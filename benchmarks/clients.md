# Concurrent HTTP clients

[Interactive report](clients.html) · [Raw samples](clients.json) · [Runner](../tests/src/tools/compare_clients.rs)

Download the HTML and open it locally. The report is self-contained. The controls select concurrency, response latency percentiles or completed requests per second. Use the dropdown to compare one operation across all three loads.

## Latency

![P95 latency at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white. The table below has the values.](latency.svg)

P95 in milliseconds, lower is better:

| Operation | Jelly, 1 | Jellyfin, 1 | Jelly, 4 | Jellyfin, 4 | Jelly, 8 | Jellyfin, 8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Title search | 0.689 | 18.650 | 1.420 | 28.391 | 2.376 | 40.655 |
| Item details | 0.628 | 15.179 | 1.286 | 17.385 | 2.927 | 31.513 |
| Playback info | 0.529 | 13.669 | 0.938 | 17.276 | 1.498 | 28.111 |
| First 64 KiB | 0.292 | 7.329 | 0.457 | 10.273 | 0.878 | 12.985 |

**Figure 1.** P95 latency by operation at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars mark the pooled 95th percentile across 144 requests. Whiskers span the P95 of each of the three 48-request rounds. All panels share a logarithmic vertical scale. The last group measures a byte-range read and excludes video decoding.

## Throughput

![Requests per second at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white. The table below has the values.](throughput.svg)

Requests per second, higher is better:

| Operation | Jelly, 1 | Jellyfin, 1 | Jelly, 4 | Jellyfin, 4 | Jelly, 8 | Jellyfin, 8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Title search | 1,776 | 73 | 3,456 | 222 | 5,262 | 256 |
| Item details | 1,993 | 94 | 4,186 | 298 | 3,819 | 333 |
| Playback info | 2,950 | 96 | 6,429 | 317 | 7,478 | 391 |
| First 64 KiB | 4,899 | 184 | 11,925 | 565 | 13,363 | 791 |

**Figure 2.** Successful requests per second at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars show the pooled rate over three rounds. Whiskers mark the lowest and highest round rates. All panels share a logarithmic vertical scale, so equal vertical distances represent equal ratios.

From four to eight clients, Jelly's item details fell from 4,186 to 3,819 requests per second, while the other operations rose. The benchmark includes the client's work and cannot isolate the cause of these limits.

## What was measured

On January 1, 2027, Jelly [41baae3](https://github.com/Nichokas/Jelly/commit/41baae3d875e3378e2d680eee9f50d37e853161e) and Jellyfin 12.4.0 ran on the same Linux host with eight logical CPUs and no explicit CPU or memory limits. The Jellyfin archive is the [reference archive](summary.json).

Both servers indexed 24 distinct titles backed by hard links to the same six-second 320×180 H.264/AAC video. The client used loopback HTTP and one authenticated viewer. Each worker kept one connection open, waited for the previous response, then immediately sent its next request. Separate batches tested 1, 4 and 8 clients. Server order reversed after each round.

Each operation received 24 warmup requests before each batch of 48 measured requests. Three rounds produced 144 measurements per operation, server and client count. The client checked search membership, item identity, direct playback availability and the first 65,536 bytes against the source file. Latency includes reading the body. Throughput includes response checks and uses total successful requests divided by summed batch durations. Percentiles use nearest rank over pooled successful samples. P99 here is the second slowest sample.

We ran the whole benchmark five times. With eight clients, the ratio of Jellyfin to Jelly P95 search latency ranged from 14.1× to 24.2×. The tables, figures and raw samples show the run with the median ratio of 17.1×. Each run completed 3,456 measured requests without errors. We repeated a run only when other programs used the CPU while it was being measured, whatever its result.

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

Run `cargo e2e figures` from the repository root. It starts no server. It reads the saved samples, shares the interactive report's aggregation code, and writes [Figure 1](latency.svg) and [Figure 2](throughput.svg). It also draws [showcase-light.svg](showcase-light.svg) and [showcase-dark.svg](showcase-dark.svg) from [clients.json](clients.json) and [the 2027-01-01 summary](2027-01-01/summary.json).
