# Concurrent HTTP clients

[Interactive report](clients.html) · [Raw samples](clients.json) · [Runner](../scripts/compare_clients.py)

Download the HTML and open it locally. The report is self-contained. The controls select concurrency, response latency percentiles or completed requests per second. Use the dropdown to compare one operation across all three loads.

## Latency

![P95 latency in milliseconds at 1, 4 and 8 clients. Jelly stays between 0.35 and 2.26 ms. Jellyfin ranges from 6.74 to 40.20 ms. At eight clients: search 1.86 and 40.20, details 2.26 and 32.58, playback info 1.78 and 23.56, first 64 KiB 1.96 and 15.96.](latency.png)

**Figure 1.** P95 latency by operation at 1, 4 and 8 concurrent clients. Bars show the pooled 95th percentile, the time by which at least 95% of the 144 requests finished. Whiskers span the P95 of each of the three 48-request rounds. All panels share a logarithmic vertical scale. The last group measures a byte-range read and excludes video decoding.

## Throughput

![Requests per second at 1, 4 and 8 clients. Jelly rises from 1,867–3,622 at one client to 5,381–6,484 at eight and flattens between four and eight. Jellyfin rises from 71–190 to 249–690 and continues to gain most on playback info and byte-range reads.](throughput.png)

**Figure 2.** Successful requests per second at 1, 4 and 8 concurrent clients. Bars show the pooled rate over three rounds. Whiskers mark the lowest and highest round rates. All panels share a logarithmic vertical scale, so equal vertical distances represent equal ratios.

From four to eight clients, Jelly’s title search rose from 4,974 to 5,381 requests per second while its first 64 KiB reads fell from 6,348 to 6,088. The benchmark includes the client’s work and cannot isolate the cause of the plateau.

## What was measured

The two processes ran on the same Linux host with eight logical CPUs available, without explicit CPU or memory limits. The Rust release build corresponds to 41fa321 (the build preceded a formatting-only change). Jellyfin was 12.4.0. The archive SHA-256 matched the [reference archive](summary.json).

Both servers indexed 24 distinct titles backed by hard links to the same six-second 320×180 H.264/AAC video. The client used loopback HTTP and one authenticated viewer. Each worker kept one connection open, waited for the previous response, then immediately sent its next request. Separate batches tested 1, 4 and 8 clients. Server order reversed after each round.

Each operation received 24 warmup requests before each batch of 48 measured requests. Three rounds produced 144 measurements per operation, server and client count. The client checked search membership, item identity, direct playback availability and the first 65,536 bytes against the source file. Latency includes reading the body. Throughput includes response checks and uses total successful requests divided by summed batch durations. Percentiles use nearest rank over pooled successful samples. P99 here is the second slowest sample.

The client, database, file cache and HTTP server share a machine. These short warm runs exclude internet latency, artwork downloads, decoding and real-time streaming. Jellyfin and Jelly can return different amounts of metadata. Request rates are observations for this workload, not a capacity recommendation or a measure of functional parity.

## Repeat

Use the official binary and a release build. Run the benchmark when the machine is otherwise idle.

```sh
cargo build --release --locked
export JFRS_UPSTREAM=/path/to/jellyfin
python3 scripts/compare_clients.py > benchmarks/clients.json
python3 scripts/client_report.py benchmarks/clients.json > benchmarks/clients.html
```

The benchmark creates temporary libraries and starts its own servers. It requires Python 3, FFmpeg and FFprobe. The standalone report uses no third-party libraries.

### Regenerate the figures

Run `uv run scripts/paper_figures.py` from the repository root. It reads the saved samples, shares the interactive report’s aggregation code and writes [Figure 1](latency.png) and [Figure 2](throughput.png) without starting either server.
