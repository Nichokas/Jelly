# Jelly · ALPHA

> [!WARNING]
> **Jelly is in Alpha.** Use a separate test library on localhost. Do not replace a Jellyfin installation, open Jelly to the internet, or reuse a Jellyfin database.

Jelly is an independent Rust media server for Jellyfin clients. It targets the [Jellyfin API](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json) and exercises all 364 operations in the [12.4.0 inventory](docs/operations.tsv). See the [compatibility limits](PORTING.md#work-remaining) before testing a client.

- Direct play streams the original file without an encoder. Software conversion is opt-in.
- Incremental scans skip unchanged media. SQLite indexes titles for substring search.
- Serve the original Jellyfin Web client from the same port, or run the API alone.

## Progress toward Jellyfin 12.4

[![Done and remaining. OpenAPI operations 364/364, Jellyfin Web 12.4 scenarios 45/45, client replays with no blocking step 5/5, and parameter and error cases matching Jellyfin 12.4 2,140/2,501 (85.57%, 361 left). The match rate rose from 30.11% to 85.57% over eleven integration runs.](findings/progress.png)](findings/params.md)

**Figure 1.** (a) Done and remaining per measure. (b) Share of the 2,501 fixed-seed parameter, error and ID cases that get the same answer from Jelly and Jellyfin 12.4.0, per integration run.

| Measure | Done | Left |
| --- | ---: | ---: |
| [OpenAPI 12.4.0 operations](docs/operations.tsv) | 364/364 (100%) | 0 |
| [Jellyfin Web 12.4.0 scenarios in Chromium](findings/web_e2e.md) | 45/45 (100%) | 0 |
| [Client replays with no blocking step](findings/clients.md): Android, Android TV, Swiftfin, Kodi, Infuse | 5/5 | 0 blocking, 102 degraded field or response differences |
| [Parameter and error cases matching 12.4](findings/params.md) | 2,140/2,501 (85.57%) | 361 (14.43%), including 94 outside the allowlist |

The suite exercised every OpenAPI operation at least once. Only Jellyfin Web ran as a real client. The other five tests replayed requests. The match rate covers the sampled cases, including 255 where Jellyfin returned HTTP 500. Excluding just those errors leaves 106 differences in 2,246 cases (95.28% matched). Regenerate the figure with `uv run scripts/progress_figure.py`.

## HTTP benchmarks

[![P95 latency at 1, 4 and 8 local clients. Jelly measured 0.35–2.26 ms and Jellyfin 12.4 measured 6.74–40.20 ms across four operations. With eight clients, Jelly measured 1.78–2.26 ms and Jellyfin 15.96–40.20 ms.](benchmarks/latency.png)](benchmarks/clients.md)

**Figure 2.** P95 latency in milliseconds on a shared log scale. Each bar summarizes 144 warm requests on one host with a 24-title library. Whiskers span the P95 of each of the three rounds. Timing ends when the client has read the response body. The servers can return different amounts of metadata.

[Throughput at 1, 4 and 8 clients](benchmarks/clients.md#throughput) · [Methods and interactive report](benchmarks/clients.md) · [Raw samples](benchmarks/clients.json)

An [early build](benchmarks/README.md) played 1080p video under a 1 GB, quarter-core limit. With 44 movies, idle anonymous memory was 21 MiB for Jelly and 151 MiB for Jellyfin 12.4. That was one local measurement per server, not a production sizing guarantee.

[Run Jelly](docs/guide.md) · [Port status and clients](PORTING.md) · [Benchmarks](benchmarks/README.md) · [Contribute](CONTRIBUTING.md)
