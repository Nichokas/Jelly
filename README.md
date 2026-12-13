# Jelly · ALPHA

> [!WARNING]
> **Jelly is in Alpha.** Use a separate test library on localhost. Do not replace a Jellyfin installation, open Jelly to the internet, or reuse a Jellyfin database.

Jelly is an independent Rust media server for Jellyfin clients. It targets the [Jellyfin API](https://api.jellyfin.org/openapi/stable/jellyfin-openapi-12.4.json) and exercises all 364 operations in the [12.4.0 inventory](docs/operations.tsv). See the [compatibility limits](PORTING.md#work-remaining) before testing a client.

- Direct play streams the original file without an encoder. Software conversion is opt-in.
- Incremental scans skip unchanged media. SQLite indexes titles for substring search.
- Serve the original Jellyfin Web client from the same port, or run the API alone.

The [interactive HTTP comparison](benchmarks/clients.md) includes raw samples and a reproducible workload for 1, 4 and 8 clients.

An [early build](benchmarks/README.md) played 1080p video under a 1 GB, quarter-core limit. With 44 movies, idle anonymous memory was 21 MiB for Jelly and 151 MiB for Jellyfin 12.4. That was one local measurement per server, not a production sizing guarantee.

[Run Jelly](docs/guide.md) · [Port status and clients](PORTING.md) · [Benchmarks](benchmarks/README.md) · [Contribute](CONTRIBUTING.md)
