//! `jelly import <data> <config>` copies a Jellyfin 12.4 server into Jelly's own database.
//!
//! The Jellyfin files are opened read-only. A run adds what Jelly lacks and never undoes work
//! done in Jelly, so it can run beside a live Jellyfin and again at the moment of the switch:
//! an account that already exists keeps its password and policy, one that was deleted stays deleted,
//! and only sign-ins made since the last run are added. A watch state that changed in Jelly gives way only to a later play date. Item ids differ between the servers, so titles match by path.

use crate::{
    App, artwork, auth, dates,
    image_store::ImageStore,
    library::{MOVIES, MUSIC, TV},
    metadata,
    providers::{self, remote::Picture},
    stream::open_media_file,
    subtitles,
};
use anyhow::{Context, Result, ensure};
use jiff::{Timestamp, civil::DateTime};
use roxmltree::{Document, Node};
use serde_json::{Map, Value, json};
use sqlx::{
    FromRow, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    types::Json,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

mod activity;
mod groups;
mod plugins;

pub struct Source {
    db: SqlitePool,
    /// Jellyfin's `--datadir`, which holds `data/jellyfin.db` and `metadata/`.
    data: PathBuf,
    /// Jellyfin's `--configdir`, which holds `system.xml`.
    config: PathBuf,
    /// Jelly account ids by Jellyfin account id.
    accounts: HashMap<String, String>,
    folders: Folders,
    /// When this run started, in Jellyfin's date format.
    started: String,
    /// When the last complete run started. `None` until one completes, so a failed first run
    /// still brings the server settings over when it is repeated.
    last: Option<String>,
    report: Report,
}

#[derive(Default)]
struct Report {
    counts: BTreeMap<&'static str, usize>,
    warnings: Vec<String>,
}

impl Report {
    fn add(&mut self, what: &'static str, count: usize) {
        *self.counts.entry(what).or_default() += count;
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }
}

/// Jellyfin library ids and the built-in Jelly library that holds the same media.
#[derive(Default)]
struct Folders(Vec<(String, Option<&'static str>)>);

impl Folders {
    fn builtin(&self, id: &str) -> Option<&'static str> {
        self.0.iter().find(|(own, _)| own == id)?.1
    }

    /// For ordering and display, where a wrong guess hides nothing.
    fn display(&self, ids: &[String]) -> Vec<&'static str> {
        let mut found = Vec::new();
        for id in ids.iter().filter_map(|id| self.builtin(id)) {
            if !found.contains(&id) {
                found.push(id);
            }
        }
        found
    }

    /// For permissions. Jelly keeps all movies in one library, so an account that may see only
    /// one of two Jellyfin movie libraries gets neither.
    fn granted(&self, ids: &[String]) -> Vec<&'static str> {
        self.display(ids)
            .into_iter()
            .filter(|builtin| {
                self.0
                    .iter()
                    .all(|(id, target)| *target != Some(*builtin) || ids.contains(id))
            })
            .collect()
    }
}

fn simple(id: &str) -> String {
    id.replace('-', "").to_ascii_lowercase()
}

fn date(text: &str) -> Option<Timestamp> {
    let date = dates::from_utc(DateTime::strptime("%Y-%m-%d %H:%M:%S%.f", text).ok()?);
    // Jellyfin writes year 1 for "never".
    (date.as_second() > 0).then_some(date)
}

fn premiere(text: &str) -> Option<String> {
    let date = DateTime::strptime("%Y-%m-%d %H:%M:%S%.f", text).ok()?;
    (date.year() > 1).then(|| dates::zulu(dates::from_utc(date), 0))
}

fn list(text: Option<&str>) -> Vec<String> {
    text.unwrap_or_default()
        .split('|')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(FromRow)]
#[sqlx(rename_all = "PascalCase")]
struct Account {
    id: String,
    username: String,
    password: Option<String>,
    authentication_provider_id: String,
    audio_language_preference: Option<String>,
    subtitle_language_preference: Option<String>,
    display_collections_view: bool,
    display_missing_episodes: bool,
    enable_next_episode_auto_play: bool,
    hide_played_in_latest: bool,
    play_default_audio_track: bool,
    remember_audio_selections: bool,
    remember_subtitle_selections: bool,
    subtitle_mode: i64,
    sync_play_access: i64,
    login_attempts_before_lockout: Option<i64>,
    max_active_sessions: i64,
    max_parental_rating_score: Option<i64>,
    max_parental_rating_sub_score: Option<i64>,
    remote_client_bitrate_limit: Option<i64>,
    last_login_date: Option<String>,
}

/// `PermissionKind` in Jellyfin 12.4, for the permissions Jelly enforces.
const PERMISSIONS: [(i64, &str); 17] = [
    (0, "IsAdministrator"),
    (1, "IsHidden"),
    (2, "IsDisabled"),
    (4, "EnableRemoteAccess"),
    (5, "EnableLiveTvManagement"),
    (6, "EnableLiveTvAccess"),
    (7, "EnableMediaPlayback"),
    (8, "EnableAudioPlaybackTranscoding"),
    (9, "EnableVideoPlaybackTranscoding"),
    (10, "EnableContentDeletion"),
    (11, "EnableContentDownloading"),
    (16, "EnableAllFolders"),
    (19, "EnablePlaybackRemuxing"),
    (21, "EnableCollectionManagement"),
    (22, "EnableSubtitleManagement"),
    (23, "EnableLyricManagement"),
    // Jelly cannot limit an account to some devices.
    (14, ALL_DEVICES),
];
const ALL_DEVICES: &str = "EnableAllDevices";

/// `PreferenceKind` in Jellyfin 12.4.
const BLOCKED_TAGS: i64 = 0;
const ENABLED_FOLDERS: i64 = 5;
const DELETION_FOLDERS: i64 = 6;
const LATEST_EXCLUDES: i64 = 7;
const MEDIA_EXCLUDES: i64 = 8;
const GROUPED_FOLDERS: i64 = 9;
const BLOCK_UNRATED: i64 = 10;
const ORDERED_VIEWS: i64 = 11;
const ALLOWED_TAGS: i64 = 12;

const SUBTITLE_MODES: [&str; 5] = ["Default", "Always", "OnlyForced", "None", "Smart"];
const SYNC_PLAY: [&str; 3] = ["CreateAndJoinGroups", "JoinGroups", "None"];
const HOME_SECTIONS: [&str; 10] = [
    "none",
    "smalllibrarytiles",
    "librarybuttons",
    "activerecordings",
    "resume",
    "resumeaudio",
    "latestmedia",
    "nextup",
    "livetv",
    "resumebook",
];

/// The most bytes read from one picture or subtitle. Real ones are far smaller.
const MAX_BYTES: u64 = 32 * 1024 * 1024;

impl Source {
    pub async fn open(data: PathBuf, config: PathBuf) -> Result<Self> {
        let (data, config) = (std::path::absolute(data)?, std::path::absolute(config)?);
        let file = data.join("data/jellyfin.db");
        ensure!(
            file.is_file(),
            "{} is missing or not readable",
            file.display()
        );
        // SQLite needs a shared memory file for a write-ahead log. A stopped Jellyfin leaves
        // neither, and this account cannot create one in Jellyfin's directory.
        let live = data.join("data/jellyfin.db-wal").exists();
        let options = SqliteConnectOptions::new()
            .filename(&file)
            .read_only(true)
            .immutable(!live);
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .with_context(|| format!("Cannot open {}", file.display()))?;
        let mut folders = Folders::default();
        let mut report = Report::default();
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT Id,Name,Data->>'CollectionType' FROM BaseItems
             WHERE Type='MediaBrowser.Controller.Entities.CollectionFolder'",
        )
        .fetch_all(&db)
        .await
        .context("This is not a Jellyfin 12.4 database")?;
        for (id, name, kind) in rows {
            let builtin = match kind.as_deref() {
                Some("movies") => Some(MOVIES),
                Some("tvshows") => Some(TV),
                Some("music") => Some(MUSIC),
                Some("boxsets") => None,
                other => {
                    report.warn(format!(
                        "Library {} has type {}. Add it again in the dashboard.",
                        name.unwrap_or_default(),
                        other.unwrap_or("mixed")
                    ));
                    None
                }
            };
            folders.0.push((simple(&id), builtin));
        }
        Ok(Self {
            db,
            data,
            config,
            accounts: HashMap::new(),
            folders,
            started: dates::utc(Timestamp::now())
                .strftime("%Y-%m-%d %H:%M:%S%.6f")
                .to_string(),
            last: None,
            report,
        })
    }

    /// Copies the server id, accounts, sign-ins and API keys. Runs before Jelly reads its id.
    pub async fn accounts(&mut self, jelly: &SqlitePool, images: &ImageStore) -> Result<()> {
        let accounts: Vec<Account> = sqlx::query_as("SELECT * FROM Users ORDER BY InternalId")
            .fetch_all(&self.db)
            .await
            .context("Unsupported Jellyfin account table")?;
        ensure!(!accounts.is_empty(), "This Jellyfin has no accounts");
        let mut tx = jelly.begin_with("BEGIN IMMEDIATE").await?;
        let fresh: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM users)")
            .fetch_one(&mut *tx)
            .await?;
        self.last = sqlx::query_scalar("SELECT value FROM settings WHERE key='jellyfin_import'")
            .fetch_optional(&mut *tx)
            .await?;
        // Beside a running Jellyfin, clients that saw both under one id would merge them into one server.
        let own_id = std::env::var("JFRS_IMPORT_OWN_ID").is_ok_and(|value| value == "1");
        if fresh || own_id {
            // Clients file their sign-in under the server id.
            let id = std::fs::read_to_string(self.data.join("data/device.txt"))
                .context("Cannot read Jellyfin's server id")?;
            let id = Uuid::parse_str(id.trim_start_matches('\u{feff}').trim())
                .context("Invalid Jellyfin server id")?
                .simple()
                .to_string();
            if own_id {
                let current: Option<String> =
                    sqlx::query_scalar("SELECT value FROM settings WHERE key='id'")
                        .fetch_optional(&mut *tx)
                        .await?;
                ensure!(
                    current.as_deref() != Some(id.as_str()),
                    "This database answers with Jellyfin's server id. Set JFRS_DB to a new file."
                );
            } else {
                sqlx::query("INSERT OR REPLACE INTO settings VALUES ('id',?)")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let copied: Option<Json<HashSet<String>>> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='jellyfin_accounts'")
                .fetch_optional(&mut *tx)
                .await?;
        let mut seen: HashSet<String> = accounts.iter().map(|a| simple(&a.id)).collect();
        let mut administrator = None;
        for account in accounts {
            let source = simple(&account.id);
            // Without a list, from an older version, an account made since cannot be told from one
            // that was deleted. Leaving out a new account does less harm than opening an old one.
            let earlier = match &copied {
                Some(copied) => copied.contains(&source),
                None => self.last.is_some(),
            };
            if earlier && !auth::account_exists(&mut tx, &source, &account.username).await? {
                self.report.warn(format!(
                    "{} is not copied again, because Jelly no longer has this account.",
                    account.username
                ));
                continue;
            }
            let earlier = self.report.warnings.len();
            let (policy, configuration) = self.policy(&account).await?;
            let imported = auth::import_account(
                &mut tx,
                &source,
                &account.username,
                account.password.as_deref(),
                &policy,
                &configuration,
                account
                    .last_login_date
                    .as_deref()
                    .and_then(date)
                    .map(Timestamp::as_second),
            )
            .await
            .with_context(|| format!("Cannot import the account {}", account.username))?;
            if !imported.usable_password {
                self.report.warn(format!(
                    "{} needs a new password. Jelly cannot verify the old one.",
                    account.username
                ));
            }
            if imported.created {
                self.report.add("accounts", 1);
                self.sessions(&mut tx, &account.id, &imported.id, None)
                    .await?;
                self.preferences(&mut tx, &account.id, &imported.id).await?;
                self.portrait(&mut tx, images, &account.id, &imported.id)
                    .await?;
            } else {
                self.report.warnings.truncate(earlier);
                // An older token that is missing here was signed out in Jelly. After a password
                // change in Jelly, the old password must not open new sessions.
                if let Some(last) = self.last.clone()
                    && imported.same_password
                {
                    self.sessions(&mut tx, &account.id, &imported.id, Some(&last))
                        .await?;
                }
            }
            if policy["IsAdministrator"] == true && policy["IsDisabled"] != true {
                administrator.get_or_insert(imported.id.clone());
            }
            self.accounts.insert(source, imported.id);
        }
        // An account found by its name keeps the id it has in Jelly.
        seen.extend(self.accounts.values().cloned());
        if let Some(Json(copied)) = copied {
            // Each one leaves the list here, so an administrator can enable it again.
            for id in copied.difference(&seen) {
                sqlx::query("UPDATE users SET is_disabled=1 WHERE id=?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM sessions WHERE user_id=?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('jellyfin_accounts',?)")
            .bind(Json(&seen))
            .execute(&mut *tx)
            .await?;
        if fresh {
            let owner = administrator.context("This Jellyfin has no enabled administrator")?;
            let keys: Vec<(String, String, String)> =
                sqlx::query_as("SELECT Name,AccessToken,DateCreated FROM ApiKeys ORDER BY Id")
                    .fetch_all(&self.db)
                    .await?;
            for (name, token, created) in keys {
                let created = date(&created).map(Timestamp::as_second);
                auth::import_key(&mut tx, &owner, &name, &token, created).await?;
                self.report.add("API keys", 1);
            }
            let policy = self.network();
            sqlx::query("INSERT OR REPLACE INTO settings VALUES ('network',?)")
                .bind(Json(policy))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn policy(&mut self, account: &Account) -> Result<(Value, Value)> {
        let permissions: HashMap<i64, bool> =
            sqlx::query_as("SELECT Kind,Value FROM Permissions WHERE UserId=?")
                .bind(&account.id)
                .fetch_all(&self.db)
                .await?
                .into_iter()
                .collect();
        let preferences: HashMap<i64, String> =
            sqlx::query_as("SELECT Kind,Value FROM Preferences WHERE UserId=?")
                .bind(&account.id)
                .fetch_all(&self.db)
                .await?
                .into_iter()
                .collect();
        let values = |kind: i64| list(preferences.get(&kind).map(String::as_str));
        let folders =
            |kind: i64| -> Vec<String> { values(kind).iter().map(|id| simple(id)).collect() };
        let mut policy = json!({
            "MaxActiveSessions": account.max_active_sessions,
            "MaxParentalRating": account.max_parental_rating_score,
            "MaxParentalSubRating": account.max_parental_rating_sub_score,
            "LoginAttemptsBeforeLockout": account.login_attempts_before_lockout.unwrap_or(-1),
            "SyncPlayAccess": SYNC_PLAY
                .get(account.sync_play_access as usize).context("Unknown SyncPlay access")?,
            "BlockedTags": values(BLOCKED_TAGS), "AllowedTags": values(ALLOWED_TAGS),
            "EnabledFolders": self.folders.granted(&folders(ENABLED_FOLDERS)),
            "EnableContentDeletionFromFolders": self.folders.granted(&folders(DELETION_FOLDERS)),
        });
        for (kind, name) in PERMISSIONS {
            // Jellyfin reads a missing permission as denied.
            let value = permissions.get(&kind).copied().unwrap_or(false);
            policy[name] = json!(value);
        }
        let mut blocked = values(BLOCK_UNRATED);
        blocked.retain(|kind| crate::access::UNRATED_KINDS.contains(&kind.as_str()));
        policy["BlockUnratedItems"] = json!(blocked);
        let schedules: i64 =
            sqlx::query_scalar("SELECT count(*) FROM AccessSchedules WHERE UserId=?")
                .bind(&account.id)
                .fetch_one(&self.db)
                .await?;
        let every_device = policy.as_object_mut().unwrap().remove(ALL_DEVICES);
        let name = &account.username;
        // Never open what Jellyfin kept closed.
        let mut close = |reason: &str| {
            policy["IsDisabled"] = json!(true);
            self.report.warn(format!(
                "{name} is disabled in Jelly, which cannot enforce {reason}."
            ));
        };
        if every_device == Some(json!(false)) {
            close("a device list");
        }
        if schedules > 0 {
            close("an access schedule");
        }
        if !account
            .authentication_provider_id
            .ends_with("DefaultAuthenticationProvider")
        {
            close("an external sign-in provider");
        }
        if account.remote_client_bitrate_limit.unwrap_or(0) > 0 {
            self.report
                .warn(format!("{name} loses the remote bitrate limit."));
        }
        let shown = |kind: i64| self.folders.display(&folders(kind));
        let configuration = json!({
            "AudioLanguagePreference": account.audio_language_preference,
            "SubtitleLanguagePreference": account.subtitle_language_preference,
            "PlayDefaultAudioTrack": account.play_default_audio_track,
            "DisplayMissingEpisodes": account.display_missing_episodes,
            "DisplayCollectionsView": account.display_collections_view,
            "HidePlayedInLatest": account.hide_played_in_latest,
            "RememberAudioSelections": account.remember_audio_selections,
            "RememberSubtitleSelections": account.remember_subtitle_selections,
            "EnableNextEpisodeAutoPlay": account.enable_next_episode_auto_play,
            "SubtitleMode": SUBTITLE_MODES
                .get(account.subtitle_mode as usize).context("Unknown subtitle mode")?,
            "OrderedViews": shown(ORDERED_VIEWS), "GroupedFolders": shown(GROUPED_FOLDERS),
            "LatestItemsExcludes": shown(LATEST_EXCLUDES), "MyMediaExcludes": shown(MEDIA_EXCLUDES),
        });
        Ok((policy, configuration))
    }

    async fn sessions(
        &mut self,
        tx: &mut SqliteConnection,
        from: &str,
        to: &str,
        since: Option<&str>,
    ) -> Result<()> {
        #[derive(FromRow)]
        #[sqlx(rename_all = "PascalCase")]
        struct Device {
            access_token: String,
            app_name: String,
            app_version: String,
            device_name: String,
            device_id: String,
            date_last_activity: String,
            custom_name: Option<String>,
        }
        let devices: Vec<Device> = sqlx::query_as(
            "SELECT d.AccessToken,d.AppName,d.AppVersion,d.DeviceName,d.DeviceId,d.DateLastActivity,
                o.CustomName
             FROM Devices d LEFT JOIN DeviceOptions o ON o.DeviceId=d.DeviceId
             WHERE d.UserId=? AND (?2 IS NULL OR d.DateCreated>=?2)",
        )
        .bind(from)
        .bind(since)
        .fetch_all(&self.db)
        .await?;
        for device in devices {
            let added = auth::import_session(
                tx,
                to,
                &device.access_token,
                [
                    &device.device_id,
                    &device.device_name,
                    &device.app_name,
                    &device.app_version,
                ],
                date(&device.date_last_activity).map(Timestamp::as_second),
            )
            .await?;
            self.report.add("sign-ins", usize::from(added.is_some()));
            if let Some(name) = device.custom_name.filter(|name| !name.trim().is_empty()) {
                sqlx::query(
                    "INSERT OR IGNORE INTO device_options(device_id,custom_name) VALUES (?,?)",
                )
                .bind(&device.device_id)
                .bind(name.trim())
                .execute(&mut *tx)
                .await?;
            }
        }
        Ok(())
    }

    /// Display preferences by client and page, in the document clients save.
    async fn preferences(&mut self, tx: &mut SqliteConnection, from: &str, to: &str) -> Result<()> {
        #[derive(FromRow)]
        #[sqlx(rename_all = "PascalCase")]
        struct Display {
            id: i64,
            client: String,
            item_id: String,
            show_sidebar: bool,
            show_backdrop: bool,
            scroll_direction: i64,
            skip_forward_length: i64,
            skip_backward_length: i64,
            enable_next_video_info_overlay: bool,
            dashboard_theme: Option<String>,
            tv_home: Option<String>,
        }
        let mut pages: BTreeMap<(String, String), Value> = BTreeMap::new();
        let rows: Vec<Display> = sqlx::query_as("SELECT * FROM DisplayPreferences WHERE UserId=?")
            .bind(from)
            .fetch_all(&self.db)
            .await?;
        for row in rows {
            let mut custom = json!({
                "skipForwardLength": row.skip_forward_length.to_string(),
                "skipBackLength": row.skip_backward_length.to_string(),
                "enableNextVideoInfoOverlay":
                    if row.enable_next_video_info_overlay { "True" } else { "False" },
                "dashboardTheme": row.dashboard_theme, "tvhome": row.tv_home,
            });
            let sections: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT \"Order\",Type FROM HomeSection WHERE DisplayPreferencesId=?",
            )
            .bind(row.id)
            .fetch_all(&self.db)
            .await?;
            for (order, kind) in sections {
                if let Some(name) = HOME_SECTIONS.get(kind as usize) {
                    custom[format!("homesection{order}")] = json!(name);
                }
            }
            pages.insert(
                (row.client, simple(&row.item_id)),
                json!({
                    "ShowSidebar": row.show_sidebar, "ShowBackdrop": row.show_backdrop,
                    "ScrollDirection":
                        if row.scroll_direction == 1 { "Vertical" } else { "Horizontal" },
                    "CustomPrefs": custom,
                }),
            );
        }
        let custom: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT Client,ItemId,Key,Value FROM CustomItemDisplayPreferences WHERE UserId=?",
        )
        .bind(from)
        .fetch_all(&self.db)
        .await?;
        for (client, item, mut key, value) in custom {
            // Jellyfin Web names a library's view settings after the library.
            if let Some((id, rest)) = key.split_once('-')
                && let Some(folder) = self.folders.builtin(id)
            {
                key = format!("{folder}-{rest}");
            }
            let page = pages
                .entry((client, simple(&item)))
                .or_insert_with(|| json!({"CustomPrefs":{}}));
            page["CustomPrefs"][key] = json!(value);
        }
        for ((client, item), mut data) in pages {
            // Jellyfin stores the MD5 of a page name. Every client saves its settings as this one.
            let id = if item == "3ce5b65de116d73165d1efc4a30ec35c" {
                "usersettings".to_owned()
            } else {
                self.folders.builtin(&item).map_or(item, str::to_owned)
            };
            data["Id"] = json!(id);
            data["Client"] = json!(client);
            sqlx::query("INSERT OR IGNORE INTO preferences VALUES (?,?,?,?)")
                .bind(to)
                .bind(&client)
                .bind(&id)
                .bind(data.to_string())
                .execute(&mut *tx)
                .await?;
        }
        Ok(())
    }

    async fn portrait(
        &mut self,
        tx: &mut SqliteConnection,
        images: &ImageStore,
        from: &str,
        to: &str,
    ) -> Result<()> {
        let path: Option<String> =
            sqlx::query_scalar("SELECT Path FROM ImageInfos WHERE UserId=? LIMIT 1")
                .bind(from)
                .fetch_optional(&self.db)
                .await?;
        let Some(path) = path.map(|path| self.expand(&path)) else {
            return Ok(());
        };
        let saved = match File::open(&path).ok().and_then(bounded) {
            Some(bytes) => artwork::import_portrait(tx, images, to, bytes).await?,
            None => false,
        };
        if saved {
            self.report.add("profile pictures", 1);
        } else {
            self.report
                .warn(format!("Skipped the profile picture {}", path.display()));
        }
        Ok(())
    }

    fn expand(&self, path: &str) -> PathBuf {
        for (name, folder) in [("%MetadataPath%", "metadata"), ("%AppDataPath%", "data")] {
            if let Some(rest) = path.strip_prefix(name) {
                return self.data.join(folder).join(rest.trim_start_matches('/'));
            }
        }
        PathBuf::from(path)
    }

    /// Reads a file that Jellyfin's database names. Jellyfin copies picture paths from NFO files
    /// unchecked, so whoever made a media file can name any file of the host.
    fn read(&self, app: &App, path: &Path) -> Option<Vec<u8>> {
        if let Ok(relative) = path.strip_prefix(&*app.root) {
            return bounded(open_media_file(&app.media_dir, relative.to_str()?).ok()?.0);
        }
        // Jellyfin may know its folder by another name than the one this command was given.
        let own = [&self.data, &self.config].into_iter().any(|folder| {
            [Some(folder.clone()), folder.canonicalize().ok()]
                .into_iter()
                .flatten()
                .filter_map(|folder| path.strip_prefix(folder).ok())
                .any(|rest| !rest.components().any(|part| part == Component::ParentDir))
        });
        bounded(own.then(|| File::open(path).ok()).flatten()?)
    }

    fn xml(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.config.join(name)).ok()
    }

    fn network(&mut self) -> crate::configuration::Network {
        let text = self.xml("network.xml").unwrap_or_default();
        let doc = Document::parse(text.trim_start_matches('\u{feff}')).ok();
        let field = |name| child(doc.as_ref()?.root_element(), name);
        let mut policy = crate::configuration::Network::default();
        policy.enable_remote_access = field("EnableRemoteAccess").as_deref() != Some("false");
        policy.base_url = crate::paths::base_url(&field("BaseUrl").unwrap_or_default())
            .unwrap_or_else(|| {
                self.report
                    .warn("Invalid BaseUrl in network.xml. Serving at the root.");
                String::new()
            });
        policy
    }

    /// Copies server settings, titles, artwork and watch history. Runs after a scan.
    pub async fn library(mut self, app: &App) -> Result<()> {
        if self.last.is_none() {
            self.settings(app).await?;
        }
        let titles = self.titles(app).await?;
        self.subtitles(app, &titles).await?;
        self.groups(app, &titles).await?;
        self.history(app, &titles).await?;
        self.activity(app, &titles).await?;
        self.plugins(app, &titles).await?;
        self.people(app).await?;
        let unknown: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM items WHERE id NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(json!(titles.values().collect::<Vec<_>>()).to_string())
        .fetch_one(&app.db)
        .await?;
        if unknown > 0 {
            self.report.warn(format!(
                "Jelly shows {unknown} file(s) that Jellyfin does not list."
            ));
        }
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('jellyfin_import',?)")
            .bind(&self.started)
            .execute(&app.db)
            .await?;
        for (what, count) in self.report.counts.iter().filter(|(_, count)| **count > 0) {
            println!("{what}: {count}");
        }
        for warning in &self.report.warnings {
            println!("warning: {warning}");
        }
        Ok(())
    }

    async fn settings(&mut self, app: &App) -> Result<()> {
        if let Some(text) = self.xml("system.xml") {
            let doc = Document::parse(text.trim_start_matches('\u{feff}'))
                .context("Invalid system.xml")?;
            for (key, value) in server_settings(doc.root_element()) {
                if !crate::configuration::import(app, &key, value).await {
                    self.report
                        .warn(format!("Jelly kept its own value for {key}."));
                }
            }
        }
        if let Some(text) = self.xml("encoding.xml") {
            let doc = Document::parse(text.trim_start_matches('\u{feff}'))
                .context("Invalid encoding.xml")?;
            let mut options = Map::new();
            for key in ["EncodingThreadCount", "H264Crf", "MaxMuxingQueueSize"] {
                if let Some(number) =
                    child(doc.root_element(), key).and_then(|v| v.parse::<i64>().ok())
                {
                    options.insert(key.into(), json!(number));
                }
            }
            if let Some(preset) = child(doc.root_element(), "EncoderPreset") {
                options.insert("EncoderPreset".into(), json!(preset));
            }
            if !crate::transcode::settings::import(&app.db, Value::Object(options)).await? {
                self.report.warn("Jelly kept its own encoding settings.");
            }
        }
        if let Some(text) = self.xml("branding.xml") {
            let doc = Document::parse(text.trim_start_matches('\u{feff}'))
                .context("Invalid branding.xml")?;
            let root = doc.root_element();
            crate::branding::import(
                &app.db,
                child(root, "LoginDisclaimer"),
                child(root, "CustomCss"),
                child(root, "SplashscreenEnabled").as_deref() == Some("true"),
            )
            .await?;
        }
        Ok(())
    }

    /// Jelly ids by Jellyfin item id, for every title both servers have. Fills in the metadata
    /// and artwork of titles that have none yet.
    async fn titles(&mut self, app: &App) -> Result<HashMap<String, String>> {
        #[derive(FromRow)]
        #[sqlx(rename_all = "PascalCase")]
        struct Item {
            id: String,
            #[sqlx(rename = "Type")]
            kind: String,
            path: Option<String>,
            series_path: Option<String>,
            index_number: Option<i64>,
            date_created: Option<String>,
            name: Option<String>,
            original_title: Option<String>,
            forced_sort_name: Option<String>,
            overview: Option<String>,
            tagline: Option<String>,
            official_rating: Option<String>,
            custom_rating: Option<String>,
            community_rating: Option<f64>,
            critic_rating: Option<f64>,
            production_year: Option<i64>,
            premiere_date: Option<String>,
            production_locations: Option<String>,
            genres: Option<String>,
            studios: Option<String>,
            tags: Option<String>,
            is_locked: bool,
            preferred_metadata_language: Option<String>,
            preferred_metadata_country_code: Option<String>,
        }
        let items: Vec<Item> = sqlx::query_as(
            "SELECT i.*,s.Path SeriesPath FROM BaseItems i LEFT JOIN BaseItems s ON s.Id=i.SeriesId
             WHERE NOT i.IsVirtualItem AND i.Type IN (
                'MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.Video',
                'MediaBrowser.Controller.Entities.TV.Series','MediaBrowser.Controller.Entities.TV.Season',
                'MediaBrowser.Controller.Entities.TV.Episode','MediaBrowser.Controller.Entities.Audio.Audio')",
        )
        .fetch_all(&self.db)
        .await
        .context("Unsupported Jellyfin item table")?;
        let root = app.root.clone();
        let relative = |path: Option<&str>| -> Option<PathBuf> {
            Some(Path::new(path?).strip_prefix(&*root).ok()?.to_owned())
        };
        let entries: HashMap<String, String> = sqlx::query_as("SELECT id,name FROM entries")
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
        let described: HashSet<String> =
            sqlx::query_scalar("SELECT owner FROM metadata WHERE fingerprint NOT LIKE 'path:%'")
                .fetch_all(&app.db)
                .await?
                .into_iter()
                .collect();
        let (mut found, mut lost) = (HashMap::new(), 0);
        for item in &items {
            let kind = item.kind.rsplit('.').next().unwrap_or_default();
            let id = match kind {
                "Series" => relative(item.path.as_deref()).map(|path| series_id(&path)),
                "Season" => relative(item.series_path.as_deref())
                    .zip(item.index_number)
                    .map(|(path, number)| Uuid::new_v5(&series_id(&path), &number.to_be_bytes())),
                _ => relative(item.path.as_deref()).and_then(|path| {
                    Some(Uuid::new_v5(
                        &Uuid::NAMESPACE_URL,
                        path.to_str()?.as_bytes(),
                    ))
                }),
            }
            .map(|id| id.simple().to_string());
            let Some((id, fallback)) = id.and_then(|id| {
                let name = entries.get(&id)?;
                Some((id, name))
            }) else {
                lost += 1;
                continue;
            };
            found.insert(simple(&item.id), id.clone());
            if let Some(created) = item.date_created.as_deref().and_then(date) {
                // Keeps the order of recently added titles.
                sqlx::query("UPDATE items SET added=? WHERE id=?")
                    .bind(created.as_second())
                    .bind(&id)
                    .execute(&app.db)
                    .await?;
            }
            // Jelly reads music from its tags.
            if kind == "Audio" {
                continue;
            }
            self.pictures(app, &item.id, &id).await?;
            if described.contains(&id) {
                continue;
            }
            let mut details = Map::new();
            let mut set = |key: &str, value: Value| {
                if !matches!(&value, Value::Null)
                    && value != ""
                    && value.as_array().is_none_or(|list| !list.is_empty())
                {
                    details.insert(key.into(), value);
                }
            };
            set("Name", json!(item.name));
            set("OriginalTitle", json!(item.original_title));
            set("SortName", json!(item.forced_sort_name));
            set("Overview", json!(item.overview));
            set("Taglines", json!(list_one(item.tagline.as_deref())));
            set("OfficialRating", json!(item.official_rating));
            set("CustomRating", json!(item.custom_rating));
            set("CommunityRating", json!(item.community_rating.map(short)));
            set("CriticRating", json!(item.critic_rating.map(short)));
            set("ProductionYear", json!(item.production_year));
            set(
                "PremiereDate",
                json!(item.premiere_date.as_deref().and_then(premiere)),
            );
            set(
                "ProductionLocations",
                json!(list(item.production_locations.as_deref())),
            );
            set("Genres", json!(list(item.genres.as_deref())));
            set("Tags", json!(list(item.tags.as_deref())));
            set(
                "Studios",
                list(item.studios.as_deref())
                    .into_iter()
                    .map(|name| json!({"Name":name}))
                    .collect(),
            );
            set(
                "PreferredMetadataLanguage",
                json!(item.preferred_metadata_language),
            );
            set(
                "PreferredMetadataCountryCode",
                json!(item.preferred_metadata_country_code),
            );
            if item.is_locked {
                set("LockData", json!(true));
            }
            set("People", json!(self.cast(&item.id).await?));
            let ids = self.provider_ids(&item.id).await?;
            if !ids.is_empty() {
                set("ProviderIds", Value::Object(ids));
            }
            let mut details = Value::Object(details);
            let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
            // What the path says, such as a 3D format, stays where Jellyfin tells nothing.
            let facts: Option<String> =
                sqlx::query_scalar("SELECT details FROM metadata WHERE owner=?")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(facts) = facts {
                metadata::underlay(&mut details, serde_json::from_str(&facts)?);
            }
            // Provider data stays until someone refreshes or edits the title.
            metadata::store(&mut tx, &id, "tmdb", fallback, details).await?;
            tx.commit().await?;
            self.report.add("titles with metadata", 1);
        }
        ensure!(
            !found.is_empty() || items.is_empty(),
            "No Jellyfin title is under {}. Set JFRS_MEDIA to the folder that holds its libraries.",
            root.display()
        );
        self.music_pictures(app, &found).await?;
        self.report.add("matched titles", found.len());
        if lost > 0 {
            self.report
                .warn(format!("{lost} Jellyfin title(s) have no match in Jelly."));
        }
        Ok(found)
    }

    async fn music_pictures(&mut self, app: &App, titles: &HashMap<String, String>) -> Result<()> {
        let mut cursor = String::new();
        loop {
            let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "SELECT Id,Type,Name FROM BaseItems WHERE Id>? AND Type IN (
                    'MediaBrowser.Controller.Entities.Audio.Audio',
                    'MediaBrowser.Controller.Entities.Audio.MusicAlbum',
                    'MediaBrowser.Controller.Entities.Audio.MusicArtist')
                 AND EXISTS(SELECT 1 FROM BaseItemImageInfos WHERE ItemId=BaseItems.Id)
                 ORDER BY Id LIMIT 128",
            )
            .bind(&cursor)
            .fetch_all(&self.db)
            .await?;
            let Some(last) = rows.last() else {
                return Ok(());
            };
            cursor.clone_from(&last.0);
            let mut page = Vec::with_capacity(rows.len());
            let mut artists = Vec::new();
            for (item, kind, name) in rows {
                let owner = if kind.ends_with(".Audio") {
                    titles.get(&simple(&item)).cloned()
                } else if kind.ends_with(".MusicAlbum") {
                    self.album(app, titles, &item).await?
                } else {
                    name.map(|name| {
                        let id = metadata::facet_id("MusicArtist", &name);
                        artists.push(id.clone());
                        id
                    })
                };
                page.push((item, kind, owner));
            }
            let artists: HashSet<String> = sqlx::query_scalar(
                "SELECT DISTINCT id FROM music_tags WHERE role IN ('Artist','AlbumArtist')
                 AND id IN (SELECT value FROM json_each(?))",
            )
            .bind(Json(artists))
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
            let owners: Vec<_> = page
                .iter()
                .filter_map(|(_, _, owner)| owner.as_ref())
                .collect();
            // An imported track list can reserve catalog position zero before the
            // first backdrop is readable. A client edit drops that empty position.
            let mut known: HashSet<(String, String)> = sqlx::query_as(
                "WITH owners AS (SELECT value FROM json_each(?))
                 SELECT owner,image_type FROM catalog_images WHERE downloaded<>4 AND owner IN owners
                 UNION SELECT owner,image_type FROM image_edits WHERE owner IN owners
                   AND (image_type<>'Backdrop' OR slots->>0 IS NOT 0)",
            )
            .bind(Json(owners))
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
            for (item, kind, owner) in page {
                let owner =
                    owner.filter(|id| !kind.ends_with(".MusicArtist") || artists.contains(id));
                let images = self.images(&item).await?;
                for image in images.first {
                    let Some(id) = &owner else {
                        self.report.add("skipped music images", 1);
                        continue;
                    };
                    let key = (id.clone(), image.kind.to_owned());
                    if known.contains(&key) {
                        self.report.add("skipped music images", 1);
                        continue;
                    }
                    let Some(picture) = image.read(self, app).await? else {
                        self.report.add("skipped music images", 1);
                        continue;
                    };
                    let mut db = app.db.acquire().await?;
                    if kind.ends_with(".Audio") {
                        picture.save(&mut db, &app.images, id).await?;
                    } else {
                        picture.save_entity(&mut db, &app.images, id).await?;
                    }
                    known.insert(key);
                    self.report.add("music images", 1);
                }
                if let Some(id) = owner {
                    let target = if kind.ends_with(".Audio") {
                        Backdrops::Entry
                    } else {
                        Backdrops::Entity
                    };
                    self.extra_backdrops(app, &id, images.extra_backdrops, target)
                        .await?;
                } else {
                    self.report
                        .add("skipped extra backdrops", images.extra_backdrops.len());
                }
            }
        }
    }

    /// Adds the pictures a title lacks, including those an earlier run could not read.
    async fn pictures(&mut self, app: &App, item: &str, id: &str) -> Result<()> {
        let known: Vec<String> =
            sqlx::query_scalar("SELECT image_type FROM downloaded_images WHERE owner=?")
                .bind(id)
                .fetch_all(&app.db)
                .await?;
        let images = self.images(item).await?;
        for image in images.first {
            // A picture beside the media is already in the catalog.
            if image.path.starts_with(&*app.root) || known.iter().any(|kind| kind == image.kind) {
                continue;
            }
            match image.read(self, app).await? {
                Some(picture) => {
                    picture
                        .save(&mut *app.db.acquire().await?, &app.images, id)
                        .await?;
                    self.report.add("title images", 1);
                }
                None => self.report.add("skipped images", 1),
            }
        }
        self.extra_backdrops(app, id, images.extra_backdrops, Backdrops::Entry)
            .await
    }

    async fn extra_backdrops(
        &mut self,
        app: &App,
        id: &str,
        images: Vec<Image>,
        target: Backdrops,
    ) -> Result<()> {
        if images.is_empty() {
            return Ok(());
        }
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        let stored: Option<Json<Vec<Value>>> = sqlx::query_scalar(
            "SELECT slots FROM ordered_images WHERE owner=? AND image_type='Backdrop'",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let retry = stored.is_some();
        let mut slots = match stored {
            Some(Json(slots)) => slots,
            None => sqlx::query_scalar::<_, i64>(
                "SELECT position FROM catalog_images WHERE owner=? AND image_type='Backdrop' ORDER BY position",
            ).bind(id).fetch_all(&mut *tx).await?.into_iter().map(Value::from).collect(),
        };
        // Position zero may become available on a later import if the first file was unreadable.
        if !retry && slots.is_empty() {
            slots.push(json!(0));
        }
        let mut missing: HashMap<String, usize> = slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| Some((slot.get("missing")?.as_str()?.to_owned(), index)))
            .collect();
        if retry && missing.is_empty() {
            self.report.add("skipped extra backdrops", images.len());
            return Ok(());
        }
        let mut changed = false;
        for image in images {
            if image.path.starts_with(&*app.root) {
                self.report.add("skipped extra backdrops", 1);
                continue;
            }
            let path = image.path.strip_prefix(&self.data).unwrap_or(&image.path);
            let key = providers::tag(path.as_os_str().as_encoded_bytes());
            let index = if retry {
                let Some(index) = missing.remove(&key) else {
                    self.report.add("skipped extra backdrops", 1);
                    continue;
                };
                index
            } else {
                slots.push(json!({"missing": key}));
                slots.len() - 1
            };
            let Some(bytes) = self.read(app, &image.path) else {
                self.report.add("skipped extra backdrops", 1);
                continue;
            };
            if let Some(tag) = artwork::import_blob(&mut tx, &app.images, bytes).await? {
                if let Some((hash, width, height)) = image.analysis {
                    artwork::save_analysis(&mut *tx, &tag, &hash, width, height).await?;
                }
                slots[index] = Value::String(tag);
                changed = true;
                self.report.add("extra backdrops", 1);
            } else {
                self.report.add("skipped extra backdrops", 1);
            }
        }
        if changed {
            let sql = match target {
                Backdrops::Entry => "INSERT OR REPLACE INTO image_edits VALUES (?,'Backdrop',?)",
                Backdrops::Entity => "INSERT OR REPLACE INTO entity_backdrops VALUES (?,?)",
            };
            sqlx::query(sql)
                .bind(id)
                .bind(Json(slots))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn cast(&self, item: &str) -> Result<Vec<Value>> {
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT p.Name,p.PersonType,m.Role FROM PeopleBaseItemMap m JOIN Peoples p ON p.Id=m.PeopleId
             WHERE m.ItemId=? ORDER BY m.ListOrder,m.SortOrder",
        )
        .bind(item)
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(name, kind, role)| {
                let mut person =
                    json!({"Name":name,"Type":kind.unwrap_or_else(|| "Unknown".into())});
                if let Some(role) = role.filter(|role| !role.is_empty()) {
                    person["Role"] = json!(role);
                }
                person
            })
            .collect())
    }

    async fn provider_ids(&self, item: &str) -> Result<Map<String, Value>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT ProviderId,ProviderValue FROM BaseItemProviders WHERE ItemId=?")
                .bind(item)
                .fetch_all(&self.db)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(name, value)| (name, json!(value)))
            .collect())
    }

    async fn images(&self, item: &str) -> Result<Images> {
        let rows: Vec<(i64, String, Option<String>, u32, u32)> = sqlx::query_as(
            "SELECT ImageType,Path,CAST(Blurhash AS TEXT),Width,Height FROM BaseItemImageInfos WHERE ItemId=? ORDER BY ImageType,length(Path),Path",
        )
        .bind(item)
        .fetch_all(&self.db)
        .await?;
        let mut images = Images::default();
        for (kind, path, hash, width, height) in rows {
            let kind = match kind {
                0 => "Primary",
                1 => "Art",
                2 => "Backdrop",
                3 => "Banner",
                4 => "Logo",
                5 => "Thumb",
                6 => "Disc",
                _ => continue,
            };
            if path.starts_with("http") {
                continue;
            }
            let target = if !images.first.iter().any(|image| image.kind == kind) {
                &mut images.first
            } else if kind == "Backdrop" {
                &mut images.extra_backdrops
            } else {
                continue;
            };
            target.push(Image {
                kind,
                path: self.expand(&path),
                analysis: hash
                    .filter(|hash| !hash.is_empty() && width > 0 && height > 0)
                    .map(|hash| (hash, width, height)),
            });
        }
        Ok(images)
    }

    /// Subtitles Jellyfin downloaded into its own folder. The scan finds those beside the media.
    async fn subtitles(&mut self, app: &App, titles: &HashMap<String, String>) -> Result<()> {
        #[derive(FromRow)]
        #[sqlx(rename_all = "PascalCase")]
        struct Track {
            item_id: String,
            path: String,
            language: Option<String>,
            codec: Option<String>,
            is_forced: bool,
            is_hearing_impaired: bool,
        }
        let tracks: Vec<Track> = sqlx::query_as(
            "SELECT ItemId,Path,Language,Codec,IsForced,coalesce(IsHearingImpaired,0) IsHearingImpaired
             FROM MediaStreamInfos WHERE IsExternal AND StreamType=2 AND Path IS NOT NULL",
        )
        .fetch_all(&self.db)
        .await?;
        for track in tracks {
            let path = self.expand(&track.path);
            let Some(owner) = titles.get(&simple(&track.item_id)) else {
                continue;
            };
            if path.starts_with(&*app.root) {
                continue;
            }
            let format = match track.codec.as_deref() {
                Some("subrip" | "srt") => "srt",
                Some("webvtt" | "vtt") => "vtt",
                _ => {
                    self.report
                        .warn(format!("Skipped the subtitle {}", path.display()));
                    continue;
                }
            };
            let text = self
                .read(app, &path)
                .and_then(|bytes| String::from_utf8(bytes).ok());
            let saved = match text {
                Some(text) => {
                    subtitles::import(
                        app,
                        owner,
                        format,
                        track.language.as_deref().unwrap_or("und"),
                        (track.is_forced, track.is_hearing_impaired),
                        text.trim_start_matches('\u{feff}').to_owned(),
                    )
                    .await?
                }
                None => None,
            };
            match saved {
                Some(true) => self.report.add("downloaded subtitles", 1),
                Some(false) => {}
                None => self
                    .report
                    .warn(format!("Skipped the subtitle {}", path.display())),
            }
        }
        Ok(())
    }

    async fn history(&mut self, app: &App, titles: &HashMap<String, String>) -> Result<()> {
        #[derive(FromRow)]
        #[sqlx(rename_all = "PascalCase")]
        struct Row {
            user_id: String,
            item_id: String,
            #[sqlx(rename = "Type")]
            kind: String,
            name: Option<String>,
            played: bool,
            play_count: i64,
            is_favorite: bool,
            playback_position_ticks: i64,
            last_played_date: Option<String>,
            rating: Option<f64>,
            likes: Option<bool>,
            audio_stream_index: Option<i64>,
            subtitle_stream_index: Option<i64>,
        }
        // Jellyfin keeps a row per provider id of a title, and one under the title's own id that
        // every change updates. Rows under ids from older metadata can be out of date.
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT u.*,b.Type,b.Name FROM UserData u JOIN BaseItems b ON b.Id=u.ItemId
             WHERE b.Type<>'PLACEHOLDER'
             ORDER BY lower(u.CustomDataKey)=lower(u.ItemId),u.LastPlayedDate",
        )
        .fetch_all(&self.db)
        .await
        .context("Unsupported Jellyfin watch history table")?;
        let mut states: BTreeMap<(String, String), Row> = BTreeMap::new();
        for row in rows {
            let Some(user) = self.accounts.get(&simple(&row.user_id)) else {
                continue;
            };
            let kind = row.kind.rsplit('.').next().unwrap_or_default();
            let id = match (titles.get(&simple(&row.item_id)), &row.name) {
                (Some(id), _) => id.clone(),
                (None, Some(name))
                    if matches!(
                        kind,
                        "Person" | "Studio" | "Genre" | "MusicGenre" | "MusicArtist"
                    ) =>
                {
                    metadata::facet_id(kind, name)
                }
                (None, _) if kind == "MusicAlbum" => {
                    match self.album(app, titles, &row.item_id).await? {
                        Some(id) => id,
                        None => continue,
                    }
                }
                _ => continue,
            };
            states.insert((user.clone(), id), row);
        }
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        // What the last run left in Jelly. A row that still matches has not changed since.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS imported_progress(
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, item_id TEXT NOT NULL,
                state TEXT NOT NULL, PRIMARY KEY(user_id,item_id)
            ) WITHOUT ROWID",
        )
        .execute(&mut *tx)
        .await?;
        const STATE: &str = "json_array(position,played,favorite,play_count,last_played,rating)";
        for ((user, id), state) in states {
            let rating = state
                .rating
                .or(state.likes.map(|liked| if liked { 10.0 } else { 1.0 }));
            let before: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {STATE} FROM progress WHERE user_id=? AND item_id=?"
            )))
            .bind(&user)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO progress(user_id,item_id,position,played,favorite,play_count,last_played,rating)
                 SELECT ?,id,?,?,?,?,?,? FROM items WHERE id=?
                 ON CONFLICT(user_id,item_id) DO UPDATE SET position=excluded.position,
                    played=excluded.played,favorite=excluded.favorite,play_count=excluded.play_count,
                    last_played=excluded.last_played,rating=excluded.rating
                 WHERE julianday(excluded.last_played)>coalesce(julianday(progress.last_played),0)
                    OR EXISTS(SELECT 1 FROM imported_progress p
                        WHERE p.user_id=progress.user_id AND p.item_id=progress.item_id AND p.state=?)",
            )
            .bind(&user)
            .bind(state.playback_position_ticks.max(0))
            .bind(state.played)
            .bind(state.is_favorite)
            .bind(state.play_count.max(0))
            .bind(
                state
                    .last_played_date
                    .as_deref()
                    .and_then(date)
                    .map(dates::rfc3339),
            )
            .bind(rating)
            .bind(&id)
            .bind(&before)
            .execute(&mut *tx)
            .await?;
            let after: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {STATE} FROM progress WHERE user_id=? AND item_id=?"
            )))
            .bind(&user)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
            if after != before {
                self.report.add("watch states", 1);
                sqlx::query("INSERT OR REPLACE INTO imported_progress VALUES (?,?,?)")
                    .bind(&user)
                    .bind(&id)
                    .bind(&after)
                    .execute(&mut *tx)
                    .await?;
            }
            // A series, person or studio can only be a favorite.
            if after.is_none() {
                if state.is_favorite {
                    let saved = sqlx::query("INSERT OR IGNORE INTO entity_preferences(user_id,entity_id,favorite) VALUES (?,?,1)")
                        .bind(&user).bind(&id).execute(&mut *tx).await?;
                    self.report
                        .add("watch states", saved.rows_affected() as usize);
                }
                continue;
            }
            if state.audio_stream_index.is_none() && state.subtitle_stream_index.is_none() {
                continue;
            }
            // Both servers number a file's streams alike once sidecars are first.
            let order = crate::streams::StreamOrder::load(&mut *tx, &id).await?;
            let stored = |index: Option<i64>| -> Option<i64> {
                match index? {
                    -1 => Some(-1),
                    index => order.stored(index.try_into().ok()?).map(i64::from),
                }
            };
            sqlx::query(
                "INSERT INTO track_selections(user_id,item_id,audio,subtitle) VALUES (?,?,?,?)
                 ON CONFLICT(user_id,item_id) DO UPDATE SET
                    audio=coalesce(audio,excluded.audio),subtitle=coalesce(subtitle,excluded.subtitle)",
            )
                .bind(&user)
                .bind(&id)
                .bind(stored(state.audio_stream_index).filter(|index| *index >= 0))
                .bind(stored(state.subtitle_stream_index))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The album Jelly built from the tags of this Jellyfin album's songs.
    async fn album(
        &self,
        app: &App,
        titles: &HashMap<String, String>,
        album: &str,
    ) -> Result<Option<String>> {
        // Songs can sit in a folder per disc.
        let songs: Vec<String> =
            sqlx::query_scalar("SELECT ItemId FROM AncestorIds WHERE ParentItemId=?")
                .bind(album)
                .fetch_all(&self.db)
                .await?;
        let songs: Vec<&String> = songs
            .iter()
            .filter_map(|id| titles.get(&simple(id)))
            .collect();
        Ok(sqlx::query_scalar(
            "SELECT album_id FROM music_tracks WHERE album_id IS NOT NULL
             AND item_id IN (SELECT value FROM json_each(?)) LIMIT 1",
        )
        .bind(json!(songs).to_string())
        .fetch_optional(&app.db)
        .await?)
    }

    /// Biographies, ids and portraits of the people in the catalog, and studio artwork.
    async fn people(&mut self, app: &App) -> Result<()> {
        type Person = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Person> = sqlx::query_as(
            "SELECT Id,Name,CASE Type WHEN 'MediaBrowser.Controller.Entities.Person' THEN 'Person'
                ELSE 'Studio' END,Overview,PremiereDate FROM BaseItems WHERE Name IS NOT NULL AND Type IN
             ('MediaBrowser.Controller.Entities.Person','MediaBrowser.Controller.Entities.Studio')",
        )
        .fetch_all(&self.db)
        .await?;
        let known: HashSet<String> = sqlx::query_scalar(
            "SELECT DISTINCT entity_id FROM facets WHERE kind IN ('Person','Studio')
             AND entity_id NOT IN (SELECT entity_id FROM entity_metadata)",
        )
        .fetch_all(&app.db)
        .await?
        .into_iter()
        .collect();
        for (item, name, kind, overview, born) in rows {
            let id = metadata::facet_id(kind.as_deref().unwrap_or_default(), &name);
            if !known.contains(&id) {
                continue;
            }
            let mut update = json!({"ProviderIds": self.provider_ids(&item).await?});
            if let Some(overview) = overview.filter(|text| !text.is_empty()) {
                update["Overview"] = json!(overview);
            }
            if let Some(born) = born.as_deref().and_then(premiere) {
                update["PremiereDate"] = json!(born);
            }
            let images = self.images(&item).await?;
            for image in images.first {
                match image.read(self, app).await? {
                    Some(picture) => {
                        picture
                            .save_entity(&mut *app.db.acquire().await?, &app.images, &id)
                            .await?;
                        self.report.add("people and studio images", 1);
                    }
                    None => self.report.add("skipped images", 1),
                }
            }
            providers::merge_entity(&mut *app.db.acquire().await?, &id, &update, &[]).await?;
        }
        Ok(())
    }
}

enum Backdrops {
    Entry,
    Entity,
}

#[derive(Default)]
struct Images {
    first: Vec<Image>,
    extra_backdrops: Vec<Image>,
}

struct Image {
    kind: &'static str,
    path: PathBuf,
    /// The BlurHash, width and height Jellyfin worked out.
    analysis: Option<(String, u32, u32)>,
}

impl Image {
    /// `None` when Jelly cannot use the file.
    async fn read(self, source: &Source, app: &App) -> Result<Option<Picture>> {
        let Some(picture) = source
            .read(app, &self.path)
            .and_then(|bytes| Picture::new(self.kind, bytes).ok())
        else {
            return Ok(None);
        };
        if let Some((hash, width, height)) = &self.analysis {
            let tag = providers::tag(&picture.bytes);
            artwork::save_analysis(&app.db, &tag, hash, *width, *height).await?;
        }
        Ok(Some(picture))
    }
}

fn bounded(file: File) -> Option<Vec<u8>> {
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_BYTES).then_some(bytes)
}

fn series_id(path: &Path) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, path.as_os_str().as_encoded_bytes())
}

/// Jellyfin stores ratings as 32-bit floats, so 7.617 reads back as 7.617000102996826.
fn short(value: f64) -> f64 {
    (value as f32).to_string().parse().unwrap_or(value)
}

fn list_one(text: Option<&str>) -> Vec<&str> {
    text.into_iter().filter(|text| !text.is_empty()).collect()
}

fn child(node: Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|node| node.has_tag_name(name))?
        .text()
        .map(|text| text.trim().to_owned())
}

const SETTINGS: [&str; 24] = [
    "ServerName",
    "UICulture",
    "MetadataCountryCode",
    "PreferredMetadataLanguage",
    "QuickConnectAvailable",
    "AllowClientLogUpload",
    "LibraryUpdateDuration",
    "MinResumePct",
    "MaxResumePct",
    "MinResumeDurationSeconds",
    "MinAudiobookResume",
    "MaxAudiobookResume",
    "ActivityLogRetentionDays",
    "LogFileRetentionDays",
    "EnableLegacyAuthorization",
    "DisplaySpecialsWithinSeasons",
    "EnableExternalContentInSuggestions",
    "EnableFolderView",
    "EnableGroupingMoviesIntoCollections",
    "EnableGroupingShowsIntoCollections",
    "RemoteClientBitrateLimit",
    "DummyChapterDuration",
    "ChapterImageResolution",
    "TrickplayOptions",
];

fn server_settings(root: Node<'_, '_>) -> Vec<(String, Value)> {
    root.children()
        .filter(Node::is_element)
        .filter(|node| SETTINGS.contains(&node.tag_name().name()))
        .filter_map(|node| {
            let name = node.tag_name().name();
            let value = if name == "TrickplayOptions" {
                node.children()
                    .filter(Node::is_element)
                    .map(|field| {
                        let widths: Vec<Value> = field
                            .children()
                            .filter(Node::is_element)
                            .filter_map(|width| Some(scalar(width.text()?)))
                            .collect();
                        let value = if widths.is_empty() {
                            scalar(field.text().unwrap_or_default())
                        } else {
                            json!(widths)
                        };
                        (field.tag_name().name().to_owned(), value)
                    })
                    .collect()
            } else if matches!(
                name,
                "ServerName" | "UICulture" | "MetadataCountryCode" | "PreferredMetadataLanguage"
            ) {
                // A server can be called 2001. An empty value means the default.
                json!(node.text().filter(|text| !text.trim().is_empty())?)
            } else {
                scalar(node.text()?)
            };
            Some((name.to_owned(), value))
        })
        .collect()
}

fn scalar(text: &str) -> Value {
    match text.trim() {
        "true" => json!(true),
        "false" => json!(false),
        text => text
            .parse::<i64>()
            .map_or_else(|_| json!(text), |number| json!(number)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partly_granted_library_type_stays_closed() {
        let folders = Folders(vec![
            ("a".into(), Some(MOVIES)),
            ("b".into(), Some(MOVIES)),
            ("c".into(), Some(TV)),
            ("d".into(), None),
        ]);
        let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        assert_eq!(folders.granted(&ids(&["a", "c", "d"])), [TV]);
        assert_eq!(folders.granted(&ids(&["b", "a"])), [MOVIES]);
        assert_eq!(folders.display(&ids(&["c", "a", "b"])), [TV, MOVIES]);
    }

    #[tokio::test]
    async fn a_deleted_account_stays_deleted() -> Result<()> {
        let folder = std::env::temp_dir().join(format!("jelly-import-{}", Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("data"))?;
        std::fs::write(folder.join("data/device.txt"), Uuid::new_v4().to_string())?;
        let options = SqliteConnectOptions::new()
            .filename(folder.join("data/jellyfin.db"))
            .create_if_missing(true);
        let jellyfin = SqlitePool::connect_with(options).await?;
        sqlx::raw_sql(
            "CREATE TABLE Users(InternalId INTEGER PRIMARY KEY,Id,Username,Password,
                AuthenticationProviderId DEFAULT 'DefaultAuthenticationProvider',
                AudioLanguagePreference,SubtitleLanguagePreference,DisplayCollectionsView DEFAULT 0,
                DisplayMissingEpisodes DEFAULT 0,EnableNextEpisodeAutoPlay DEFAULT 0,
                HidePlayedInLatest DEFAULT 0,PlayDefaultAudioTrack DEFAULT 0,
                RememberAudioSelections DEFAULT 0,RememberSubtitleSelections DEFAULT 0,
                SubtitleMode DEFAULT 0,SyncPlayAccess DEFAULT 0,LoginAttemptsBeforeLockout,
                MaxActiveSessions DEFAULT 0,MaxParentalRatingScore,MaxParentalRatingSubScore,
                RemoteClientBitrateLimit,LastLoginDate);
             CREATE TABLE Permissions(UserId,Kind,Value);
             CREATE TABLE Preferences(UserId,Kind,Value);
             CREATE TABLE AccessSchedules(UserId);
             CREATE TABLE BaseItems(Id,Name,Type,Data);
             CREATE TABLE Devices(UserId,AccessToken,AppName,AppVersion,DeviceName,DeviceId,
                DateLastActivity,DateCreated);
             CREATE TABLE DeviceOptions(DeviceId,CustomName);
             CREATE TABLE ApiKeys(Id,Name,AccessToken,DateCreated);
             CREATE TABLE DisplayPreferences(Id,UserId);
             CREATE TABLE CustomItemDisplayPreferences(UserId,Client,ItemId,Key,Value);
             CREATE TABLE ImageInfos(UserId,Path);
             INSERT INTO Users(Id,Username) VALUES ('A1','owner'),('B2','former');
             INSERT INTO Permissions VALUES ('A1',0,1),('A1',14,1),('B2',14,1);
             INSERT INTO Devices VALUES ('B2','stolen','App','1','Phone','phone',
                '2026-12-01 00:00:00','2026-12-01 00:00:00');",
        )
        .execute(&jellyfin)
        .await?;
        let jelly = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&jelly)
            .await?;
        let mut schema = jelly.acquire().await?;
        providers::migrate(&mut schema).await?;
        artwork::migrate(&mut schema).await?;
        drop(schema);
        auth::migrate(&jelly).await?;
        let images = ImageStore::beside(&folder.join("jelly.db"));
        let import = async || -> Result<Vec<String>> {
            let mut source = Source::open(folder.clone(), folder.clone()).await?;
            source.accounts(&jelly, &images).await?;
            if source.last.is_none() {
                assert!(
                    source
                        .report
                        .warnings
                        .iter()
                        .any(|warning| warning.contains("owner needs a new password"))
                );
                let hash: String =
                    sqlx::query_scalar("SELECT password_hash FROM users WHERE name='owner'")
                        .fetch_one(&jelly)
                        .await?;
                use argon2::{Argon2, PasswordHash, PasswordVerifier};
                assert!(
                    Argon2::default()
                        .verify_password(b"", &PasswordHash::new(&hash).unwrap())
                        .is_err()
                );
            }
            Ok(sqlx::query_scalar("SELECT name FROM users ORDER BY name")
                .fetch_all(&jelly)
                .await?)
        };
        std::fs::write(
            folder.join("network.xml"),
            "<NetworkConfiguration><BaseUrl>/jellyfin/</BaseUrl></NetworkConfiguration>",
        )?;
        assert_eq!(import().await?, ["former", "owner"]);
        let policy = crate::configuration::Network::load(&jelly).await?;
        assert_eq!(policy.base_url, "/jellyfin");
        sqlx::raw_sql(
            "INSERT INTO settings VALUES ('jellyfin_import','2026-12-02 00:00:00');
             DELETE FROM users WHERE name='former';",
        )
        .execute(&jelly)
        .await?;
        sqlx::raw_sql(
            "INSERT INTO Users(Id,Username) VALUES ('C3','new');
             INSERT INTO Permissions VALUES ('C3',14,1);",
        )
        .execute(&jellyfin)
        .await?;
        assert_eq!(import().await?, ["new", "owner"]);
        let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
            .fetch_one(&jelly)
            .await?;
        assert_eq!(sessions, 0);
        sqlx::query("INSERT INTO sessions(token_hash,id,user_id,expires_at) SELECT randomblob(32),'test',id,unixepoch()+3600 FROM users WHERE name='new'").execute(&jelly).await?;
        sqlx::query("DELETE FROM Users WHERE Id='C3'")
            .execute(&jellyfin)
            .await?;
        assert_eq!(import().await?, ["new", "owner"]);
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT is_disabled FROM users WHERE name='new'")
                .fetch_one(&jelly)
                .await?
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sessions")
                .fetch_one(&jelly)
                .await?,
            0
        );
        // Each start of a trial imports again, which must not undo an administrator's choice.
        let disabled = async |name: &str| {
            sqlx::query_scalar::<_, bool>("SELECT is_disabled FROM users WHERE name=?")
                .bind(name.to_owned())
                .fetch_one(&jelly)
                .await
        };
        sqlx::query("UPDATE users SET is_disabled=0 WHERE name='new'")
            .execute(&jelly)
            .await?;
        import().await?;
        assert!(!disabled("new").await?);
        // Made again in Jellyfin under another id, the account is matched by its name.
        sqlx::raw_sql(
            "INSERT INTO Users(Id,Username) VALUES ('D4','new');
             INSERT INTO Permissions VALUES ('D4',14,1);",
        )
        .execute(&jellyfin)
        .await?;
        sqlx::query("DELETE FROM settings WHERE key='jellyfin_accounts'")
            .execute(&jelly)
            .await?;
        import().await?;
        assert!(!disabled("new").await?);
        sqlx::query("DELETE FROM Users WHERE Id='D4'")
            .execute(&jellyfin)
            .await?;
        import().await?;
        assert!(disabled("new").await?);
        // A database from before the list was kept.
        sqlx::raw_sql("DELETE FROM settings WHERE key='jellyfin_accounts'")
            .execute(&jelly)
            .await?;
        assert_eq!(import().await?, ["new", "owner"]);
        std::fs::remove_dir_all(folder)?;
        Ok(())
    }

    #[test]
    fn jellyfin_dates_and_ratings() {
        assert_eq!(
            date("2026-12-21 16:13:24.2145784").unwrap().as_second(),
            1_797_869_604
        );
        assert_eq!(date("0001-01-01 00:00:00"), None);
        assert_eq!(
            premiere("1966-09-08 00:00:00").as_deref(),
            Some("1966-09-08T00:00:00Z")
        );
        assert_eq!(short(7.617000102996826), 7.617);
    }

    #[test]
    fn settings_keep_their_types() {
        let doc = Document::parse(
            "<S><ServerName>2001</ServerName><MinResumePct>5</MinResumePct><UICulture />
             <QuickConnectAvailable>true</QuickConnectAvailable><CacheSize>200</CacheSize>
             <TrickplayOptions><Interval>10000</Interval><WidthResolutions><int>320</int>
             </WidthResolutions></TrickplayOptions></S>",
        )
        .unwrap();
        let settings: Map<String, Value> =
            server_settings(doc.root_element()).into_iter().collect();
        assert_eq!(
            Value::Object(settings),
            json!({"ServerName":"2001","MinResumePct":5,"QuickConnectAvailable":true,
                "TrickplayOptions":{"Interval":10000,"WidthResolutions":[320]}})
        );
    }
}
