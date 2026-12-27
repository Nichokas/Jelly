# Concurrent HTTP clients

[Interactive report](clients.html) · [Raw samples](clients.json) · [Runner](../tests/src/tools/compare_clients.rs)

Download the HTML and open it locally. The report is self-contained. The controls select concurrency, response latency percentiles or completed requests per second. Use the dropdown to compare one operation across all three loads.

## Latency

![P95 latency at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white, with no printed bar values. Jelly stays between 0.363 and 3.370 ms, and Jellyfin ranges from 7.781 to 36.185 ms. At eight clients, search is 3.370 and 36.185 ms, details 2.247 and 26.058 ms, playback info 1.603 and 25.728 ms, and first 64 KiB 0.957 and 13.397 ms.](latency.svg)

**Figure 1.** P95 latency by operation at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars mark the pooled 95th percentile across 144 requests. Whiskers span the P95 of each of the three 48-request rounds. All panels share a logarithmic vertical scale. The last group measures a byte-range read and excludes video decoding.

## Throughput

![Requests per second at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white, with no printed bar values. Jelly rises from between 1,049 and 3,421 at one client to between 3,362 and 12,020 at eight. After four clients, search and first 64 KiB reads fall while details and playback info rise. Jellyfin rises from between 71 and 177 to between 283 and 817.](throughput.svg)

**Figure 2.** Successful requests per second at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars show the pooled rate over three rounds. Whiskers mark the lowest and highest round rates. All panels share a logarithmic vertical scale, so equal vertical distances represent equal ratios.

From four to eight clients, Jelly's title search fell from 3,477 to 3,362 requests per second and first 64 KiB reads fell from 14,336 to 12,020. Item details rose from 2,611 to 3,914 and playback info rose from 5,048 to 6,279. The benchmark includes the client's work and cannot isolate the cause of these limits.

## What was measured

The two processes ran on the same Linux host with eight logical CPUs available, without explicit CPU or memory limits. The Rust release build is commit [d43b2bd](https://github.com/Nichokas/Jelly/commit/d43b2bd264ed5356c18f24536820013148fae9b1), measured on December 27, 2026. Jellyfin was 12.4.0. The archive SHA-256 matched the [reference archive](summary.json).

Both servers indexed 24 distinct titles backed by hard links to the same six-second 320×180 H.264/AAC video. The client used loopback HTTP and one authenticated viewer. Each worker kept one connection open, waited for the previous response, then immediately sent its next request. Separate batches tested 1, 4 and 8 clients. Server order reversed after each round.

Each operation received 24 warmup requests before each batch of 48 measured requests. Three rounds produced 144 measurements per operation, server and client count. The client checked search membership, item identity, direct playback availability and the first 65,536 bytes against the source file. Latency includes reading the body. Throughput includes response checks and uses total successful requests divided by summed batch durations. Percentiles use nearest rank over pooled successful samples. P99 here is the second slowest sample.

The whole benchmark ran three times. At eight clients, Jelly's P95 search latency was 9.1, 10.7, and 12.1 times lower than Jellyfin's. This page shows the run with the middle ratio.

The client, database, file cache and HTTP server share a machine. These short warm runs exclude internet latency, artwork downloads, decoding and real-time streaming. Jellyfin and Jelly can return different amounts of metadata. Request rates are observations for this workload, not a capacity recommendation or a measure of functional parity.

## Repeat

Use the official binary and a release build. Run the benchmark when the machine is otherwise idle.

```sh
cargo build --release --locked
export JFRS_UPSTREAM=/path/to/jellyfin
cargo e2e compare-clients > benchmarks/clients.json
cargo e2e client-report benchmarks/clients.json > benchmarks/clients.html
```

The benchmark creates temporary libraries and starts its own servers. It requires FFmpeg and FFprobe. The standalone report uses no third-party libraries.

### Regenerate the figures

Run `cargo e2e figures` from the repository root. It starts no server. It reads the saved samples, shares the interactive report's aggregation code, and writes [Figure 1](latency.svg) and [Figure 2](throughput.svg). It also draws [showcase-light.svg](showcase-light.svg) and [showcase-dark.svg](showcase-dark.svg) from [clients.json](clients.json) and [the 2026-12-27 summary](2026-12-27/summary.json).
