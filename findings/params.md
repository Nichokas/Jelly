# Differential parameter findings

Goal: measure functional parity between Jelly and the official Jellyfin Server 12.4.0 for parameter combinations, validation failures, and safe state-changing requests. The rerunnable harness is `scripts/diff_params.py`. Its accepted intentional differences are in `scripts/diff_params_allowlist.json`.

## Integration runs

The [parameter comparison](../scripts/diff_params.py) replayed seed `20261214` against the official Jellyfin Server 12.4.0 binary. Each case must match after normalization. An accepted exception still counts as a difference.

| Revision | Matches | Match rate | Differences | Outside the allowlist |
| --- | ---: | ---: | ---: | ---: |
| Original run | 753 | 30.11% | 1,748 | 1,488 |
| Parameter integration `f762577` | 1,771 | 70.81% | 730 | 338 |
| Client and Instant Mix integration | 1,788 | 71.49% | 713 | 321 |
| December 16 wizard, playback settings and image editor | 1,789 | 71.53% | 712 | 320 |
| December 16 search hints, music ordering and TV lineups | 1,798 | 71.89% | 703 | 311 |
| December 16 recursive browsing, collections and latest media | 1,908 | 76.29% | 593 | 201 |
| December 16 progressive playback, subtitles and ID handling | 2,063 | 82.49% | 438 | 121 |
| December 16 catalog filters, similar items and sessions | 2,090 | 83.57% | 411 | 94 |
| December 17 activity, suggestions, TV and playback `16cd68e` | 2,122 | 84.85% | 379 | 64 |
| December 17 playlist mixes `031a9cf` | 2,124 | 84.93% | 377 | 62 |
| December 18 years, channels and fonts `b60c3ae` | 2,140 | 85.57% | 361 | 94 |
| December 19 alpha trial integration | 2,145 | 85.77% | 356 | 89 |
| December 19 response audit | 2,191 | 87.60% | 310 | 45 |
| December 19 track and library integration | 2,193 | 87.68% | 308 | 43 |
| December 20 dashboard and storage integration | 2,194 | 87.72% | 307 | 43 |
| December 20 scheduled tasks | 2,199 | 87.92% | 302 | 38 |
| December 20 provider and playback checks | 2,200 | 87.96% | 301 | 38 |
| December 21 playback history and favorites | 2,199 | 87.92% | 302 | 38 |
| December 22 equal configuration, details and names | 2,234 | 89.32% | 267 | 0 |
| December 24 with 1,043 more cases, most of them empty values | 3,175 | 89.59% | 369 | 0 |

![Matching share in panel (a) rises in an orange line from 30.11% in run 1 to 89.59% in run 20. Unexplained differences in panel (b) fall in hatched white bars from 1,488 to 0.](parity.png)

*Figure 1. Each point and bar corresponds to one row above, in order. Panel (a) plots the matching share across 2,501 comparisons in runs 1 through 19 and 3,544 comparisons in run 20 as an orange line. Panel (b) plots unexplained differences as hatched white bars on a logarithmic scale and excludes accepted differences. Bars carry no printed counts, with 0 marked at the baseline for runs 19 and 20. Rebuild with `uv run scripts/parity_figure.py`.*

## December 24 comparison

The release matched 3,175 of 3,544 cases, or 89.59%, with **zero differences outside the allowlist**. The corpus grew by 1,043 cases from December 22, mostly sending a parameter with an empty value. Of the 369 differences, Jellyfin answered 355 with HTTP 500, and the other 14 are in the allowlist. `scripts/diff_params_allowlist.json` now holds 23 entries, adding `GetChannelMappingOptions:empty:providerId` for a deterministic Jellyfin 500 response.

An initial December 24 run surfaced 158 unexplained differences. Of those, 139 came from unexpected `PrimaryImageAspectRatio` values in movie and series lists, a regression from PR #5. Another 3 were error messages for empty parameter values. Commit `4895ca1` fixed both bugs, reclassified 16 cases where Jellyfin returns HTTP 500, and added the full parameter comparison to CI.

Across all 3,544 cases, the OpenAPI [response audit](../scripts/response_contract.py) recorded 3,027 conforming responses. Both servers shared the same first validation problem on 509 cases. The remaining 8 violated the schema only on Jelly, where Jellyfin returned HTTP 500.

## December 22 comparison

The release matched 2,234 of 2,501 cases, and **no difference remains outside the allowlist**. Of the 267 differences, 253 are requests where Jellyfin answers with HTTP 500. The other 14 are listed below. An earlier run of the same day had 251 and 16, because Jellyfin fails some audio requests before and some after it sends the headers.

Part of the gain comes from the test, not from Jelly. The comparison used to run Jelly without providers, plugin repository, web client or tuner support, all of which a default Jellyfin has. Both servers now use the same loopback providers, repository, browser origins, web bundle and library options. We measured the two effects apart.

| Comparison | Matches | Outside the allowlist |
| --- | ---: | ---: |
| December 21 | 2,199 | 38 |
| Subtitle fields and Quick Connect errors fixed, previous configuration | 2,206 | 30 |
| The same build with equal configuration | 2,222 | 14 |
| Remaining differences fixed | 2,234 | 0 |

Three changes in the test exposed defects that it had hidden.

- Suggestions are random, so the comparison stopped at their order. Ignoring the order showed that Jelly left out most fields. It now sends the full item, as Jellyfin does.
- The fixture movies were hard links with one timestamp, which gave the latest row no correct order. Separate copies showed that Jelly grouped a full page differently. The [latest check](../scripts/check_latest.py) covers how Jellyfin chooses between an episode, a season and a series.
- The corpus only opens the detail page of a movie. A [paired check](../scripts/check_parameter_outcomes.py) of 50 items of 22 types found missing fields on collections, playlists and folders, a 404 for years and wrong counts for music and genres. All 50 now match in fields, counts and sort names.

These differences stay by design. The [saved report](params-open-12.4.json) has the details of each.

| Case | Jelly | Reason |
| --- | --- | --- |
| Physical paths and the Collections library (2) | No directories for collections and playlists | Both live in SQLite |
| Packages (1) | Also lists Intro Skipper | It is a native port that installs like a plugin |
| Splash screen (3) | Serves a default image | Jellyfin returns 404 until one is configured |
| Drives (1) | Lists the media root | Host mount points stay private |
| Password reset and sign-in providers (4) | Its own provider names, no reset PIN | Resets go through an administrator |
| Universal audio (2) | The original FLAC, or 406 for a 1 Hz limit | Jellyfin's conversion fails for this file |
| Video stream with a reused session (1) | The video | Jellyfin returns its cached audio file |

We removed 76 exceptions that no longer matched anything. The allowlist holds 22 entries.

### A real library

We ran the release beside the official 12.4.0 server of one user, on loopback and with read-only access to 202 videos. The first attempt misread 48 of 194 episodes as movies, merged two shows named only by their `S01` folders and indexed a hidden download folder. The synthetic corpus had never used names like those. Jelly now applies Jellyfin's own naming rules. All 202 files got the same type, season and episode number, except for ten episodes that Jellyfin leaves unnumbered. Titles still differ where Jellyfin had metadata from TMDb, which this run could not reach.

The same library showed that 37 videos with PGS subtitles would have needed conversion. With the original PGS and ASS tracks available, all 202 offered direct play for a browser profile. One random 64 KiB range of each file matched the bytes on disk. The run did not include a real client, transcoding or a migration of accounts and history.

## December 21 comparison

The release matched 2,199 of 2,501 cases. Of the 302 differences, 255 had HTTP 500 on Jellyfin. The same 38 cases fell outside the allowlist as on December 20. One concurrent run also saw Jellyfin omit `LastPlayedDate` in the favorite and rating responses after playback. Both fields matched on two subsequent runs. We kept the comparison unchanged.

The [paired tests](../scripts/check_parameter_outcomes.py) also cover ten types of favorites and a brief replay of a watched video. Opening a watched video and immediately closing it now preserves its playback date. The [resume test](../scripts/check_resume_sequences.py) checks the date again below and above the resume threshold after a restart. These extra cases are separate from the fixed corpus.

## December 20 comparison

That run matched 2,200 of 2,501 cases. The difference of one match from the previous run is within the observed variation in streaming responses. All five scheduled task comparisons now match. The paired check requires all 20 task definitions in order, including identifiers, descriptions, visibility, triggers and both values of each filter. Of the 301 differences, 251 had a Jellyfin 500 response. We removed the obsolete exception for a 401 on Quick Connect state requests. Jelly returns the documented 404 problem object with the detail `Unknown secret`. Jellyfin sends the same text as a JSON string. Both probes still count as differences.

The 38 differences outside the allowlist included these groups.

- The comparison still checks random suggestion order and page membership. Separate comparisons of the indexed candidate sets matched for 45 global entries and 22 user entries. The [suggestion checks](../scripts/check_suggestions.py) cover folder identities, private playlists and user data.
- The reference found a poster through OMDb in six queries where Jelly ran without credentials. The paired run also checks ten numeric image filters outside the original corpus. Jellyfin accepts signed integers, maps zero to Primary and returns no providers for undefined values such as 13 and -1. With both servers connected to identical loopback providers, [the remote search comparison](../scripts/check_remote_search.py) matched 83 of 83 answers.
- External subtitles now precede embedded tracks. Seven media response comparisons still differ. Jelly provides delivery URLs and keeps local subtitle paths private. The [client replays](clients.md#december-19-client-replays) verified 19 playback paths and final watched states.
- The remaining administration differences include the installed plugins and their configuration pages, metadata writers, library paths and configuration. HDHomeRun playback requires network opt-in. Jelly does not advertise it by default. The [scheduler check](../scripts/check_tasks.py) runs database optimization and verifies SQLite statistics and integrity.

The [paired run](../scripts/check_parameter_outcomes.py) checks results that the raw comparison cannot distinguish from configuration or timing differences. The same seven item and playback requests returned matching track indices, codecs, languages, default and forced flags and display titles. Both subtitle endpoints delivered the same cue and timestamps. Six plugin entries and their dashboard pages matched exactly with all six providers configured. Both servers listed the same tuner types, saved the same repository and returned the same package version and image URL. With local extraction and music NFO export implemented, 15 complete library option forms matched with the same providers and write permissions. These included new and existing movie, TV, music, mixed and playlist libraries. The saved options for all three indexed libraries also matched. The two WebSocket authorization modes agreed for each of `ApiKey`, `apiKey` and `api_key`. Both servers returned matching configured CORS origins and reported disk usage for the web bundle and both cache locations after resizing a poster. These checks do not change the raw score.

With the web bundle omitted from Jelly, the storage response lacks disk statistics for that folder. Jelly stores collections and playlists in SQLite, so its physical media directory list excludes two server-managed paths. The servers also use different default browser origin policies.

## Response audit

The [audit](../scripts/response_contract.py) checked all 2,501 cases against the pinned OpenAPI 12.4 document. Jelly passed the response checks in 2,103 cases, including all 1,849 in which the reference passed. Both servers had the same status and first validation problem in 390 cases. These include undocumented 400 and 404 responses, a missing timer returned as JSON null, and media types used by the official server. Matching a diagnostic does not establish identical response bodies.

Eight cases had a different violation on Jelly. Jellyfin returned 500 in all eight. In an earlier run with `maxAudioSampleRate=1`, Jellyfin returned 200 but the FFmpeg log showed AAC encoding at 1 Hz failed and wrote no packets. The schema check only sees the status and content type for binary responses. Jelly returned 404 for five missing resources (a provider mapping, a recording user, a remote subtitle and two subtitle tracks), 406 for two impossible audio constraints, and 400 for a collection without a name. The audit retains all eight. The [run instructions](../docs/testing.md#check-the-contract) explain what it validates.

The December 19 response audit recorded 2,191 matches and 310 differences, including 255 reference errors with status 500. The allowlist did not change. The 45 differences outside it include random suggestions, external artwork, scheduled jobs and stream indices. That build still exposed the internal FFmpeg indices when it found external subtitles.

The year queries in this run matched after traversing library folders and linked collection members before deduplication and paging. Explicit year sorting remains available. The [hierarchy check](../scripts/check_hierarchy.py) exercises both paths with the collection present and checks the initial order before collection creation. Other scans can produce different orders in Jellyfin.

## Earlier runs

The December 19 comparison ran all 2,501 cases with seed `20261214` and the same allowlist. The old binary reproduced 2,140 matches. Setting Jelly's minimum resume duration to 300 seconds to match Jellyfin raised that to 2,142. The old test let Jelly resume a four-second video. Jellyfin marked it played. That changed the subsequent favorite and rating responses.

The integrated binary matched 2,145 cases. Three more matches came from default metadata options and the catalog of remote image providers. The catalog lists providers even without credentials. Six image queries still returned different counts. The scan task now has the default 12-hour trigger, but the task response still differs. The largest remaining groups outside the allowlist were years (33), suggestions (9), remote images (6), and scheduled task lists (5).

Of the 356 differences, 254 involved a Jellyfin HTTP 500 in this run. Excluding those responses leaves 2,145 matches in 2,247 comparisons (95.46%). The number of reference errors varied between 254 and 255 across runs. This measures the sampled responses only. It does not cover transferring accounts, settings, or watch history.

The December 17 runs added 34 matches with the same 2,501 cases and the same allowlist. All activity log cases now match. Playlist mixes report the full candidate count even at a limit of zero. An administrator querying a nonexistent user gets the mix without account data. Jelly records downloads with user and item IDs and keeps restart diagnostics in `startup.log`. The [audio check](../scripts/check_audio_progressive.py) uses ffprobe to verify that requesting a movie soundtrack returns a single audio stream. The [subtitle check](../scripts/check_subtitle_edits.py) verifies both the default HLS media type from the running server and the explicitly requested OpenAPI type.

The [operation inventory](../docs/operations.tsv) separately counts successful calls by route and method. Progressive audio and video now negotiate output containers when an encoder is available. The regression checks inspect the resulting media with ffprobe.

All 266 `GetItems` cases matched. The [hierarchy check](../scripts/check_hierarchy.py) covers recursive view scope, parental ratings, premiere dates and video resolution classes. For the same genre name, a playlist links to the general genre ID and its tracks link to the music genre ID. The [similarity check](../scripts/check_similar_types.py) compares 48 combinations of six routes and eight item IDs, including one missing ID. All six routes use the actual seed type.

The December 18 run gained 16 matches and lost none. Fourteen were year queries, one requested a channel page beyond the last result and one requested a font without a configured font directory. Year counts now include visible catalog entries and linked items before the server groups them by year.

Removing 48 obsolete exceptions exposed 33 year ordering and pagination differences that the old count exceptions had hidden. The reference server can return different year orders across fresh scans. The comparison still checks exact page contents and order. Of the 94 differences outside the allowlist, the largest groups were years (33), suggestions (9), remote images (7), scheduled tasks (5), latest media (4) and library options (4).

In the December 18 run, the other 267 differences included 255 cases where Jellyfin returned HTTP 500. These came from trailers (225), universal audio (20) and other operations (10). Jelly does not reproduce those failures. Excluding only those 255 cases gives 2,140 matches out of 2,246 (95.28%). The chart retains all 2,501 cases, including the 12 other accepted differences.

The [suggestions check](../scripts/check_suggestions.py) separately checks the candidate set, private playlists, library restrictions and page counts. Random order can differ even when the sets match. The four latest-media cases returned the same movies in a different order. All four files are hard links with identical timestamps. Repeating the scan on clean 12.4 servers produced several different orders. Jelly breaks this tie by descending sort name. The comparison still checks exact order.

The reference server once reported successful collection creation but returned no members. That run matched 1,863 cases. The harness now waits up to 15 seconds for the reference collection to contain both requested movies before comparing responses. A timeout stops the run. This readiness check changes neither the 2,501 cases nor the allowlist.

Two consecutive runs produced the same set of 593 differing case IDs. The recursive browsing run had ten differences for `GetItems`. Six concern individual filters, three concern projected genre items and one concerns the scope of a recursive library request. All measured `GetItemCollections` cases matched.

Before the recursive browsing change, 91 of the 96 differences for `GetItems` first appeared in the total count. The report includes `page_types` for these differences. It counts the types on the returned page, which can be shorter than the full result.

The [hierarchy regression test](../scripts/check_hierarchy.py) uses the same media layout. Both servers now return 22 rows for `GET /Items?recursive=true`, up from 13 on Jelly. The additional rows are four directories, one collection, one playlist, the manual playlists folder, one album and one artist. The test checks each page of four, including the shorter last page. With `hasSubtitles=true`, the result includes the movie, its collection and two directories. A separate account can see only the five rows in the Movies library after restrictions are applied.

For `/Items/Latest`, Jelly now ranks playable items and groups them before applying the page limit. The fixture yields one album, four movies and one series. Scoping to the Movies view still produces a different order for titles with equal timestamps. The comparison uses generated media and does not establish compatibility across all library layouts or clients.

The rest of this document records the original run and its investigation. Some findings below have since been fixed.

## Original run

- Seed: `20261214`
- Ports: upstream `127.0.0.1:18131`, Jelly `127.0.0.1:18132`
- Cases: **2,501** total: 2,478 read-only GET cases, 21 safe POST cases, and 2 shared playlist/collection setup cases
- Matching: **753 / 2,501 = 30.11%**
- Different: **1,748**
- Unallowlisted differences after the checked-in allowlist: **1,488**
- Full JSON evidence: `/scratch/cache/swe-diff/params-report.json` (volatile scratch path), SHA-256 `aaa89252343f39c4b552f318b16a73268157f65be609973581c90df5137973e3`
- Upstream: official `jellyfin_12.4-amd64.tar.gz`, MD5 `79772a34a99c91ee676929996436a410`, SHA-256 `e835e224571ac9186eed1d2239eeb0e972ab31eb61ade44594289afc94c15875`
- Locked Jellyfin API document SHA-256: `02a6064916b7e08f1f1d8d7ffc1fb1c7623df0e378729fcd7fd353766868036e`

Reproduce the complete run:

```bash
python3 scripts/diff_params.py --report /scratch/cache/swe-diff/params-report.json
```

Reproduce one row or route family while reusing the already built Jelly binary:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItems:baseline:valid' \
  --report /scratch/cache/swe-diff/repro.json
```

The harness exits 1 while unallowlisted differences exist. That is the expected failure signal, not a harness crash.

## Method and interpretation

The fixture is deterministic synthetic media: four main movies, one feature with local trailer/extras, three FLAC tracks in one album, and one series with a special and two regular episodes. NFO files, local posters, one external subtitle, genre/studio/person/tag/year metadata, a playlist, and a collection exercise cross-item behavior. Both servers scan the same files. Upstream library creation explicitly clears `MetadataFetchers`, `MetadataFetcherOrder`, `ImageFetchers`, and `ImageFetcherOrder` for every type because `EnableInternetProviders` alone does not prevent Jellyfin 12.4 internet metadata lookups. This matters: an earlier scan downloaded real cast/studio/image metadata for the synthetic names, so earlier reports were discarded.

The harness covers all 186 GET operations in `docs/operations.tsv` that are present in the locked OpenAPI document. For each operation it emits a baseline request, every documented query parameter alone, both boolean values, missing required parameters, unknown valid UUIDs, malformed UUIDs, selected wrong-item-type path substitutions, and pairwise combinations of high-value list parameters (`sortBy`, `sortOrder`, `filters`, `includeItemTypes`, `fields`, `recursive`, `parentId`, paging, prefix, years, genres, played state, search term, media types, tags, and studios). Targeted `/Items` cases cover repeated/comma-separated values, invalid scalar values, negative paging, unknown types/sorts/filters, and series/album scoping. Safe POSTs cover authentication, playback information/progress, capabilities, display preferences, user data, password reset, path validation, Quick Connect, and invalid playlist/collection creation. Destructive restart, shutdown, logout, revocation, delete, and library-mutation operations are not exercised.

Item IDs are mapped independently on each server by logical tokens such as `@movie`, `@audio`, `@series`, `@album`, `@movies_view`, and by `(Type, Name)` across servers. UUIDs, server IDs, dates, and scratch paths are normalized. Comparisons check status, content type, `TotalRecordCount`, array membership/order, and the set/type of JSON field paths. Instant-mix rows are compared as unordered same-type samples because upstream explicitly sorts instant mixes randomly. `/Similar` membership is exact but ordering is ignored because upstream similarity ordering is randomized. Explicit random ordering is unordered. Binary bytes are not hashed. Transcoding and remote-image probes are serialized because upstream caches those responses. Stream comparisons currently compare status and media type.

A match is exact after normalization. One missing nullable field, one media type, one count, or one ordering difference makes the whole case nonmatching. The 30.11% figure is strict response parity, not the fraction of endpoints that exist.

Counts below are affected-case counts, not counts of independent bugs. Each case contributes only its first mismatch. Pairwise rows are attribution-sensitive. The harness therefore compares the normalized first-difference signature of a matrix row with the operation baseline and with differing single-parameter constituents before using the pair name as a fallback. `inherited-baseline-response` is a suppression bucket for rows whose normalized first-difference signature is the baseline signature. It prevents repeated manifestations from inflating the root-cause counts. Residual matrix rows can still combine more than one upstream/Jelly behavior. For non-targeted cases whose first mismatch is the status code, endpoint status is assigned before query-parameter families so an existing endpoint failure is not mislabeled as paging, sorting, projection, or filtering behavior.

## Bucket summary

| Count | Bucket |
| ---: | --- |
| 364 | `response-field-shape` |
| 250 | `error-response-payload` |
| 154 | `inherited-baseline-response` |
| 145 | `garbage-id-validation` |
| 114 | `content-negotiation` |
| 110 | `filter-semantics` |
| 81 | `endpoint-status` |
| 80 | `response-content` |
| 77 | `unknown-id-handling` |
| 35 | `default-list-scope` |
| 22 | `parent-and-recursive-scope` |
| 18 | `wrong-item-type-handling` |
| 8 | `field-projection` |
| 7 | `media-source-shape` |
| 7 | `paging-and-windowing` |
| 7 | `search-and-prefix-matching` |
| 7 | `sorting` |
| 2 | `missing-required-parameter-validation` |

## Root-cause buckets

### 1. Successful responses use different DTO shapes, 364 cases

Example:

```http
GET /Artists
```

Both servers return 200. Upstream items include `ChannelId` even when null. Jelly omits it. Jelly adds `AlbumCount`, `ChildCount`, `DisplayPreferencesId`, and music `GenreItems` that upstream does not emit in the same shape. Across the recorded first-difference details, the most frequent upstream-only successful-item fields are `Items[].ChannelId` (290 detail rows), `Items[].ImageBlurHashes` (163), and `Items[].HasSubtitles` (78). The report truncates detail lists, so these counts are lower bounds. Frequent Jelly-only fields are `GenreItems`, `ChildCount`, `DisplayPreferencesId`, and `AlbumCount`.

Other manifestations:

- `POST /Users/AuthenticateByName`: upstream nests playback capabilities under `SessionInfo.Capabilities`. Jelly emits capability-like fields directly on `SessionInfo`.
- User-data POST responses: Jelly emits explicit null/zero fields such as `Likes` and `PlayedPercentage` where upstream omits them.
- `GET /Items/{itemId}/Images`: upstream image-info objects include `BlurHash`, `Height`, `Path`, and `Width`. Jelly emits only `ImageIndex`, `ImageTag`, `ImageType`, and `Size`.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetArtists:baseline:valid' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'AuthenticateUserByName:post:valid' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:337-412` (`Item::dto`), `src/catalog.rs:292-307` (`user_data`), `src/auth.rs:162-173` (authentication response), and `src/artwork.rs:142-169` (image info DTOs). The implementation builds sparse Jelly-specific JSON rather than reproducing Jellyfin's always-present nullable DTO properties and nested capability object.

### 2. Error responses use different payload contracts, 250 cases

Example:

```http
GET /Albums/123e4567-e89b-12d3-a456-426614174000/InstantMix
```

Both servers return 404, but upstream emits ASP.NET-style problem details containing lowercase fields such as `title` and `status`, while Jelly emits `{"StatusCode":404,"Message":"Not Found"}`. Another example is a wrong-password authentication POST: both return 401, but upstream uses `text/plain` and Jelly uses `application/json`.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetInstantMixFromAlbum:unknown-path-guid' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'AuthenticateUserByName:post:wrong-password' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly location: `src/main.rs:71-84`. `ApiError` centralizes every error into the same JSON shape, while upstream errors vary among empty bodies, plain strings, validation problem details, and endpoint-specific JSON. Authentication failures are built in `src/auth.rs` and `src/auth/users.rs`.

### 3. Matrix rows inherit baseline mismatches, 154 cases

This is a repeated-manifestation bucket, not an additional implementation defect. A row lands here when its normalized first mismatch exactly equals the operation's baseline mismatch. The largest contributors are:

| Rows | Operation |
| ---: | --- |
| 33 | `GetItems` |
| 23 | `GetYears` |
| 21 | `GetGenres` |
| 17 | `GetQueryFilters` / `/Items/Filters2` |
| 16 | `GetPersons` |
| 11 | `GetLatestMedia` |
| 6 | `GetUserViews` |

Example:

```http
GET /Genres?userId=@user
```

This repeats the baseline result: upstream `TotalRecordCount=4`, Jelly `3`. The extra upstream genre is the music genre `Soundtrack`, which Jelly stores as a music-specific facet rather than a general `Genre` row.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetGenres:baseline' --report /scratch/cache/swe-diff/repro.json
```

Underlying locations are the same as the baseline roots: `src/catalog.rs:1086-1119` for root/list dispatch, `src/catalog/facets.rs:62-197` for facet selection, `src/catalog/years.rs:73-118` for year distincting/counts, and `src/catalog.rs:1158-1181` plus `src/catalog.rs:886-888` for Latest grouping. Key measured baseline facts are in the `default-list-scope` section below.

### 4. Malformed UUIDs bypass endpoint validation in Jelly, 145 cases

Examples:

```http
GET /Albums/not-a-guid/InstantMix
GET /Artists?parentId=not-a-guid
```

Observed statuses:

- Path example: upstream 400, Jelly 404.
- Query `parentId` example: upstream 400, Jelly 200.

Upstream ASP.NET model binding rejects malformed GUIDs before endpoint logic. Jelly generally treats IDs as strings. Depending on where the value is used, the malformed value becomes a lookup miss (404) or a syntactically valid but empty filter (200). The 145 rows split into 96 upstream-400/Jelly-404 cases and 49 upstream-400/Jelly-200 cases.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetInstantMixFromAlbum:garbage-path-guid' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetArtists:garbage-query-guid' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: route extraction as `String` throughout catalog/music/stream handlers, `src/catalog.rs:827-857` (`parentId` is normalized but never parsed as a UUID), `src/catalog.rs:1192-1216` (`find` and `check_legacy_user`), and equivalent string lookups in `src/catalog/music.rs:297-326`.

### 5. Stream content negotiation ignores transcode parameters, 114 cases

Examples:

```http
GET /Audio/{itemId}/stream?container=mp4
GET /Videos/{itemId}/stream?videoCodec=h264
GET /Videos/{itemId}/{mediaSourceId}/Subtitles/{index}/subtitles.m3u8?segmentLength=1
```

Observed behavior:

- Audio with `container=mp4`: both 200, upstream `video/mp4`, Jelly `audio/flac`.
- Video with `videoCodec=h264`: both 200, upstream `video/mp2t`, Jelly `video/mp4`.
- Subtitle HLS playlist: both 200, upstream `application/vnd.apple.mpegurl`, Jelly `application/x-mpegurl`.

The two direct-play baseline rows are intentionally allowlisted. The remaining rows show that stream parameters such as `container`, codec, bitrate, dimensions, `static=false`, device profile, and stream indexes rarely change Jelly's response. Jelly's transcoding gate is `StreamOptions::convert`, which currently returns true only for `static=false`. Video conversion is further limited to `stream.ts`. Audio requests do not have an equivalent transcode path.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetAudioStream:single:container=mp4' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetVideoStream:single:videoCodec=h264' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/transcode.rs:12-47` (`StreamOptions` and `convert`), `src/transcode.rs:40-100` (the only ffmpeg encoder path), `src/stream.rs:127-180` (kind/container lookup and direct file response), and `src/subtitles.rs:257-288` (subtitle playlist MIME).

### 6. List filters apply different semantics, 110 cases

Examples:

```http
GET /Artists?includeItemTypes=Movie
GET /Artists?mediaTypes=Video
GET /Artists?person=Alex Doe
GET /Persons?isFavorite=false
GET /Items?includeItemTypes=NotAType
GET /Items?audioLanguages=eng
```

Measured examples:

- `/Artists?includeItemTypes=Movie`: upstream 0 rows, Jelly 1.
- `/Artists?mediaTypes=Video`: upstream 0 rows, Jelly 1.
- `/Artists?person=Alex Doe`: upstream 1 row, Jelly 0.
- `/Persons?isFavorite=false`: upstream 0 rows, Jelly 2.
- `/Items?includeItemTypes=NotAType`: upstream 5 rows, Jelly 0.
- `/Items?audioLanguages=eng`: upstream 14 rows, Jelly 7.

Several independent causes are visible:

- `src/catalog/music.rs:286-295` forcibly replaces user-supplied `includeItemTypes` with the artist or album-artist kind before calling `browse`.
- `src/catalog.rs:899-912` maps media/type exclusions only for `Movie`, `Audio`, `Series`, `Season`, and `Episode`. Music grouping entities are not consistently constrained by `mediaTypes` or arbitrary type names.
- `src/catalog/facets.rs:62-97` implements genre/studio/person/tag/year filtering with special music-facet behavior that does not match upstream's cross-library relationships.
- `src/catalog.rs:821-826` treats missing user data as false for `isPlayed`/`isFavorite`. Upstream behavior is user/context dependent and does not treat every unmarked row as a positive false match in the same way.
- `src/catalog.rs:803-816` implements audio/subtitle language filters, but the selected upstream population includes virtual/inherited items that Jelly's physical-item query does not.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetArtists:single:includeItemTypes=Movie' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetItems:targeted:unknown-type' --report /scratch/cache/swe-diff/repro.json
```

Pairwise rows in this bucket are either exact single-parameter repetitions or residual interactions involving filter parameters.

### 7. Endpoint status behavior diverges, 81 cases

Examples:

```http
GET /Genres/{name}/Images/{imageType}
GET /Items/{itemId}/InstantMix
GET /Videos/{routeItemId}/{routeMediaSourceId}/Subtitles/{routeIndex}/Stream.vtt?format=png
```

Measured behavior:

- Genre primary image: upstream 200, Jelly 404. The 30 genre image rows are the largest subgroup. Upstream inherits/derives genre artwork from items in the clean offline fixture. Jelly only serves explicit genre images and does not infer them.
- Movie/item instant mix: upstream 200, Jelly 404 for the movie seed. Jelly's generic instant-mix path only falls back to playlist-style mixing for some misses and otherwise expects music members.
- Subtitle query override `format=png`: upstream 400, Jelly 200 because the query parameter is ignored and the route extension remains `.vtt`. Conversely `endPositionTicks=1` is upstream 200 and Jelly 400 because Jelly rejects an end at or before the start.

Because status mismatches are classified before parameter families, valid optional parameters on already divergent channel and instant-mix endpoints remain here rather than inflating the paging, sorting, or projection buckets. Other rows are Live TV/channel provider states, unknown live stream IDs, remote subtitle/segment features, device options, and one upstream 500 versus Jelly 400 for collection creation without a name. Intentional default splashscreen, disabled Quick Connect, and no-custom-CSS statuses are allowlisted and excluded.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetGenreImage:baseline' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetSubtitle:single:format=png' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/artwork.rs` and `src/catalog/facets.rs` image attachment for missing inherited facet artwork, `src/catalog/music.rs:362-375` for instant-mix fallback, `src/subtitles.rs:118-127` and `src/subtitles.rs:290-349` for ignored/validated subtitle timing and format parameters, and `src/livetv.rs` for provider-less Live TV behavior.

### 8. Successful responses omit filters and counts, 80 cases

This is the residual content bucket after shape, status, validation, paging, sorting, field projection, scope, and known filters. It is dominated by `GetItems` (62 rows), especially query parameters that are documented upstream but absent from Jelly's `Browse` model or not applied in `filtered`.

Examples:

```http
GET /Items?adjacentTo=@episode
GET /Items?indexNumber=1
GET /Genres?enableTotalRecordCount=false
```

Measured behavior:

- `adjacentTo`: upstream 3 rows, Jelly 13.
- `indexNumber=1`: upstream 4 rows, Jelly 13.
- Genre `enableTotalRecordCount=false`: upstream reports `TotalRecordCount=0`, Jelly still reports 3.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItems:single:adjacentTo' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetGenres:single:enableTotalRecordCount=false' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:422-544` (`Browse` lacks many documented fields such as `adjacentTo`, index-number constraints, ratings, dimensions, HD/4K state, location types, and series-state filters), `src/catalog.rs:760-965` (`filtered` never applies them), and `src/catalog/facets.rs:144-197` (facet list paging/count code does not implement `enableTotalRecordCount=false`).

### 9. Unknown valid UUIDs use inconsistent validation, 77 cases

Examples:

```http
GET /Artists?userId=123e4567-e89b-12d3-a456-426614174000
GET /Artists?parentId=123e4567-e89b-12d3-a456-426614174000
```

Observed behavior:

- Unknown `userId`: upstream usually ignores the missing legacy user and returns 200. Jelly returns 404 or 403.
- Unknown `parentId`: upstream returns 400. Jelly treats it as an empty filter and returns 200.

The status-pair distribution is mixed rather than one simple rule: 26 cases are upstream-200/Jelly-404, 13 are both-200 with different content, 10 are upstream-400/Jelly-200, 9 are upstream-404/Jelly-200, and smaller groups include upstream-200/Jelly-403 and upstream-5xx rows.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetArtists:unknown-query-guid' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetItems:targeted:unknown-parent-guid' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:1211-1216` (`check_legacy_user` hard-fails missing users), `src/catalog.rs:827-857` (parent IDs are not existence-checked), and per-endpoint `find` lookups. Upstream distinguishes optional legacy user context from required object identity. Jelly currently uses a small number of uniform lookup rules.

### 10. Default list scope differs, 35 cases

This bucket contains baseline content/count differences that are not already classified as DTO shape or status mismatches. The most important measured baselines are:

| Request | Upstream | Jelly | Interpretation |
| --- | ---: | ---: | --- |
| `GET /Items` | 5 | 13 | upstream defaults to root library folders such as Movies, Music, TV Shows, Collections, and Playlists. Jelly returns physical catalog entries |
| `GET /Items?recursive=true` | 22 | 13 | upstream includes virtual folders, music groups, collections, playlists, and media. Jelly mostly returns physical library rows |
| `GET /Genres` | 4 | 3 | upstream includes music `Soundtrack`. Jelly separates music genres |
| `GET /Persons` | 3 | 2 | upstream includes `Example Artist` as a person-like entity. Jelly does not |
| `GET /Years` | 26 total, 5 returned years | 5 total | upstream count does not count the distinct year objects it returns |
| `GET /Items/Latest` | album, movies, series | individual songs/episodes/movies | upstream groups music by album and TV by series. Jelly returns leaf items |
| `GET /UserViews` | `UserView:Playlists` | `CollectionFolder:Playlists` | playlist home-view type differs |

The upstream `/Years` behavior is important evidence: the response contains five distinct `Year` items while `TotalRecordCount` is 26. The count therefore does not count the returned year objects. This is an upstream counting bug or legacy compatibility behavior, not 21 missing year objects.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItems:baseline' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetYears:baseline' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetLatestMedia:baseline' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:1086-1119` (no implicit root parent when `parentId` is empty), `src/catalog.rs:827-857` (scope construction), `src/catalog.rs:120-152` (`folders` and home-view DTO types), `src/catalog.rs:886-888` plus `src/catalog.rs:1158-1181` (Latest excludes series/season but not leaf audio/episodes), `src/catalog/facets.rs:144-197` (facet populations), and `src/catalog/years.rs:94-118` (deduplicated count).

### 11. Parent and recursive scope differ, 22 cases

Examples:

```http
GET /Items?recursive=true&parentId=@movies_view
GET /Years?recursive=false
GET /Items?parentId=@series&recursive=true&includeItemTypes=Episode
```

Measured behavior:

- Movies view recursive: upstream 5 rows, Jelly 4. Upstream includes the `movies` filesystem folder itself as well as the four movie files. Jelly returns only the four playable movie entries.
- `/Years?recursive=false`: upstream 0 rows, Jelly 5. Upstream scopes a nonrecursive request to the root. Jelly applies no parent scope when `parentId` is empty, so the nonrecursive flag has no effect.
- Parent-scoped Latest and legacy filter rows also preserve different ordering/grouping because the scoped populations differ.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItems:matrix:recursivexparentId' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetYears:single:recursive=false' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:827-857` (parent recursive SQL includes members but not the parent folder row), `src/catalog.rs:1086-1119` (root/default parent handling), `src/catalog/years.rs:73-118` (year recursion default/override), and `src/environment.rs` member expansion used by `include_members`.

### 12. Routes validate item types inconsistently, 18 cases

Examples:

```http
GET /Albums/@movie/InstantMix
GET /Shows/@movie/Episodes
GET /Audio/@movie/stream
```

Measured behavior:

- Wrong-type album/artist/song instant-mix and similar-item routes: upstream often returns 200, Jelly returns 404.
- `/Shows/{movie}/Episodes` and `/Shows/{movie}/Seasons`: upstream 404, Jelly 200 with an empty result.
- `/Audio/{movie}/stream`: upstream 200, Jelly 404. The status pair suggests that upstream can use the movie's audio stream, while Jelly requires the item kind to be exactly `Audio`.
- Video stream/download/playback-info routes with a series ID are generally upstream 400, Jelly 404.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetEpisodes:wrong-item-type' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetAudioStream:wrong-item-type' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog/music.rs:297-326` and `src/catalog/music.rs:362-375` (strict music member lookup), `src/catalog.rs:1122-1140` (`seasons`/`episodes` set `series_id` without validating that the path ID is a series), and `src/stream.rs:136-143` (exact item-kind SQL constraint).

### 13. Field projection semantics differ, 8 cases

Example:

```http
GET /Artists?fields=Overview,Genres
```

Upstream's artist `GenreItems` array is empty for this fixture. Jelly emits the music genre object `Soundtrack`. The same exact mismatch repeats in pairwise rows with sorting and unplayed filters, which is why the causal attribution assigns them here.

A second shape example is episode projection: with `fields=Overview,Genres`, upstream includes empty `GenreItems`/`Genres` arrays for episodes while Jelly omits those properties entirely. That row is counted in the larger field-shape bucket because the baseline shape already differs.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetArtists:single:fields=Overview-Genres' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetEpisodes:single:fields=Overview-Genres' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:337-412` (`Item::dto` copies selected metadata and music fields), `src/catalog.rs:359-412` (music fields are attached independently of upstream's exact `ItemFields` semantics), and music aggregate metadata construction in `src/catalog/music.rs`.

### 14. Media-source identities differ, 7 cases

Example:

```http
GET /Items/{itemId}
```

Both servers return one default file media source. Upstream names it `Alpha River (2024)` from the media file identity. Jelly names it `Alpha River` from the item title. The same mismatch appears in GET and POST playback-info responses.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItem:baseline' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetPostedPlaybackInfo:post:empty-options' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly location: `src/catalog.rs:309-335`, especially `source["Name"] = self.name` at `src/catalog.rs:326`. The implementation does not preserve the filename-derived media-source display name.

### 15. Paging windows and totals differ, 7 cases

Examples:

```http
GET /Items?startIndex=-1&limit=2
GET /Items?limit=-1
GET /Items/Suggestions?startIndex=1
GET /Playlists/{itemId}/InstantMix?limit=2
```

Measured behavior:

- Negative `startIndex` or `limit`: upstream 200, Jelly 400 because `Browse` deserializes both as unsigned integers.
- `/Items/Suggestions?startIndex=1`: upstream total 44, Jelly total 0. Jelly forcibly disables total-record counting for suggestions.
- Playlist instant mix with `limit=2`: upstream reports total 3, Jelly total 2. The first mismatch is the count alone, so the current evidence does not distinguish different mix-population construction from different total-count arithmetic.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItems:targeted:negative-start-index' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetSuggestions:single:startIndex=1' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:473-477` (`u32` paging types), `src/catalog.rs:1005-1045` (limit/window/total computation), `src/catalog.rs:175-188` (`suggestions` forces `enable_total_record_count=false`), and playlist/instant-mix paging in `src/catalog/playlists.rs` and `src/catalog/music.rs`.

### 16. Search flags and prefix matching differ, 7 cases

Examples:

```http
GET /Search/Hints?searchTerm=Alpha&isSeries=true
GET /Search/Hints?searchTerm=Alpha&includeMedia=false
GET /Items?nameStartsWithOrGreater=A
```

Measured behavior:

- For `searchTerm=Alpha`, upstream returns 0 when restrictive type flags such as `isSeries=true`, `isNews=true`, `isKids=true`, `isSports=true`, or `includeMedia=false` are present. Jelly still returns the Alpha movie because those flags are absent from `Browse` and ignored.
- Prefix-bound differences on `/Items` are entangled with the root/recursive catalog scope. For example `nameLessThan=Z` is upstream 22 versus Jelly 13, reflecting the different populations more than a string-comparison failure.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetSearchHints:single:includeMedia=false' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:422-544` (`Browse` lacks the boolean search type flags and `includeMedia`), `src/catalog.rs:930-949` (search-term SQL), and `src/catalog.rs:1069-1077` (search-hint projection).

### 17. Sort keys and ordering differ, 7 cases

Examples:

```http
GET /Items?parentId=@album&includeItemTypes=Audio&sortBy=SortName
GET /Items?sortOrder=Descending&includeItemTypes=Movie
GET /Genres?sortOrder=Descending&includeItemTypes=Movie
```

Measured behavior:

- Album track order with explicit `sortBy=SortName`: upstream returns `First Song`, `Second Song`, `Finale`, while Jelly returns alphabetical `Finale`, `First Song`, `Second Song`. The upstream behavior is consistent with its sort keys, not a special exemption from `sortBy`. Upstream stores audio sort names with zero-padded disc and track prefixes, such as `0001 - 0001 - First Song`. Jelly derives `sort_name` only from the title.
- With `sortOrder=Descending` combined with type/parent/media/tag restrictions, upstream often keeps the scoped natural/ascending order while Jelly applies descending sort. The isolated `sortOrder=Descending` case matches, so this is a pairwise interaction rather than a universally inverted descending flag.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetItems:targeted:track-order' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetItems:matrix:sortOrderxincludeItemTypes' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:546-572` (`sort_column`), `src/catalog.rs:974-1004` (`ORDER BY` construction and descending flag), `src/catalog.rs:980-988` (album disc/track ordering only when `sortBy` is empty), and `src/schema.sql:92-96` (the generated `sort_name` does not include music disc or track numbers).

### 18. Missing required parameters bypass validation, 2 cases

Examples:

```http
GET /Search/Hints
GET /MusicGenres/InstantMix
```

Measured behavior:

- Missing `searchTerm`: upstream 400, Jelly 200 with an empty search result because `search_term` defaults to an empty string.
- Missing the required music-genre `id` query parameter: upstream 400, Jelly 404 because the empty default `id` is looked up as a music genre instead of being rejected by query validation.

Reproduction:

```bash
python3 scripts/diff_params.py --skip-build --only 'GetSearchHints:missing-required' --report /scratch/cache/swe-diff/repro.json
python3 scripts/diff_params.py --skip-build --only 'GetInstantMixFromMusicGenreById:missing-required' --report /scratch/cache/swe-diff/repro.json
```

Suspected Jelly locations: `src/catalog.rs:1150-1156` (`hints` does not validate a nonempty term), `src/catalog.rs:473-479` (query deserialization defaults), and the `/MusicGenres/InstantMix` handler in `src/catalog/music.rs:388-395`, where absence becomes a lookup miss instead of model-binding validation.

## Allowlisted intentional differences and upstream defects

The allowlist has 13 entries and suppresses 260 manifestations in the final report. It is intentionally narrow:

- Direct-play baselines for `/Audio/{id}/stream` and `/Videos/{id}/stream`: Jelly intentionally serves original bytes by default. `docs/guide.md` and `PORTING.md` describe transcoding as limited/experimental.
- `GetTrailers:*`: upstream 12.4.0 throws a `NullReferenceException` for valid `/Trailers` requests in this authenticated fixture. The upstream log points through `ClaimsPrincipalExtensions.GetIsApiKey` and `ItemsController.GetItems`.
- `GetUniversalAudioStream:*`: upstream's generated ffmpeg command writes AAC data to an `.mp3` output path in this environment and exits with code 234. Depending on timing it returns 500 or fails after success headers, so valid default/MP3-output universal-audio comparisons are unreliable. Explicit MP4 transcode-output and invalid-ID rows are not allowlisted. Jelly returns playable audio for the baseline. The upstream log contains the exact command and failure.
- Auth/password-reset provider lists and password reset results: Jelly intentionally has no password-reset provider and its existing `scripts/check_users.py` contract asserts empty-provider and `Success=false` behavior.
- Branding CSS/default splashscreen and disabled Quick Connect statuses: existing `scripts/check_branding.py` and `scripts/check_quickconnect.py` assert Jelly's intentional default behavior.
- `/Environment/Drives`: Jelly intentionally exposes the configured media root rather than host mount points. `scripts/check_environment.py` asserts that contract.

These entries are not evidence of parity. They are documented exceptions so new unreviewed differences remain visible.

## Harness limitations and stability notes

- Repeated full runs produced the same aggregate counts: 2,501 cases, 753 matches, 1,748 differences, and 1,488 unallowlisted differences. Normalizing the textual representation of the fixed unknown UUID accounts for the only difference-ID representation change. The final classifier refinement reassigned 11 affected rows into more precise validation/endpoint buckets without changing whether any case matched. Detail text for two user-data POST rows can vary because Jelly does not always expose the same optional playback user-data fields; bucket assignment is unaffected. Request generation itself is seeded and deterministic.
- A case stops at its first difference. For example, a status mismatch can hide a body-shape mismatch behind it.
- Matrix counts measure affected rows. They are useful for prioritization but should not be read as 111 separate filter implementations or 364 separate DTO bugs.
- Safe POSTs execute after the read matrix and share ordered state. They are suitable for idempotent/user-data behavior but are not a complete mutation matrix.
- No destructive or permission-denied operations were run. Permission behavior is therefore still mostly untested despite being called out in `PORTING.md`.

## Highest-value parity work suggested by the evidence

1. Define Jellyfin-compatible DTO nullability/field-presence for core item, user-data, image-info, and authentication responses.
2. Add boundary UUID parsing/validation and replicate upstream's distinction between malformed, unknown-optional, unknown-required, and wrong-type IDs.
3. Fix default `/Items` root scope before tuning individual filters. Many filter/count rows are amplified by the 5-vs-13 baseline population mismatch.
4. Separate physical items, virtual folders, music grouping entities, collections, and playlists the way upstream does in recursive/latest/home-view queries.
5. Implement or consciously reject stream parameter negotiation. Today most stream parameters are ignored except the narrow `static=false`/`stream.ts` path.
6. Normalize error bodies and content types per upstream endpoint class rather than using one centralized payload everywhere.
7. Implement missing documented `/Items` filters in `Browse`/`filtered`, then revisit pairwise matrix noise.
