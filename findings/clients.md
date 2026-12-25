# Client flows: Jelly against Jellyfin 12.4

Goal: find what breaks for the clients Jelly has not been tested with. [`cargo e2e client-flows`](../tests/src/tools/client_flows/mod.rs) replays the request sequences of Jellyfin for Android TV, Jellyfin for Android, Swiftfin, Jellyfin for Kodi and Infuse against Jelly and Jellyfin 12.4.0. Both servers index the same generated media. The script then diffs the responses.

## How the comparison works

Each [fixture](../tests/fixtures/clients/) is read from the client's public source at a pinned commit:

| Client | Source | Model check |
| --- | --- | --- |
| Android TV | `jellyfin-androidtv` 640683f4f3f0, `jellyfin-sdk-kotlin` 6b9ae9cb7178 | Kotlin SDK: required fields, types and enums, with the SDK's `coerceInputValues` and `explicitNulls=false` |
| Android (ExoPlayer) | `jellyfin-android` 15dcbe4ff536 | Kotlin SDK, as above |
| Swiftfin (MPV) | `Swiftfin` dd144aeefdf8, `jellyfin-sdk-swift` ed63079fb182 | Swift SDK: types and enums, every field optional |
| Kodi (add-on mode) | `jellyfin-kodi` 8147fc93045b | The keys the add-on reads with `dict[...]` |
| Infuse | Request captures in [jellyfin#4654](https://github.com/jellyfin/jellyfin/issues/4654), [#7921](https://github.com/jellyfin/jellyfin/issues/7921) and [#18944](https://github.com/jellyfin/jellyfin/issues/18944), `InfuseSync` 273bd0cb8ce4 | None. Infuse is closed source, and steps without a capture are marked `inferred` |

The flow covers sign-in, the home rows (views, resume, next up, latest), library browsing, item detail, playback and reporting. Playback sends PlaybackInfo with the client's DeviceProfile, then fetches the URL the client would build: a direct stream, or the HLS master playlist, variant playlist, init section and first segment. Each item gets start, progress and stop reports. A WebSocket stays open the whole time. Kodi adds its `/Users/{id}/Items` library sync with its long `Fields` list. The media is three movies (H.264/AAC MP4 over 300 s, HEVC/AC-3 5.1 MKV with an SRT track, H.264 High 10 MKV) and one season with three episodes. The High 10 file forces Android TV and Android onto the HLS conversion path.

Where Jelly fails a request the client needs, the replay retries with the nearest request Jelly accepts. Later steps can then still be compared. The step itself still reports the failure.

Run it with the release build and the [Jellyfin 12.4 archive](https://repo.jellyfin.org/files/server/linux/latest-stable/amd64/jellyfin_12.4-amd64.tar.xz) (sha256 `29831bfd…80375f`, as in [benchmarks/summary.json](../benchmarks/summary.json)):

```sh
CARGO_TARGET_DIR=/scratch/cache/opus-clients/target cargo build --release
CARGO_TARGET_DIR=/scratch/cache/opus-clients/target JFRS_UPSTREAM=/path/to/jellyfin/jellyfin \
  cargo e2e client-flows --out report.json --differences findings/client-flows-12.4.json
cargo e2e client-outcomes report.json
cargo e2e suites library_notifications
```

The servers listen on 127.0.0.1:18121 (Jelly) and 127.0.0.1:18122 (Jellyfin). The script re-runs itself in a user and network namespace that has only loopback. A full run takes about 15 minutes. `--recompare report.json` re-diffs saved observations without starting the servers. [client-flows.json](client-flows.json) holds the per-step differences of the run described here, at base d5078b2.

## December 22 retest

The five clients completed all 19 playback paths with the expected watched states. The [remaining differences](client-flows-12.4.json) are the same six as before, in three steps, and none blocks a client. All ten [HLS profiles](../tests/src/suites/hls/mod.rs) still match.

The [subtitle format check](../tests/src/suites/subtitle_formats.rs) sends nine requests to both servers. Decisions and files matched for embedded ASS and PGS tracks and for an ASS file beside the video. Before this change Jelly converted ASS to plain text and offered no PGS track, so a browser needed a converted video for most Blu-ray subtitles. Jelly keeps the original times of an extracted track. Jellyfin moves them by the lead-in of the audio, 23 ms in this fixture.

## December 21 playback and favorites

The [HLS comparison](../tests/src/suites/hls/mod.rs) now fails if a profile differs. All ten profiles matched Jellyfin 12.4 for playback decisions, normalized playlists, segment codecs and dimensions, and the rounded segment start time. The checks also exercise the H.264 level and verify the WebVTT time map against the MPEG-TS offset. This fixture uses software encoding.

The [paired catalog test](../tests/src/tools/parameter_outcomes.rs) marks and removes favorites for series, seasons, artists, albums, playlists, collections, music genres, genres, studios and people. Both servers returned the same favorites in filtered lists and item details. The first six types increase the favorite item count. The four metadata types do not. A person only appears under `/Persons?isFavorite=false` after an explicit removal.

The [music test](../tests/src/suites/music.rs) connects two WebSocket clients after a restart. Each account sees its own changes to the same artist and album. The [permission test](../tests/src/suites/facet_favorites.rs) removes library access, checks that metadata favorites cannot be read or changed, then restores access and verifies the saved choices.

## December 19 client replays

The December 20 rerun reproduced the same counts and all 19 playback outcomes. The [latest differences](client-flows-12.4.json) cover 181 steps across five accounts on the same generated library. The unmodified comparison recorded six degraded differences across three steps, down from 102 in a fresh baseline. It counts individual differences each time they occur. These figures cannot predict how many devices will work.

| Client | Blocking | Degraded | Cosmetic | Playback paths passed |
| --- | ---: | ---: | ---: | ---: |
| Android | 0 | 2 | 24 | 4/4 |
| Android TV | 0 | 3 | 56 | 4/4 |
| Infuse | 0 | 1 | 42 | 3/3 |
| Kodi | 0 | 0 | 83 | 4/4 |
| Swiftfin | 0 | 0 | 77 | 4/4 |
| **Total** | **0** | **6** | **282** | **19/19** |

The [outcome check](../tests/src/tools/client_outcomes.rs) reads the full local report. It verifies the 17 HTTP range responses, the two HLS playlist and segment sequences, and the last watched state of each item and parent. It also checks how many tokens survive concurrent sign-in. Keep the full report private because it contains session credentials.

- **Android** opened a WebSocket with a valid token in the legacy `api_key` parameter. Jelly accepted it (101) and sent events. The default reference server rejected it (403), accounting for both differences. Jellyfin Web 12.4 also uses that parameter. In a separate Android run with `EnableLegacyAuthorization` enabled on a disposable reference server, both returned 101 and the final states matched. The first event batches still differed. The outcome check verifies Jelly's events against the playback sequence when no reference events exist.
- **Android TV** received one batch of watched changes from Jelly and two from Jellyfin. The first frames differed on played state and the number of unwatched movies. Both finished with one unwatched movie and two unwatched episodes. The third difference was an initial scan notification during the reference socket's listening window. The [dedicated scan test](../tests/src/suites/library_notifications.rs) waits through the 30-second window, checks additions and removals, and verifies that a user without folder access receives neither. Jelly omits deleted IDs for restricted accounts because their visibility can no longer be established.
- **Infuse** signed in five times concurrently with one device ID. Each server accepted exactly one resulting token and rejected four. The successful token occupied a different position in the request list.

The [track selection test](../tests/src/suites/track_preferences.rs) checks 50 combinations, including distinguishable audio tones. Jelly now puts external subtitles first in the client response and translates the selected track to the index FFmpeg uses. A scan can move a sidecar to a new index without changing the saved choice. The [attachment test](../tests/src/suites/attachments.rs) checks the contents of the subtitle and both attachments.

The changes also cover episode names without sidecars, requested hierarchy fields, MP4 container aliases, direct `stream.mov` requests, HLS profile constraints and byte ranges, and stream metadata. Older libraries retain their cached probe data until files are probed again. The official TypeScript SDK 1.0.2 passed the movie and series checks. Native clients and optional third-party plugins still need device testing.

## December 18 client replays

The five request sequences completed without a blocking difference on `b60c3ae`. A repeat with gzip, web validators and image cache changes also recorded 102 degraded differences, with the same totals per client. Cosmetic differences varied from 1,430 to 1,428 across the two runs.

| Client | Blocking | Degraded | Cosmetic on `b60c3ae` |
| --- | ---: | ---: | ---: |
| Android | 0 | 21 | 182 |
| Android TV | 0 | 34 | 207 |
| Infuse | 0 | 11 | 162 |
| Kodi | 0 | 21 | 386 |
| Swiftfin | 0 | 15 | 493 |
| **Total** | **0** | **102** | **1,430** |

The replays count each field difference at each step. In the second run, 32 of the 102 degraded differences concerned `Container`. Jelly returned `mp4` where Jellyfin returned `mov,mp4,m4a,3gp,3g2,mj2` (20 times) or `mov` (12 times). The replays cannot determine whether those values change playback on a device.

## Client integration retest

The December 15 replay used the same five fixtures and Jellyfin Server 12.4.0. The table counts individual response differences at every step. Repeated omissions count each time they occur. The earlier summary below groups findings by cause.

| Client | Blocking | Degraded | Cosmetic |
| --- | ---: | ---: | ---: |
| Android | 0 | 22 | 172 |
| Android TV | 0 | 34 | 209 |
| Infuse | 0 | 11 | 184 |
| Kodi | 0 | 21 | 376 |
| Swiftfin | 0 | 16 | 463 |
| **Total** | **0** | **104** | **1,404** |

The same replay on `f762577` reported 334 blocking differences. The fixes include the session and media fields required by the Kotlin decoder, Kodi’s legacy requests and simultaneous sign-ins from one Infuse device. [Regression tests](../tests/src/suites/client_compat.rs) exercise these cases on each local run.

Remaining differences include container names, episode titles, HLS conversion decisions and WebSocket messages. The replay checks HTTP and socket traffic. Native apps and device decoders still need testing.

## Original summary at `d5078b2`

The counts below are distinct findings, ranked by what the user of that client would see. The script's raw counts in `client-flows.json` count every differing field once per step, so they are much larger.

| Client | Break | Degrade | Cosmetic |
| --- | --- | --- | --- |
| Android TV | 3 | 7 | 5 |
| Android (ExoPlayer) | 1 | 3 | 6 |
| Swiftfin | 0 | 5 | 6 |
| Kodi | 4 | 6 | 5 |
| Infuse (inferred) | 1 | 3 | 5 |

Android TV cannot sign in. Kodi cannot add the server. Android cannot play video in its default native player. Swiftfin works, with wrong subtitles and some missing badges and years. Infuse stops after sign-in at its first library request.

## Break

### B1. Sign-in response is missing fields the Kotlin SDK requires

Clients: **Android TV break**. Android signs in through Jellyfin Web, so it does not notice.

`POST /Users/AuthenticateByName` returns a `SessionInfo` without `HasCustomDeviceName`, `LastPlaybackCheckIn`, `SupportsMediaControl` or `SupportsRemoteControl`. `User.Policy`, also in `GET /Users/Me`, lacks `EnableMediaConversion`, `EnablePublicSharing`, `EnableRemoteControlOfOtherUsers`, `EnableSharedDeviceControl`, `EnableSyncTranscoding`, `ForceRemoteSourceTranscoding` and `RemoteClientBitrateLimit`. These properties have no `?` and no default in `SessionInfoDto.kt` and `UserPolicy.kt`, so kotlinx throws `MissingFieldException` while decoding the login and the current user. Jellyfin sends all of them.

Reproduce: sign in, then check the response for those keys, or run `--clients androidtv` and read `model` differences on `login` and `current-user`.

Suspected code: `src/auth.rs:176` builds `SessionInfo` by hand. `src/auth/users/policy.rs:96` (`Policy::dto`) omits the seven policy flags.

### B2. MediaSourceInfo and MediaStream lack required Kotlin fields

Clients: **Android TV break, Android break**. Swiftfin, Kodi and Infuse read these fields optionally and do not notice.

Each media source in PlaybackInfo, `/Items/{id}` and any list with `Fields=MediaSources` omits `ReadAtNativeFramerate`, `IgnoreDts`, `IgnoreIndex`, `GenPtsInput`, `IsInfiniteStream`, `RequiresOpening`, `RequiresClosing`, `RequiresLooping`, `SupportsProbing`, `HasSegments` and `TranscodingSubProtocol`. The Kotlin SDK requires all of them. Video and audio streams omit `IsOriginal`, `IsTextSubtitleStream` and `SupportsExternalStream`, which the SDK also requires. Decoding `PlaybackInfoResponse` fails, so Android TV shows a playback error for every title. Android's native player reports `NetworkFailure`. Android TV's detail screen and season episode list request `MediaSources` and `MediaStreams`, so they fail too.

Reproduce: `POST /Items/{id}/PlaybackInfo` with the [Android TV profile](../tests/fixtures/clients/androidtv.json) and look for `IgnoreDts`. Jellyfin also sends `TranscodingSubProtocol: "http"` for direct-play sources.

Suspected code: `src/catalog.rs:348` (media source JSON) and `src/scan.rs:172` (stream JSON). `src/playback.rs:318` sets the decision fields only on the converted path.

### B3. Trickplay info lacks `Bandwidth`

Clients: **Android TV break** (detail and episode list). Others do not request `Trickplay`.

With `Fields=Trickplay`, each resolution entry lacks `Bandwidth`, an `Int` the Kotlin `TrickplayInfoDto` requires. Android TV requests this field for detail pages, series next up and episode lists, so those screens fail to decode even once B2 is fixed.

Reproduce: `GET /Items/{id}?fields=Trickplay` and compare `Trickplay.<source>.320` with Jellyfin.

Suspected code: `src/trickplay.rs:94`.

### B4. Routes are case-sensitive

Clients: **Kodi break**.

Kodi probes `GET /system/info/public` when adding a server and validates its token with `GET /system/info`, both in lower case (`jellyfin_kodi/jellyfin/api.py`). Jelly answers 404. Jellyfin matches routes without regard to case and answers 200. Kodi reports the server as unreachable.

Reproduce: `curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18121/system/info/public` prints 404. Port 18122 prints 200.

Suspected code: `src/main.rs:160` (`router`). Axum matches paths exactly.

### B5. `/Users/{userId}/Views` is missing

Clients: **Kodi break, Infuse break**.

Kodi's `get_views` and Infuse's first library request both call `GET /Users/{userId}/Views`. Jelly returns 404, while Jellyfin 12.4 still serves it. Kodi raises `IndexError("Unable to retrieve libraries")`. The Infuse capture in jellyfin#4654 shows Infuse sending no further requests once this response went wrong.

Reproduce: `GET /Users/{userId}/Views` with a valid token.

Suspected code: `src/catalog.rs:52`, where `/Users/{userId}/Items` and `/Users/{userId}/Items/{itemId}` are the only legacy user routes.

### B6. Capitalised booleans in queries return 400

Clients: **Kodi break**.

Python `requests` sends `True` and `False`. Kodi's sync queries pass `Recursive=True`, `IsMissing=False`, `EnableTotalRecordCount=True`, `EnableImages=True` and `EnableUserData=True`. Jelly answers `400 Bad Request` to `/Users/{id}/Items`, `/Shows/{id}/Seasons` and `/Shows/{id}/Episodes`. Jellyfin parses booleans without regard to case. Every library sync request fails, so the Kodi library stays empty.

Reproduce: `GET /Users/{userId}/Items?Recursive=True` returns 400. `Recursive=true` returns 200.

Suspected code: `src/catalog.rs:450` (`Browse`) uses serde `bool`, which accepts only lower case. `src/transcode.rs:42` already compares with `eq_ignore_ascii_case`.

### B7. Requested `Fields` are dropped from item lists

Clients: **Kodi break** (once B4 to B6 are fixed), **Infuse degrade**. Swiftfin and Android TV ask for fields that are empty in this library, so they do not notice.

`/Users/{id}/Items` and `/Items` never return `Path`, `MediaSources[].Path`, `DateCreated`, `Etag`, `SortName` or `RemoteTrailers`, even when `Fields` asks for them. `Genres`, `People`, `Studios`, `Tags`, `Taglines`, `ProviderIds` and `ProductionLocations` appear only when an NFO or TMDb lookup stored them, so an item without metadata omits them. Jellyfin returns each, as an empty list or object when there is no data. Kodi's `Movies.get_path_filename` runs `obj["Path"].rsplit("/", 1)[1]`, which raises `IndexError` on the empty path, so no movie or episode gets added. Its `DateAdded` and change detection (`Etag`) also depend on these fields. Infuse requests the same fields in its captured sync query and keys Recently Added on `DateCreated`.

Reproduce: `GET /Users/{userId}/Items?Ids={movieId}&Fields=Path,DateCreated,Etag,ProviderIds` and compare the keys.

Suspected code: `src/catalog.rs:359` (`dto`) copies only stored metadata keys, and `item_columns` at `src/catalog.rs:759` decides which metadata to load.

## Degrade

### D1. No `UserDataChanged` on the WebSocket

Clients: **Android TV degrade, Kodi degrade**. Swiftfin ignores this message, so it does not notice. Infuse's socket use is unconfirmed.

After start, progress and stop reports or `POST /UserPlayedItems/{id}`, Jellyfin pushes `UserDataChanged` with the new `UserDataList` within about 3 seconds. Jelly sends only `ForceKeepAlive` and `KeepAlive`. Kodi uses this message to mark items played and store resume points without the KodiSyncQueue plugin (`entrypoint/service.py:320`). Android TV uses it to refresh its rows.

Reproduce: open `/socket`, report a stop at 50%, and wait for 6 seconds.

Suspected code: `src/sessions.rs:55` (`send_event`) lists `UserDataChanged`, but only `src/syncplay.rs:55` calls it. The report handlers in `src/playback.rs:459` and the played-items routes never publish.

### D2. A subtitle is selected by default

Clients: **Android TV, Android, Swiftfin and Kodi degrade**. Infuse ignores the server's choice.

With `SubtitleMode: Default` and no language preference, Jelly sets `DefaultSubtitleStreamIndex` to an SRT track that is neither default nor forced. Jellyfin selects no subtitle. Clients turn subtitles on for that title. Jelly also returns `DeliveryMethod: External`, where Jellyfin returns `Embed` for the same profiles.

Reproduce: PlaybackInfo for `Codec Test (2021)` returns `DefaultSubtitleStreamIndex: 2` from Jelly. Jellyfin omits the key.

Suspected code: `src/playback/tracks.rs:70`. The arm `None if matches && !forced => 2` also applies in `Default` mode.

### D3. Legacy user routes for Latest and PlayedItems are missing

Clients: **Kodi degrade** (counted as two findings: Latest and PlayedItems).

`GET /Users/{id}/Items/Latest` returns 404, so Kodi's Recently Added widgets stay empty. `POST /Users/{id}/PlayedItems/{itemId}` returns 404, so marking an item watched in Kodi never reaches the server. Jellyfin serves both.

Suspected code: `src/catalog.rs:52` and `src/playback.rs:43`. The same fix as B5 applies.

### D4. `/Users/{id}/Items` without `ParentId` lists every item

Clients: **Kodi degrade**.

Kodi's `get_media_folders` calls `GET /Users/{id}/Items`. Jellyfin returns the user's root folders: Movies, TV Shows and Playlists. Jelly returns all 8 movies, seasons and episodes. Kodi's library picker then offers each title as a "mixed" library.

Suspected code: `src/catalog.rs:1363` (`legacy_list`).

### D5. Latest TV is not grouped by series

Clients: **Android TV degrade, Swiftfin degrade**.

`/Items/Latest?parentId={tv}&groupItems=true` returns the three episodes from Jelly. Jellyfin returns one `Test Show` series card.

Suspected code: `src/catalog.rs:1302` (`latest`).

### D6. Series and season counts are missing

Clients: **Android TV degrade, Swiftfin degrade**.

Series and seasons lack `UserData.UnplayedItemCount`, and series lack `RecursiveItemCount`. Library views lack `ChildCount`. Both apps draw the unwatched-episode badge from `UnplayedItemCount`, so the badge disappears.

Suspected code: `src/catalog.rs:359` (`dto`) and `UserData` built by `user_data()`.

### D7. Year is kept in the name, and `ProductionYear` is missing

Clients: **Android TV, Android, Swiftfin, Kodi and Infuse degrade**.

For `Test Show (2019)/`, Jellyfin names the series `Test Show` with `ProductionYear: 2019`. Jelly keeps `Test Show (2019)` as `Name` and `SeriesName`, and it omits `ProductionYear` for every movie and series. Movie names keep the year on both servers in this metadata-free setup. Kodi maps `Year` from `ProductionYear`. Android TV and Swiftfin show it in the info row.

Suspected code: folder-name parsing in `src/scan.rs`. No `ProductionYear` is set outside NFO, TMDb, Live TV and recordings.

### D8. An empty Music library appears

Clients: **Android TV, Android and Swiftfin degrade**. Kodi and Infuse do not notice because of B5.

`/UserViews` lists Movies, Music and TV Shows, although the media has no audio. Jellyfin lists only the libraries that exist.

Suspected code: `src/catalog.rs:208` (`views`).

### D9. Parallel sign-ins get 429

Clients: **Infuse degrade** (inferred from jellyfin#18944).

Infuse 8.5 sends 4 to 6 logins at once with one `DeviceId`. With 5 parallel logins, Jelly answers `[200, 200, 429, 429, 429]`, and only one of the two returned tokens still works. Jellyfin answers 200 five times and revokes all but the last token, which is the bug that issue describes. Infuse retries on failure, so both servers depend on that retry. Jelly adds 429 responses that Infuse may report as a sign-in error.

Suspected code: `src/main.rs:350` (`login_slots`, 2 permits) and `src/auth.rs:417` (`try_acquire_owned`, then 429).

### D10. Display preferences lack required Kotlin fields

Clients: **Android TV degrade**.

`GET /DisplayPreferences/usersettings?client=emby` lacks `PrimaryImageHeight`, `PrimaryImageWidth`, `RememberIndexing`, `RememberSorting`, `ScrollDirection`, `ShowBackdrop` and `ShowSidebar`. `DisplayPreferencesStore` catches the decode error and falls back to defaults, so the home sections a user configured in Jellyfin Web are ignored.

Suspected code: `src/auth.rs:361`.

## Cosmetic

These change a field or URL that the replayed client either ignores or handles the same way.

- **C1. Direct-play sources report `SupportsDirectStream` and `SupportsTranscoding` as false, without `TranscodingSubProtocol`** (all clients). Jellyfin reports true, true and `http`. Every client tries direct play first. The missing protocol is part of B2 for Kotlin. Location: `src/catalog.rs:350`.
- **C2. Stream metadata** (all clients). Items lack `Width` and `Height`. Streams lack `VideoRange` and `VideoRangeType` (Jellyfin: `Unknown` for these files), `BitDepth` on HEVC and audio streams, and `DisplayTitle`. Several null keys are omitted rather than sent as null. `Container` is `mp4` where Jellyfin reports ffprobe's `mov,mp4,m4a,3gp,3g2,mj2`. Direct streams are served as `video/mp4` where Jellyfin sends `video/quicktime`. Location: `src/scan.rs:172`.
- **C3. HLS URL details** (Android TV, Android). Both servers convert the High 10 file and serve playable master and variant playlists and segments. Jelly's `TranscodingUrl` uses `/Videos/` where Jellyfin uses `/videos/`. Jelly sends `TranscodeReasons=DirectPlayError` where Jellyfin names the reasons, adds `MinSegments=1`, and omits `EnableAudioVbrEncoding`, `MaxFramerate` and the `h264-*` condition parameters. For Android it passes the profile's whole audio list (`mp1,…,truehd`), where Jellyfin keeps the codecs it can encode (`mp3,aac,ac3,eac3`). Segment responses lack `Accept-Ranges`. Location: `src/playback.rs:454`, `src/hls.rs`.
- **C4. `TotalRecordCount` with `enableTotalRecordCount=false`** (Android TV, Kodi). Jelly returns 0. Jellyfin returns the real count. Clients that disable the count do not read it.
- **C5. Formats** (all clients). Dates use 9 fractional digits and `+00:00` (`2026-12-15T12:56:45.184411035+00:00`). Jellyfin sends 7 digits and `Z`. Both SDKs parse either. Infuse's developers have said Infuse expects full dates with fractions ([jellyfin#4654](https://github.com/jellyfin/jellyfin/issues/4654)). Jelly keeps the fraction, so this should hold, but it is unverified on a device. Access tokens are not 32-hex GUIDs. No client parses them.
- **C6. Episode names** (all clients). Without metadata providers, Jellyfin names episodes after the file (`Test Show - S01E01 - Pilot`), and Jelly uses the title part (`Pilot`). Jelly's name reads better, so the difference is not a regression.
- **C7. Legacy authentication is accepted** (Android, Swiftfin). Jellyfin 12.4 rejects `api_key` query parameters and `X-Emby-Token` by default (403 on `/socket?api_key=`), and Jelly accepts them. Jellyfin Web 12.4 bundles `jellyfin-apiclient` 1.11.0, which opens its socket with `api_key`, so the Android web view gets a socket only from Jelly. Swiftfin uses `ApiKey`, which both servers accept. Clients keep working on Jelly, but Jelly accepts tokens in URLs that Jellyfin now refuses.

Per-client cosmetic counts: Android TV C1–C3, C5 and C6. Android C1–C3 and C5–C7. Swiftfin C1, C2, C5–C7 and D1, which it ignores. Kodi C1, C2 and C4–C6. Infuse C1, C2, C5 and C6, plus D1 as unverified.

## Same on both servers

Login with lower-case `username` (Kodi), unquoted and percent-encoded `Authorization` values (Kodi, Kotlin SDK), dashed UUIDs in report bodies (Kotlin SDK), `ApiKey` stream URLs (Swiftfin, Kodi), comma-delimited `PlayableMediaTypes` strings in `/Sessions/Capabilities/Full` (Kodi), resume after a 50% stop, played state and Next Up after a 98% stop, `ForceKeepAlive` (60 s) and `KeepAlive` replies, byte-range direct streams (206), and HLS conversion of the High 10 file. `KodiSyncQueue` and `InfuseSync` return 404 on both servers, so both clients fall back to full sync.

## Limits

- Device profiles assume one device per client. The assumptions are listed in each fixture. Android TV's library grid parameters and Swiftfin's page sizes are approximate.
- Infuse is inferred except for the captured requests. Its progress reports and socket use are guesses.
- Android's home and browse requests stand in for Jellyfin Web, which PORTING.md already covers. The native part is playback.
- The media has no music, Live TV, collections or external subtitles. No step requests images.
- The replays add the token to every stream URL. On December 22 a request without credentials showed that Jellyfin 12.4 serves artwork, original files, attachments and subtitles to anyone, while Jelly answered 401. Clients that rely on this would have shown no posters. Jelly now answers like Jellyfin, and the suites cover it.
- Until B1–B7 are fixed, a real Android TV or Kodi stops at sign-in or setup. The later steps show what would come next, not what a user sees today.
