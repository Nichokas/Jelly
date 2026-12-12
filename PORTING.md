# Jelly port status · Alpha

The goal is compatibility with Jellyfin clients and the [official stable OpenAPI contract](spec/README.md). Jelly does not aim to reproduce Jellyfin's internal architecture.

## API coverage

The HTTP suite exercised **76 of 364** operations in Jellyfin 12.4.0. The other 288 have no successful observation in this suite. One successful call does not cover every parameter, permission, error, or client.

[Operation inventory](docs/operations.tsv) lists each method, path, operation ID, and whether a test received an expected success. [Regenerate it](CONTRIBUTING.md#check-the-contract) when changing the API. JSON responses are checked against the official schema. Binary streams, ranges, persistence, and access control have separate assertions. The [drift monitor](spec/README.md) compares versions, not the number of missing features.

## Clients

| Client | Evidence | Limits |
| --- | --- | --- |
| Jellyfin Web 12.4.0 in Chromium | Sign in, search, poster, NFO titles, plot and cast, movie and selected episode playback, active SRT subtitle cue | Local MP4 fixture. Optional requests still fail. |
| Official TypeScript SDK 1.0.2 | Authentication, views, movie and TV browse, playback info, logout | No decoder or device UI |
| Android, Android TV, iOS, Swiftfin, Infuse, Kodi | Not tested | No compatibility claim |

## Working paths

| Workflow | Implemented behavior |
| --- | --- |
| Connect | Public server info, ping, login by name, current user, request endpoint and logout. `Version` indicates the targeted API, not full compatibility. |
| Scan | Startup and synchronous `POST /Library/Refresh`. Local files only. Size and modification time determine whether to run `ffprobe` again. A rename creates a new item. Removing an item removes its history. |
| Browse | Movies, Music, and TV Shows, item details, ancestors, latest, counts, title search, hints, played and favorite filters, sorting, and pagination. `/Items` defaults to 100 results and caps pages at 500. Unsupported query options can be ignored. |
| TV | Series, seasons, specials, and episodes. Basic Next Up returns the first unplayed regular episode of each started series. |
| Metadata | [Local NFO files](docs/guide.md#add-local-metadata) for movies, series, seasons, and episodes. Editing or removing an NFO updates title search and preserves watch history. |
| Browse by metadata | List genres, studios, and people. Filter titles by name or ID, year, tag, or parental rating. Similar titles of the same type rank by shared genres, tags, studios, and people. Ranking can differ from Jellyfin. |
| Artwork | Local JPEG, PNG, and WebP originals. Supports `HEAD`, ETags, and conditional requests. No image resizing or remote downloads. |
| Play | Playback info, source codecs and duration, original video and audio, `HEAD`, single byte ranges and seeking. Direct play uses a 64 KiB reader per stream and no encoder. |
| Resume | Report start, progress and stop. The server marks an item played at 95% of its known duration. Progress, favorites and personal ratings survive restarts. |
| Subtitles | Local SRT and WebVTT, language filters, basic timed conversion and seeking. |
| Web | Optional same-origin static hosting, display preferences, session capabilities, and selected legacy routes. |

## Work remaining

1. **Metadata and images.** Remote providers, image resizing, portraits, studio images, and full editor options. [Manual metadata changes](docs/guide.md#edit-a-catalog-entry) work through the API.
2. **Playback and browsing.** More device profiles, HLS, embedded subtitles, language selection, intros, collections, albums, artists, and playlists.
3. **Accounts and administration.** User and library permissions, admin tools, scheduled tasks, and migration. All Alpha accounts can read all indexed media.
4. **Other Jellyfin features.** WebSockets, discovery, remote control, SyncPlay, Live TV, DVR, plugins, and hardware acceleration.

The order reflects client needs. A missing feature stays open until a test demonstrates the expected behavior. The [guide](docs/guide.md) lists known differences in search, scanning, playback, and resume behavior.
