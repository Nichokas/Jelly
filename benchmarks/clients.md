# Concurrent HTTP clients

[Interactive report](clients.html) · [Raw samples](clients.json) · [Runner](../scripts/compare_clients.py)

Download the HTML and open it locally. The report is self-contained. The controls select concurrency, response latency percentiles or completed requests per second. Use the dropdown to compare one operation across all three loads.

## Latency

![P95 latency at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white, with no printed bar values. Jelly stays between 0.359 and 2.035 ms, and Jellyfin ranges from 6.756 to 36.223 ms. At eight clients, search is 1.724 and 36.223 ms, details 2.035 and 30.144 ms, playback info 1.620 and 24.443 ms, and first 64 KiB 1.489 and 10.220 ms.](latency.png)

**Figure 1.** P95 latency by operation at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars mark the pooled 95th percentile across 144 requests. Whiskers span the P95 of each of the three 48-request rounds. All panels share a logarithmic vertical scale. The last group measures a byte-range read and excludes video decoding.

## Throughput

![Requests per second at 1, 4, and 8 clients with Jelly in orange and Jellyfin in hatched white, with no printed bar values. Jelly rises from between 1,828 and 3,489 at one client to between 5,170 and 8,098 at eight and mostly flattens after four. Jellyfin rises from between 70 and 185 to between 296 and 950.](throughput.png)

**Figure 2.** Successful requests per second at 1, 4, and 8 concurrent clients. Solid orange bars show Jelly, hatched white bars show Jellyfin, and bars have no printed values. Bars show the pooled rate over three rounds. Whiskers mark the lowest and highest round rates. All panels share a logarithmic vertical scale, so equal vertical distances represent equal ratios.

From four to eight clients, Jelly's title search stayed flat from 5,559 to 5,556 requests per second. Item details rose slightly from 5,065 to 5,170, playback info rose from 5,503 to 6,391, and first 64 KiB reads rose from 7,837 to 8,098. Across the same step, P95 latency roughly doubled on all four operations. The benchmark includes the client's work and cannot isolate the cause of the plateau.

## What was measured

The two processes ran on the same Linux host with eight logical CPUs available, without explicit CPU or memory limits. The Rust release build is commit `4895ca1`, titled "fix(api): match Jellyfin on poster shapes and empty values, and compare in CI". Jellyfin was 12.4.0. The archive SHA-256 matched the [reference archive](summary.json).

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
