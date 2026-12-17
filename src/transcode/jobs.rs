//! Conversion lifecycle: at most one FFmpeg process per play session, bounded slots and disk.
//!
//! An HLS [`Job`] owns a directory of finished segments. Each FFmpeg run writes into its own
//! subdirectory, starting at the segment a client asked for, so a seek far ahead restarts the
//! encoder there instead of waiting. Every keyframe the run writes starts a segment, which keeps
//! segment boundaries identical across runs. Runs stop when the client stops, deletes the
//! encoding, goes idle, or gets far ahead of playback.
use super::{Media, Output, Plan, Run, ffmpeg};
use crate::{ApiError, ApiResult, App, scan::DEMUXERS};
use axum::http::StatusCode;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    sync::{OwnedSemaphorePermit, Semaphore},
};

/// Seconds a run may encode ahead of the last requested segment before it pauses.
const AHEAD: f64 = 90.0;
/// Seconds of finished segments kept behind the last requested segment.
const BEHIND: f64 = 60.0;
/// A request this many seconds past the encoder's progress restarts it there.
const GAP: f64 = 24.0;

/// Keyframe times of a file, keyed by item and size.
type Keyframes = Arc<[f64]>;

/// Who a conversion belongs to. Each owner has at most one conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub user: String,
    pub session: String,
    pub device: String,
}

pub struct Encodings {
    slots: Arc<Semaphore>,
    root: PathBuf,
    idle: Duration,
    max_jobs: usize,
    jobs: Mutex<Vec<Arc<Job>>>,
    streams: Mutex<HashMap<u64, (Owner, Run)>>,
    keyframes: Mutex<HashMap<(String, i64), Keyframes>>,
    next: AtomicU64,
}

impl Encodings {
    /// Prepares the cache directory, removing what an earlier process left there.
    pub fn new(root: PathBuf, slots: usize, idle: Duration) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&root)?;
        for entry in std::fs::read_dir(&root)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("job-") || name.starts_with("scratch-") {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        let encodings = Arc::new(Self {
            slots: Arc::new(Semaphore::new(slots)),
            root,
            idle,
            max_jobs: slots * 2 + 2,
            jobs: Mutex::default(),
            streams: Mutex::default(),
            keyframes: Mutex::default(),
            next: AtomicU64::new(0),
        });
        let weak = Arc::downgrade(&encodings);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(encodings) = weak.upgrade() else {
                    return;
                };
                encodings.maintain().await;
            }
        });
        Ok(encodings)
    }

    /// A slot for universal audio conversion, which belongs to no session.
    pub fn audio_slot(&self) -> ApiResult<OwnedSemaphorePermit> {
        self.slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))
    }

    /// A slot for a new progressive conversion, ending the owner's other conversions first.
    pub(super) async fn slot(&self, owner: &Owner) -> ApiResult<OwnedSemaphorePermit> {
        self.end(|other| other == owner, None).await;
        self.acquire(owner, None).await
    }

    /// A free slot, or one taken from a run that a client stopped requesting or that the same
    /// device started, since a device plays one title at a time.
    async fn acquire(
        &self,
        owner: &Owner,
        except: Option<&Job>,
    ) -> ApiResult<OwnedSemaphorePermit> {
        if let Ok(slot) = self.slots.clone().try_acquire_owned() {
            return Ok(slot);
        }
        let mut jobs = self.jobs.lock().unwrap().clone();
        jobs.sort_by_key(|job| *job.touched.lock().unwrap());
        for job in jobs {
            let same_device = job.owner.user == owner.user && job.owner.device == owner.device;
            if except.is_some_and(|except| std::ptr::eq(except, &*job))
                || (job.idle() < 5.0 && !same_device)
            {
                continue;
            }
            if let Ok(mut state) = job.state.try_lock()
                && state.run.is_some()
            {
                state.halt().await;
                if let Ok(slot) = self.slots.clone().try_acquire_owned() {
                    return Ok(slot);
                }
            }
        }
        Err(ApiError(StatusCode::TOO_MANY_REQUESTS))
    }

    /// Keeps a progressive conversion registered until the response body is dropped.
    pub(super) fn register(self: &Arc<Self>, owner: Owner, run: Run) -> Registration {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.streams.lock().unwrap().insert(id, (owner, run));
        Registration {
            encodings: self.clone(),
            id,
        }
    }

    pub(super) fn scratch(&self) -> ApiResult<Scratch> {
        let path = self
            .root
            .join(format!("scratch-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&path).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        Ok(Scratch(path))
    }

    /// Stops every conversion of a play session, as `DELETE /Videos/ActiveEncodings` asks.
    pub async fn end_session(&self, user: &str, session: &str) {
        if session.is_empty() {
            return;
        }
        self.end(|owner| owner.user == user && owner.session == session, None)
            .await;
    }

    async fn end(&self, matches: impl Fn(&Owner) -> bool, keep: Option<&Arc<Job>>) {
        let runs: Vec<Run> = {
            let mut streams = self.streams.lock().unwrap();
            let ids: Vec<u64> = streams
                .iter()
                .filter(|(_, (owner, _))| matches(owner))
                .map(|(id, _)| *id)
                .collect();
            ids.iter()
                .filter_map(|id| streams.remove(id).map(|(_, run)| run))
                .collect()
        };
        for run in runs {
            run.stop().await;
        }
        let removed: Vec<Arc<Job>> = {
            let mut jobs = self.jobs.lock().unwrap();
            let (gone, kept) = jobs.drain(..).partition(|job| {
                matches(&job.owner) && keep.is_none_or(|keep| !Arc::ptr_eq(keep, job))
            });
            *jobs = kept;
            gone
        };
        for job in removed {
            job.remove().await;
        }
    }

    /// Stops all processes before the server exits or restarts.
    pub async fn shutdown(&self) {
        self.end(|_| true, None).await;
    }

    /// The HLS job for this owner and plan, replacing the owner's earlier conversion.
    pub async fn job(
        &self,
        app: &App,
        owner: Owner,
        media: Media,
        plan: Plan,
        boundaries: Arc<[f64]>,
        length: f64,
    ) -> ApiResult<Arc<Job>> {
        let find = |jobs: &[Arc<Job>], owner: &Owner, media: &Media, plan: &Plan| {
            jobs.iter()
                .find(|job| job.owner == *owner && job.media == *media && job.plan == *plan)
                .cloned()
        };
        if let Some(job) = find(&self.jobs.lock().unwrap(), &owner, &media, &plan) {
            job.touch();
            return Ok(job);
        }
        let text = super::burn_text(app, &media, &plan, 0).await?;
        let dir = self
            .root
            .join(format!("job-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir(&dir)
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        let job = Arc::new(Job {
            owner: owner.clone(),
            media,
            plan,
            boundaries,
            length,
            dir,
            text,
            touched: Mutex::new(Instant::now()),
            state: tokio::sync::Mutex::default(),
        });
        let (job, evicted) = {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(existing) = find(&jobs, &job.owner, &job.media, &job.plan) {
                (existing, vec![job])
            } else {
                jobs.push(job.clone());
                let mut evicted = Vec::new();
                while jobs.len() > self.max_jobs {
                    let oldest = (0..jobs.len())
                        .min_by_key(|&i| *jobs[i].touched.lock().unwrap())
                        .unwrap();
                    evicted.push(jobs.remove(oldest));
                }
                (job, evicted)
            }
        };
        for stale in evicted {
            stale.remove().await;
        }
        self.end(|other| *other == owner, Some(&job)).await;
        Ok(job)
    }

    /// Segment start times. Remuxed video follows its keyframes; encoded video uses `length`.
    pub async fn boundaries(
        &self,
        app: &App,
        media: &Media,
        plan: &mut Plan,
        length: f64,
    ) -> ApiResult<Arc<[f64]>> {
        let duration = media.seconds().ok_or(ApiError(StatusCode::BAD_REQUEST))?;
        if plan.video.copy {
            let starts = self.keyframes(app, media).await?;
            let mut starts: Vec<f64> = starts
                .iter()
                .copied()
                .filter(|time| *time > 0.0 && *time < duration - 0.1)
                .collect();
            starts.insert(0, 0.0);
            let usable = starts
                .iter()
                .chain([&duration])
                .zip(&starts[1..])
                .all(|(a, b)| b - a <= 12.0)
                && duration - starts[starts.len() - 1] <= 12.0;
            if usable {
                return Ok(starts.into());
            }
            plan.encode_video(media);
        }
        let count = (duration / length).ceil().max(1.0) as usize;
        Ok((0..count).map(|k| k as f64 * length).collect())
    }

    async fn keyframes(&self, app: &App, media: &Media) -> ApiResult<Arc<[f64]>> {
        let key = (media.id.clone(), media.size);
        if let Some(found) = self.keyframes.lock().unwrap().get(&key) {
            return Ok(found.clone());
        }
        let file = media.open(app).await?;
        let mut command = Command::new("ffprobe");
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .kill_on_drop(true)
            .stdin(file)
            .stderr(Stdio::null())
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
            ])
            .args([DEMUXERS, "-select_streams", "v:0", "-show_entries"])
            .args(["packet=pts_time,flags", "-of", "csv=p=0", "/proc/self/fd/0"]);
        let output = tokio::time::timeout(Duration::from_secs(120), command.output())
            .await
            .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT))?
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        let mut times: Vec<f64> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (time, flags) = line.split_once(',')?;
                flags.contains('K').then(|| time.parse().ok())?
            })
            .collect();
        times.sort_by(f64::total_cmp);
        times.dedup();
        let times: Arc<[f64]> = times.into();
        let mut cache = self.keyframes.lock().unwrap();
        if cache.len() >= 32 {
            cache.clear();
        }
        cache.insert(key, times.clone());
        Ok(times)
    }

    /// Ends idle jobs, pauses runs far ahead of playback and drops old segments.
    async fn maintain(&self) {
        let jobs = self.jobs.lock().unwrap().clone();
        for job in jobs {
            if job.idle() > self.idle.as_secs_f64() {
                self.jobs
                    .lock()
                    .unwrap()
                    .retain(|other| !Arc::ptr_eq(other, &job));
                job.remove().await;
                continue;
            }
            let Ok(mut state) = job.state.try_lock() else {
                continue;
            };
            state.refresh();
            let at = job.boundaries[state.requested.min(job.boundaries.len() - 1)];
            if let Some(active) = &state.run
                && active.process.exited().is_none()
                && job.boundaries[state.frontier()] - at > AHEAD
            {
                state.halt().await;
            }
            let stale: Vec<usize> = state
                .done
                .keys()
                .copied()
                .filter(|&index| job.boundaries[index] < at - BEHIND)
                .collect();
            for index in stale {
                if let Some(path) = state.done.remove(&index) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
        }
    }
}

/// Removes a progressive conversion from the registry and stops it when the response ends.
pub struct Registration {
    encodings: Arc<Encodings>,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let run = self.encodings.streams.lock().unwrap().remove(&self.id);
        drop(run);
    }
}

/// A private working directory, deleted when dropped.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Job {
    owner: Owner,
    pub media: Media,
    pub plan: Plan,
    pub boundaries: Arc<[f64]>,
    length: f64,
    dir: PathBuf,
    text: Option<String>,
    touched: Mutex<Instant>,
    state: tokio::sync::Mutex<State>,
}

struct Active {
    start: usize,
    dir: PathBuf,
    process: Run,
}

#[derive(Default)]
struct State {
    run: Option<Active>,
    done: BTreeMap<usize, PathBuf>,
    init: Option<PathBuf>,
    requested: usize,
    runs: u32,
}

impl State {
    fn refresh(&mut self) {
        if let Some(dir) = self.run.as_ref().map(|active| active.dir.clone()) {
            self.record(&dir);
        }
    }

    /// Records the segments a run has finished, which FFmpeg lists in its playlist.
    fn record(&mut self, dir: &Path) {
        let Ok(playlist) = std::fs::read_to_string(dir.join("index.m3u8")) else {
            return;
        };
        for line in playlist.lines().filter(|line| !line.starts_with('#')) {
            let Some(index) = line
                .split_once('.')
                .and_then(|(stem, _)| stem.parse::<usize>().ok())
            else {
                continue;
            };
            let path = dir.join(line);
            if self.init.is_none() && dir.join("init.mp4").exists() {
                self.init = Some(dir.join("init.mp4"));
            }
            if let Some(previous) = self.done.insert(index, path.clone())
                && previous != path
            {
                let _ = std::fs::remove_file(previous);
            }
        }
    }

    /// The last finished segment of the current run, or where it started.
    fn frontier(&self) -> usize {
        let Some(active) = &self.run else { return 0 };
        self.done
            .range(active.start..)
            .next_back()
            .map_or(active.start, |(index, _)| *index)
    }

    /// Stops the current run and deletes the segments it left unfinished.
    async fn halt(&mut self) {
        let Some(active) = self.run.take() else {
            return;
        };
        let dir = active.dir;
        active.process.stop().await;
        self.record(&dir);
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let kept =
                self.done.values().any(|done| *done == path) || self.init.as_ref() == Some(&path);
            if !kept {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }
}

impl Job {
    fn touch(&self) {
        *self.touched.lock().unwrap() = Instant::now();
    }

    fn idle(&self) -> f64 {
        self.touched.lock().unwrap().elapsed().as_secs_f64()
    }

    async fn remove(&self) {
        let mut state = self.state.lock().await;
        state.halt().await;
        state.done.clear();
        state.init = None;
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
    }

    /// Opens a finished segment, or the fMP4 initialization segment for `None`.
    pub async fn segment(
        &self,
        encodings: &Encodings,
        app: &App,
        index: Option<usize>,
    ) -> ApiResult<tokio::fs::File> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            {
                let mut state = self.state.lock().await;
                self.touch();
                if let Some(index) = index {
                    state.requested = index;
                }
                state.refresh();
                let ready = match index {
                    Some(index) => state.done.get(&index),
                    None => state.init.as_ref(),
                };
                if let Some(path) = ready
                    && let Ok(file) = tokio::fs::File::open(path).await
                {
                    return Ok(file);
                }
                let wanted = index.unwrap_or(state.requested);
                let running = state.run.as_ref().map(|active| {
                    (
                        active.start,
                        active.process.exited(),
                        self.boundaries[wanted] - self.boundaries[state.frontier()],
                    )
                });
                match running {
                    Some((start, None, ahead)) if start <= wanted && ahead <= GAP => {}
                    Some((start, Some(_), _)) if start == wanted => {
                        state.halt().await;
                        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
                    }
                    _ => self.start(&mut state, encodings, app, wanted).await?,
                }
            }
            if Instant::now() > deadline {
                return Err(ApiError(StatusCode::GATEWAY_TIMEOUT));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn start(
        &self,
        state: &mut State,
        encodings: &Encodings,
        app: &App,
        index: usize,
    ) -> ApiResult<()> {
        let failure = || ApiError(StatusCode::INTERNAL_SERVER_ERROR);
        state.halt().await;
        let slot = encodings.acquire(&self.owner, Some(self)).await?;
        state.runs += 1;
        let dir = self.dir.join(format!("run{}", state.runs));
        tokio::fs::create_dir(&dir).await.map_err(|_| failure())?;
        if let Some(text) = &self.text {
            tokio::fs::write(dir.join("burn.srt"), text)
                .await
                .map_err(|_| failure())?;
        }
        let file = self.media.open(app).await?;
        let copy = self.plan.video.copy;
        // Demuxers may land on an earlier keyframe; `-copypriorss 0` drops what precedes the seek,
        // and the margin absorbs rounding in the probed keyframe time.
        let seek = self.boundaries[index] - if copy { 0.0005 } else { 0.0 };
        let mut command = ffmpeg(file, &dir, (index > 0).then_some(seek));
        let extension = self.plan.output.extension();
        command
            .args(self.plan.encoding((!copy).then_some(self.length)))
            .args([
                "-copyts",
                "-avoid_negative_ts",
                "disabled",
                "-muxdelay",
                "0",
            ])
            .args(["-max_muxing_queue_size", "2048", "-f", "hls"])
            // Every keyframe starts a segment, so runs started anywhere agree on boundaries.
            .args(["-hls_time", "0.001", "-hls_list_size", "0"])
            .args(["-hls_playlist_type", "event", "-start_number"])
            .arg(index.to_string());
        if self.plan.output == Output::Fmp4 {
            command.args([
                "-hls_segment_type",
                "fmp4",
                "-hls_fmp4_init_filename",
                "init.mp4",
            ]);
        } else {
            command.args(["-hls_segment_type", "mpegts"]);
        }
        command
            .arg("-hls_segment_filename")
            .arg(format!("%d.{extension}"))
            .arg("index.m3u8");
        if let Ok(log) = std::fs::File::create(dir.join("ffmpeg.log")) {
            command.stderr(log);
        }
        let child = command
            .spawn()
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        state.run = Some(Active {
            start: index,
            dir,
            process: Run::spawn(child, slot),
        });
        Ok(())
    }
}
