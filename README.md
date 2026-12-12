# jellyfin-rs

An independent Rust media server for local movies and music. It targets a subset of the [Jellyfin 12.4 API](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json). It does not use Jellyfin's database, plugins, or web client. Do not point this prototype at a production database or expose it to the internet.

## Run locally on Linux

Install stable Rust, a C compiler, and FFmpeg with `ffprobe`. Use a trusted media directory. Keep the SQLite database outside it.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
export JFRS_DB="$HOME/jellyfin-rs.db"
export JFRS_USER=viewer
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
./target/release/jellyfin-rs
```

The server prints its listening address after scanning. `JFRS_BIND` defaults to `127.0.0.1:8096`. Use a different loopback port to run beside another server. The root URL has no web UI. Try `curl http://127.0.0.1:8096/System/Info/Public`.

Each start provisions the named account. Changing its password revokes its sessions. Changing the username adds another account and leaves existing accounts active. All users can read all media and trigger a refresh. Each user has separate favorites and playback history. Sessions expire after 30 days. Prefer the `Authorization` header over streaming URL tokens because proxies can log URLs.

## What works

| Workflow | Implemented behavior |
| --- | --- |
| Connect | Public server info, ping, login by name, current user and logout. `Version` indicates the targeted API, not full compatibility. |
| Scan | Startup and synchronous `POST /Library/Refresh`. Local files only. Size and modification time determine whether to run `ffprobe` again. A rename creates a new item. Removing an item removes its history. |
| Browse | Movies and Music views, item detail, latest, counts, name search, played and favorite filters, sort and pagination. List pages default to 100 and cap at 500. Unsupported query options can be ignored. |
| Play | Playback info, source codecs and duration, original video and audio, `HEAD`, single byte ranges and seeking. Direct play uses a 64 KiB reader per stream and no encoder. |
| Resume | Report start, progress and stop. The server marks an item played at 95% of its known duration. Resume and favorites survive restarts. |

Set `JFRS_TRANSCODE=1` to allow one on-demand software video conversion. The fallback is progressive MPEG-TS over HTTP with H.264 video and AAC audio. It requires Linux procfs and FFmpeg with `libx264`. Clients can request `POST /Items/{id}/PlaybackInfo` with `EnableDirectPlay` set to `false` and follow `TranscodingUrl` with authentication. The stream accepts `maxHeight` from 64 to 1080, `videoBitRate` from 100000 to 12000000, and `startTimeTicks`. The bitrate is an encoder target, not a strict network cap. A second conversion returns 429. No hardware acceleration, HLS, or adaptive bitrate switching.

SQLite runs in WAL mode. Scans stage probe results in batches of 100 before a single catalog update. The scanner still keeps a path inventory in memory. It runs at most two probes at once. Corrupt media can appear with no streams. Fix or replace the file and refresh. Do not refresh while the library is unmounted.

## Verify a build

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
python3 scripts/check.py
```

For the official TypeScript SDK check, install Node.js and run:

```bash
npm install --no-save --no-package-lock --ignore-scripts @jellyfin/sdk@1.0.2
JFRS_SDK_CHECK=1 python3 scripts/check.py
```

The Python check starts temporary loopback servers and generates MP4 and FLAC files. It compares bytes, decodes a stream, inspects a conversion, and checks state after restarts. These tests are original. They exercise selected behaviors from the API contract and local policies. They are neither upstream's test suite nor proof that a complete Jellyfin application works.

## Outstanding compatibility work

Test complete client sessions before relying on this as a replacement. Gaps include TV seasons and episodes, albums and artists, artwork, external subtitles, metadata providers, richer device profiles, playlists, WebSockets, discovery broadcasts, admin controls, libraries with different permissions, and migration. Use a separate test library. Do not replace an existing Jellyfin installation.
