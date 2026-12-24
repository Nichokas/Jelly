# Concurrent HTTP clients

[Interactive report](clients.html) · [Raw samples](clients.json) · [Runner](../scripts/compare_clients.py)

Download the HTML and open it locally. The report is self-contained. The controls select concurrency, response latency percentiles or completed requests per second. Use the dropdown to compare one operation across all three loads.

## Latency

![P95 latency at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white, with no printed bar values. Jelly stays between 0.415 and 2.859 ms, and Jellyfin ranges from 6.627 to 39.641 ms. At eight clients, search is 2.859 and 39.641 ms, details 1.940 and 34.476 ms, playback info 2.400 and 20.500 ms, and first 64 KiB 1.397 and 12.902 ms.](latency.png)

**Figure 1.** P95 latency by operation at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars mark the pooled 95th percentile across 144 requests. Whiskers span the P95 of each of the three 48-request rounds. All panels share a logarithmic vertical scale. The last group measures a byte-range read and excludes video decoding.

## Throughput

![Requests per second at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white, with no printed bar values. Jelly rises from between 1,537 and 4,171 at one client to between 3,915 and 8,694 at eight, with search falling and the other three operations nearly flat after four. Jellyfin rises from between 73 and 193 to between 243 and 877.](throughput.png)

**Figure 2.** Successful requests per second at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars show the pooled rate over three rounds. Whiskers mark the lowest and highest round rates. All panels share a logarithmic vertical scale, so equal vertical distances represent equal ratios.

From four to eight clients, Jelly's title search fell from 4,471 to 3,915 requests per second. Item details stayed nearly flat from 5,367 to 5,405, playback info rose slightly from 4,974 to 5,065, and first 64 KiB reads rose from 8,407 to 8,694. Across the same step, P95 latency more than doubled on all four operations. The benchmark includes the client's work and cannot isolate the cause of the plateau.

## What was measured

The two processes ran on the same Linux host with eight logical CPUs available, without explicit CPU or memory limits. The Rust release build is commit `1b27479`, titled "fix(jellyup): start the original even when container cleanup hangs". Jellyfin was 12.4.0. The archive SHA-256 matched the [reference archive](summary.json).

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

Run `uv run scripts/paper_figures.py` from the repository root. It reads the saved samples, shares the interactive report's aggregation code, and writes [Figure 1](latency.png) and [Figure 2](throughput.png) without starting either server. Run `uv run scripts/showcase_figure.py` to rebuild [showcase-light.png](showcase-light.png) and [showcase-dark.png](showcase-dark.png) from [clients.json](clients.json) and [the 2026-12-24 summary](2026-12-24/summary.json).
