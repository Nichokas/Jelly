<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo/banner-dark.svg">
  <img alt="Jelly" src="assets/logo/banner-light.svg" width="360">
</picture>

# A Rust media server for Jellyfin clients

Jelly is a single-binary Rust media server backed by SQLite that targets the [Jellyfin 12.4 OpenAPI contract](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json) for existing apps and browsers.

> [!WARNING]
> **Jelly is alpha software. Security work is ongoing.** Run it only on `localhost` with a test library and its own database. Never expose Jelly to the public internet or use Jellyfin's database as Jelly's own.

## Try Jelly alongside Jellyfin

On Linux, [`jellyup beside`](docs/jellyup.md#run-jelly-beside-jellyfin) runs Jelly on a separate port while Jellyfin keeps serving. Jelly imports accounts, watch history, and metadata into its own database and reads the same media files at the same paths. Choose a `--state` directory outside your media and Jellyfin folders.

For a Docker container named `jellyfin`, run these commands from the repository root as a normal user with Docker access and Python 3.9 or later.

```bash
docker build -t jelly:local .
scripts/jellyup beside --docker --container jellyfin --state ~/jelly-beside
```

The image includes FFmpeg and serves the API without a web client.

For a packaged Jellyfin, set the folder that contains your libraries and choose the native binary or [the Docker image](docs/jellyup.md#run-jelly-beside-jellyfin).

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
scripts/jellyup beside --jelly "${CARGO_TARGET_DIR:-target}/release/jelly" \
	--import-from /var/lib/jellyfin /etc/jellyfin --state ~/jelly-beside
```

Add `http://127.0.0.1:8097` as a separate server in your Jellyfin client and sign in with your existing account. Press Ctrl-C to stop Jelly. Run `beside` again with the same `--state` to import updates. Jelly never writes changes back to Jellyfin.

## Speed compared with Jellyfin 12.4.0

<a href="benchmarks/clients.md">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="benchmarks/showcase-dark.svg">
    <img alt="Four bar charts with Jelly in solid orange and Jellyfin 12.4.0 in hatched bars. Jelly is 14x faster on title search, 162x faster to restart, 6.6x lower in idle memory, and 14x lower in API CPU time." src="benchmarks/showcase-light.svg" width="100%">
  </picture>
</a>

**Figure 1.** Solid orange bars show Jelly, hatched bars show Jellyfin 12.4.0, and each label gives the ratio. Panel (a) shows eight-client P95 title search on 24 titles. Panels (b) through (d) show restart time, idle anonymous memory, and API CPU time across 44 movies under 1 GB RAM and a quarter core. Rebuild with `cargo e2e figures`.

| Measure | Jelly | Jellyfin | Ratio |
| --- | --- | --- | --- |
| Title search, P95, 8 clients | 2.86 ms | 39.6 ms | 14x |
| Item details, P95, 8 clients | 1.94 ms | 34.5 ms | 18x |
| Playback info, P95, 8 clients | 2.40 ms | 20.5 ms | 8.5x |
| First 64 KiB of a video, P95, 8 clients | 1.40 ms | 12.9 ms | 9.2x |
| Restart until ready, 1 GB and a quarter core | 0.098 s | 15.9 s | 162x |
| Idle anonymous memory, 1 GB and a quarter core | 28 MiB | 182 MiB | 6.6x |
| CPU time for the same API requests, 1 GB and a quarter core | 0.14 s | 1.93 s | 14x |
| First scan of 44 movies from a fresh start, same limits | 9.3 s | 46.5 s | 5.0x |

Measured on 2026-12-24 against Jellyfin 12.4.0 on one eight-CPU Linux host with local clients and 24-title and 44-title libraries. The servers can return different metadata. Decoding dominates warm starts, so the first decoded frame took 33 ms on Jelly and 39 ms on Jellyfin. Encoders differ, so these numbers make no transcoding claim. See the [concurrent client report](benchmarks/clients.md) and [single-instance benchmarks](benchmarks/README.md).

## Run Jelly with a new account

To run by hand on Linux instead, install stable Rust, a C compiler, and FFmpeg with `ffprobe`. Start Jelly on loopback:

```bash
cargo build --release --locked
read -rsp 'Password: ' JFRS_PASSWORD; echo
JFRS_MEDIA=/path/to/media JFRS_DB="$HOME/jelly.db" JFRS_BIND=127.0.0.1:8097 JFRS_PASSWORD="$JFRS_PASSWORD" ./target/release/jelly
```

See the [setup guide](docs/guide.md) for variables and [the jellyup guide](docs/jellyup.md) for the import limits and other commands.

## What works and what does not

- **Streams.** Direct play serves original video and audio with byte ranges, track choices, SRT, WebVTT, ASS, PGS, and fallback fonts. Set `JFRS_TRANSCODE=1` on Linux for software H.264 HLS and audio conversion.
- **Catalog.** Incremental `ffprobe` scans index movies, shows, music, books, photos, NFO metadata, artwork, collections, and playlists for SQLite search.
- **Extras.** Quick Connect, SyncPlay, trickplay, XMLTV and M3U Live TV, and Intro Skipper are built in. Optional flags enable TMDb, OMDb, MusicBrainz, TheAudioDB, ListenBrainz, and LRCLIB.

Read [Work remaining](PORTING.md#work-remaining) before switching:

- **Transcoding limits.** Hardware acceleration, HDR tone mapping, multi-bitrate HLS, and Live TV transcoding are missing.
- **Unsupported rules.** Jelly cannot load .NET plugin DLLs. It rejects device limits, channel limits, access schedules, and user password resets.
- **Hardware and migration.** Auto-discovery, HDHomeRun recording, and post-processors are missing, and recordings live outside libraries. Imports skip playlists, collections, plugins, plugin data, activity logs, extra backdrops, and music artwork.
- **Native devices.** Android, Android TV, Swiftfin, Kodi, and Infuse were tested only as HTTP replays.

## Progress toward Jellyfin 12.4

[![Completed shares show API operations 364/364, Web scenarios 45/45, Client replays 5/5, and Matching answers 3,175/3,544. Matching answers rise across 20 runs to 89.59%.](findings/progress.svg)](findings/params.md)

**Figure 2.** Orange bars show completed shares and the hatched white bar shows remaining cases in panel (a). Panel (b) plots matching answers against Jellyfin 12.4.0 across 20 runs and reaches 89.59% on 3,544 cases. Rebuild with `cargo e2e figures`.

| Measure | Done | Left |
| --- | --- | --- |
| [OpenAPI 12.4.0 operations](docs/operations.tsv) | 364 of 364 (100%) | 0 |
| [Jellyfin Web 12.4.0 scenarios in Chromium](findings/web_e2e.md) | 45 of 45 (100%) | 0 |
| [Client replays for Android, Android TV, Swiftfin, Kodi, and Infuse](findings/clients.md) | 5 of 5 without a blocking step | 0 blocking, 6 degraded differences across 3 steps |
| [Parameter and error cases matching 12.4](findings/params.md) | 3,175 of 3,544 (89.59%) | 369 (10.41%), with 355 Jellyfin HTTP 500s and 14 allowlisted |

Client replays passed 19 playback paths on December 22. In the December 24 [parameter run](findings/params.md#december-24-comparison), 3,027 of 3,544 responses passed the OpenAPI audit and 509 shared a validation error with Jellyfin. Eight failed only on Jelly where Jellyfin returned HTTP 500. On 202 real videos tested December 22, Jelly matched type, season, and episode numbers except on 10 unnumbered Jellyfin episodes.

## Documentation

- [Setup guide](docs/guide.md) covers configuration, accounts, providers, conversion, Live TV, and backups.
- [jellyup guide](docs/jellyup.md) covers detection, cutover, systemd, Docker, and recovery.
- [Port status](PORTING.md) lists working paths, client test limits, and open work.
- [Contributing guide](CONTRIBUTING.md) explains how to start, and [AGENTS.md](AGENTS.md) holds the project rules.
- [Testing guide](docs/testing.md) explains suites, contract audits, parity checks, and CI. All the code in `tests/` is Rust tests, benchmarks and tools, not part of the server.
- [Concurrent benchmarks](benchmarks/clients.md) and [single-instance benchmarks](benchmarks/README.md) document methods and results.

## Credits

The Jelly logo is adapted from the [Jellyfin logo](https://github.com/jellyfin/jellyfin-ux) by the Jellyfin contributors under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Jelly is independent and is not affiliated with Jellyfin or the Rust project.

## License

Jelly's code is under the [MIT License](LICENSE). Two sets of data files come from Jellyfin 12.4.0 and stay under the [GNU GPL version 2](LICENSE-GPL-2.0): the catalogs in `src/localization/` and the parental rating table `src/access/ratings.json`. Jelly compiles them into its binary, so anyone who redistributes the binary must also meet the GPL for them. The name and type tables in `src/body/types.json`, `docs/routes.tsv` and `docs/enums.tsv` list the API’s fields, routes and options. They were generated from Jellyfin 12.4.0’s OpenAPI document and public signatures. They will be replaced with data under a permissive license. The logo keeps its CC BY-SA 4.0 license, as Credits says.

The name Jelly and its logo are covered by the [trademark policy](TRADEMARK.md), not by the code licenses.
