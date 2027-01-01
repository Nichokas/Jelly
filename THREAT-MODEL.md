# Threat model: Jelly
<!-- threat-model-format: 1 -->

Read this file before you review Jelly for security. It says who can attack the server, what must hold, which defects the maintainers want, and what proof they need. `(assumed)` marks a statement that no maintainer has confirmed. If the code contradicts a statement here, believe the code and report the statement.

**Never publish a finding.** The repository is public. Do not put a suspected vulnerability in an issue, a pull request, a commit, a branch name, or this file. Report it through GitHub's private vulnerability reporting, as [AGENTS.md](AGENTS.md#security-issues) says.

## System

Jelly is a media server for homes, written in Rust, that speaks the Jellyfin 12.4 API to unmodified Jellyfin clients. One process serves plain HTTP/1.1, reads one media root, stores its state in SQLite, and starts FFmpeg and FFprobe as child processes. The person who runs it is also its administrator, and the accounts belong to family and friends.

- **Exposure.** `JFRS_BIND` defaults to `127.0.0.1:8096`. The Docker image binds `0.0.0.0:8096`. [The guide](docs/guide.md) says that Jelly is not ready for public access. Review it as if it were exposed, because some installs are reachable from the internet through a reverse proxy that terminates TLS (assumed).
- **Proxy.** Jelly takes the client address from the connection, never from `X-Forwarded-For`. Behind a proxy every peer is the proxy, so checks on the peer address see a local client.
- **Hardware.** Servers with 1 GB of RAM and a hard disk are the normal case. Unbounded memory or disk use is an attack, not only a slowdown.
- **Failover.** On an install made by `scripts/jellyup trial` or `install`, the first HTTP 500 or panic stops Jelly and starts Jellyfin again.
- **Off by default.** Conversion (`JFRS_TRANSCODE`), Quick Connect, network tuners (`JFRS_TUNER_URLS`), restore (`JFRS_RESTORE`), NFO writes (`JFRS_NFO_SAVER`), CORS (`JFRS_CORS_HOSTS`), and every metadata provider.
- **Does not ship.** `tests/`, `benchmarks/`, `findings/`, `spec/`, and `docs/`, except `docs/routes.tsv` and `docs/enums.tsv`, which are compiled into the server.

## Principals

From least to most trusted.

- P1 Anonymous client: anyone who can reach the listener, and any web page open in a user's browser. Controls: the whole request, including path encoding, headers, and body. Trusted for: nothing.
- P2 Media author: whoever made or can write a file under the media root, such as a download, a synced folder, or a shared disk. Controls: file names, timestamps, links, containers, tags, images, NFO, subtitles, XMLTV, and M3U files. Trusted for: nothing.
- P3 Remote service: a metadata provider, plugin repository, or tuner that the operator turned on, and anyone who can answer for it. Controls: response bodies, image bytes, URLs in responses, and redirects. Trusted for: metadata text only.
- P4 Limited account: a signed-in account with library limits or withdrawn permissions, such as a child's. Controls: everything P1 does, with a token. Trusted for: its own data and the items its limits leave visible.
- P5 Ordinary account: a signed-in account without limits. Trusted for: reading every library, its own data, and its own sessions.
- P6 Contributor: the author of a pull request from a fork. Controls: the repository content that CI checks out. Trusted for: nothing.
- P7 Administrator: an account with `IsAdministrator`. Trusted for: accounts, settings, metadata, backups, and restarts. Not trusted for: the host. An administrator must not read or write outside the media root and Jelly's own state, or run a command (assumed).
- P8 Operator: whoever sets the environment, the service unit, and the files of the host. Trusted for: everything.

## Assets

- A1 Library limits: a limited account sees or plays what its parents or the administrator hid.
- A2 Accounts and credentials: password hashes, session tokens, and API keys. An API key acts as an administrator and is stored readable, because clients read it back.
- A3 Private data of the household: who watches what, when, from which address and device.
- A4 The host: files outside the media root, provider keys in the environment, the local network, and command execution.
- A5 The media files: Jelly never deletes or changes a file it did not write.
- A6 Availability: the server keeps answering on small hardware, and a trial install stays on Jelly.
- A7 The release: the source, the Docker image, and the repository secrets.

## Wanted

In order of concern (assumed).

- W1 A request reaches code execution, or reads or writes a file outside the media root and Jelly's state. Where: S4, S5, S7, S8. Why: Jelly runs beside the household's other data.
- W2 A request without a valid credential does what needs an account, beyond the public routes of N1. Where: S1, S2, S4. Why: some installs face the internet (assumed).
- W3 An account gains rights: it becomes administrator, acts for another account, or uses a permission that its policy withdraws. Where: S1, S2, S6, S7.
- W4 A limited account learns of or plays a hidden item through any route, list, count, search, image tag, socket message, playlist, collection, or SyncPlay queue. Where: S3, S4, S6. Why: past advisories were mostly of this class.
- W5 Access outlives its end: a deleted, disabled, demoted, or signed-out account keeps a session, a socket, a cached right, or an approval, also after a restart, an import, or a restore. Where: S1, S6, S7, S9.
- W6 One account or anonymous client makes Jelly answer 500, panic, hang, or exhaust memory, disk, processes, or connections. Where: all. Why: the first 500 ends a trial, and servers have 1 GB.
- W7 A media file or a remote response does the same as W6 or W1 without a request. Where: S5, S8. Why: people scan files that they did not make.
- W8 A pull request or a dependency reaches the repository's secrets, a write token, or a release. Where: S10.

## Not wanted

- N1 Artwork and profile pictures without credentials, and original streams, subtitles, and attachments without credentials for a known item ID while `JFRS_PUBLIC_MEDIA` is unset or `1`. This includes hidden items. Listing, downloading, or converting without credentials is still wanted, and so is any leak while `JFRS_PUBLIC_MEDIA=0`.
  Reason: Jellyfin 12.4 behavior that native players need, with an opt-out. Source: [docs/guide.md](docs/guide.md), GHSA-h3xx-x9gx-372j.
- N2 An account without `EnableContentDownloading` gets the original file through a stream route.
  Reason: direct play sends the original file, as in Jellyfin. Source: [PORTING.md](PORTING.md), maintainer decision of 2026-12-25.
- N3 Wrong passwords do not lock an account that has no `LoginAttemptsBeforeLockout`, or the `JFRS_USER` account.
  Reason: Jellyfin 12.4 default. A way around a lockout that is configured is wanted. Source: [docs/guide.md](docs/guide.md), maintainer decision of 2026-12-25.
- N4 `GET /System/Info` answers any signed-in account.
  Reason: Jellyfin 12.4 policy, as observed in `tests/fixtures/access-12.4.tsv`. Source: `docs/routes.tsv`, maintainer decision of 2026-12-25.
- N5 `EnableRemoteAccess` does not stop remote clients behind a reverse proxy.
  Reason: the proxy enforces its own network policy. Source: [docs/guide.md](docs/guide.md).
- N6 Every regular file under `JFRS_WEB` is public.
  Reason: it holds only the web client. Leaving that directory is wanted. Source: [docs/guide.md](docs/guide.md).
- N7 Clients can send the token in the URL.
  Reason: Jellyfin clients do, and operators are told to keep query strings out of proxy logs. A token that Jelly itself logs, stores, or sends to another party is wanted. Source: [docs/guide.md](docs/guide.md).

## Validation

- V1 Name the principal, the exact request or file, the code path from entry to effect with `file:line`, and the control that is missing. A class of bug without a path is a lead, not a finding.
- V2 Say what the principal gains that this file does not already grant. Check `Not wanted` first.
- V3 For W4, show an item that answers 404 to the account on `GET /Items/{id}` and that the finding exposes. Say how the account learns the ID if the attack needs it.
- V4 For W6 and W7, give the input size, the number of requests, and the measured effect: the status code, RSS, disk use, or time. A 500 or a panic from one account counts on its own. A flood of ordinary requests does not.
- V5 "Jellyfin does the same" does not close a finding. Report it, say what Jellyfin 12.4 does, and let a maintainer decide between compatibility and safety. Never copy Jellyfin's code into a fix.
- V6 Reproduce only on a server that you started, on loopback, with generated media and made-up accounts. Never test an install that people use, or a live provider. Stop only the processes that you started.
- V7 Turn the finding into a failing HTTP example in the matching suite of `tests/src/suites/`, and run it with `cargo build --release --locked` and `cargo e2e suites <suite>`. Useful suites: `users`, `quickconnect`, `api_keys`, `devices`, `sessions`, `library_access`, `versions`, `assets`, `transcoding_policy`, `hls`, `tuners`, `backup`, `reports`.
- V8 `cargo e2e fuzz-auth` probes sign-in, account isolation, and socket revocation. `cargo e2e fuzz-inputs` sends malformed input. [docs/testing.md](docs/testing.md) explains the test setup.
- V9 A fix keeps Jellyfin clients working, adds no unbounded cache, and comes with a test that fails without it.

## Surfaces

### S1 Sign-in, sessions, and accounts
- paths: `src/auth.rs`, `src/auth/**`
- reached by: P1, P4, P5, P7
- input: credentials, tokens in headers, URLs, and the `jfrs_art` cookie, device names, Quick Connect codes, account policies
- invariants:
  - I1 Session tokens and Quick Connect secrets are random and stored only as SHA-256. Enforced: `src/auth.rs` `grant`, `src/auth/quick_connect.rs` `initiate`.
  - I2 A session counts only while it exists, has not expired, and its account is enabled. Enforced: `src/auth.rs` `SESSION_QUERY`, `ASSET_QUERY`, `LIVE_QUERY`.
  - I3 Every change to `sessions` or `users` clears the session cache after it commits. Enforced: `src/auth.rs` `SessionCache::invalidate`, `src/sessions.rs` `reconcile`.
  - I4 The `jfrs_art` cookie opens only images and subtitles, only with GET or HEAD. Enforced: `src/auth.rs` `asset_key`.
  - I5 Sign-in gives the same answer for an unknown name, a wrong password, and a disabled account, and hashes a password in each case. Enforced: `src/auth.rs` `sign_in`.
  - I6 At most two sign-ins hash at once. Enforced: `App::login_slots`.
  - I7 Changing your own password needs the current one. Any password change ends the other sessions and unused approvals. Enforced: `src/auth/users.rs` `password`, `revoke`.
  - I8 A Quick Connect code lasts 10 minutes, works once, and an account gets five wrong codes per window. Enforced: `src/auth/quick_connect.rs` `TTL_SECONDS`, `Misses`.
  - I9 The setup wizard works without credentials only from loopback, without forwarding headers, in the process that created the database. Enforced: `src/auth.rs` `local_wizard`, `App::local_setup`.
- sinks: `grant`, `UPDATE users`, password hashing

### S2 Routing, binding, and policies
- paths: `src/lib.rs`, `src/routes.rs`, `src/paths.rs`, `src/binding.rs`, `src/binding/**`, `src/body.rs`, `src/body/**`, `src/cors.rs`, `src/compress.rs`, `src/web.rs`, `src/json.rs`, `src/dates.rs`, `docs/routes.tsv`, `docs/enums.tsv`
- reached by: P1, P4, P5, P7
- input: method, path in any case and encoding, repeated and unknown query keys, JSON bodies
- invariants:
  - I10 Every route outside the `public_routes` functions, the four public routes that `router` names, and the web client passes `auth::require`. Enforced: `src/lib.rs` `router`.
  - I11 `auth::require` checks the policies of `docs/routes.tsv` before the handler. A route without a row there gets no policy check, so its handler must check. The policies come from the OpenAPI documents of Jellyfin and are checked against a running 12.4 with twelve kinds of account, except for `/System/Restart`, whose policy is only the documented one. Enforced: `src/auth.rs` `User::passes`. Tested: `tests/src/suites/access_policies.rs`.
  - I12 `User::passes` accepts any policy name it does not know. A new name needs an arm there or a check in the handler. Enforced: review only.
  - I13 The middleware and the handler read the same item ID from the path, whatever its encoding. Enforced: `src/paths.rs` `canonical`, `src/access.rs` `path_item`.
  - I14 Only an administrator can name another account in `userId`. Enforced: `src/auth.rs` `User::acting_for`.
  - I15 A bound JSON body stops at 4 MiB with four above 64 KiB in memory at a time, an uploaded subtitle at 30 MB with one upload in memory at a time, and request headers at 30 seconds. Enforced: `src/body.rs` `bind`, `src/lib.rs` `serve`.
  - I16 No origin gets CORS access unless `JFRS_CORS_HOSTS` names it exactly. Enforced: `src/cors.rs` `normalize`, `allowed_origin`.
- sinks: every handler

### S3 Catalog and library limits
- paths: `src/access.rs`, `src/access/**`, `src/catalog.rs`, `src/catalog/**`, `src/library.rs`, `src/library/**`, `src/versions.rs`, `src/user_data.rs`, `src/extras.rs`, `src/grouping.rs`, `src/editor.rs`, `src/localization.rs`, `src/localization/**`, `src/*.sql`
- reached by: P4, P5, P7
- input: item, parent, person, playlist, and collection IDs, filters, sort keys, search terms
- invariants:
  - I17 Every query that returns, counts, or summarizes `entries` or `items` for an account applies its limits. Enforced: `src/access.rs` `restrict`, `clause`, `src/auth.rs` `User::visible`.
  - I18 The middleware checks only the item in the path. An ID from the query, the body, or a stored list needs `access::check` or `restrict` in the handler. Enforced: `src/versions.rs` `resolve`, `src/user_data.rs`, `src/syncplay.rs` `in_library`.
  - I19 Limits bind administrators too, and a hidden item answers 404, like one that does not exist. Enforced: `src/access.rs` `check`.
  - I20 Only the owner shares or deletes a playlist, and only people it is shared with can edit it. Enforced: `src/catalog/playlists.rs` `Playlist::load`.
  - I21 Request values reach SQL as bound parameters. Text in `AssertSqlSafe` comes only from constants. The number of SQL terms does not grow with the request. Enforced: review only.
- sinks: SQLite queries, `AssertSqlSafe`

### S4 Media delivery and conversion
- paths: `src/stream.rs`, `src/stream/**`, `src/streams.rs`, `src/hls.rs`, `src/hls/**`, `src/transcode.rs`, `src/transcode/**`, `src/playback.rs`, `src/playback/**`, `src/attachments.rs`, `src/subtitles.rs`, `src/subtitles/**`, `src/lyrics.rs`, `src/trickplay.rs`, `src/trickplay/**`, `src/segments.rs`, `src/fonts.rs`, `src/artwork.rs`, `src/artwork/**`, `src/image_store.rs`, `src/child.rs`
- reached by: P1, P2, P4, P5
- input: item and source IDs, codecs, containers, bitrates, segment numbers, byte ranges, uploaded images and subtitles
- invariants:
  - I22 Only the routes in `public_media` answer without a session, and a guest never converts audio or video. Enforced: `src/auth.rs` `public_media`, `User::guest`.
  - I23 A media file opens relative to the media root, one component at a time, and a link or a swapped file is refused. Enforced: `src/stream.rs` `open_media_file`, `check_file`.
  - I24 FFmpeg and FFprobe run without a shell, with a cleared environment and a protocol whitelist. On Linux, media files reach them as open descriptors, not as paths. Enforced: each `Command::new("ffmpeg")` and `Command::new("ffprobe")`.
  - I25 A request value becomes an FFmpeg argument only after it is parsed to a number or matched to a known list. Enforced: `src/transcode.rs` `Plan`, `Output`.
  - I26 Conversion slots, jobs, and the lead over the player are bounded, and an abandoned process is killed and reaped. Busy slots answer 429, never 500. Enforced: `src/transcode/jobs.rs` `Encodings`, `src/child.rs` `Reaped`.
  - I27 A request to stop conversions ends only those of the caller. Enforced: `src/transcode/jobs.rs` `Owner`.
  - I28 Images are decoded only within 8192 pixels per side, 12 million pixels, and 96 MiB. Enforced: `src/artwork/edits.rs`, `src/artwork/variants.rs`.
- sinks: child processes, file reads, the segment directory, `<database>.images`

### S5 Scanner and parsers of media files
- paths: `src/scan.rs`, `src/scan/**`, `src/nfo.rs`, `src/naming.rs`, `src/metadata.rs`, `src/normalization.rs`, `src/livetv/xmltv.rs`, `src/plugins/intro_skipper/**`, `src/plugins/runtime.rs`, `plugins/**`
- reached by: P2
- input: names, timestamps, containers, tags, NFO and XMLTV documents, ignore files
- invariants:
  - I29 A file that Jelly cannot parse or probe, or a folder without read permission, never stops a scan. Any other I/O error while Jelly lists the media root ends the scan. Enforced: `src/scan.rs` `inventory`.
  - I30 The scan reads sidecars and FFprobe's output up to a byte limit, and gives each probe 15 seconds. Enforced: `src/scan.rs` `probe_output`, `src/metadata.rs` `MAX_NFO_BYTES`, `src/livetv/xmltv.rs` `MAX_BYTES`.
  - I31 XML never expands custom entities or fetches a DTD, and its node count is limited. Enforced: `src/nfo.rs` and `src/livetv/xmltv.rs` `ParsingOptions`.
  - I32 The work per file grows about linearly with its size. Enforced: review only.
  - I54 The Intro Skipper module is part of the Jelly binary. It gets only its settings without the exclusion lists, durations, chapters, black frames, and fingerprints, and it has no network. Installed modules follow I55 to I57. For every module, its memory, instructions, and output are limited, and every address it returns is checked. Enforced: `src/plugins/runtime.rs` `MEMORY_LIMIT`, `FUEL_PER_ITEM`, `FUEL_PER_REQUEST`, `OUTPUT_LIMIT`, `call`.
- sinks: FFprobe, FFmpeg, regular expressions on file names, SQLite writes

### S6 Sessions, sockets, and SyncPlay
- paths: `src/sessions.rs`, `src/sessions/**`, `src/syncplay.rs`, `src/syncplay/**`
- reached by: P4, P5, P7
- input: socket messages, remote control commands, play state, capabilities, group queues
- invariants:
  - I33 An account sees and controls only its own sessions and those it was added to. Administrators see all. Enforced: `src/sessions.rs` `visible`, `target`.
  - I34 An open socket reloads its account before each session list and closes when the session ends. Enforced: `src/sessions/socket.rs` `run`, `src/auth.rs` `session_user`.
  - I35 Sockets, queued messages, message sizes, groups, members, and queues are bounded. Enforced: `src/sessions/hub.rs`, `src/sessions/socket.rs` `MESSAGE_LIMIT`, `src/syncplay/group.rs` `MAX_GROUPS`, `MAX_MEMBERS`, `MAX_QUEUE`. The 500 ms batch of user-data changes holds each changed item once, so only the size of the catalog limits it: `src/sessions/hub.rs` `queue_user_data`.
- sinks: messages to other people's clients

### S7 Administration and writes to disk
- paths: `src/configuration.rs`, `src/configuration/**`, `src/backup.rs`, `src/backup/**`, `src/lifecycle.rs`, `src/environment.rs`, `src/environment/**`, `src/diagnostics.rs`, `src/diagnostics/**`, `src/tasks.rs`, `src/branding.rs`, `src/plugins.rs`, `src/plugins/metadata.rs`, `src/plugins/intro_skipper.rs`, `src/saver.rs`, `src/saver/**`, `src/recordings.rs`
- reached by: P4, P5, P7
- input: settings, library paths, snapshot names, plugin pages, client logs, metadata edits
- invariants:
  - I36 Handlers that change server settings, make backups, or restart Jelly take the `Admin` extractor. The first-run handlers take `Setup`. Enforced: `src/diagnostics.rs` `Admin`, `src/auth.rs` `Setup`.
  - I37 Folder browsing and library paths stay inside the media root. Enforced: `src/environment.rs` `relative`, `src/environment/folders.rs` `location`.
  - I38 A snapshot is restored only from the backup folder, with `JFRS_RESTORE=1`, for the same server, and without its old sessions and approvals. Enforced: `src/backup/restore.rs` `stage`, `verify`, `apply_pending`.
  - I39 The NFO saver replaces only a file whose hash it recorded, and creates files with `create_new`. Enforced: `src/saver.rs`.
  - I40 The slow-request log, incident files, and usage counts hold no token, URL, title, user name, or request body. Enforced: `src/configuration.rs` `access`, `src/diagnostics/reports.rs`, `src/diagnostics/usage.rs`.
- sinks: the database, `<database>.backups`, sidecars, recordings, process restart

### S8 Outbound requests
- paths: `src/tmdb.rs`, `src/tmdb/**`, `src/providers.rs`, `src/providers/**`, `src/lyrics/**`, `src/subtitles/remote.rs`, `src/plugins/packages.rs`, `src/plugins/packages/**`, `src/plugins/modules.rs`, `src/plugins/subtitles.rs`, `src/plugins/runtime.rs`, `src/livetv.rs`, `src/livetv/**`
- reached by: P2, P3, P4, P5, P7
- input: provider responses, image URLs, manifests, tuner addresses, stream URLs in playlists
- invariants:
  - I41 When a build or server supplies a TMDb token, Jelly automatically requests metadata and images from TMDb unless the operator sets `JFRS_TMDB_AUTO=0`. Other providers require the operator to enable them. An administrator can also add a repository, open the plugin catalog or install a plugin. The catalog asks Jelly's own repository on GitHub unless an administrator removed it. The nightly update of `jellyup` is separate, see I54. Enforced: `src/providers/remote.rs` `Remote::configured`, `src/tmdb.rs` `Provider::configured`.
  - I42 Jelly's HTTP clients follow no redirect and have timeouts. A response that Jelly keeps in memory has a byte limit. Enforced: `src/tmdb.rs` `Http`, `src/livetv/tuners.rs` `client`.
  - I43 An image URL must name a host of its provider over HTTPS. Jelly downloads it from there, or over plain HTTP from the loopback gateway that the operator set in `JFRS_<NAME>_GATEWAY`. Enforced: `src/providers/remote.rs` `Remote::serves`, `Remote::resolve`.
  - I44 Manifests come only from Jelly's own repository, which is on the list from the start, and from URLs in `JFRS_PLUGIN_MANIFEST_URLS`. Enforced: `src/plugins/packages/manifest.rs` `allowed`, `src/plugins/packages.rs` `stored_repositories`.
  - I55 Jelly downloads a module only when an administrator installs that version. The module lies next to or below its manifest and must match the SHA-256 there. The checksum comes from the same place, so whoever controls a repository controls its plugins. For Jelly's own, that is whoever can merge to `main`. Jelly never runs Jellyfin assemblies. Enforced: `src/plugins/packages/manifest.rs` `Version::release`, `Release::download`.
  - I56 An installed module connects only over HTTPS to the hosts that it declares, which the settings page shows. If the operator sets `JFRS_PLUGIN_GATEWAY`, as the tests do, that loopback address receives every HTTPS request of the plugins and their repositories instead, with its keys, over plain HTTP. Jelly limits the number of requests, their size and their time, and the module cannot set headers that choose another server. Enforced: `src/plugins/runtime.rs` `permitted`, `exchange`, `gateway`, `reach`, `src/plugins/modules.rs` `About::check`.
  - I57 A subtitle provider gets its settings, the title, year, numbers, IMDb and TMDb ids, and a hash of the video. It never gets a path or a Jelly account. Without metadata, the title comes from the file name. The API reports a stored password only as asterisks, and removing the plugin deletes it. Enforced: `src/subtitles/remote.rs` `describe`, `src/plugins/modules.rs` `About::report`, `remove`.
  - I45 Playlist URLs and HDHomeRun devices need `JFRS_TUNER_URLS=1`. A device must have a private or loopback IP. Enforced: `src/livetv/tuners.rs` `urls_allowed`, `src/livetv/tuners/hdhomerun.rs`.
- sinks: HTTP requests from inside the home network, FFmpeg with a URL input, which follows redirects

### S9 Import and jellyup
- paths: `src/import.rs`, `scripts/**`
- reached by: P5 through the Jellyfin database, P8
- input: Jellyfin's database and settings, container and unit names, media paths, release lists and archives from GitHub
- invariants:
  - I46 Import opens Jellyfin's database read-only. The file paths in that database are not confined to Jellyfin's folders. Enforced: `src/import.rs` `Source::open`.
  - I47 An account deleted in Jelly stays deleted after the next import. Enforced: `src/import.rs` `accounts`.
  - I48 The `jelly` account can start and stop only `jellyfin.service`. The Docker install also gives it the Docker socket, which is root on the host. Enforced: `scripts/systemd/49-jelly.rules`.
  - I49 `jellyup` passes argument lists, never shell text, and checks instance names first. Enforced: `scripts/jellyup` `run`, `SAFE_ID`.
  - I54 `jellyup update --from` runs as root and installs what GitHub serves, so whoever can publish a release controls every server that updates itself. It uses HTTPS only, limits size and time, checks the SHA-256 that GitHub reports for the archive, and takes only `jelly` and `jellyup` from the archive. The checksum comes from the same place, so it proves an intact download and not its author. `jellyup install` turns this on, and `jellyup auto off` stops it. Enforced: `scripts/jellyup` `fetch`, `download`, `unpack`, `schedule`.
- sinks: `systemctl`, `docker`, unit files, the account tables

### S10 Build, CI, and release
- paths: `.github/**`, `plugins/**`, `Dockerfile`, `.dockerignore`, `Cargo.toml`, `Cargo.lock`, `.cargo/**`, `deny.toml`, `renovate.json`
- reached by: P6
- input: pull request code, titles, branch names, comments, dependency updates
- invariants:
  - I50 A `pull_request_target` workflow never checks out or runs code from the pull request, and event text reaches shell scripts only through `env`. Enforced: `.github/workflows/pr-limit.yml`, `.github/workflows/pr-size.yml`.
  - I51 Workflows start from read-only or empty permissions, and third-party actions are pinned to a commit. The exception is the review bot of the same owner. Its workflow in `Nichokas/SDAT` is pinned to a commit too, but checks out the bot's script from `main` and runs it with the repository secrets and `pull-requests: write`, so whoever can push there controls both. Enforced: `permissions` and `uses` in `.github/workflows/*.yml`.
  - I52 Crates come only from crates.io, without known advisories. Enforced: `deny.toml`, `.github/workflows/security.yml`.
  - I53 CI publishes an image only for a push to `main` whose checks passed. A release takes its binaries from that image and compiles nothing. Enforced: `.github/workflows/ci.yml` `image`, `.github/workflows/image.yml`, `.github/workflows/release.yml`, `.github/actions/pack/action.yml`.
- sinks: `GITHUB_TOKEN`, repository secrets, `ghcr.io/nichokas/jelly`, GitHub releases

## Global invariants

- G1 No request from an account or an anonymous client makes Jelly answer 500 or panic. Enforced: `src/diagnostics/reports.rs` records the first one.
- G2 Every cache, queue, map, and buffer that input can grow has a limit. Enforced: review only.
- G3 Jelly never deletes a media file. It deletes only recordings, sidecars, and state that it wrote. Enforced: `src/recordings.rs`, `src/saver.rs`.
- G4 A right that an administrator withdraws applies to the next request of every open session. Enforced: `src/sessions.rs` `reconcile`, `src/auth.rs` `require`.
