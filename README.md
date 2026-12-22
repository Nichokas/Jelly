# Jelly · ALPHA

> [!WARNING]
> **Jelly is in Alpha.** Use a separate test library on localhost. Do not replace a Jellyfin installation, open Jelly to the internet, or reuse a Jellyfin database.

Jelly is an independent Rust media server for Jellyfin clients. It targets the [Jellyfin API](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json) and exercises all 364 operations in the [12.4.0 inventory](docs/operations.tsv). See the [compatibility limits](PORTING.md#work-remaining) before testing a client.

- Direct play streams the original file without an encoder. Software conversion is opt-in.
- Incremental scans skip unchanged media. SQLite indexes titles for substring search.
- Serve the original Jellyfin Web client from the same port, or run the API alone.

To replace a Jellyfin 12.4 server on Linux, use [`scripts/jellyup`](docs/jellyup.md). It copies accounts, sign-ins, watch history, metadata and settings into Jelly, takes over the port, and brings Jellyfin back if Jelly fails. It never writes to Jellyfin's files. Plugins, playlists and collections do not transfer.

## Progress toward Jellyfin 12.4

[![Done and remaining. OpenAPI operations 364/364, Jellyfin Web 12.4 scenarios 45/45, client replays with no blocking step 5/5, and parameter and error cases matching Jellyfin 12.4 2,234/2,501 (89.32%, 267 left). The match rate rose from 30.11% to 89.32% over nineteen integration runs.](findings/progress.png)](findings/params.md)

**Figure 1.** (a) Done and remaining per measure. (b) Share of the 2,501 fixed-seed parameter, error and ID cases that get the same answer from Jelly and Jellyfin 12.4.0, per integration run.

| Measure | Done | Left |
| --- | ---: | ---: |
| [OpenAPI 12.4.0 operations](docs/operations.tsv) | 364/364 (100%) | 0 |
| [Jellyfin Web 12.4.0 scenarios in Chromium](findings/web_e2e.md) | 45/45 (100%) | 0 |
| [Client replays with no blocking step](findings/clients.md): Android, Android TV, Swiftfin, Kodi, Infuse | 5/5 | 0 blocking, 6 degraded differences across 3 steps |
| [Parameter and error cases matching 12.4](findings/params.md) | 2,234/2,501 (89.32%) | 267 (10.68%), of which Jellyfin fails 253 with HTTP 500 and 14 are deliberate |

The suite exercised every OpenAPI operation at least once. Jellyfin Web ran in Chromium. The other five tests replayed requests. All 19 playback paths and final watched states passed [the outcome checks](findings/clients.md#december-19-client-replays). No [unexplained difference](findings/params.md#december-22-comparison) remains in the sampled cases. The [response audit](findings/params.md#response-audit) found 392 shared violations of the OpenAPI contract and eight distinct violations on Jelly. Beside a [real library](findings/params.md#a-real-library) of 202 videos, Jelly identified every file as the official server did. Accounts, settings and history still do not transfer. The [paired checks](findings/clients.md#december-21-playback-and-favorites) also compare ten playback profiles and ten types of favorites. Regenerate the figure with `uv run scripts/progress_figure.py`.

## HTTP benchmarks

[![P95 latency at 1, 4 and 8 local clients. Jelly measured 0.35–2.26 ms and Jellyfin 12.4 measured 6.74–40.20 ms across four operations. With eight clients, Jelly measured 1.78–2.26 ms and Jellyfin 15.96–40.20 ms.](benchmarks/latency.png)](benchmarks/clients.md)

**Figure 2.** P95 latency in milliseconds on a shared log scale. Each bar summarizes 144 warm requests on one host with a 24-title library. Whiskers span the P95 of each of the three rounds. Timing ends when the client has read the response body. The servers can return different amounts of metadata.

[Throughput at 1, 4 and 8 clients](benchmarks/clients.md#throughput) · [Methods and interactive report](benchmarks/clients.md) · [Raw samples](benchmarks/clients.json)

An [early build](benchmarks/README.md) played 1080p video under a 1 GB, quarter-core limit. With 44 movies, idle anonymous memory was 21 MiB for Jelly and 151 MiB for Jellyfin 12.4. That was one local measurement per server, not a production sizing guarantee.

[Run Jelly](docs/guide.md) · [Port status and clients](PORTING.md) · [Benchmarks](benchmarks/README.md) · [Contribute](CONTRIBUTING.md)
