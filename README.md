# jellyfin-rs

An independent Rust media server for local movies, TV shows, and music. It targets a subset of the [Jellyfin 12.4 API](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json). It uses its own SQLite database and does not bundle Jellyfin Web. Do not point this prototype at a production database or expose it to the internet.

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
| Browse | Movies, Music, and TV Shows, item details, ancestors, latest, counts, title search, hints, played and favorite filters, sorting, and pagination. `/Items` defaults to 100 results and caps pages at 500. Unsupported query options can be ignored. |
| TV | Series, seasons, specials, and episodes. Basic Next Up returns the first unplayed regular episode of each started series. |
| Artwork | Local JPEG, PNG, and WebP originals. Supports `HEAD`, ETags, and conditional requests. No image resizing or remote downloads. |
| Play | Playback info, source codecs and duration, original video and audio, `HEAD`, single byte ranges and seeking. Direct play uses a 64 KiB reader per stream and no encoder. |
| Resume | Report start, progress and stop. The server marks an item played at 95% of its known duration. Resume and favorites survive restarts. |

Set `JFRS_TRANSCODE=1` to allow one on-demand software video conversion. The fallback is progressive MPEG-TS over HTTP with H.264 video and AAC audio. It requires Linux procfs and FFmpeg with `libx264`. Clients can request `POST /Items/{id}/PlaybackInfo` with `EnableDirectPlay` set to `false` and follow `TranscodingUrl` with authentication. The stream accepts `maxHeight` from 64 to 1080, `videoBitRate` from 100000 to 12000000, and `startTimeTicks`. The bitrate is an encoder target, not a strict network cap. A second conversion returns 429. No hardware acceleration, HLS, or adaptive bitrate switching.

SQLite runs in WAL mode. Scans stage probe results in batches of 100 before a single catalog update. The scanner still keeps a path inventory in memory. It runs at most two probes at once. Corrupt media can appear with no streams. Fix or replace the file and refresh. Do not refresh while the library is unmounted.

## Organize TV shows and artwork

Give each show its own directory. Include a season and episode number in each video filename. Season directories are optional. Use `S00` for specials. The scanner does not split multi-episode files.

```text
Example Show/
    poster.jpg
    backdrop.jpg
    Season 01/
        poster.png
        S01E01 - Pilot.mp4
        S01E01 - Pilot-thumb.jpg
    Specials/
        S00E01 - Behind the scenes.mkv
```

The TV Shows view appears when the scanner finds an episode. File IDs depend on the relative path. On upgrade, a file previously listed as a movie keeps its ID and watch history when reclassified as an episode.

For movies, use `Movie Name-poster.jpg` next to `Movie Name.mp4`. A folder can supply `poster`, `backdrop`, `banner`, `logo`, and `thumb` images. Refresh the library after replacing images. The server sends a separate image-only cookie for same-origin Jellyfin Web. Logout revokes it. Other clients can use the token header or a stream URL key.

## Search behavior

`/Items` and `/Search/Hints` share the same title index. The scanner normalizes case, accents, and separators. SQLite FTS5 indexes overlapping three-character sequences. Shorter queries check normalized strings directly. Punctuation alone produces an empty search, not a wildcard expression. Prefix matches rank first. Default sorting ignores the leading English articles `a`, `an`, and `the`.

Rust counts all matches before pagination. In a 14-movie fixture, Jellyfin 12.4 returned a count of 3 for `river` with `limit=1`. Rust returned 6. Both returned `River` first. Later pages and rankings can differ. This is title search, not a search of cast, studios, or external metadata.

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

The Python check starts temporary loopback servers and generates MP4, FLAC, and PNG files. It checks playback, conversion, state after restarts, TV navigation, and image access. It compares paginated search results to a scan of the fixture titles. These tests are original, not copies of Jellyfin's tests.

To validate the successful JSON responses in the Python check against the published OpenAPI schema, run:

```bash
curl -fsSL https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json -o target/openapi.json
JFRS_CONTRACT=target/openapi.json uv run --no-project --python 3.12 --with openapi-schema-validator python scripts/check.py
```

The schema check does not cover byte ranges, decoding, error responses, or the watched threshold. The Python test checks those behaviors separately.

To compare ordered search results with a local Jellyfin 12.4 executable, run the following command. The script creates a temporary upstream configuration and media directory on a separate loopback port.

```bash
JFRS_UPSTREAM=/path/to/jellyfin python3 scripts/search_parity.py
```

To test the unmodified Jellyfin Web 12.4 application, install Python Playwright and Chromium. Point `JFRS_WEB` at the directory containing `index.html`. The test serves those assets and proxies API requests to an isolated Rust process on the same origin.

```bash
python -m playwright install chromium
JFRS_WEB=/path/to/jellyfin-web python scripts/web_smoke.py
```

The browser test signs in, searches for an episode by substring, loads a poster, and plays a movie and a selected episode. It checks that the video has dimensions and the playback clock advances. Optional requests can still return 404. The test does not establish compatibility with other devices or codecs.

## Outstanding compatibility work

Gaps include albums and artists, external subtitles, metadata providers, richer device profiles, playlists, WebSockets, discovery broadcasts, admin controls, per-library permissions, and migration from Jellyfin. Web also requests unsupported features such as SyncPlay, similar titles, collections, intros, and Live TV. Use a separate test library. Do not replace an existing Jellyfin installation.
