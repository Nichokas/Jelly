//! Conversion lifecycle: at most one FFmpeg process per play session, bounded slots and disk.
//!
//! An HLS [`Job`] owns a directory of finished segments. Each FFmpeg run writes into its own
//! subdirectory, starting at the segment a client asked for, so a seek far ahead restarts the
//! encoder near it instead of waiting. Remuxes restart at a keyframe aligned to the segment clock.
//! Runs stop when the client stops, deletes the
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
        atomic::{AtomicU64, AtomicUsize, Ordering},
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

/// Who a conversion belongs to. Each owner has at most one conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub user: String,
    pub session: String,
    pub device: String,
}

pub struct Encodings {
    slots: Arc<Semaphore>,
    playback_probe: tokio::sync::Mutex<()>,
    root: PathBuf,
    idle: Duration,
    max_jobs: usize,
    jobs: Mutex<Vec<Arc<Job>>>,
    /// Jobs that left `jobs` and may still hold a slot. Changes with `jobs` locked.
    leaving: AtomicUsize,
    streams: Mutex<HashMap<u64, (Owner, Run)>>,
    next: AtomicU64,
}

impl Encodings {
    pub(crate) fn directory(&self) -> &Path {
        &self.root
    }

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
            playback_probe: tokio::sync::Mutex::new(()),
            root,
            idle,
            max_jobs: slots * 2 + 2,
            jobs: Mutex::default(),
            leaving: AtomicUsize::new(0),
            streams: Mutex::default(),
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
    pub(super) async fn slot(self: &Arc<Self>, owner: &Owner) -> ApiResult<OwnedSemaphorePermit> {
        self.end(|other| other == owner, None).await;
        self.acquire(owner, None)
            .await?
            .ok_or(ApiError(StatusCode::TOO_MANY_REQUESTS))
    }

    /// A free slot, or one taken from a run that a client stopped requesting or that the same
    /// device started, since a device plays one title at a time.
    ///
    /// `None` asks an HLS job to try again soon, because another job of its device has the slot and a
    /// client waits for its segment. Jobs that stopped each other then would never finish one.
    async fn acquire(
        &self,
        owner: &Owner,
        except: Option<&Job>,
    ) -> ApiResult<Option<OwnedSemaphorePermit>> {
        if let Ok(slot) = self.slots.clone().try_acquire_owned() {
            return Ok(Some(slot));
        }
        let (mut jobs, mut again) = {
            let jobs = self.jobs.lock().unwrap();
            (jobs.clone(), self.leaving.load(Ordering::Relaxed) > 0)
        };
        jobs.sort_by_key(|job| *job.touched.lock().unwrap());
        for job in jobs {
            let same_device = job.owner.user == owner.user && job.owner.device == owner.device;
            if except.is_some_and(|except| std::ptr::eq(except, &*job))
                || (job.idle() < 5.0 && !same_device)
            {
                continue;
            }
            let Ok(mut state) = job.state.try_lock() else {
                // It may be starting a run.
                again |= same_device;
                continue;
            };
            if state.run.is_none() {
                continue;
            }
            if same_device && except.is_some() && job.waiting.load(Ordering::Relaxed) > 0 {
                again = true;
                continue;
            }
            state.halt().await;
            if let Ok(slot) = self.slots.clone().try_acquire_owned() {
                return Ok(Some(slot));
            }
            again = true;
        }
        // A job that was leaving may be gone by now.
        if let Ok(slot) = self.slots.clone().try_acquire_owned() {
            return Ok(Some(slot));
        }
        if again && except.is_some() {
            return Ok(None);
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
    pub async fn end_session(self: &Arc<Self>, user: &str, session: &str) {
        if session.is_empty() {
            return;
        }
        self.end(|owner| owner.user == user && owner.session == session, None)
            .await;
    }

    async fn end(self: &Arc<Self>, matches: impl Fn(&Owner) -> bool, keep: Option<&Arc<Job>>) {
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
            self.leaving.fetch_add(gone.len(), Ordering::Relaxed);
            gone
        };
        self.remove(removed).await;
    }

    /// Finishes what taking `jobs` out of the table and counting them as leaving began. It runs on
    /// its own, so a client that disconnects cannot leave the count too high.
    async fn remove(self: &Arc<Self>, jobs: Vec<Arc<Job>>) {
        let encodings = self.clone();
        let _ = tokio::spawn(async move {
            for job in jobs {
                job.remove().await;
                encodings.leaving.fetch_sub(1, Ordering::Relaxed);
            }
        })
        .await;
    }

    /// Stops all processes before the server exits or restarts.
    pub async fn shutdown(self: &Arc<Self>) {
        self.end(|_| true, None).await;
        // A restart replaces this process, and FFmpeg would outlive it if a job were still leaving.
        while self.leaving.load(Ordering::Relaxed) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The HLS job for this owner and plan, replacing the owner's earlier conversion.
    pub async fn job(
        self: &Arc<Self>,
        app: &App,
        owner: Owner,
        media: Media,
        plan: Plan,
        boundaries: Arc<[f64]>,
        length: f64,
    ) -> ApiResult<Arc<Job>> {
        let find = |jobs: &[Arc<Job>], owner: &Owner, media: &Media, plan: &Plan| {
            jobs.iter()
                .find(|job| {
                    job.owner == *owner
                        && job.media == *media
                        && job.plan == *plan
                        && job.length == length
                        && job.boundaries == boundaries
                })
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
            boundaries: boundaries.clone(),
            length,
            dir,
            text,
            touched: Mutex::new(Instant::now()),
            waiting: AtomicUsize::new(0),
            state: tokio::sync::Mutex::default(),
        });
        let (job, evicted) = {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(existing) = find(&jobs, &job.owner, &job.media, &job.plan) {
                self.leaving.fetch_add(1, Ordering::Relaxed);
                (existing, vec![job])
            } else {
                jobs.push(job.clone());
                let mut evicted = Vec::new();
                while jobs.len() > self.max_jobs {
                    // The new job goes last: waiting requests for the others may have outrun it.
                    let oldest = (0..jobs.len())
                        .filter(|&i| {
                            jobs[i].owner.user == owner.user
                                || jobs[i].touched.lock().unwrap().elapsed().as_secs() >= 10
                        })
                        .min_by_key(|&i| {
                            (
                                i == jobs.len() - 1,
                                jobs[i].owner.user != owner.user,
                                *jobs[i].touched.lock().unwrap(),
                            )
                        })
                        .unwrap();
                    evicted.push(jobs.remove(oldest));
                }
                self.leaving.fetch_add(evicted.len(), Ordering::Relaxed);
                (job, evicted)
            }
        };
        let rejected = evicted.iter().any(|old| Arc::ptr_eq(old, &job));
        self.remove(evicted).await;
        if rejected {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS));
        }
        self.end(|other| *other == owner, Some(&job)).await;
        Ok(job)
    }

    /// Start times and the FFmpeg segment clock for this run.
    pub async fn boundaries(
        &self,
        app: &App,
        media: &Media,
        plan: &mut Plan,
        length: f64,
    ) -> ApiResult<(Arc<[f64]>, f64)> {
        let duration = media.seconds().ok_or(ApiError(StatusCode::BAD_REQUEST))?;
        if plan.copies_video() {
            let starts = keyframes(app, &media.id, media.open(app).await?, Some(self)).await?;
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
                return Ok(remux_segments(starts, length));
            }
            plan.encode_video(media);
        }
        let count = (duration / length).ceil().max(1.0) as usize;
        Ok(((0..count).map(|k| k as f64 * length).collect(), length))
    }

    /// Ends idle jobs, pauses runs far ahead of playback and drops old segments.
    async fn maintain(self: &Arc<Self>) {
        let jobs = self.jobs.lock().unwrap().clone();
        for job in jobs {
            if job.idle() > self.idle.as_secs_f64() {
                let idle = {
                    let mut jobs = self.jobs.lock().unwrap();
                    let known = jobs.len();
                    jobs.retain(|other| !Arc::ptr_eq(other, &job));
                    let idle = jobs.len() < known;
                    self.leaving.fetch_add(idle.into(), Ordering::Relaxed);
                    idle
                };
                if idle {
                    self.remove(vec![job]).await;
                }
                continue;
            }
            let Ok(mut state) = job.state.try_lock() else {
                continue;
            };
            state.refresh();
            let at = job.segment_start(state.requested);
            if let Some(active) = &state.run
                && active.process.exited().is_none()
                && job.segment_start(state.frontier()) - at > AHEAD
            {
                state.halt().await;
            }
            let stale: Vec<usize> = state
                .done
                .keys()
                .copied()
                .filter(|&index| job.segment_start(index) < at - BEHIND)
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
    /// Requests that wait for a segment.
    waiting: AtomicUsize,
    state: tokio::sync::Mutex<State>,
}

/// Counts a request as waiting until it is answered or its client leaves.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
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
    /// Set once the job was dropped for newer ones; its folder is gone.
    removed: bool,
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

impl Plan {
    /// Whether segments can only start at the keyframes of the original video.
    pub(crate) fn copies_video(&self) -> bool {
        self.video.as_ref().is_some_and(|video| video.copy)
    }

    /// Short segments start a conversion sooner. A copy is as fast at any length.
    pub(crate) fn default_segment_length(&self) -> f64 {
        if self.copies_video() { 6.0 } else { 3.0 }
    }
}

const EVERY_KEYFRAME: f64 = 0.001;

/// Like FFmpeg's HLS muxer, pick the first keyframe at or after each
/// cumulative deadline. A four-second GOP and six-second target yield
/// alternating eight- and four-second segments. If there is no nearby
/// aligned seek point, retain individual GOPs to bound seek latency.
fn remux_segments(starts: Vec<f64>, length: f64) -> (Arc<[f64]>, f64) {
    let mut grouped = vec![0.0];
    let mut anchor = 0.0;
    for &start in &starts[1..] {
        let deadline = grouped.len() as f64 * length;
        if start < deadline {
            continue;
        }
        if start == deadline {
            anchor = start;
        } else if start - anchor > GAP {
            return (starts.into(), EVERY_KEYFRAME);
        }
        grouped.push(start);
    }
    (grouped.into(), length)
}

impl Job {
    fn segment_start(&self, index: usize) -> f64 {
        // FFmpeg can write an extra segment if the scan underestimated the duration.
        self.boundaries[index.min(self.boundaries.len() - 1)]
    }

    fn restart_index(&self, requested: usize) -> usize {
        if !self.plan.copies_video() || self.length == EVERY_KEYFRAME {
            return requested;
        }
        // FFmpeg counts deadlines from its first packet. Starting on an
        // off-grid keyframe could shift all subsequent segments after a seek.
        (0..=requested)
            .rev()
            .find(|&i| self.boundaries[i] == i as f64 * self.length)
            .unwrap_or(0)
    }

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
        state.removed = true;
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
        let _waiting = Waiting::new(&self.waiting);
        loop {
            let started = {
                let mut state = self.state.lock().await;
                // Newer play sessions took this job's place, as when every slot is busy.
                if state.removed {
                    return Err(ApiError(StatusCode::TOO_MANY_REQUESTS));
                }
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
                        self.segment_start(wanted) - self.segment_start(state.frontier()),
                    )
                });
                let restart = self.restart_index(wanted);
                match running {
                    Some((start, None, ahead)) if start <= wanted && ahead <= GAP => true,
                    Some((start, Some(_), _)) if start == restart => {
                        state.halt().await;
                        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
                    }
                    _ => self.start(&mut state, encodings, app, restart).await?,
                }
            };
            if Instant::now() > deadline {
                return Err(ApiError(if started {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Starts a run at a segment. `false` means that no slot is free yet.
    async fn start(
        &self,
        state: &mut State,
        encodings: &Encodings,
        app: &App,
        index: usize,
    ) -> ApiResult<bool> {
        let failure = || ApiError(StatusCode::INTERNAL_SERVER_ERROR);
        state.halt().await;
        let Some(slot) = encodings.acquire(&self.owner, Some(self)).await? else {
            return Ok(false);
        };
        state.runs += 1;
        let dir = self.dir.join(format!("run{}", state.runs));
        tokio::fs::create_dir(&dir).await.map_err(|_| failure())?;
        if let Some(text) = &self.text {
            tokio::fs::write(dir.join("burn.srt"), text)
                .await
                .map_err(|_| failure())?;
        }
        let file = self.media.open(app).await?;
        let copy = self.plan.copies_video();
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
            // Encoded keyframes are already forced at the requested cadence. Audio can be cut
            // anywhere, so it needs the length.
            .args([
                "-hls_time",
                &if copy || self.plan.video.is_none() {
                    self.length
                } else {
                    EVERY_KEYFRAME
                }
                .to_string(),
                "-hls_list_size",
                "0",
            ])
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
            // Apply the transport offset after decoding and filtering. Seek
            // points, forced keyframes and burned subtitles remain in media time.
            command
                .args(["-hls_segment_type", "mpegts", "-output_ts_offset"])
                .arg(crate::hls::TS_OFFSET_SECONDS.to_string());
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
        Ok(true)
    }
}

// Keyframe extraction, shared by remuxed HLS playlists and the Keyframe Extractor task.

/// Seconds a playlist request may wait for FFprobe to list a file's keyframes.
const PLAYBACK_PROBE: Duration = Duration::from_secs(120);
/// Seconds the scheduled task gives one file, which may be large or on slow storage.
const TASK_PROBE: Duration = Duration::from_secs(1800);
/// Keyframes kept for one file. Files with more, such as all-intra video, would remux into
/// segments too short to be useful, so they are cached empty and converted instead.
const MAX_KEYFRAMES: usize = 100_000;
/// Longest FFprobe output line accepted, which in practice is a time and its flags.
const MAX_LINE: u64 = 256;
/// Items the task reads from the database before it probes them.
const TASK_PAGE: i64 = 64;

/// Size and modification time in nanoseconds of an opened file, which identify its contents
/// for the keyframe cache.
fn stamp(file: &std::fs::File) -> ApiResult<(i64, i64)> {
    let failure = |_| ApiError(StatusCode::INTERNAL_SERVER_ERROR);
    let metadata = file.metadata().map_err(failure)?;
    let modified = metadata.modified().map_err(failure)?;
    let nanos = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    };
    Ok((i64::try_from(metadata.len()).unwrap_or(i64::MAX), nanos))
}

fn encode(times: &[f64]) -> Vec<u8> {
    times.iter().flat_map(|time| time.to_le_bytes()).collect()
}

fn decode(blob: &[u8]) -> Arc<[f64]> {
    let (chunks, _) = blob.as_chunks::<8>();
    chunks
        .iter()
        .take(MAX_KEYFRAMES)
        .map(|bytes| f64::from_le_bytes(*bytes))
        .filter(|time| time.is_finite())
        .collect()
}

/// Keyframe times of an indexed video's first video track, sorted, from the persistent cache
/// while the opened file keeps the size and modification time it was probed with. A miss
/// probes `file` and replaces the item's entry. No database connection is held while probing.
async fn keyframes(
    app: &App,
    id: &str,
    file: std::fs::File,
    playback: Option<&Encodings>,
) -> ApiResult<Arc<[f64]>> {
    let (size, mtime) = stamp(&file)?;
    let cached = || async {
        let cached: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT times FROM keyframes WHERE item_id=? AND size=? AND mtime_ns=?",
        )
        .bind(id)
        .bind(size)
        .bind(mtime)
        .fetch_optional(&app.db)
        .await?;
        Ok::<_, ApiError>(cached.map(|blob| decode(&blob)))
    };
    if let Some(times) = cached().await? {
        return Ok(times);
    }
    // The scheduled extractor is serial and can take half an hour per file.
    // Keep one independent playback slot and reuse a concurrent request's result.
    let (_guard, limit) = if let Some(encoder) = playback {
        let guard = tokio::time::timeout(Duration::from_secs(5), encoder.playback_probe.lock())
            .await
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        if let Some(times) = cached().await? {
            return Ok(times);
        }
        (Some(guard), PLAYBACK_PROBE)
    } else {
        (None, TASK_PROBE)
    };
    let times = probe(file, limit).await?;
    // The item may have been removed while it was probed; then there is nothing to cache.
    sqlx::query(
        "INSERT INTO keyframes(item_id,size,mtime_ns,times) SELECT id,?,?,? FROM items WHERE id=?
         ON CONFLICT(item_id) DO UPDATE SET size=excluded.size, mtime_ns=excluded.mtime_ns,
             times=excluded.times",
    )
    .bind(size)
    .bind(mtime)
    .bind(encode(&times))
    .bind(id)
    .execute(&app.db)
    .await?;
    Ok(times.into())
}

/// Lists keyframe packet times with FFprobe, reading its output a line at a time. A file with
/// more than [`MAX_KEYFRAMES`] keyframes yields none, so its video is converted.
async fn probe(file: std::fs::File, limit: Duration) -> ApiResult<Vec<f64>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let unavailable = || ApiError(StatusCode::SERVICE_UNAVAILABLE);
    let mut command = Command::new("ffprobe");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .kill_on_drop(true)
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-v",
            "error",
            "-max_alloc",
            "268435456",
            // As in the conversion itself, room for 8K DCI frames.
            "-max_pixels",
            "35651584",
            "-max_streams",
            "128",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
        ])
        .args([DEMUXERS, "-threads", "1", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg("/proc/self/fd/0");
    let mut child = command.spawn().map_err(|_| unavailable())?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    let read = async {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut times = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| unavailable())?;
            if read == 0 {
                break;
            }
            if line.last() != Some(&b'\n') && read as u64 == MAX_LINE {
                return Err(unavailable());
            }
            let Some(time) = std::str::from_utf8(&line).ok().and_then(keyframe) else {
                continue;
            };
            if times.len() == MAX_KEYFRAMES {
                return Ok(Vec::new());
            }
            times.push(time);
        }
        let status = child.wait().await.map_err(|_| unavailable())?;
        if !status.success() {
            return Err(unavailable());
        }
        Ok(times)
    };
    let mut times = tokio::time::timeout(limit, read)
        .await
        .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT))??;
    times.sort_by(f64::total_cmp);
    times.dedup();
    Ok(times)
}

/// The time of a keyframe packet in a `pts_time,flags` line.
fn keyframe(line: &str) -> Option<f64> {
    let (time, flags) = line.trim_end().split_once(',')?;
    let time: f64 = time.parse().ok()?;
    (flags.contains('K') && time.is_finite()).then_some(time)
}

/// Jellyfin's Keyframe Extractor: caches the keyframes of every indexed video, so remuxed
/// HLS playlists need no probe at playback. It runs one probe at a time and takes no
/// conversion slot, so it works with conversion disabled and never delays playback. A file
/// that cannot be opened or probed is skipped, as Jellyfin does.
pub(crate) async fn extract_keyframes(app: &App) -> ApiResult<()> {
    let mut after = String::new();
    loop {
        let page: Vec<(String, String)> = sqlx::query_as(
            "SELECT id,path FROM items WHERE kind='Movie' AND id>? ORDER BY id LIMIT ?",
        )
        .bind(&after)
        .bind(TASK_PAGE)
        .fetch_all(&app.db)
        .await?;
        let Some((last, _)) = page.last() else {
            return Ok(());
        };
        after = last.clone();
        for (id, path) in page {
            let opened = super::open_path(app, &path).await;
            let result = match opened {
                Ok(file) => keyframes(app, &id, file, None).await.map(drop),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                eprintln!("Keyframe Extractor: skipped {path}: {}", error.0);
            }
        }
    }
}

#[cfg(test)]
mod keyframe_tests {
    use super::*;

    #[test]
    fn remux_follows_cumulative_deadlines_and_bounds_seeks() {
        let keys = vec![0., 4., 8., 12., 16., 20., 24.];
        let (starts, length) = remux_segments(keys, 6.);
        assert_eq!(&*starts, &[0., 8., 12., 20., 24.]);
        assert_eq!(length, 6.);
        let irregular = vec![0., 3., 6.1, 11., 13., 19., 23., 25.];
        let (starts, length) = remux_segments(irregular.clone(), 6.);
        assert_eq!(&*starts, &irregular);
        assert_eq!(length, EVERY_KEYFRAME);
    }

    #[test]
    fn keyframe_lines_and_cache_encoding() {
        assert_eq!(keyframe("3.000000,K__\n"), Some(3.0));
        assert_eq!(keyframe("3.041667,___\n"), None);
        assert_eq!(keyframe("N/A,K__\n"), None);
        assert_eq!(keyframe("nan,K__"), None);
        assert_eq!(keyframe("garbage"), None);
        let times = [0.0, 3.0, 6.5];
        assert_eq!(&*decode(&encode(&times)), &times);
        let mut corrupt = encode(&[1.0, f64::NAN]);
        corrupt.push(7);
        assert_eq!(&*decode(&corrupt), &[1.0]);
    }
}
