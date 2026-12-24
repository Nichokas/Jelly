<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo/banner-dark.svg">
  <img alt="Jelly" src="assets/logo/banner-light.svg" width="360">
</picture>

# A Rust media server for Jellyfin clients

> [!WARNING]
> **Jelly is in Alpha.** Run it on localhost with a test library and a separate database. Never expose it to the public internet or point it at Jellyfin's database. On Linux, use [`scripts/jellyup`](docs/jellyup.md) for a reversible trial in place of Jellyfin, or run Jelly on another port beside it.

Jelly is an independent media server written in Rust for existing Jellyfin apps and browsers. It targets the [Jellyfin 12.4 OpenAPI contract](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json). By default, Jelly streams original files directly from a single binary backed by SQLite.

## Quick start

On Linux, install stable Rust, a C compiler, and FFmpeg with `ffprobe`. Choose a trusted media folder and keep your SQLite database outside it.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
export JFRS_DB="$HOME/jelly.db"
export JFRS_USER=viewer
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
./target/release/jelly
```

In another terminal, verify that the server responds.

```bash
curl http://127.0.0.1:8096/System/Info/Public
```

The command returns JSON containing `"ProductName":"Jelly"` and `"StartupWizardCompleted":true`. Use these environment variables to configure startup behavior.

- `JFRS_MEDIA` sets the required path to your media folder.
- `JFRS_DB` sets the database file path. Without it, Jelly opens `jellyfin-rs.db` in the working directory if present, or creates `jelly.db`.
- `JFRS_USER` sets the operator account name and defaults to `viewer`.
- `JFRS_PASSWORD` sets that account's password on a fresh database. Once the database has an administrator, you can leave it unset on later starts.
- `JFRS_ADMIN=1` makes `JFRS_USER` an administrator.
- `JFRS_WEB=/path/to/jellyfin-web` serves an extracted [Jellyfin Web 12.4](https://github.com/jellyfin/jellyfin-web/tree/v12.4) bundle at `http://127.0.0.1:8096/`. Without it, Jelly runs the API only.
- `JFRS_BIND` sets the listen address and port, defaulting to `127.0.0.1:8096`.
- `JFRS_TRANSCODE=1` turns on software FFmpeg video and audio conversion on Linux.

See the [setup guide](docs/guide.md) for reverse proxies, user accounts, metadata providers, subtitles, Live TV, and backups.

## What works and what does not

Jelly implements the core tasks that Jellyfin Web 12.4 and common Jellyfin clients use.

- **Playback and subtitles.** Direct play streams original video and audio with byte ranges and saved track choices. Jelly supports SRT, WebVTT, ASS, and PGS subtitles, plus fallback fonts. With `JFRS_TRANSCODE=1` on Linux, Jelly adds software H.264 HLS and progressive audio conversion.
- **Libraries and search.** Jelly scans movies, shows, music, books, and photos incrementally with `ffprobe`. It reads local NFO files and artwork, indexes titles in SQLite for substring search, and handles collections and playlists.
- **Live TV, SyncPlay, and providers.** Quick Connect, SyncPlay, trickplay seek previews, local XMLTV and M3U Live TV, and native Intro Skipper are built in. Optional flags add TMDb, OMDb, MusicBrainz, TheAudioDB, ListenBrainz, and LRCLIB lookups.

Several Jellyfin capabilities are missing or partial. Read [Work remaining](PORTING.md#work-remaining) before switching a setup to Jelly.

- **Software conversion only.** Video conversion lacks hardware acceleration, HDR tone mapping, and multi-bitrate HLS variants. Live TV streams play only directly.
- **No .NET plugins.** Jelly cannot load official plugin DLLs. Popular plugins are ported directly into Jelly, starting with Intro Skipper.
- **No device or schedule limits.** Requests for device limits, channel limits, access schedules, and user password resets are rejected.
- **No network tuner discovery.** Automatic tuner discovery, HDHomeRun recording, and recording post-processors are missing. Recordings live outside the main libraries. Manual HDHomeRun playback works when opted in.
- **Partial Jellyfin imports.** Imports skip playlists, collections, plugins, plugin data, activity logs, extra backdrops, and music artwork.
- **Simulated native client tests.** Android, Android TV, Swiftfin, Kodi, and Infuse were tested with replayed HTTP sequences rather than physical devices.

## Try Jelly beside or in place of Jellyfin

To run Jelly beside an existing server, set an unused loopback port with `JFRS_BIND` and a separate `JFRS_DB` file.

On Linux, [`scripts/jellyup`](docs/jellyup.md) runs a reversible trial in place of a systemd or Docker Jellyfin 12.4 instance. It stops Jellyfin temporarily, serves Jelly on the same port with its own database, and restores Jellyfin when you stop it or if Jelly fails. `jellyup` reads Jellyfin's files read-only and never alters Jellyfin's database or your media.

Pass `--import-from` to copy accounts, passwords, sign-in tokens, API keys, settings, watch history, metadata, primary artwork, and downloaded SRT and VTT subtitles before clients reconnect. Playlists, collections, plugins, plugin data, activity logs, extra backdrops, and music artwork do not transfer. Watch state recorded during the trial stays in Jelly's database. After importing a Jellyfin 12.4 server in testing, 35 client views matched with the same tokens and passwords.

## Progress toward Jellyfin 12.4

[![Done and remaining. OpenAPI operations 364/364, Jellyfin Web 12.4 scenarios 45/45, client replays with no blocking step 5/5, and parameter and error cases matching Jellyfin 12.4 3,175/3,544 (89.59%, 369 left). The match rate rose from 30.11% to 89.59% over 20 integration runs.](findings/progress.png)](findings/params.md)

**Figure 1.** The left panel shows done and remaining counts across four compatibility measures. The right panel tracks matching answers across 20 runs against Jellyfin 12.4.0. Runs 1 through 19 tested 2,501 fixed-seed cases, and run 20 tested 3,544 cases.

| Measure | Done | Left |
| --- | --- | --- |
| [OpenAPI 12.4.0 operations](docs/operations.tsv) | 364 of 364 (100%) | 0 |
| [Jellyfin Web 12.4.0 scenarios in Chromium](findings/web_e2e.md) | 45 of 45 (100%) | 0 |
| [Client replays for Android, Android TV, Swiftfin, Kodi, and Infuse](findings/clients.md) | 5 of 5 without a blocking step | 0 blocking, 6 degraded differences across 3 steps |
| [Parameter and error cases matching 12.4](findings/params.md) | 3,175 of 3,544 (89.59%) | 369 (10.41%), with 355 Jellyfin HTTP 500s and 14 allowlisted |

The suite exercised all 364 OpenAPI 12.4.0 operations, and all 45 Jellyfin Web 12.4.0 scenarios passed in Chromium. Client replays were not rerun after December 22, when all 19 playback paths and final watched states passed.

In the December 24 [parameter comparison](findings/params.md#december-24-comparison), 3,175 of 3,544 cases matched Jellyfin 12.4.0 with no unallowlisted differences. An OpenAPI schema audit of those 3,544 cases found 3,027 conforming responses and 509 shared validation errors. Jelly violated the schema alone on 8 cases where Jellyfin returned HTTP 500. In a December 22 test of 202 real videos, Jelly matched Jellyfin's type, season, and episode numbers except on 10 episodes that Jellyfin leaves unnumbered. Rebuild Figure 1 with `uv run scripts/progress_figure.py`.

## How fast Jelly runs

[![P95 latency at 1, 4, and 8 local clients. Jelly measured 0.359 to 2.035 ms and Jellyfin 12.4.0 measured 6.756 to 36.223 ms across four operations. With eight clients, Jelly measured 1.489 to 2.035 ms and Jellyfin 10.220 to 36.223 ms.](benchmarks/latency.png)](benchmarks/clients.md)

**Figure 2.** P95 latency in milliseconds on a shared logarithmic scale for 1, 4, and 8 concurrent local clients. Each bar summarizes 144 warm requests across three rounds against a 24-title library on one eight-CPU Linux host. Both servers returned zero errors. Timing includes reading the response body, and the two servers can return different amounts of metadata.

Across those four warm operations, Jelly measured 0.359 ms to 2.035 ms P95 latency. It served 1,828 to 3,489 requests per second with one client, rising to 5,170 to 8,098 with eight clients. On the same host and workload, Jellyfin 12.4.0 measured 6.756 ms to 36.223 ms P95 latency. It served 70 to 185 requests per second with one client, rising to 296 to 950 with eight clients. See the [HTTP benchmark report](benchmarks/clients.md), [throughput chart](benchmarks/clients.md#throughput), and [raw samples](benchmarks/clients.json).

A separate benchmark of early build `ea115f2` tested 1080p playback with 44 movies under a 1 GB memory and quarter-core CPU limit. Idle anonymous memory was 21 MiB on that early build and 151 MiB on Jellyfin 12.4.0. Both benchmarks are local observations for those test workloads, not capacity guarantees. See the [early-build benchmark](benchmarks/README.md).

## Documentation

- [Setup and operations guide](docs/guide.md) covers accounts, permissions, metadata providers, transcoding, Live TV, and backups.
- [Reversible Linux trials with jellyup](docs/jellyup.md) covers detection, cutover, systemd setup, and recovery.
- [Port status and clients](PORTING.md) lists working paths, client test limits, and open work.
- [Contributing guide](CONTRIBUTING.md) explains local suites, OpenAPI checks, parity checks, and pull request checks.
- [Benchmarks](benchmarks/clients.md) and [early-build measurements](benchmarks/README.md) document methodology and results.

The Jelly logo is adapted from the [Jellyfin logo](https://github.com/jellyfin/jellyfin-ux) by the Jellyfin contributors under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Jelly is independent and is not affiliated with Jellyfin or the Rust project.
