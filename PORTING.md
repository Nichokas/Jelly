# Jelly port status · Alpha

The goal is compatibility with Jellyfin clients and the [official stable OpenAPI contract](spec/README.md). Jelly does not aim to reproduce Jellyfin's internal architecture.

## API coverage

The local HTTP suite observed an expected success for **364 of 364 operations** in Jellyfin 12.4.0. Coverage counts each method and route once. Parameter combinations, permissions, error responses, playback devices and provider behavior still need separate testing.

[Operation inventory](docs/operations.tsv) lists each method, path, operation ID, and whether a test received an expected success. [Regenerate it](CONTRIBUTING.md#check-the-contract) when changing the API. The suite checks JSON response schemas and declared media types. It exercises extra live TV behavior such as radio audio and HEAD requests separately. Binary streams, ranges, persistence, and access control have separate assertions. The [drift monitor](spec/README.md) compares versions, not the number of missing features.

## Clients

| Client | Evidence | Limits |
| --- | --- | --- |
| Jellyfin Web 12.4.0 in Chromium | Sign in, search, poster, NFO titles, plot and cast, featurette and trailer button, movie and selected episode playback, active SRT subtitle cue, private playlist and collection browsing | Local MP4 fixture. Optional requests still fail. |
| Official TypeScript SDK 1.0.2 | Authentication, views, movie and TV browse, playback info, logout | No decoder or device UI |
| Android, Android TV, Swiftfin, Infuse, Kodi | [Recorded request sequences](findings/clients.md) and [client regression tests](scripts/check_client_compat.py) | No device UI or decoder tests. Some Infuse requests are inferred. |

## Working paths

| Workflow | Implemented behavior |
| --- | --- |
| Connect | Public server info, ping, login by name, current user, request endpoint and logout. `Version` indicates the targeted API, not full compatibility. |
| [Quick Connect](docs/guide.md#sign-in-with-quick-connect) | Opt-in code approval from a signed-in account. Codes expire after 10 minutes and work once. |
| [Accounts](docs/guide.md#manage-accounts) | Administrators create, rename, promote, hide, disable, and delete accounts and set passwords. Users read their own account, save their configuration, and change their password with the current one. Policy stores administrator, disabled, hidden, download, conversion, playback, remote access, Live TV, collection, subtitle, lyric and SyncPlay permissions, a session limit and a login lockout. Requests for device, channel or schedule limits return 400. |
| [Library access](docs/guide.md#limit-library-access) | Per-account library folders, parental rating ceilings, unrated item types, and blocked or allowed tags, with Jellyfin 12.4 rating tables and inheritance. Hidden items leave every listing and return 404 by ID, for administrators too. |
| [Sessions and SyncPlay](docs/guide.md#sessions-and-syncplay) | Session capabilities, remote control over authenticated WebSockets, shared playback queues, readiness, and timing commands. The three-client test checks messages and group state. Playback drift between devices remains unmeasured. |
| Scan | Startup and synchronous `POST /Library/Refresh` for administrators and the `JFRS_USER` operator. Media update webhooks with an empty `Updates` list change nothing. Local files only. Size and modification time determine whether to run `ffprobe` again. A rename creates a new item. Removing an item removes its history. |
| Browse | Movies, Music, and TV Shows, item details, ancestors, latest, counts, title search, hints, played and favorite filters, sorting, and pagination. `/Items` defaults to 100 results and caps pages at 500. Unsupported query options can be ignored. |
| [TV guide](docs/guide.md#browse-a-local-tv-guide) | Local XMLTV channels, schedules, program details, date and category filters, recommendations, shared timers, local M3U playback and completed recordings from external recorders. |
| [Recording](docs/guide.md#record-live-tv) | Timers record M3U channels with FFmpeg into MPEG-TS, with padding, tuner limits, conflicts, cancellation, series rules, guide refreshes, `KeepUpTo` retention, NFO files and restart recovery. Recordings list, play with byte ranges and delete. The [loopback test](scripts/check_dvr.py) records a real-time HTTP stream. Recordings are not library items, so they have no user data or detail page. |
| Discovery | Movie recommendations use personal playback history, favorites, ratings and shared cast or directors. Upcoming episodes include dated regular episodes starting yesterday in UTC. |
| TV | Series, seasons, specials, and episodes. Next Up ranks series by viewing history and picks the next regular episode after the highest numbered one watched. It supports date cutoffs, rewatching and resumable episodes. Specials with custom air order and multi-episode files remain unsupported. |
| [Local extras](docs/guide.md#add-local-extras) | Trailers, special features, intros, theme songs, theme videos, soundtracks, and additional video parts. Episodes can inherit themes from the season or series. |
| Metadata | [Local NFO files](docs/guide.md#add-local-metadata) for movies, series, seasons, and episodes. Editing or removing an NFO updates title search and preserves watch history. |
| [Music](docs/guide.md#organize-music) | Artists, album artists, albums, and music genres from audio tags. Similar albums and artists, and instant mixes from a song, album, artist, or genre. |
| Browse by metadata | List genres, studios, people, and production years. Filter titles by name or ID, year, tag, or parental rating. Similar titles of the same type rank by shared genres, tags, studios, and people. Ranking can differ from Jellyfin. |
| Metadata editor | An [administrator](docs/guide.md#edit-a-catalog-entry) can edit catalog fields, critic ratings, provider IDs, `LockData` and `LockedFields`, and restore local metadata and artwork. Editor options and external IDs per item type match Jellyfin 12.4. |
| TMDb | [Optional lookup](docs/guide.md#identify-movies-and-series-with-tmdb) for movies, series, people, and collections. Apply results to movies, series, seasons and episodes. Person portraits for cast and crew. HTTP tests use a simulated provider. Live provider behavior remains unverified. |
| [Other providers](docs/guide.md#add-ratings-studio-artwork-and-music-details) | The other remote providers in Jellyfin 12.4 core: OMDb critic ratings, English-only titles, plots, genres and US ratings, optional cast lists and posters, studio thumbnails from the Artwork Repository, MusicBrainz IDs from tags and exact-name search, MusicBrainz album and artist details, TheAudioDB biographies and artist and album artwork, and ListenBrainz similar artists. [Library options](docs/guide.md#choose-providers-for-a-library) choose music metadata fetchers, images and remote similar item providers with Jellyfin's defaults. A missing studio list leaves the other providers running. [Tests](scripts/check_metadata_providers.py) use one loopback fixture. Live services remain untested. |
| [Remote search](docs/guide.md#search-providers-and-apply-a-result) | Identify searches merge every core provider in Jellyfin's order and result shape. Apply TMDb movie, series and person, OMDb, MusicBrainz and TheAudioDB results. Remote image lists follow Jellyfin's language order and provider list. TMDb similar movies and series when the library enables them. The [check](scripts/check_remote_search.py) compares 59 answers with Jellyfin 12.4 behind the same loopback fake: searches, image lists, applies, library options and similar items. iTunes remains an opt-in extra. |
| Artwork | [Editable artwork and profile pictures](docs/guide.md#edit-artwork-and-avatars). Local and downloaded images, JPEG, PNG and WebP conversion, sizing, bounded cache, `HEAD`, ETags, and conditional requests. [Local images](docs/guide.md#add-artwork-for-people-genres-studios-and-artists) for people, genres, music genres, studios, and artists. |
| Playlists | Ordered video and audio entries, duplicate tracks, reordering, owner permissions, sharing, and a basic audio mix. |
| Collections | Administrators create and manage shared BoxSets. Users browse collections from the home screen or a member's detail page. Deleting a group leaves media untouched. |
| [Seek previews and attachments](docs/guide.md#seek-previews-and-attachments) | On-demand Trickplay JPEG sheets on Linux and authenticated Matroska attachment downloads. |
| Play | Playback info, per-user audio and subtitle selections for each indexed video, source codecs and duration, original video and audio, `HEAD`, single byte ranges and seeking. Optional universal audio conversion supports MP3, AAC and Opus. Direct play uses a 64 KiB reader per stream and no encoder. Direct play does not check the download policy. |
| [Convert video](docs/guide.md#convert-video) | Optional software conversion to H.264 over HLS with MPEG-TS or fragmented MP4 segments, or progressive TS, MP4 and Matroska. Remuxing when only the container differs, seeking by segment, bitrate and size caps, audio track selection and burned-in subtitles. One FFmpeg process per play session with stop, idle and slot limits. For 10 [compared profiles](scripts/check_hls.py), the direct play decision and the URL's codecs, bitrates, size limits, tracks, segment container and reasons match Jellyfin 12.4. |
| [Download](docs/guide.md#download-original-files) | `/Items/{id}/Download` and `/Items/{id}/File` serve the original file with `HEAD` and single byte ranges. Only administrators and accounts with `EnableContentDownloading` can use them. |
| Resume | Report start, progress and stop. The default [resume window](docs/guide.md#resume-playback) is 5% through 90% for titles at least five minutes long. Progress, favorites and personal ratings survive restarts. |
| Subtitles | Authenticated [fallback fonts](docs/guide.md#add-fallback-fonts), local SRT and WebVTT, embedded Matroska, WebM and MP4-family text extraction, language preferences, timed conversion and seeking. |
| Web | Optional same-origin static hosting, display preferences, session capabilities, and selected legacy routes. Jellyfin 12.4 country, culture, language, and parental rating lists. |
| [Administration](docs/guide.md#administer-the-server) | Administrators list, rename, and revoke devices. Set the login disclaimer, custom CSS, and splash screen. Manage scan schedules, local packages and application keys. Inspect activity and client logs. Create and restore SQLite snapshots. |
| [Intro Skipper](docs/guide.md#detect-introductions-and-credits) | Native catalog installation, plugin configuration and image, an upstream-compatible detection task, Chromaprint intro/credits consensus with black-frame and chapter evidence, SQLite persistence and native Intro/Outro media segments. Recap, Preview and Commercial detection, silence and keyframe adjustment, and upstream resource pages remain missing. |

The local comparison with Jellyfin 12.4 matched trailer and special feature counts, names, types, and theme media for the [movie fixture](scripts/search_parity.py). Adding `soundtrack/Finale.flac` to that folder made Jellyfin return empty extras lists in two runs. Jelly still returned the extras and exposed the track in `SoundtrackSongsResult`. The [HTTP tests](scripts/check_extras.py) cover that layout separately.

## Work remaining

1. **Metadata and images.** TMDb person details during scans, MusicBrainz album artist credits, library options for TMDb and OMDb metadata fetchers, and applying results to studios and genres or without provider IDs. Season and episode enrichment requires a TMDb series ID and local numbering.
2. **Playback and browsing.** More device profiles, hardware encoding, HDR tone mapping, multi-bitrate HLS variants, and live TV conversion. Like Jellyfin 12.4, Jelly burns image subtitles into converted video rather than converting them to text.
3. **Accounts and administration.** Device, channel and access schedule limits. Self-service password reset, jobs beyond library scans and activity cleanup, and migration.
4. **Other Jellyfin features.** Network discovery, hardware TV tuners, recordings as library items with user data, recording post-processors, and hardware acceleration. Jelly cannot load .NET plugin assemblies; popular plugins are being ported natively and listed under `/Plugins` like installed plugins.

The order reflects client needs. A missing feature stays open until a test demonstrates the expected behavior. The [guide](docs/guide.md) lists known differences in search, scanning, playback, and resume behavior.
