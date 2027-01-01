<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo/banner-dark.svg">
  <img alt="Jelly" src="assets/logo/banner-light.svg" width="360">
</picture>

# A lightweight Rust media server for Jellyfin clients

> [!WARNING]
> **Alpha. Security work is ongoing.** Test on localhost with a separate database and a test library. Never expose Jelly to the public internet.

I don't have access to Claude CVP or ChatGPT Daybreak. If you do, could you review Jelly's code? [Report security issues privately](https://github.com/Nichokas/Jelly/security/advisories/new).

## Jelly vs. Jellyfin 12.4.0

In our tests, Jelly searched titles **17× faster** (P95, eight clients). On a simulated small server with 1 GB of RAM and a quarter of a CPU core, it used **9 MiB vs. 158 MiB** of anonymous memory at idle and started in **0.14 s vs. 15.9 s** with its library already scanned.

<a href="benchmarks/clients.md">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="benchmarks/showcase-dark.svg">
    <img alt="Four bar charts with Jelly in solid orange and Jellyfin 12.4.0 in hatched bars. Jelly is 17x faster on title search, 111x faster to start, 17x lower in idle anonymous memory, and 12x lower in API CPU time." src="benchmarks/showcase-light.svg" width="100%">
  </picture>
</a>

Orange is Jelly. Hatched bars are Jellyfin. [Search tests · 24 titles](benchmarks/clients.md) · [Startup, memory and CPU · 44 movies, ¼ core](benchmarks/README.md) · Measured on January 1, 2027 at commit [41baae3](https://github.com/Nichokas/Jelly/commit/41baae3d875e3378e2d680eee9f50d37e853161e)

## Set up

Builds with a TMDb token automatically send movie and series titles, years, provider IDs and episode numbers to TMDb for metadata and artwork. Set `JFRS_TMDB_AUTO=0` before startup to [disable automatic matching](docs/guide.md#identify-movies-and-series-with-tmdb).

You need Linux with Python 3.9+ and a running Jellyfin 12.4. Jelly copies its accounts, history and metadata into its own database. First, get Jelly:

```bash
git clone https://github.com/Nichokas/Jelly && cd Jelly && mkdir -p target/release
curl -fL "https://github.com/Nichokas/Jelly/releases/download/v0.1.0-alpha.8/jelly-0.1.0-alpha.8-linux-$(uname -m).tar.gz" |
	tar -xz -C target/release --strip-components=1
```

### Next to Jellyfin

Jellyfin keeps running. Open `http://127.0.0.1:8097` and sign in with your usual account.

**Docker.** Replace `jellyfin` with your container's name. Stop Jelly with `docker rm --force jelly`.

```bash
docker pull ghcr.io/nichokas/jelly:alpha
scripts/jellyup beside --docker --container jellyfin --state ~/jelly-beside
```

**Bare metal.** Stop Jelly with Ctrl-C.

```bash
export JFRS_MEDIA=/path/to/media JFRS_WEB=/usr/share/jellyfin/web PATH=/usr/lib/jellyfin-ffmpeg:$PATH
scripts/jellyup beside --jelly target/release/jelly --state ~/jelly-beside \
	--import-from /var/lib/jellyfin /etc/jellyfin
```

### In place of Jellyfin

Jelly takes over Jellyfin's address and starts at boot. If Jelly fails, Jellyfin comes back by itself. You need systemd.

```bash
# Docker
sudo scripts/jellyup install --container jellyfin --yes-replace-jellyfin
# Bare metal
sudo scripts/jellyup install --media /path/to/media --yes-replace-jellyfin
```

Go back to Jellyfin with `sudo systemctl disable --now jelly`.

[All options and limits](docs/jellyup.md) · [Fresh install](docs/guide.md) · [Compatibility](PORTING.md) · [Test results](findings/params.md) · [Contributing](CONTRIBUTING.md) · [Testing](docs/testing.md)

## Credits

The Jelly logo is adapted from the [Jellyfin logo](https://github.com/jellyfin/jellyfin-ux) by the Jellyfin contributors under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Jelly's version adds the cog teeth, new colors and a wordmark set in Rajdhani Bold, and keeps the same license. Jelly is independent and is not affiliated with Jellyfin or the Rust project.

## License

<details>
<summary>MIT code, GPL-2.0 data and trademark terms</summary>

Jelly's code is under the [MIT License](LICENSE). Two sets of data files come from Jellyfin 12.4.0 and stay under the [GNU GPL version 2](LICENSE-GPL-2.0): the catalogs in `src/localization/` and the parental rating table `src/access/ratings.json`. Jelly compiles them into its binary, so anyone who redistributes the binary must also meet the GPL for them. The tables in `src/body/types.json`, `docs/routes.tsv` and `docs/enums.tsv` list the API’s fields, routes and options. [`cargo e2e api-tables`](docs/testing.md#rebuild-the-api-tables) builds them from the OpenAPI documents that Jellyfin publishes and the answers of a running Jellyfin 12.4.0, without its code. The logo artwork is under CC BY-SA 4.0, as [Credits](#credits) says.

None of these licenses lets you present your project as Jelly. The [trademark policy](TRADEMARK.md) covers the use of the name and logo as a brand.

</details>
