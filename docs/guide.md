# Run Jelly Alpha on Linux

Use a test library and a separate database. Jelly is not ready for public access.

## Run with Docker

The image runs on x86-64 and ARM64 and includes FFmpeg and [Jellyfin Web](#use-jellyfin-web). Its user has the ID 65532 and must be able to read the media.

```bash
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
docker run -d --name jelly -p 127.0.0.1:8096:8096 \
	-v /path/to/media:/media:ro -v jelly-state:/state \
	-e JFRS_USER=viewer -e JFRS_PASSWORD ghcr.io/nichokas/jelly:alpha
```

| Tag | What it is |
| --- | --- |
| `alpha` | The newest commit on `main` that passed every check |
| `sha-` and seven characters | One commit. Name it when you report a bug |
| A version, such as `0.1.0-alpha.2` | A [release](https://github.com/Nichokas/Jelly/releases), which also has the binaries |

Back up the `jelly-state` volume before you change to another tag. An older Jelly may not read a database that a newer one has updated.

## Run locally on Linux

Install stable Rust, a C compiler, and FFmpeg with `ffprobe`. Use a trusted media directory. Keep the SQLite database outside it.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
export JFRS_DB="$HOME/jelly.db"
export JFRS_USER=viewer
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
./target/release/jelly
```

The server prints its listening address after scanning. The first start answers no requests until the scan ends. Later starts serve the known library at once and scan in the background. `JFRS_BIND` defaults to `127.0.0.1:8096`. Use a different loopback port to run beside another server. Without `JFRS_WEB`, Jelly runs the API only. Try `curl http://127.0.0.1:8096/System/Info/Public`.

Set `JFRS_AUTO_DISCOVERY=1` to let Jellyfin apps find this server on the LAN. Jelly then listens on UDP port 7359 and answers local discovery probes. Bind HTTP to `0.0.0.0` to receive IPv4 broadcasts on all interfaces. Leave the variable unset to keep discovery off.

In Dashboard → Networking, set the internal HTTP and HTTPS ports and restart Jelly. An explicit `JFRS_BIND` fixes the HTTP address and port and the address used by HTTPS. The dashboard still controls the HTTPS port. Without that variable, Jelly uses loopback and the saved HTTP port.

To serve HTTPS, enter the path to a PKCS #12 file of up to 4 MiB containing the certificate chain and private key, enter its password, and enable HTTPS. Protect the database and its backups because Jelly stores the password there. The dashboard leaves the password field blank on read. To clear a saved password, post only `{"CertificatePassword":""}` to `/System/Configuration/network`. Set the public HTTPS port to the port clients use before turning on **Require HTTPS**. Jelly redirects HTTP requests only when the HTTPS listener starts successfully. If the certificate fails to load or the port is busy, Jelly logs the error and keeps serving HTTP.

To publish Jelly under a path such as `/jellyfin`, set **Base URL** in Dashboard → Networking and restart. Forward the entire path, including the prefix, to Jelly. Forward WebSocket upgrades on `/jellyfin/socket`. Use an empty base URL to serve at the root again. `jelly import` reads this setting from `network.xml`.

Existing installations can keep their `JFRS_*` settings. Without `JFRS_DB`, Jelly reuses `jellyfin-rs.db` in the working directory if present. Otherwise it creates `jelly.db`. Back up the database before upgrading.

Each start provisions the `JFRS_USER` account. Changing its password revokes its sessions. Changing the username adds another account and leaves existing accounts active. A disabled account is enabled again when it becomes `JFRS_USER`. Only administrators and the `JFRS_USER` operator can trigger a refresh, and each account reads the media its [library limits](#limit-library-access) allow. To add more accounts, see [Manage accounts](#manage-accounts). Each user has separate favorites and playback history. Sessions expire after 30 days. As in Jellyfin 12.4, every route also accepts the token as an `ApiKey` or `api_key` URL parameter, because native players cannot send headers. Prefer the `Authorization` header elsewhere, because proxies can log URLs.

## Host a web client on another origin

Set `JFRS_CORS_HOSTS=https://web.example.org` on the Jelly server and restart it. List additional origins separated by spaces or commas. Include the scheme and any nonstandard port. The dashboard reports the normalized list as `CorsHosts`. Jelly rejects wildcards and leaves cross-origin access off by default. A browser still needs the usual credentials for authenticated requests.

## Legacy client authentication

Jelly keeps legacy authorization enabled by default for existing clients. An administrator can set `EnableLegacyAuthorization` to `false` through `POST /System/Configuration`. This disables the `X-Emby-Token`, `X-MediaBrowser-Token` and `X-Emby-Authorization` headers and the `api_key` URL parameter for new requests. The change survives a restart. Check that your clients support the `Authorization: MediaBrowser` header and use `ApiKey` or `apiKey` for WebSocket connections before switching. Some clients will otherwise lose live updates.

## Sign in with Quick Connect

Quick Connect is off by default. Administrators can enable it in the General dashboard. Disabling it cancels pending requests and unused approvals. Set `JFRS_QUICKCONNECT=1` or `0` to override the dashboard setting. A new device shows a six-digit code. Approve the code from a signed-in account, and the device signs in as that account. Only an administrator can approve a code for another account. A code expires after 10 minutes and works once. The approved device must use the same `DeviceId` that requested the code. Changing the account password revokes approved codes that have not been used.

## Manage accounts

Set `JFRS_ADMIN=1` only for a trusted `JFRS_USER`. That account is then an administrator and cannot be demoted. An administrator can promote other accounts. A promoted account stays an administrator after a restart without `JFRS_ADMIN=1`. Without `JFRS_ADMIN=1`, the `JFRS_USER` account is an administrator only if an administrator promoted it. Policy changes apply to signed-in sessions at once.

| Request | Who | Effect |
| --- | --- | --- |
| `POST /Users/New` | Administrator | Creates an account with `Name` and `Password`. A password is required. Names are unique regardless of case. |
| `GET /Users` | Signed in | Lists every account for an administrator, otherwise only the caller. Filter with `isHidden` and `isDisabled`. |
| `GET /Users/Public` | Anyone | Lists names and profile picture tags of enabled accounts that are not hidden. New accounts are hidden. |
| `POST /Users?userId=<id>` | Administrator | Renames an account. Existing sessions continue. Any account can save its own `Configuration` here. |
| `POST /Users/Configuration` | The account or an administrator | Replaces the whole configuration. Missing fields return to their defaults. `EnableLocalPassword` must stay `false`. |
| `POST /Users/{id}/Policy` | Administrator | Changes the stored policy flags described below. |
| `DELETE /Users/{id}` | Administrator | Deletes the account. |

The policy stores `IsAdministrator`, `IsDisabled`, `IsHidden`, `EnableContentDownloading`, `EnableAudioPlaybackTranscoding`, `EnableVideoPlaybackTranscoding`, `MaxActiveSessions`, the [library limits](#limit-library-access) and the [permissions](#account-permissions) per account. Every other policy field reports what Jelly does for all accounts. A policy update may repeat the reported value or send an empty value, such as `false`, `0`, `-1`, `null`, or an empty list. Any other value returns 400 and changes nothing. Jelly refuses device limits, channel limits, access schedules, remote bitrate limits, `EnableUserPreferenceAccess: false`, and password reset providers.

Both conversion permissions default to true. The server still needs `JFRS_TRANSCODE=1` to run the encoder. The audio permission controls progressive and universal audio conversion. The video permission controls the whole video conversion job, including its audio track. Changing either permission takes effect on the next request and leaves direct play available.

A positive `MaxActiveSessions` caps password and Quick Connect sign-ins. Once the account reaches its limit, sign-in returns 403 even on the same device. Sign out or revoke a device to free a slot. Jelly counts unexpired user sessions across restarts and excludes application keys. Lowering the limit leaves existing sessions connected.

Disabling an account revokes its sessions and its unused Quick Connect approvals. The account then cannot sign in, use an existing token, or redeem a Quick Connect code. You cannot disable your own account or the `JFRS_USER` account.

Deleting an account removes its sessions, devices, display preferences, playlists, Quick Connect approvals, profile picture, favorites, ratings, and playback history. Media files stay in place. You cannot delete the `JFRS_USER` account. Without `JFRS_ADMIN=1`, Jelly refuses to demote, disable, or delete the last enabled administrator.

To change your own password, send `CurrentPw` and `NewPw` to `POST /Users/Password`. Jelly keeps the current session and revokes your other sessions. An administrator can add `?userId=<id>` and omit `CurrentPw` to set another account's password. That revokes every session of the account. Both changes revoke unused Quick Connect approvals. `ResetPassword` returns 400 because every account needs a password. The `JFRS_USER` password comes only from the environment, so this endpoint returns 403 for that account. `POST /Users/ForgotPassword` always tells the user to contact an administrator.

### Limit library access

Library limits hide items from an account with the Jellyfin 12.4 rules. They apply to administrators too. A hidden item is missing from listings, searches, counts, Next Up, Resume, recommendations, similar items, instant mixes, playlists, collections, SyncPlay queues and remote play commands. A request for it by ID returns 404. That includes streams, downloads, images, subtitles, trickplay, lyrics and user data.

- `EnableAllFolders: false` shows only the library views in `EnabledFolders`. Movies, Music and TV Shows have fixed IDs. Extra libraries and the Collections folder can be listed too. Jelly stores the IDs in lowercase without dashes.
- `MaxParentalRating` hides rated items with a higher score. At the same score, `MaxParentalSubRating` decides, and a missing value counts as 0. Jelly scores `OfficialRating` with the US table first and then with each country table from Jellyfin 12.4, so `PG-13`, `Rated R`, `US-PG-13`, `FSK-16` and `15` all have a score. A custom rating, set in the metadata editor or with `<customrating>` in an NFO file, decides before the official one. An item without a rating uses its season's rating, then its series' rating. Extras use their owner's rating. Unknown names, such as `NR`, count as unrated.
- `BlockUnratedItems` hides unrated items of the listed kinds: `Movie`, `Series` for shows, seasons and episodes, `Music`, `Trailer`, and `Other` for other extras. `Book` is accepted and has no effect. Live TV and channel kinds return 400.
- `BlockedTags` hides items with any listed tag. A non-empty `AllowedTags` shows only items with a listed tag. Seasons and episodes inherit their series' tags. Matching ignores case.

Artists, albums and genres appear only through songs the account can see. Unlike Jellyfin, Jelly also returns 404 for the stream of a hidden item. Listing a hidden library view returns no items, where Jellyfin returns 401.

### Account permissions

- `EnableMediaPlayback: false` reports `PlayAccess: None` on items. Jelly also answers playback info with `ErrorCode: NotAllowed` and no sources, and returns 403 from stream routes. Jellyfin 12.4 still streams.
- `EnableLiveTvAccess: false` returns 403 from every `/LiveTv` route and hides channel playback info. `EnableLiveTvManagement` lets the account create and cancel timers.
- `EnableCollectionManagement`, `EnableSubtitleManagement` and `EnableLyricManagement` let the account curate collections, upload and fetch subtitles, and change lyrics. Administrators hold these whatever their policy reports. Only administrators delete collections and subtitles.
- `SyncPlayAccess` defaults to `CreateAndJoinGroups`. `JoinGroups` refuses `POST /SyncPlay/New`, and `None` refuses every SyncPlay route. Administrators are not limited.
- `EnableRemoteAccess: false` refuses sign-in and requests from remote clients. Loopback is always local. By default, private and link-local addresses are also local. Set `LocalNetworkSubnets` in Dashboard → Networking to replace those defaults with a list of IP addresses or CIDR ranges.
- `LoginAttemptsBeforeLockout` disables the account after that many wrong passwords in a row. `0` stores the default of 3, or 5 for an administrator, and `-1` never locks. `InvalidLoginAttemptCount` reports the count, and a correct password resets it. Set `IsDisabled: false` to unlock the account. The `JFRS_USER` account is never locked.
- `EnableContentDeletion` and `EnableContentDeletionFromFolders` are stored and reported. Jelly never deletes media files.
- With video conversion disabled, `EnablePlaybackRemuxing` lets Jelly copy compatible video and audio tracks into HLS segments. This requires `JFRS_TRANSCODE=1`. If either track needs encoding, Jelly declines playback.

## Run on a small server

Jelly needs little memory, but the disk and the processor limit what it can do at once. These choices help most on a machine with a hard disk, 1 GB of memory or an old processor. [Measurements on a simulated small server](../benchmarks/lowspec.md) show what to expect.

- Point `JFRS_DB` at an SSD if the machine has one. The media can stay on the hard disk.
- Leave `JFRS_TRANSCODE` unset if your devices play your files directly. Otherwise set `JFRS_TRANSCODE_LIMIT=1`.
- Scan less often. Every scan visits each media folder, which wakes a sleeping disk. Change the interval under Dashboard → Scheduled Tasks → Scan Media Library.
- Leave trickplay and chapter image extraction off, or schedule them at night. Both decode every video.

After a scan, Jelly prepares new pictures and draws a frame for each episode without one. It does this in the background, one at a time. The FFmpeg processes behind this work run at a lower processor priority.

## Use Jellyfin Web

The Docker image already includes Jellyfin Web 12.4. For the binary, point `JFRS_WEB` at a trusted, extracted [Jellyfin Web 12.4](https://github.com/jellyfin/jellyfin-web/tree/v12.4) directory. It must contain `index.html` and the matching scripts, styles, fonts, and other assets. The official Linux server archive includes a `jellyfin/jellyfin-web` directory. Do not use the server directory, a media directory, or a directory with secrets. **Every regular file under the web root is public.** Jelly rejects symlinks.

```bash
JFRS_WEB=/path/to/jellyfin-web ./target/release/jelly
```

Open [localhost:8096](http://127.0.0.1:8096/) and sign in. Jelly redirects to `/web/`. No proxy or separate web server is required. The original client retains its own branding. Jelly's code and binary do not include it. The [Dockerfile](../Dockerfile) builds the image's copy from the unmodified source at the commit it names, without the bundled Noto fonts, so browsers show the system's own. Jellyfin Web is [GPL-2.0-or-later](https://github.com/jellyfin/jellyfin-web/blob/v12.4/package.json). If you redistribute it, preserve the license and notices, provide the corresponding source under the applicable terms, and check third-party asset licenses.

## Sessions and SyncPlay

In Dashboard → Networking, set `KnownProxies` to the IP addresses or CIDR ranges of your reverse proxies. Jelly reads `X-Forwarded-For` and `X-Forwarded-Proto` only from these proxies. Configure each proxy to append the address of its peer and set the protocol. Jelly stops at the first unlisted address, starting with the direct connection. That address determines remote access, playback bitrate limits and the address in the activity log. Leave `KnownProxies` empty to use the direct connection.

`RemoteIPFilter` applies only to remote clients. Leave it empty to skip filtering, list IP addresses or CIDR ranges to allow only those clients, or turn on `IsRemoteIPFilterBlacklist` to block the listed clients instead.

If you use a reverse proxy, forward WebSocket upgrades on `/socket`. Keep query strings out of your access logs because clients can send an access token in the URL. A user can control their own sessions and sessions they have been invited to share. Administrators can control all sessions.

SyncPlay groups share a queue. Players report readiness, buffering, and latency so Jelly can schedule playback commands. Groups live in memory and disappear when the server restarts. Jelly supports up to 128 groups, 32 sessions per group, and 2,000 queue entries per group. Sessions that send no SyncPlay requests for 15 minutes can drop out.

## Playback and scanning

Set `JFRS_TRANSCODE=1` to let FFmpeg convert video and audio. Conversions share `JFRS_TRANSCODE_LIMIT` slots, 2 by default. When an audio client cannot play the original track, `/Audio/{id}/universal` can convert to MP3, AAC in ADTS or fragmented MP4, and Opus in Ogg or WebM. Output is mono or stereo. The server can seek to `startTimeTicks` during conversion.

For progressive playback, `/Audio/{id}/stream?static=false` defaults to AAC in ADTS. A client can request MP3 with `audioCodec=mp3` or AAC in MP4 with `container=mp4`. The MP4 and MPEG-TS containers use the same media types as Jellyfin 12.4 even for audio-only responses.

With audio conversion enabled, pass a video ID to `/Audio/{id}/stream` or `/Audio/{id}/universal` to hear the first soundtrack as AAC. Use `stream.flac` or `stream.mp3` to select another format. On the stream route, `static=true` sends the original video file.

Subtitle HLS playlists use `application/vnd.apple.mpegurl` by default, as on Jellyfin 12.4. Jelly also honors an explicit `Accept: application/x-mpegURL` for clients that require the type in the 12.4 OpenAPI document.

On `/Videos/{id}/stream`, `static=false` selects MOV by default. Requesting `videoCodec=h264` selects MPEG-TS unless the client also specifies a container. With conversion enabled and permitted, an extensionless URL defaults to progressive conversion. Use `static=true` for original bytes and range requests. Plain URLs still serve the original file when conversion is unavailable.

Playback info checks the selected audio track and the video against the device’s direct play profiles. Codec and container conditions can restrict resolution, frame rate, codec level, video range, audio channels and sample rate. Jelly identifies HLG and HDR10 from color transfer metadata. It does not distinguish Dolby Vision or HDR10+ enhancements. Some profile properties remain unsupported. The fallback encoder uses its own output settings.

### Convert video

With `JFRS_TRANSCODE=1`, administrators can tune software encoding under Dashboard → Playback → Transcoding. New HLS and progressive conversions use the saved H.264 CRF (default 23), x264 preset (`veryfast`), thread count (4) and maximum muxing queue size (2,048). Stream copies keep the original quality. Changes to hardware acceleration and other unsupported settings return 400.

When a device profile rules out direct play, playback info returns a `TranscodingUrl` built from the first video transcoding profile Jelly can produce. Jelly produces H.264 with AAC or MP3 audio. An `hls` profile with a `ts` or `mp4` container yields `/Videos/{id}/master.m3u8` and `TranscodingSubProtocol` `hls`. An `http` profile with `ts`, `mp4` or `mkv` yields a progressive `/Videos/{id}/stream.{container}`. The URL carries the access key, play session, selected audio track, bitrates, size limits from H.264 codec conditions, and `TranscodeReasons`. These values match Jellyfin 12.4. Jelly leaves out the sample rate, frame rate, tag and codec condition parameters Jellyfin adds. Without a device profile, `EnableDirectPlay` set to `false` still returns the earlier progressive MPEG-TS URL.

Conversion needs Linux procfs and FFmpeg with `libx264`. It runs in software. The account policy `EnableVideoPlaybackTranscoding` must allow it.

- **Remux.** When the original video and audio codecs are in the request's codec lists and fit its limits, Jelly copies them into the new container instead of encoding. Remuxed HLS segments start at source keyframes, with a target duration of six seconds. If keyframes are more than 12 seconds apart, Jelly needs permission to encode the video.
- **Encode.** Encoded HLS segments use `SegmentLength` when specified. The default is six seconds for bitrate-only changes and three seconds for resizing, changing codecs or burning in captions. `VideoBitrate` sets the encoder's maximum rate. `MaxStreamingBitrate` without it leaves 128 kbit/s for audio up to 640 kbit/s in total and 192 kbit/s above. `MaxWidth`, `MaxHeight`, `Width`, `Height` and `MaxFramerate` limit the picture, which never exceeds 1920 pixels wide.
- **Audio.** `AudioStreamIndex` selects the track. `TranscodingMaxAudioChannels`, `MaxAudioChannels` and `AudioChannels` cap channels, and `AudioBitrate` caps the encoded rate.
- **Subtitles.** A selected subtitle is drawn into the picture when the device lists no way to show its format separately. Text tracks can be drawn from embedded, external or uploaded files. Image tracks must be embedded. An embedded subtitle does not prevent direct play, as in Jellyfin.
- **Seeking.** Requesting a segment more than 24 seconds past the encoder's progress, or before where it started, restarts FFmpeg at that segment. `StartTimeTicks` seeks a progressive stream.

Each play session owns one FFmpeg process. `DELETE /Videos/ActiveEncodings` with `deviceId` and `playSessionId`, or a `POST /Sessions/Playing/Stopped` report with its `PlaySessionId`, stops it. A job nobody requests for `JFRS_TRANSCODE_IDLE_SECONDS`, 120 by default, ends and its files are deleted. The encoder pauses once it is 90 seconds ahead of the last requested segment, and Jelly deletes segments more than 60 seconds behind it. When all slots are busy, a new conversion takes the slot of a session that has made no request for 5 seconds or that belongs to the same account and device. If that device still waits for a segment of the other session, the new conversion starts after it. Otherwise it returns 429. Segments live in `JFRS_TRANSCODE_DIR`, by default the database path followed by `.transcodes`. Jelly removes leftover job directories there at startup.

There is no hardware acceleration, HDR tone mapping or multi-bitrate variant. `BANDWIDTH` in the master playlist is the encoder's maximum rate, or the file's average rate for a remux. Jellyfin 12.4 uses 6-second segments for a remux and offsets MPEG-TS timestamps by 10 seconds. Jelly keeps the source timestamps.

### Select audio and subtitles

Use the indices returned by the current media source. As in Jellyfin 12.4, external subtitles come before the file's embedded tracks. Jelly translates these indices for FFmpeg and preserves saved subtitle selections when a scan changes the order of sidecar files. Refresh cached playback info after adding or deleting a subtitle.

Save `AudioLanguagePreference`, `PlayDefaultAudioTrack`, `SubtitleLanguagePreference` and `SubtitleMode` in the account configuration. Playback info uses the selected audio language when deciding whether Smart mode needs a full subtitle track or only forced captions. A request can override these choices with `audioStreamIndex` and `subtitleStreamIndex`. Use `-1` for subtitles to turn them off. Video conversion follows the selected audio stream.

Jelly remembers the audio and subtitle indices sent to `POST /Sessions/Playing/Progress` for each account and indexed video source. A report can change just one track without a playback position. Playback info uses an explicit request first, then the saved selection, then language preferences. A saved subtitle index of `-1` keeps captions off after a restart.

`RememberAudioSelections` and `RememberSubtitleSelections` both default to true. Turning either off ignores its saved choice. Reporting that track while the setting is off clears its saved choice. If you replace a video and reorder its tracks, a saved index may select a different language.

### Resume playback

Starting playback increments the play count. For media with a known duration of at least 300 seconds, Jelly saves positions from 5% through 90%. Beyond 90% it clears the position and marks the item played. A positive position on a shorter item also marks it played. Administrators can save both percentages and the minimum duration under Dashboard → Playback → Resume. Saved values override the duration default from `JFRS_MIN_RESUME_SECONDS`. Audiobook preferences persist but do not affect tracks indexed as music. A failed stop leaves the last saved position intact. Replaying a title preserves its played flag.

For chapter-like markers, place `Film.segments.json` beside `Film.mp4`. Use a JSON array of objects with `Type`, `StartTicks` and `EndTicks`. Ten million ticks equal one second. See the [segment fixture](../tests/src/suites/segments.rs) for examples. When Intro Skipper is installed, its detected Intro and Outro rows are merged with these sidecars in `/MediaSegments/{itemId}`.

### Download original files

`GET /Items/{id}/Download` returns the original media file as an attachment with its file name. `GET /Items/{id}/File` returns the same file without a download name. Both accept `HEAD` and one byte range. Only administrators and accounts with `EnableContentDownloading` can use them. New accounts start without it. Other accounts get 403 before Jelly looks up the ID. Send the token in a header when the client allows it. Image cookies do not authorize these routes.

**`EnableContentDownloading` is not an access control.** Direct playback through `/Videos/{id}/stream` and `/Audio/{id}/stream` needs no download permission and returns the same bytes. The flag controls only the two download routes.

SQLite runs in WAL mode. Scans stage probe results in batches of 100 before a single catalog update. The scanner still keeps a path inventory in memory. It runs one probe per logical CPU core. A rescan reads an NFO file only if the file changed. Corrupt media can appear with no streams. Fix or replace the file and refresh. Do not refresh while the library is unmounted.

## Seek previews and attachments

On Linux, Jelly generates seek previews when a client requests them. Dashboard settings control the sampling interval, widths, tile layout, JPEG quality and keyframe selection. Jelly enforces a one-second minimum interval and limits sheet size. Large on-demand requests use keyframes to bound decoding work. Rendering uses software FFmpeg.

Enable trickplay image extraction on a library to have **Generate Trickplay Images** precompute JPEG sheets. They take up space in the [picture folder](#back-up-the-database) and in backups. The task keeps completed sheets if interrupted. On its next run it removes sheets for videos that no enabled library needs. Clients must authenticate each image request. The playlist contains no credentials.

**Migrate Trickplay Image Location** imports matching JPEG sheets from existing Jellyfin folders such as `Movie.trickplay/320 - 10x10/0.jpg` when extraction is enabled and `SaveTrickplayWithMedia` is off. It keeps the original files. Jelly does not export sheets to the media folder.

Jelly indexes Matroska attachments during scanning. The first scan after this upgrade runs FFprobe once on each existing video to populate device profile fields and subtitle delivery URLs. The previous details stay available until it finishes. Attachments appear in `MediaSources[].MediaAttachments`. On Linux, FFmpeg extracts them on demand with a 16 MiB limit per attachment and at most two extractions at once.

## Organize TV shows and artwork

For series with a TMDb ID, enable `JFRS_TMDB_UNAIRED=1` for upcoming episodes or `JFRS_TMDB_MISSING=1` for episodes missing from disk. Both require a configured TMDb provider. Add `JFRS_TMDB_SPECIALS=1` to include specials. The weekly task creates virtual entries and removes them when the file arrives. It does not download episode images. Leave both import modes off to remove placeholders at the next run. Shows list these episodes to accounts with **Display missing episodes within seasons** on, as in Jellyfin.

Jelly reads names with the rules of Jellyfin 12.4. Put shows in a directory named `TV`, `TV Shows`, `Shows`, `Series` or `Anime`, and movies in `Movies` or `Films`, at the top of the media root. Each directory inside a TV library is one show. Its seasons can be `Season 1`, `S01`, `Temporada 1` or just `1`, or be missing altogether. Episodes can be named `S01E02`, `1x02`, `Show - 02` or `Show.E02.1080p`. Use `S00` or `Specials` for specials. A special with `<airsbefore_season>`, `<airsbefore_episode>` or `<airsafter_season>` in its NFO also appears inside the season it airs in, unless **Display specials within seasons they aired in** is off for the server. A file such as `S01E03-E04` is one entry that covers both episodes.

Outside those directories Jelly goes by the file alone, so an episode needs a number like `S01E02` or `1x02` there. Movies take the name of their directory if they are alone in it, or else the file name without release tags. Like Jellyfin, Jelly skips hidden files and directories, samples and system folders such as `lost+found` and `@eaDir`. A directory it cannot read is skipped, and entries from an earlier scan stay. An empty `.ignore` file hides its directory. With lines in it, the file hides what matches them, with the patterns of a `.gitignore`.

Jellyfin leaves an episode such as `[Group] Show 08 (BD 1080p)` without a number. Jelly files it as episode 8 of season 1. The [naming check](../tests/src/suites/library_names.rs) compares realistic paths with answers recorded from the official server.

```text
Example Show/
    tvshow.nfo
    poster.jpg
    backdrop.jpg
    Season 01/
        season.nfo
        poster.png
        S01E01 - Pilot.mp4
        S01E01 - Pilot.nfo
        S01E01 - Pilot-thumb.jpg
    Specials/
        S00E01 - Behind the scenes.mkv
```

The TV Shows view appears when the scanner finds an episode. File IDs depend on the relative path. On upgrade, a file previously listed as a movie keeps its ID and watch history when reclassified as an episode.

Next Up uses each account’s watch history. If you skip episode 2 and finish episode 3, the next suggestion is episode 4. Use `enableResumable=false` to hide partly watched suggestions or `enableRewatching=true` to include episodes you have seen. The Latest row groups new episodes from the same series by default. Set `groupItems=false` to list them separately.

For movies, use `Movie Name-poster.jpg` next to `Movie Name.mp4`. A folder can supply `poster`, `backdrop`, `banner`, `logo`, and `thumb` images. Refresh the library after replacing images.

By default, Jelly serves original video and audio streams, attachments and subtitles without credentials, like Jellyfin 12.4. Some native players send no token. Anyone who knows an item ID can play the file, even if parental controls hide it.

Set `JFRS_PUBLIC_MEDIA=0` and restart Jelly to require a valid session for those files. Players that send no token will get HTTP 401. Leave the variable unset or set it to `1` to allow public playback. Artwork and profile pictures stay public in both modes. Listings, downloads and conversion always require a session.

The Movies, Music and TV Shows libraries show a card like the ones Jellyfin 12.4 generates. It is the backdrop of one title, darkened, with the library's name on it. Jelly uses a thumbnail or a poster when no title has a backdrop.

### Edit artwork and avatars

Administrators can upload, reorder, or hide images for movies, episodes, series, and seasons. Jelly stores edits beside its database and leaves the original files untouched. A regular library refresh keeps your edits. To discard edits and downloaded images for one item, send `POST /Items/{id}/Refresh?replaceAllImages=true`. Jelly then shows the local artwork again.

Users can manage their own profile picture through `/UserImage`. Administrators can also manage another user's picture. Account listings and sign-in responses report the picture as `PrimaryImageTag`. Deleting an account deletes its picture. Each uploaded image must be at most 10 MiB and 12 megapixels, with neither side longer than 8192 pixels.

## Browse a local TV guide

Put an XMLTV file at `.jelly/LiveTv/guide.xml` under the media root. Jelly reads local files up to 32 MiB and ignores external icons. The guide can list up to 2,000 channels and 100,000 programs. Replace the file to update listings. Jelly checks the file size and modification time on each request.

An absent, invalid, oversized or symlinked guide produces empty listings. Multiple selected categories match any of those categories. Administrators can select one local XMLTV provider and remap channels. Its channels form the lineup. The countries endpoint uses the public Schedules Direct country and postcode table captured from the Jellyfin 12.4 cache on 2026-12-19. To replace it locally, put a current copy in `.jelly/LiveTv/SchedulesDirectCountries.json`. The endpoint does not contact Schedules Direct.

To play a guide channel from a local file, place a playlist such as `demo.m3u` in `.jelly/LiveTv`. Match `tvg-id` to the XMLTV channel ID. This example plays an indexed movie from the media root.

```m3u
#EXTM3U
#EXTINF:-1 tvg-id="demo",Demo
../../Movies/Example.mp4
```

An administrator can discover the playlist at `GET /LiveTv/Tuners/Discover` and register it with `POST /LiveTv/TunerHosts` using `Type` set to `m3u` and `Url` set to `demo.m3u`. By default discovery reads local playlists only. Jelly skips network URLs by default. Clients request `/Items/{channelId}/PlaybackInfo`, pass a source’s `OpenToken` to `POST /LiveStreams/Open`, and play the returned `MediaSource.Path`. Close the stream with `POST /LiveStreams/Close?liveStreamId={id}`. Set `EnableStreamLooping` to repeat a file. Playback starts at the beginning of the file, independent of the guide clock.

With `JFRS_TUNER_URLS=1`, administrators can also register an HDHomeRun device manually. Send `{"Type":"hdhomerun","Url":"http://192.168.1.20"}` to `POST /LiveTv/TunerHosts`, using the device's private or loopback IP. Jelly reads `/lineup.json`, skips DRM channels and matches channels to XMLTV by name or number. Set `ImportFavoritesOnly` to restrict playback to favorites. Streams must use the device's address and protocol, on the same port or port 5004. With this option enabled, an administrator who opens tuner discovery also requests an IPv4 broadcast on UDP port 65001. Jelly returns responding HDHomeRun devices without saving them. Use `NewDevicesOnly=true` to omit registered tuners. HDHomeRun recording is unavailable.

`GET /System/Configuration/livetv` lists registered tuner hosts for administrators. Hosts persist across restarts. Open streams live in memory and require authentication. They serve the original bytes without seeking, transcoding or track selection. Radio playback and `HEAD` are extensions to the video stream route. Resetting, editing or deleting a host ends its active transfers.

Administrators and accounts with `EnableLiveTvManagement` can schedule individual programs and recurring series. All accounts share the timers. Series matching uses program titles. A timer expires a day after the program ends.

Place completed MP4, MKV, TS, M2TS or WebM files directly in `.jelly/LiveTv/Recordings`. Jelly lists and streams these files with its own recordings, separately from the main library. Deleting one moves it to a hidden `.archive-<uuid>` subdirectory. Move it back to restore it.

### Record live TV

Jelly records a channel when a timer starts. It reads the channel through a registered M3U tuner and writes MPEG-TS with FFmpeg, copying the streams. If that writes nothing, Jelly converts the audio to AAC and keeps the video. To record an IPTV stream, name its server in `JFRS_TUNER_URLS`, as in `JFRS_TUNER_URLS=tv.example.com,192.168.1.30:8080`. Playlist entries can then use `http` and `https` URLs on those hosts, and Jelly contacts them for playback and recording. Without a port, every port of the host is allowed. Jelly skips entries on other hosts, because anyone who can write to the media folder can edit the playlist. While recording, FFmpeg follows a redirect from an allowed host to any other, so name only hosts you trust. Up to 0.1.0-alpha.2, the value `1` allowed every host.

```m3u
#EXTM3U
#EXTINF:-1 tvg-id="demo",Demo
http://192.0.2.10/demo.ts
```

Recording starts `PrePaddingSeconds` before the program and stops `PostPaddingSeconds` after it ends. The timer reports `New`, then `InProgress`. A finished timer disappears from the timer list, as in Jellyfin, and its recording appears in `GET /LiveTv/Recordings`. A failed source or a missing channel reports `Error`. A program that is already airing records from the moment you schedule it.

Recordings and viewers share each tuner host's `TunerCount`. When every tuner is busy, the timer stays `New` and retries each second until its window closes. Jellyfin 12.4 also leaves it `New`, but retries a minute later and moves its `StartDate`. Padding that is not required gives way to a conflict. A recording in optional post-padding stops so another timer can start, and a timer whose optional pre-padding is blocked waits as `New` until its program begins. Higher `Priority` timers claim tuners first. Cancelling a timer that is recording stops it and keeps what it captured.

Series timers create a timer for each matching upcoming airing. `RecordNewOnly` skips repeats, `SkipEpisodesInLibrary` skips season and episode numbers the library has, and `RecordAnyTime` and `RecordAnyChannel` widen the match. The scheduler rereads the guide each time the file changes and at least every minute, so new airings are scheduled without a client request. With `KeepUpTo` set, starting an episode deletes older finished recordings of that series beyond the limit. `KeepUntil` is stored but not enforced, as in Jellyfin.

Administrators set recording options in `POST /System/Configuration/livetv`. `RecordingPath`, `MovieRecordingPath` and `SeriesRecordingPath` must sit under the media root. A relative path starts at the root. By default Jelly records into `.jelly/LiveTv/Recordings`, which the library scan skips. A separate movie or series folder appears in `/LiveTv/Recordings/Folders` as `Recorded Movies` or `Recorded Shows`, and the library scan also indexes it. Recordings follow Jellyfin's layout, such as `Night Shift/Season 1/Night Shift S01E04 Part 4.ts`. `EnableRecordingSubfolders` adds `Series`, `Movies`, `Kids`, `Sports` and `Other` folders. With `SaveRecordingNFO`, Jelly writes an NFO beside each recording and a `tvshow.nfo` for each series. Guide programs have no images, so `SaveRecordingImages` saves nothing. Jelly refuses a `RecordingPostProcessor`.

Recordings carry the program's title, episode, overview, genres, channel and times. They play at `/LiveTv/LiveRecordings/{id}/stream` with byte ranges, including while still recording, and through `PlaybackInfo`. To delete one, an account needs `EnableLiveTvManagement` and `EnableContentDeletion` or deletion rights for that recording folder. Deleting removes the file and its NFO.

If Jelly stops during a recording, it marks that timer and recording `Error` at the next start and keeps the partial file. It does not record that timer again. Future timers stay scheduled, and a timer whose window began while Jelly was stopped starts as soon as Jelly runs.

## Browse books and photos

In Dashboard → Libraries, create a Books library (`books`) or a Home Videos and Photos library (`homevideos`) and scan the library. Choose a directory under the media root. Jelly lists EPUB, PDF, MOBI, CBZ and CBR files in a flat book list. For EPUB files, the scan reads the title, first author and description from the embedded OPF package. If the title is missing, Jelly uses the usual file or folder name. Home Videos and Photos libraries keep the directory hierarchy. A directory with images becomes a photo album, any other becomes a folder, and videos and JPEG, PNG and WebP images are listed inside. Images elsewhere in the media root stay out of the photo list.

Accounts need access to the library. Books count as unrated Book items and photos as unrated Other items. Downloading originals, including slideshow requests for the original photo, also requires download permission. Browsing a book opens its details. Jelly does not track reading progress.

## Organize music

Place `Track.lrc`, `Track.elrc` or `Track.txt` beside `Track.flac` for lyrics. Without such a file, Jelly shows the lyrics in the tags. The lyrics API also accepts LRC and plain text uploads. Remote searches are optional. Set `JFRS_LRCLIB=1` for lyrics, or see [Search providers](#search-providers-and-apply-a-result) for music metadata. Enabling these providers sends search terms to external services.

To download missing lyrics daily, set both `JFRS_LRCLIB=1` and `JFRS_LRCLIB_AUTO=1`. The job sends the title, artist, album and duration of tagged tracks to LRCLIB. It skips existing lyrics and local LRC files, respects disabled lyric fetchers, and stores matches in SQLite. Leave the second flag unset for manual lookup only.

Jelly reads audio tags with `ffprobe`. It uses the title, artist, album, album artist, genre, composer, date, disc, and track tags. Albums group by album name and album artist. Without an album artist tag, Jelly uses the artist. A track with a guest artist still belongs to the album artist's album. Theme songs and soundtracks linked to a movie stay out of music listings.

A tag can hold several artists, genres or composers separated by `;`. For other separators, enable `UseCustomTagDelimiters` in the library's options and list them in `CustomTagDelimiters`. As in Jellyfin, they don't apply to composers. Names in `DelimiterWhitelist`, such as `AC/DC`, stay whole and always count as a value of their own. `PreferNonstandardArtistsTag` reads the `ARTISTS` tag before `ARTIST`. The next scan reads the audio files of that library again to apply a change. The first scan after upgrading to a version with these options also reads every audio file once.

With MusicBrainz enabled, an album takes its album artists from the release when MusicBrainz credits more than one, so `A & B` becomes two artists. With a single credit, Jelly keeps the name in the tags. Lock the album or its `Cast` field to return to the tags.

Browse with `/Artists`, `/Artists/AlbumArtists`, `/MusicGenres`, and `/Items?includeItemTypes=MusicAlbum`. Instant mixes start from a song, album, artist, or music genre and contain only indexed tracks. After a refresh, Jelly removes albums and artists that no longer have tracks.

## Add artwork for people, genres, studios, and artists

Put images under `.jelly` in the media root, in a folder for each type and name.

```text
.jelly/
    Persons/Ada Lovelace/folder.jpg
    Persons/Ada Lovelace/fanart.jpg
    Genres/Drama/poster.png
    MusicGenres/Ambient/thumb.jpg
    Studios/Acme Films/logo.png
    Artists/Björk/folder.png
```

Folder names match case-insensitively and across Unicode normalization forms. Jelly accepts JPEG, PNG, and WebP. `folder`, `poster`, `primary`, and `cover` are primary images. `backdrop`, `fanart`, and `background` are backdrops, and `backdrop2.jpg` is the second one. Jelly also reads `banner`, `logo`, `clearlogo`, `thumb`, and `landscape`. The name must match an entity in the catalog. Jelly ignores symlinks. Changes take effect without a library refresh. Cast lists include a `PrimaryImageTag` for people with a portrait.

## Add local extras

Keep one movie per folder so Jelly can associate extras with it. For example, use this layout under the media root.

```text
Garden/
  Garden.mp4
  Garden-trailer.mp4
  featurettes/Making of.mp4
  intros/Opening.mp4
  theme.flac
  backdrops/Loop.mp4
  soundtrack/Finale.flac
```

Refresh the library. Linked extras stay out of ordinary movie and music listings. If several movies share a folder, match the trailer filename to the movie, as in `Garden-trailer.mp4`. Jelly skips ambiguous folder associations.

For a series, put `theme.flac` or `backdrops/` in the series or season folder. Clients can request inherited themes. Jelly looks for songs and videos separately, starting with the closest folder.

For a split movie, use `Garden - cd1.mp4`, `Garden - cd2.mp4`, and so on. Clients can request the additional parts in numeric order. Automatic playback of the next part depends on the client.

## Add local metadata

Use a UTF-8 XML file of up to 1 MiB. Place `Film.nfo` beside `Film.mp4` or use `movie.nfo` in a subdirectory containing a single movie. A file named after the video takes priority. For example, save this as `Film.nfo`.

```xml
<movie>
  <title>El jardín</title>
  <year>2024</year>
  <plot>A &amp; B</plot>
  <genre>Drama</genre>
  <actor><name>Alex Doe</name><role>Sam</role></actor>
</movie>
```

For TV, use `<tvshow>` in `tvshow.nfo`, `<season>` in `season.nfo`, and `<episodedetails>` in an NFO named after each episode. With episodes directly in the show directory, use `season01.nfo` for season 1. An `<episode>` number replaces the one in the filename when the season is the same. A `<namedseason number="1">` in `tvshow.nfo` names a season.

For music, place `album.nfo` beside the tracks of an album and `artist.nfo` in the artist's directory. Jelly takes the overview, dates, ratings, provider IDs and an artist's genres from them. Names and album genres come from the tags.

Refresh the library after an edit. Each scan reads NFO files of up to 1 MiB that changed, even if an editor kept their size and modification time. A new title changes search results while retaining the item ID, favorites, and playback position. Removing the NFO restores the filename or folder title. Jelly ignores malformed XML, DTDs, oversized files, and symlinks. Automatic matching can use the TMDb ID of a series to look up its seasons and episodes.

Use `/Genres`, `/Studios`, `/Persons`, and `/Years` to discover names and IDs. Try `/Items?genres=Drama&years=2024` or `/Items?personIds=<id>`. Request `fields=Overview&fields=People` to include plots and cast in lists.

Like Jellyfin 12.4, `/Years` reports the number of catalog entries before it selects distinct years. Entries without a year and links in visible playlists and collections can increase this count. Stop paging when the server returns a short or empty page. Use `parentId` to restrict the query to one library.

### Edit a catalog entry

An administrator can use `POST /Items/{id}` to update titles, dates, overviews, community and critic ratings, credits, genres, tags, studios, production locations and provider IDs. Omitted fields keep their values. An empty provider ID removes it. `LockData` stops providers from changing the entry. `LockedFields` protects individual fields, such as `Overview` or `Cast`, when TMDb, OMDb or TheAudioDB data arrives. People, studios, artists and albums accept edits to their overview, provider IDs and locks. Their names come from item metadata and tags. `GET /Items/{id}/MetadataEditor` returns the Jellyfin 12.4 country, culture and rating lists and the external IDs for the item type. By default Jelly stores edits in SQLite and leaves media and NFO files untouched. The edited record takes precedence over future NFO changes. To discard the override, use `POST /Items/{id}/Refresh?replaceAllMetadata=true`. This rescans the library and resets only the selected entry. Other accounts have read-only access to these metadata fields.

For optional NFO export, set `JFRS_NFO_SAVER=1` and enable **Nfo** in the library’s metadata savers. Manual edits to movies and episodes can then write a sibling `.nfo` file. Editing a music album or album artist can export `album.nfo` or `artist.nfo` when up to 10,000 tracks identify a single unambiguous directory. The artist directory must match the album artist name. Jelly skips files it did not create and files whose contents have changed since its last write. A skipped export leaves the database edit in place. Use a disposable library when testing this option.

## Administer the server

Administrators can manage the following settings.

- **Devices.** `/Devices` lists signed-in devices by `DeviceId`. `POST /Devices/Options?id=<device>` sets a custom name of up to 128 characters. `DELETE /Devices?id=<device>` signs that device out.
- **Branding.** `POST /System/Configuration/Branding` sets the login disclaimer, custom CSS, and splash screen option. `POST /Branding/Splashscreen` accepts a PNG or JPEG of up to 16 MiB. `DELETE` restores the default image. Branding is public and persists in SQLite.
- **Diagnostics.** `/System/Info/Storage` reports space for the database, web, media and active transcoding folders. Slow-response warnings print the duration and HTTP status to standard error without a URL or token. They do not create incident reports. `/System/Logs` includes the latest scan summary and up to 20 client logs of at most 256 KiB each. Client logs may contain private information. Administrators can filter `/System/ActivityLog/Entries` by account name, item ID, event type or date. Account events can include the client IP. Each successful GET to `/Items/{id}/Download` records the user, item, app and device, including separate range requests. Opening `/Items/{id}/File` adds no download event. The latest startup summary appears as `log_YYYYMMDD.log` using its UTC date. The download endpoint also accepts `startup.log`.
- **Setup.** Start a fresh database with `JFRS_ADMIN=1` and `JFRS_SETUP=1`. For browser setup, bind to loopback and open Jellyfin Web directly on that listener. Only the process that created the database accepts local wizard requests without credentials. Completion or restart closes that window. To finish an interrupted setup, sign in with the environment account, create a managed administrator via `POST /Startup/User` and finish with `POST /Startup/Complete`. Dashboard → Networking can change `EnableRemoteAccess` for the whole server. Listener and base URL changes take effect at the next restart.
- **Application keys.** `POST /Auth/Keys?app=Example` creates a key and returns it in the `X-Emby-Token` header. Keys follow the issuing administrator’s account and session revocations. As in Jellyfin 12.4, `GET /Auth/Keys` returns the key itself in `AccessToken`, because the dashboard and other tools read it back, so the database stores keys as plain text. Protect the database file like a password. Revoke a key with `DELETE /Auth/Keys/{key}`.
- **Tasks.** Schedule jobs independently at startup, at intervals, daily or weekly. **Refresh Guide** reloads the XMLTV file, updates timers and refreshes registered HDHomeRun lineups daily. The task is hidden without a registered tuner. **Media Segment Scan** runs enabled segment providers every 12 hours. **Keyframe Extractor** is manual by default. It stores keyframes for HLS remuxing. **Clean Log Directory** removes uploaded client logs older than `LogFileRetentionDays` (three days by default). **Clean Transcode Directory** removes expired files in Jelly job directories after one day. Every six hours, **Optimize database** reclaims unused SQLite pages and refreshes query statistics for a populated library. It skips the run if a scan is in progress. SQLite may need up to twice the database size in free disk space during compaction. `ActivityLogRetentionDays` defaults to 30. Setting it to zero removes the entire activity history on the next cleanup. Send `null` to restore the default. `POST /System/Shutdown` stops Jelly. `POST /System/Restart` replaces the process on Unix. A service manager may relaunch a stopped process.

Jelly lists the chapters stored in a video or audiobook. The first scan after upgrading reads every video again to find them. For videos with one chapter or none, a positive `DummyChapterDuration` sets the chapter spacing in seconds for video entries up to 12 hours long. Set it to zero to turn automatic chapters off. Chapter names are in English. Enable chapter image extraction on a library and run **Extract Chapter Images** to generate previews. Jelly handles up to 1,024 chapters per video. Changing the resolution does not regenerate existing images. A positive `RemoteClientBitrateLimit` caps playback negotiation for remote clients. It does not limit direct file downloads or treat forwarded headers as a trusted source of client IP addresses.

Enable `EnableLUFSScan` on a music library for daily **Audio Normalization**. Jelly reads ReplayGain track tags during scanning and uses FFmpeg to measure untagged tracks and multi-track albums. The first scan after upgrading rechecks audio tags. Changes in size or modification time invalidate measured gains.

**Refresh People** runs weekly when automatic TMDb matching is enabled. It respects metadata locks.

When a scan loses a file, Jelly keeps its watched state and favorites separately. They return if the same item ID reappears. The manual **User data cleanup task** deletes detached entries older than 90 days. It leaves current items alone.

### Back up the database

Jelly keeps downloaded, uploaded and extracted pictures as files in `<database>.images`, so the database stays small. **This folder is not a cache.** Move or copy it together with the database.

`POST /Backup/Create` saves a SQLite snapshot under `<database>.backups`. The snapshot includes the pictures and needs no other file. Back up media and sidecars separately. To restore a listed snapshot, set `JFRS_RESTORE=1`, start Jelly, and send its filename as `ArchiveFileName` to `POST /Backup/Restore`. Keep the option enabled for the next restart. Jelly checks integrity, server ID and media root before replacing the database. It retains the previous database as `before-restore-<uuid>.sqlite` and clears sessions and Quick Connect approvals. Changes made after the snapshot will be absent from the restored database.

Databases from older versions hold the pictures themselves. Jelly moves them to files in the background after the next scan, and the **Optimize database** task then shrinks the database. An older Jelly cannot show pictures that were moved. Create a backup first if you may want to go back.

### Local channels and dashboard extensions

The dashboard lists native metadata providers when configured. Each has a local icon and a settings page. The pages show active values without disclosing API keys. Change provider settings in the server environment.

The [channel fixture](../tests/src/suites/channels.rs) shows how to group indexed videos in `.jelly/Channels.json`. To refresh a provider feed daily, set `JFRS_CHANNEL_GATEWAY` to a loopback socket address. **Refresh Channels** reads `GET /Channels.json` from that address. While configured, this feed replaces the local JSON file. Run the task once after setup. Jelly keeps the last valid response in SQLite if the next download fails. The feed can only select already indexed videos.

Dashboard extensions use [JSON descriptors](../tests/src/suites/plugins.rs) in `.jelly/Plugins/registry.json`. A repository URL such as `local://catalog.json` refers to `.jelly/Repositories/catalog.json`. Installation copies a descriptor into SQLite immediately or at restart with `installOnRestart=true`. Jelly does not execute Jellyfin plugin assemblies.

To update selected local dashboard descriptors automatically, set `JFRS_PLUGIN_AUTO_UPDATE` to a space-separated list of installed plugin IDs. **Update Plugins** checks enabled local repositories at startup and daily. It skips disabled plugins, pending installations and native providers. Only select IDs from repositories you trust.

To browse standard Jellyfin package manifests, set `JFRS_PLUGIN_MANIFEST_URLS` to a whitespace-separated list of exact HTTPS manifest URLs. Restart Jelly and add the same URLs in Dashboard → Plugins → Manage Repositories. HTTP is accepted only for loopback IP addresses. Jelly reads up to 2 MiB per manifest and skips unavailable repositories. Packages made for Jellyfin are only listed. Local packages and the built-in Intro Skipper take precedence when IDs coincide.

### Install plugins

Jelly has its own [plugin repository](../plugins/manifest.json), which is already on the list in Dashboard → Plugins → Manage Repositories. Its plugins appear in the catalog and work as soon as you install them, without a restart.

| Plugin | What it does |
| --- | --- |
| Open Subtitles | Finds and downloads subtitles from opensubtitles.com. It needs an API key, which you create for free at [opensubtitles.com/consumers](https://www.opensubtitles.com/consumers). With the user name and password of an account, downloads count towards that account. The settings page shows how many are left. OpenSubtitles does not make or endorse this plugin. |

Jelly asks GitHub for the catalog only when an administrator opens it or installs a plugin from it. The request carries Jelly's version, but nothing about your library or users. To stop that, remove the repository from the list or disable it. If you stored other repositories before you updated Jelly, add this one yourself:

```
https://raw.githubusercontent.com/Nichokas/Jelly/main/plugins/manifest.json
```

To allow another repository, add its manifest to `JFRS_PLUGIN_MANIFEST_URLS`.

A plugin is one WebAssembly module of up to 4 MiB. Jelly compares its SHA-256 with the manifest, stores it in SQLite and loads it only while it works. A plugin sees neither files nor paths. It can connect only to the servers that its settings page lists. Install a newer version from the catalog to update it, which keeps its settings. Removing a plugin deletes them.

For now, plugins can add subtitle providers. The [interface](../src/plugins/subtitles.rs) describes what they receive and return. In a manifest, versions for Jelly have the `targetAbi` `jelly-1`, a SHA-256 `checksum` and a `sourceUrl` in the folder of the manifest or below it.

### Detect introductions and credits

Jelly includes a clean-room implementation of Intro Skipper. Jelly itself runs `ffmpeg` and stores the results. A bundled WebAssembly plugin without access to files or the network decides where intros and credits are. The port stays dormant until an administrator installs **Intro Skipper** from `/Packages`. Installation, enabling, disabling, configuration and removal then use the normal plugin routes. The dashboard lists the configuration page as **Intro Skipper**. The configuration uses the upstream keys.

Analysis requires an `ffmpeg` build with the `chromaprint` muxer. After a library scan, Jelly fingerprints episodes in the same season. An administrator can also start **Detect and Analyze Media Segments** from `/ScheduledTasks`. The detector looks for a dense repeated passage in the configured analysis window. Credits use repeated tail audio, black frames and chapter names such as `Opening` and `End Credits`. A sufficiently long black ending can also identify credits without a fingerprint consensus.

The detector honors `AnalysisPercent`, `AnalysisLengthLimit` and the duration limits. It also honors fingerprint tolerance, exclusions, season-zero handling, `ScanIntroduction`, `ScanCredits`, `AutoDetectIntros`, `UpdateMediaSegments`, `ScanTimeoutSeconds` and `MaxParallelism`.

Jelly stores detected rows in SQLite with the file size, modification time and duration. Replacing an episode and refreshing the library invalidates and recomputes its rows. Seasons and movies whose files and settings did not change are skipped. `/MediaSegments/{itemId}` returns the results as ordinary `Intro` and `Outro` entries. Clients that already understand Jellyfin media segments need no Intro Skipper-specific API or client plugin. Account library restrictions apply to those responses. Disabling or removing the plugin hides its entries. Jelly keeps the rows, so they return when you enable it again.

The cache-cleanup task removes orphaned fingerprint and analysis rows. The port does not detect Recap, Preview or Commercial segments. It does not implement silence-based boundary adjustment, keyframe snapping, process priority or non-black-frame credits detection. It also omits the upstream JavaScript and CSS resource pages. Chapter matching uses conservative words rather than the full upstream regular expressions. Movies receive chapter and black-frame credits evidence but not cross-movie fingerprint consensus.

## Identify movies and series with TMDb

Jelly automatically looks up movies, series, seasons and episodes when the build includes a TMDb token or you supply one. After startup and library refresh, Jelly sends eligible titles, years, provider IDs and episode numbers to TMDb. Set `JFRS_TMDB_AUTO=0` before starting Jelly to stop automatic matching and weekly people lookups.

To override the built-in token or use a build without one, set `JFRS_TMDB_TOKEN` to a [TMDb API read access token](https://developer.themoviedb.org/docs/authentication-application). With automatic matching off, manual searches require your own token. Keep credentials out of shell history, URLs and logs. The default language is `en-US`. Set `JFRS_TMDB_LANGUAGE=es-ES` for Spanish.

Distributors can supply an application read token through the `JELLY_PUBLIC_TMDB_TOKEN` environment variable when running Cargo or the `tmdb` build secret when using Docker. When changing or removing the Docker secret, change the non-secret revision (for example, `--build-arg TMDB_BUILD_REVISION=2`) because BuildKit excludes secrets from cache keys. On pushes to `main`, the image workflow reads the `JELLY_PUBLIC_TMDB_TOKEN` repository secret. **Anyone can read this token from the published binary.** Use only a token approved for public distribution. Jelly ignores the built-in token when automatic matching is off, the server supplies a token or a test gateway is configured.

With lookup enabled, signed-in users can send movie, series and collection queries to TMDb. An administrator can also search for people and apply a movie or series result. For seasons and episodes, Jelly resolves the parent series TMDb ID and the local season and episode numbers. Automatic enrichment skips local NFO data and manual edits. Applying a result replaces the catalog metadata. Jelly downloads the available poster and backdrop and stores them in SQLite. Pass `replaceAllImages=false` to keep existing pictures. Use `POST /Items/{id}/Refresh?replaceAllImages=true` to discard edits and downloaded images for one item and return to local artwork.

For automatic matching, use names such as `Movie Title (2024).mp4` or `Show Title (2024)/Season 01/`. The worker skips entries with metadata and requires a single matching normalized title and year in the returned results. Without a year in the name, it takes the best result with the same title. Review ambiguous matches manually. A provider failure can pause matching until the next refresh. Playback and local browsing remain available.

Jelly limits each downloaded image to 8 MiB. For thumbnails, try `/Items/{id}/Images/Primary?maxWidth=320&format=Webp`. Jelly processes one conversion at a time and caches up to 128 results totaling at most 16 MiB in memory. It accepts up to 16 MiB of input for conversion, 8192 pixels per edge and 12 million pixels per image. The disk space for downloaded originals grows with your library.

Applying a result also records the TMDb ID of each person in the cast and crew. A background worker downloads portraits for the first 15 cast members, guest stars, directors and writers. `People` entries then carry `PrimaryImageTag`, and `/Persons/{name}/Images/Primary` serves the portrait. Local images in `.jelly/Persons` take precedence.

This product uses the TMDB API but is not endorsed or certified by TMDB.

## Add ratings, studio artwork and music details

Jellyfin 12.4 includes these providers in addition to TMDb. All are off by default and send names or IDs to an external service once enabled. A background worker runs them after startup, after each library refresh and after edits. It queries each item once per provider ID and stores results in SQLite and images beside it, so they remain available offline. A provider that fails leaves the others running. Without the Artwork Repository list, studios are checked again on the next run.

| Provider | Enable | Adds |
| --- | --- | --- |
| OMDb | `JFRS_OMDB_KEY=<key>` | `CriticRating` from Rotten Tomatoes and `CommunityRating` and year when other metadata lacks them. With an English metadata language it also fills the title, overview and genres, and for the United States the rating. Set `JFRS_OMDB_CAST=1`, Jellyfin's `CastAndCrew` option, to fill an empty cast with actors, directors and writers. Uses the IMDb ID of movies, series and episodes. Posters appear in `/Items/{id}/RemoteImages`. |
| Artwork Repository | `JFRS_STUDIO_ARTWORK=1` | Studio `Thumb` images from the `jellyfin/emby-artwork` repository. Names match after removing spaces and `.&!,/`, ignoring case. |
| MusicBrainz | `JFRS_MUSICBRAINZ=1` | Artist and release group IDs for artists and albums without MusicBrainz tags. Only exact name matches count. Album dates, genres, tags and labels, and artist life spans, places, genres and tags. Requests are spaced at least 1.1 seconds apart. |
| TheAudioDB | `JFRS_AUDIODB_KEY=<key>` | Artist biographies and artist `Primary`, `Logo` and `Backdrop` or album `Primary` images. Album descriptions and years only when the library enables it. Requires MusicBrainz IDs from tags or MusicBrainz. |
| ListenBrainz | `JFRS_LISTENBRAINZ=1` | Similar artists from ListenBrainz Labs, when the library enables it. Results are kept in memory for 14 days. |

### Choose providers for a library

As in Jellyfin 12.4, each library's `TypeOptions` choose providers for an item type. Jelly reads them from the built-in Movies, Music and TV Shows libraries. Set them with `/Library/VirtualFolders/LibraryOptions`, using the library's `ItemId` from `/Library/VirtualFolders`. `/Libraries/AvailableOptions` lists the configured providers and their defaults.

| Option | Default | Effect |
| --- | --- | --- |
| `MetadataFetchers`, `MetadataFetcherOrder` for `Movie`, `Series`, `Season` and `Episode` | TheMovieDb, then The Open Movie Database, which has no seasons | Earlier providers win when both supply a field. OMDb needs an IMDb ID from the item or TMDb. Clear the fetcher list to stop automatic metadata lookups for this type. A new choice applies to later lookups. Refresh an item with `replaceAllMetadata=true` to look it up again. |
| `MetadataFetchers`, `MetadataFetcherOrder` for `MusicArtist` and `MusicAlbum` | MusicBrainz, then TheAudioDB, except TheAudioDB for albums | Which providers add artist and album details. An earlier provider's values win and later ones fill gaps. |
| `ImageFetchers` and `ImageFetcherOrder` for videos and songs | Episodes use `Screen Grabber` by default. Other types require explicit selection. | `Screen Grabber` takes a frame at 20% to 35% of each episode or 10% of other videos. It fills missing images and replaces downloaded portraits or repeated covers within a series. `Embedded Image Extractor` reads video cover art. `Image Extractor` reads attached audio covers. |
| `ImageFetchers` and `ImageOptions` for `MusicArtist` and `MusicAlbum` | TheAudioDB, without artist banners, album discs and album backdrops | Which images the worker downloads. `{"Type":"Disc","Limit":1}` adds album discs. |
| `SimilarItemProviders`, `SimilarItemProviderOrder` for `Movie` and `Series` | `Local Genre/Tag` | Add `TheMovieDb` to rank TMDb recommendations with local matches. |
| `SimilarItemProviders`, `SimilarItemProviderOrder` for `MusicArtist` | `Local Genre/Tag` | Add `ListenBrainz` to rank ListenBrainz similar artists with local matches. |

The six similarity routes for items, movies, shows, artists, albums and trailers use the type of the requested item to choose recommendations. For example, the album route returns similar movies when given a movie ID. Local similarity always applies. Similar item lists mix the providers in the configured order, as Jellyfin scores them: the first three results of each provider come first, then the rest alternate by position. TMDb recommendations are kept in memory for 90 days. Jellyfin 12.4 applies music library options only to artists with their own folder. Jelly applies them to every artist, because artists come from tags.

Jelly reads MusicBrainz IDs from audio tags during scans, as Jellyfin does. Songs show `MusicBrainzArtist`, `MusicBrainzAlbumArtist`, `MusicBrainzAlbum`, `MusicBrainzReleaseGroup`, `MusicBrainzTrack` and `MusicBrainzRecording`. Artists and albums inherit the matching IDs. Files scanned by an earlier version are probed once more to read them.

By default, OMDb fills empty fields and keeps TMDb's community rating. Move OMDb first to use its rating instead. TheAudioDB picks the biography in the server's preferred metadata language, then English. For tests, each provider also accepts a loopback `JFRS_<NAME>_GATEWAY` that serves the same paths. The [provider check](../tests/src/suites/metadata_providers.rs) shows the expected requests.

### Change how a library is scanned

Jelly applies these options from the library form in the dashboard, with Jellyfin's defaults. A change takes effect on the next scan.

| Option | Effect |
| --- | --- |
| `SeasonZeroDisplayName` | Names season 0. |
| `EnableEmbeddedTitles`, `EnableEmbeddedExtrasTitles` | Use the title tag of a video instead of its file name. Extras need both options. |
| `EnableEmbeddedEpisodeInfos` | Use the season and episode numbers in the file before those in its name. |
| `EnableAutomaticSeriesGrouping` | Joins folders of the same library that hold one show. An ID in the folder name, such as `[tvdbid=123]`, identifies the show, otherwise its title and year. Enabled by default. |
| `AllowEmbeddedSubtitles` | Shows all embedded subtitles, only text, only images or none. |
| `EnablePhotos` | Clear it to leave photos out of a home video library. |
| `ExtractChapterImagesDuringLibraryScan`, `ExtractTrickplayImagesDuringLibraryScan` | Draw these images as part of the scan if their extraction is enabled. Both decode every new video, so the scan takes much longer. |
| `DisabledMediaSegmentProviders` | List `Intro Skipper` to skip its analysis and hide its segments. |
| `AutomaticRefreshIntervalDays` | With automatic matching enabled, a scan asks TMDb again for matches older than this many days. Locked items and local NFO metadata stay unchanged. |

### Search providers and apply a result

The metadata editor's identify dialog calls `/Items/RemoteSearch/{type}`. Jelly asks every enabled provider for the type, in Jellyfin's order, and merges results that share a provider ID.

| Type | Providers |
| --- | --- |
| `Movie`, `Series` | TMDb, then OMDb |
| `Trailer` | OMDb |
| `Person`, `BoxSet` | TMDb |
| `MusicArtist` | MusicBrainz, then TheAudioDB, which adds its ID and image to the matching MusicBrainz result |
| `MusicAlbum` | MusicBrainz. Releases of one release group appear once. |
| `Book`, `MusicVideo` | None in Jellyfin 12.4 |

A known provider ID in the search is looked up instead of the name. Set `SearchProviderName` to ask one provider. A provider that fails leaves the others' results. Jellyfin 12.4 ships no iTunes provider. `JFRS_ITUNES=1` still adds Apple Search API results after the core providers for music artists, albums, music videos and books.

`/Items/RemoteSearch/Apply/{id}` stores the chosen result. A TMDb result, or an OMDb result whose IMDb ID TMDb knows, replaces the movie or series metadata with TMDb's, and OMDb then fills gaps. An OMDb result runs OMDb first, so its rating, and in English its title, overview and genres, win. A MusicBrainz or TheAudioDB result replaces an artist's or album's provider IDs, which then take precedence over file tags, and its details from the providers the [library enables](#choose-providers-for-a-library). A TMDb person result replaces the person's biography, birth and death dates, birthplace and IMDb ID, and keeps the name. Without a TMDb ID, the person's provider IDs become the result's and the details stay. `replaceAllImages=true`, the default, also replaces the downloaded artwork. Locked fields keep their values.

`/Items/{id}/RemoteImages` lists TMDb images in the item's metadata language first, then English, then images without text, each by rating and votes. Other languages appear with `includeAllLanguages=true`. `Providers` names every provider of the requested type, even when `providerName` selects one. The [remote search check](../tests/src/suites/remote_search.rs) covers these rules and can compare them with Jellyfin 12.4.

Jelly does not rename people or studios. The editor ignores a new `Name` for them, because items refer to people and studios by name. Jellyfin 12.4 accepts the rename but leaves every item pointing at the old name, so the person drops out of the cast and `/Persons`.

## Organize collections and playlists

Administrators and accounts with `EnableCollectionManagement` can create collections and manage their membership. Only administrators delete them. All users can browse them within their library limits. A playlist belongs to its creator and may contain duplicate items. **Playlists default to public within the server.** Send `"IsPublic": false` when creating a private playlist. Its owner can grant read or edit access to other accounts.

Jellyfin Web shows Collections and Playlists when at least one group of that type is visible to the current account. Removing a member or deleting a group leaves the original files in place. The item deletion endpoint only deletes groups.

To group movies automatically, enable **Automatically add to collection** in a movie library. The option of the built-in Movies library covers the movies outside other movie libraries. After each scan, movies that share a `<set>` name in their NFO files or a TMDb collection join the collection of that name. Like Jellyfin, Jelly creates a missing collection only when at least two movies belong to it. It never removes members, and a deleted collection comes back with the next scan while the option is on.

## Add subtitles

Place UTF-8 SRT, WebVTT, ASS or SSA files next to a movie or episode. Use the same filename stem, optionally followed by a language code and flags. For example, `A film.spa.forced.srt` and `A film.eng.vtt` belong to `A film.mp4`. Refresh the library after adding, removing, or renaming files.

Jelly lists sidecars in playback info and supports basic cue conversion and time ranges. The limit is 2 MiB per subtitle file. Conversion does not preserve every styling or positioning directive. Administrators and accounts with `EnableSubtitleManagement` can upload SRT and WebVTT subtitles. Edits live in SQLite. To search for subtitles online, [install](#install-plugins) the **Open Subtitles** plugin and enter an API key in its settings. The search is in the subtitle editor of each video. You can also set `JFRS_SUBTITLE_GATEWAY` to a loopback socket address implementing the [gateway protocol](../tests/src/suites/remote_subtitles.rs). The daily **Download missing subtitles** task uses only that gateway, not plugins, for languages selected in the built-in Movies and TV Shows libraries. It skips existing tracks, respects audio-language and embedded-subtitle exclusions, and saves downloads in SQLite. FFmpeg extracts embedded text subtitles from Matroska and WebM and `mov_text` tracks from MP4, M4V and MOV. Outside Linux the embedded extractor needs FFmpeg with the `fd:` protocol. Players that draw ASS or PGS subtitles, such as Jellyfin Web, receive the original track and the video plays unconverted. PGS tracks come from Matroska files. FFmpeg reads the whole file to collect a track, so the first subtitle of a long film can take a while. Other players get ASS as plain text, or a converted video with the image subtitles drawn in if `JFRS_TRANSCODE=1`. Without it, the video plays without them. DVD and DVB subtitles still need conversion.

### Add fallback fonts

Clients can download fallback fonts to render styled subtitles. In Jellyfin Web, turn on fallback fonts in the subtitle settings. Put font files in `.jelly/Fonts` in the media root.

```text
.jelly/
    Fonts/NotoSansCJK-Regular.otf
    Fonts/DejaVuSans.ttf
```

Jelly accepts TTF, OTF, WOFF, and WOFF2 files, matched by extension in any case. It lists at most 1024 fonts and serves files up to 64 MiB each. Jelly ignores subfolders, symlinked files, and a symlinked `.jelly` or `Fonts` folder. Changes take effect without a library refresh. Signed-in clients list fonts with `/FallbackFont/Fonts` and download one with `/FallbackFont/Fonts/{name}`. Without a configured folder the download returns an empty 200 response. A missing font in an existing folder returns 404.

## Search behavior

As in Jellyfin 12.4, a list without a `limit` returns every match. Jelly writes long lists in batches of 500, which bounds the memory they need. Ask for pages if a client can show them.

`/Items` and `/Search/Hints` share the same title index. The scanner normalizes case, accents, and separators. SQLite FTS5 indexes overlapping three-character sequences. Shorter queries check normalized strings directly. Punctuation alone produces an empty search, not a wildcard expression. Prefix matches rank first. Default sorting ignores the leading English articles `a`, `an`, and `the`.

When `includeItemTypes=Movie` and a nonempty search term have an explicit positive `limit`, Jelly bounds results to three times the limit before applying `startIndex`. This matches the six one-item pages tested for `river` on Jellyfin 12.4. Rankings can still differ for short queries such as `i`. Ordinary browsing counts all matches.

Recursive browsing of a Movies, Music or TV Shows view includes its physical directory when Jelly can identify one. Browsing the directory itself returns only its contents. The grouping options list contains movie and TV libraries. Music playlists inherit genres from tracks the viewer can access.

The `isHd` filter selects HD or SD video. Use `is4K=true` for UHD. Jellyfin 12.4 returned no rows for `is4K=false` in a library with all three resolutions, and Jelly follows that behavior. Premiere date filters use the earliest visible premiere for a collection and January 1 of the earliest tagged year for an album. A missing date passes neither bound.

`OrderedViews` places the specified library IDs first. Other views follow in name order. `HidePlayedInLatest` hides played titles unless the query overrides `isPlayed`. `LatestItemsExcludes` filters the built-in Movies, Music and TV Shows views before limiting the global latest list. Explicit parent queries use the requested library.

`/Items/Suggestions` draws a random sample on each request. Pass `userId` to sample that user's recursive library with watch data. Without it, suggestions can also include folders, people, genres and extras visible to the caller. Watched titles remain eligible. By default the total counts the returned page. Set `enableTotalRecordCount=true` to count the whole pool. Separate pages can overlap because each request reshuffles the results.

## Collect a local incident report

Create a private directory outside your media and web roots. Set `JELLY_REPORT_DIR` to its absolute path before starting Jelly. Without this variable, Jelly installs neither the response observer nor the panic hook.

The first HTTP 500 or Rust panic per process writes one `jelly-*.json` file with mode `0600` on Unix. A report contains the Jelly version, UTC time, and either the matched route template and HTTP status or the Rust source filename, line, and column. It omits the panic message, request URL, credentials, and body. Review the file before sharing it. Nothing is uploaded.

An enabled observer checks the response status on each request. Serialization and disk writes happen only on failure. A hard kill cannot run the panic hook. [jellyup](jellyup.md) can detect a child exit independently and restore the original service. Its health checks run periodically.

## Count requests Jelly cannot serve

Set `JELLY_USAGE_FILE` to an absolute path in an existing private directory, such as `/var/lib/jelly/usage.json` after `jellyup install` (add it to `/etc/jelly/env`). Without this variable, Jelly counts nothing.

Jelly then counts responses with HTTP 404 or 501 in memory, by route template such as `/Items/{id}` and by the client name from the `MediaBrowser` authorization header. Requests that match no route count as `unmatched`. The file also holds the Jelly version, the start time, the peak resident memory, and the duration of the last library scan and whether it failed. It never holds a request path, item ID, title, user name, token or address.

Jelly writes the file with mode `0600` every five minutes when something changed, and when it stops from the dashboard or with Ctrl-C. A kill or `SIGTERM` loses at most the last five minutes. Print it for an issue with [`jellyup report`](jellyup.md#print-a-usage-report). Nothing is uploaded.
