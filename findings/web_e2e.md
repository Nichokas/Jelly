# Jellyfin Web differential findings

Target: Jelly on branch `t3/jellyfin-spec-fuzzing-swarm`.
Oracle: the official Linux amd64 Jellyfin Server 12.4.0 build. The tarball SHA-256 was `e835e224571ac9186eed1d2239eeb0e972ab31eb61ade44594289afc94c15875`.
Client: the Jellyfin Web 12.4.0 bundle from that tarball, unmodified, in Playwright's headless Chromium.

The rerunnable check is `scripts/web_e2e.py`. It runs 45 scenarios against each server on a fresh data directory and the same generated media, inside a network namespace that has only loopback. It writes one JSON report per server and `diff.md`, which lists outcome, status, JSON field, type, rendering, console and WebSocket differences per scenario.

```bash
JF_SCRATCH=/scratch/cache JFRS_WEB=<tarball>/jellyfin-web JFRS_UPSTREAM=<tarball>/jellyfin \
CARGO_TARGET_DIR=<target> PLAYWRIGHT_BROWSERS_PATH=/scratch/cache/playwright \
uv run --no-project --python 3.12 --with playwright python scripts/web_e2e.py
```

`--targets jelly` reruns one server and `--diff` rewrites `diff.md` from saved reports. Intro Skipper runs on Jelly only, because the upstream plugin cannot be installed offline.

## December 22 retest

All 45 Chromium scenarios passed on Jelly after the changes to item details, file names, latest rows and subtitle delivery.

## December 20 dashboard and playback retest

All 45 Chromium scenarios passed with the 12.4 web bundle against Jelly. The run included setup, library scanning, subtitle selection, direct and converted playback, dashboard pages, Quick Connect, live TV recording and SyncPlay.

## December 19 playback retest

All 45 scenarios passed on Jelly with the unmodified 12.4 web bundle in Chromium. An earlier run caught a regression when the browser chose `stream.mov` for an MP4 file. A 404 forced a fallback to HLS. The static route now accepts the negotiated alias and returns the original bytes, including range requests. Direct play, audio switching, subtitle selection, seeking, resume after reload and forced conversion passed on the final build.

## December 17 activity and playback retest

Both `16cd68e` and the playlist mix revision `031a9cf` passed all 45 scenarios using `--targets jelly` in Chromium with the official 12.4 web client. These included the activity dashboard, server logs, direct playback, resume after reload, live TV recording and SyncPlay. The [parameter comparison](params.md) measures response differences separately.

## December 16 catalog and session retest

Jelly passed all 45 scenarios after the catalog, similarity and session updates. After adding the client address to sign-in responses, a focused run on the final binary passed all five scenarios it ran. These covered the setup wizard, password sign-in, library creation and scan, Quick Connect and sign-out.

## December 16 progressive playback retest

Jelly passed all 45 scenarios in Chromium after the progressive audio, video, subtitle timing and user preference changes. This run used `--targets jelly`. The separate server comparison below remains the reference for HTTP differences.

## December 16 library and repository integration

Jelly passed **45 of 45** scenarios with the updated checks. Jellyfin passed all 44 applicable scenarios and skipped the offline Intro Skipper test. Passing a scenario means the tested user action worked. Four requests still differed in HTTP status. Jelly returned 401 on some calls to `/Library/VirtualFolders`, `/SyncPlay/List` and `/UserViews`. The initial user policy POST returned 400 for a channel restriction. The subsequent library and parental controls saved successfully.

The client added all five libraries, displayed the EPUB details, opened a photo slideshow and listed the sample plugin from the explicitly enabled loopback repository. The plugin test checks the Available tab for the package name. Remote package installation remains unsupported.

Two harness changes matter for interpreting these results. With more than five libraries the header puts some links under More, so the test can also follow the same library link under My Media. The access editor waits for the checkbox to match the stored policy before selecting Films and checks the saved folder ID. The revised library and dashboard checks also passed on the reference server.

The earlier preference test recorded the status even when saving failed. The new assertion requires a successful POST. The network form previously returned 422 when Web posted the full set of fields. Jelly now reports the listener settings and saves the remote access policy. Attempts to alter the listener from this form return 400.

## December 16 dashboard retest

Jelly passed 41 of 45 scenarios. Jellyfin passed 44 and skipped Intro Skipper. The local first-run wizard, sign-in, user editor and image editor passed. Both playback forms saved with HTTP 204. The four failures involved adding libraries, browsing books, browsing photos and saving an HTTP plugin repository.

## December 15 integration retest

The full Chromium run passed 37 of 45 scenarios on Jelly and 44 of 45 on Jellyfin. Jellyfin skipped Intro Skipper. The extra failure on Jelly was the user access editor. Saving library access sends null for two legacy lists, `BlockedChannels` and `BlockedMediaFolders`. Jelly now accepts those nulls and continues to reject unsupported restrictions.

A focused rerun of `--targets jelly --only dashboard_users` passed the editor scenario and confirmed that the selected library and parental rating were saved. The initial Add User policy request still returned 400 for a channel restriction. The full 45 scenarios were not rerun after that fix.

Seven scenarios remained open at that point. They cover first-run setup, adding libraries, books, photos, transcoding settings, resume settings and plugin repositories. The original table below records the earlier run.

## Original result

Final run: Jellyfin passed 44 of 45 scenarios and skipped Intro Skipper. Jelly passed 38 of 45. Each Jelly failure comes from differences 2 to 7 below. Difference 1 shows only in the console and the saved policy.

<details><summary>Per scenario</summary>

| Scenario | Jellyfin 12.4.0 | Jelly |
| --- | --- | --- |
| `setup_wizard` | pass | fail |
| `sign_in` | pass | pass |
| `libraries_add_scan` | pass | fail |
| `browse_movies` | pass | pass |
| `browse_tv` | pass | pass |
| `browse_music` | pass | pass |
| `browse_books` | pass | fail |
| `browse_photos` | pass | fail |
| `played_and_favorite` | pass | pass |
| `playback_direct` | pass | pass |
| `resume_after_reload` | pass | pass |
| `playback_transcode` | pass | pass |
| `home_sections` | pass | pass |
| `metadata_editor` | pass | pass |
| `identify` | pass | pass |
| `image_editor` | pass | pass |
| `settings_display` | pass | pass |
| `settings_home` | pass | pass |
| `settings_playback` | pass | pass |
| `settings_subtitles` | pass | pass |
| `password_change` | pass | pass |
| `sign_out_and_in` | pass | pass |
| `dashboard_home` | pass | pass |
| `dashboard_general` | pass | pass |
| `dashboard_users` | pass | pass |
| `dashboard_transcoding` | pass | fail |
| `dashboard_playback_pages` | pass | fail |
| `dashboard_devices` | pass | pass |
| `dashboard_activity` | pass | pass |
| `dashboard_logs` | pass | pass |
| `dashboard_tasks` | pass | pass |
| `dashboard_api_keys` | pass | pass |
| `dashboard_networking` | pass | pass |
| `dashboard_branding` | pass | pass |
| `dashboard_backups` | pass | pass |
| `plugins` | pass | pass |
| `plugin_repositories` | pass | fail |
| `plugin_catalog` | pass | pass |
| `intro_skipper` | skipped | pass |
| `livetv_setup` | pass | pass |
| `livetv_browse` | pass | pass |
| `livetv_record` | pass | pass |
| `syncplay` | pass | pass |
| `quick_connect` | pass | pass |
| `sign_out` | pass | pass |

</details>

## Fixed on this branch

Each fix has a regression assertion in a `scripts/check_*.py` suite.

| Symptom in Jellyfin Web | Cause | Check |
| --- | --- | --- |
| SyncPlay time sync, language lists, marking played or favorite, saving preferences and changing a password failed with 404 | Jelly matched paths case-sensitively and had no obsolete `/Users/{userId}/...` routes that Jellyfin 12.4 still answers | `check_routing.py` |
| Adding a library from the dashboard failed with 422 | Unknown `LibraryOptions` fields were rejected | `check_environment.py` |
| Saving a user profile failed with 400 | The empty `PasswordResetProviderId` the page saves was rejected | `check_users.py` |
| Saving the metadata editor and adding an M3U tuner failed with 400 | Numbers sent as strings were rejected | `check_editor.py`, `check_tuners.py` |
| Saving Dashboard > General failed with 400 | The form's path, limit and Quick Connect fields were rejected | `check_configuration.py` |
| Live TV program pages stayed empty and could not record | Guide programs and channels were not items | `check_livetv.py` |
| Audio and subtitle menus showed blank entries or "eng" and "spa" | `DisplayTitle` was missing or a bare language code | unit test in `src/streams.rs`, `check_embedded.py` |
| A music library added from the dashboard showed no albums or artists | Library membership held tracks only | `check_music.py` |
| No song played | `/Audio/{id}/universal` did not accept the key in its URL | `check_music.py` |
| The installed plugin's image was broken | Plugin images required credentials | `check_plugins.py` |
| Album and artist pages logged theme media errors | ThemeMedia and Collections answered 404 for albums and artists | `check_music.py` |
| Favoriting a movie listed its studio and cast under favorites | The favorite filter applied to the items behind each studio and person | `check.py` |

## Remaining differences, by user impact

1. **High. Add User does not apply its library choices.** After `POST /Users/New`, the page saves the policy with `EnableAllChannels: false`, because the channel list is hidden when there are no channels. Jelly refuses channel limits with 400, so the new account keeps access to every library, whatever the administrator selected. Jellyfin applies the selection. Fixing this needs channel access enforcement.
2. **High. No book or photo libraries.** Creating a library of type `books` or `homevideos` returns 400, so the Books and Photos scenarios cannot run. Jellyfin lists the EPUB and both photos and opens the slideshow.
3. **High. The first-run wizard does not work from the browser.** The `/Startup/*` and `/Localization/Options` routes need an administrator token in Jelly, as `docs/guide.md` documents. Jellyfin Web calls them without one, gets 401 and shows an empty wizard page. The harness then finishes setup with the operator account through the API.
4. **Medium. Dashboard > Playback > Transcoding never renders.** `GET /System/Configuration/encoding` returns 404. Jelly configures conversion through `JFRS_TRANSCODE*` variables.
5. **Medium. Dashboard > Networking cannot save.** The page posts the whole `NetworkConfiguration` and Jelly answers 422 for every field but `EnableRemoteAccess`.
6. **Medium. Dashboard > Playback > Resume cannot save.** `/System/Configuration` lacks `MinResumePct`, `MaxResumePct` and `MinResumeDurationSeconds`, so the form stays invalid and sends nothing. Jelly's thresholds are fixed at 5% and 90%, with `JFRS_MIN_RESUME_SECONDS`.
7. **Medium. Repositories cannot be added from the dashboard.** Jelly accepts only `local://` descriptor files, so an `https` manifest URL returns 400. Jellyfin also lists its default repository.
8. **Low. A new user's access tab shows every library checked.** Jelly reports all libraries in `EnabledFolders` for a new account. Jellyfin reports none.
9. **Low. Duplicate and extra home sections.** "Recently Added in Series" shows one card per new episode instead of one per series. Jelly's built-in Movies, Music and TV Shows views stay next to libraries added from the dashboard, and the home page adds a Live TV section.
10. **Low. The image editor shows no size and no Search button.** `/Items/{id}/Images` has no `Width` or `Height`, and Jelly lists no remote image provider without a configured TMDb key.
11. **Low. The plugins page lists no installed plugins.** Jellyfin lists its bundled AudioDB, MusicBrainz, ListenBrainz, OMDb, Studio Images and TMDb plugins. Jelly implements those providers without plugin entries.
12. **Low. Live TV shows no channel numbers.** Channel and program items lack `ChannelNumber`. The program dialog also offers "Record series", which Jellyfin does not offer for the same guide entry.
13. **Low. Player menus differ.** Jelly's subtitle menu has no "Secondary Subtitles" entry and its settings menu has no "Subtitle Offset".
14. **Low. A never-started series shows a Next Up card** for its first episode on the series page.
15. **Cosmetic. Optional JSON fields.** Item DTOs omit fields Jellyfin sends, most often `CanDelete`, `CanDownload`, `DateCreated`, `ImageBlurHashes`, `Chapters`, `PrimaryImageAspectRatio`, `ChildCount` and `LocationType`, and session info omits capabilities. The full list per endpoint is at the end of `diff.md`. No scenario failed because of these fields.
