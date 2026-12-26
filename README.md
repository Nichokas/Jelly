<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo/banner-dark.svg">
  <img alt="Jelly" src="assets/logo/banner-light.svg" width="360">
</picture>

# A lightweight Rust media server for Jellyfin clients

> [!WARNING]
> **Alpha. Security work is ongoing.** Test on localhost with a separate database and a test library. Never expose Jelly to the public internet.

I don't have access to Claude CVP or ChatGPT Daybreak. If you do, could you review Jelly's code? [Report security issues privately](https://github.com/Nichokas/Jelly/security/advisories/new).

## Jelly vs. Jellyfin 12.4.0

In our tests, Jelly searched titles **14× faster** (P95, eight clients) and used **28 MiB vs. 182 MiB** at idle under a 1 GB limit.

<a href="benchmarks/clients.md">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="benchmarks/showcase-dark.svg">
    <img alt="Four bar charts with Jelly in solid orange and Jellyfin 12.4.0 in hatched bars. Jelly is 14x faster on title search, 162x faster to restart, 6.6x lower in idle memory, and 14x lower in API CPU time." src="benchmarks/showcase-light.svg" width="100%">
  </picture>
</a>

Orange is Jelly. Hatched bars are Jellyfin. [Search tests · 24 titles](benchmarks/clients.md) · [Restart, memory and CPU · 44 movies, ¼ core](benchmarks/README.md)

## Try Jelly alongside Jellyfin

Keep Jellyfin running. Jelly copies accounts, history and metadata into its own database and reads the same files at the same paths.

Run from the repository root on Linux with Python 3.9+ and Docker. Replace `jellyfin` with your container name.

```bash
docker pull ghcr.io/nichokas/jelly:alpha
scripts/jellyup beside --docker --container jellyfin --state ~/jelly-beside
```

Open `http://127.0.0.1:8097` in a browser, or add it to your Jellyfin client, and sign in. Jelly keeps running after you close the terminal. To stop it, run `docker rm --force jelly`.

[Native setup and import limits](docs/jellyup.md#run-jelly-beside-jellyfin) · [Fresh install](docs/guide.md) · [Compatibility](PORTING.md) · [Test results](findings/params.md) · [Contributing](CONTRIBUTING.md) · [Testing](docs/testing.md)

## Credits

The Jelly logo is adapted from the [Jellyfin logo](https://github.com/jellyfin/jellyfin-ux) by the Jellyfin contributors under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). Jelly's version adds the cog teeth, new colors and a wordmark set in Rajdhani Bold, and keeps the same license. Jelly is independent and is not affiliated with Jellyfin or the Rust project.

## License

<details>
<summary>MIT code, GPL-2.0 data and trademark terms</summary>

Jelly's code is under the [MIT License](LICENSE). Two sets of data files come from Jellyfin 12.4.0 and stay under the [GNU GPL version 2](LICENSE-GPL-2.0): the catalogs in `src/localization/` and the parental rating table `src/access/ratings.json`. Jelly compiles them into its binary, so anyone who redistributes the binary must also meet the GPL for them. The name and type tables in `src/body/types.json`, `docs/routes.tsv` and `docs/enums.tsv` list the API’s fields, routes and options. They were generated from Jellyfin 12.4.0’s OpenAPI document and public signatures. They will be replaced with data under a permissive license. The logo artwork is under CC BY-SA 4.0, as [Credits](#credits) says.

None of these licenses lets you present your project as Jelly. The [trademark policy](TRADEMARK.md) covers the use of the name and logo as a brand.

</details>
