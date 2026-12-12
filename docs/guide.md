# Run Jelly Alpha on Linux

Use a test library and a separate database. Jelly is not ready for public access.

## Run locally on Linux

Install stable Rust, a C compiler, and FFmpeg with `ffprobe`. Use a trusted media directory. Keep the SQLite database outside it.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
export JFRS_DB="$HOME/jelly.db"
export JFRS_USER=viewer
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
./target/release/jelly
```

The server prints its listening address after scanning. `JFRS_BIND` defaults to `127.0.0.1:8096`. Use a different loopback port to run beside another server. Without `JFRS_WEB`, Jelly runs the API only. Try `curl http://127.0.0.1:8096/System/Info/Public`.

Existing installations can keep their `JFRS_*` settings. Without `JFRS_DB`, Jelly reuses `jellyfin-rs.db` in the working directory if present. Otherwise it creates `jelly.db`. Back up the database before upgrading.

Each start provisions the named account. Changing its password revokes its sessions. Changing the username adds another account and leaves existing accounts active. All users can read all media and trigger a refresh. Each user has separate favorites and playback history. Sessions expire after 30 days. Prefer the `Authorization` header over streaming URL tokens because proxies can log URLs.

## Use Jellyfin Web

Point `JFRS_WEB` at a trusted, extracted [Jellyfin Web 12.4](https://github.com/jellyfin/jellyfin-web/tree/v12.4) directory. It must contain `index.html` and the matching scripts, styles, fonts, and other assets. The official Linux server archive includes a `jellyfin/jellyfin-web` directory. Do not use the server directory, a media directory, or a directory with secrets. **Every regular file under the web root is public.** Jelly rejects symlinks.

```bash
JFRS_WEB=/path/to/jellyfin-web ./target/release/jelly
```

Open [localhost:8096](http://127.0.0.1:8096/) and sign in. Jelly redirects to `/web/`. No proxy or separate web server is required. The original client retains its own branding. Jelly does not bundle or modify it. Jellyfin Web is [GPL-2.0-or-later](https://github.com/jellyfin/jellyfin-web/blob/v12.4/package.json). If you redistribute it, preserve the license and notices, provide the corresponding source under the applicable terms, and check third-party asset licenses.

## Playback and scanning

Set `JFRS_TRANSCODE=1` to allow one on-demand software video conversion. The fallback is progressive MPEG-TS over HTTP with H.264 video and AAC audio. It requires Linux procfs and FFmpeg with `libx264`. Clients can request `POST /Items/{id}/PlaybackInfo` with `EnableDirectPlay` set to `false` and follow `TranscodingUrl` with authentication. The stream accepts `maxHeight` from 64 to 1080, `videoBitRate` from 100000 to 12000000, and `startTimeTicks`. The bitrate is an encoder target, not a strict network cap. A second conversion returns 429. No hardware acceleration, HLS, or adaptive bitrate switching.

SQLite runs in WAL mode. Scans stage probe results in batches of 100 before a single catalog update. The scanner still keeps a path inventory in memory. It runs at most two probes at once. Corrupt media can appear with no streams. Fix or replace the file and refresh. Do not refresh while the library is unmounted.

## Organize TV shows and artwork

Give each show its own directory. Include a season and episode number in each video filename. Season directories are optional. Use `S00` for specials. The scanner does not split multi-episode files.

```text
Example Show/
    tvshow.nfo
    poster.jpg
    backdrop.jpg
    Season 01/
        season.nfo
        poster.png
        S01E01 - Pilot.mp4
        S01E01 - Pilot.nfo
        S01E01 - Pilot-thumb.jpg
    Specials/
        S00E01 - Behind the scenes.mkv
```

The TV Shows view appears when the scanner finds an episode. File IDs depend on the relative path. On upgrade, a file previously listed as a movie keeps its ID and watch history when reclassified as an episode.

For movies, use `Movie Name-poster.jpg` next to `Movie Name.mp4`. A folder can supply `poster`, `backdrop`, `banner`, `logo`, and `thumb` images. Refresh the library after replacing images. Same-origin Jellyfin Web uses session cookies for images and subtitles only. They do not authorize video streams or API calls. Logout revokes them. Other clients can use the token header or a stream URL key.

## Add local metadata

Use a UTF-8 XML file of up to 1 MiB. Place `Film.nfo` beside `Film.mp4` or use `movie.nfo` in a subdirectory containing a single movie. A file named after the video takes priority. For example, save this as `Film.nfo`.

```xml
<movie>
  <title>El jardín</title>
  <year>2024</year>
  <plot>A &amp; B</plot>
  <genre>Drama</genre>
  <actor><name>Alex Doe</name><role>Sam</role></actor>
</movie>
```

For TV, use `<tvshow>` in `tvshow.nfo`, `<season>` in `season.nfo`, and `<episodedetails>` in an NFO named after each episode. With episodes directly in the show directory, use `season01.nfo` for season 1. Episode numbers still come from video filenames.

Refresh the library after an edit. A new title changes search results while retaining the item ID, favorites, and playback position. Removing the NFO restores the filename or folder title. Jelly ignores malformed XML, DTDs, oversized files, and symlinks. IMDb, TMDb, and TVDB IDs are local data. Jelly does not download metadata or images.

Use `/Genres`, `/Studios`, and `/Persons` to discover names and IDs. Try `/Items?genres=Drama&years=2024` or `/Items?personIds=<id>`. Request `fields=Overview&fields=People` to include plots and cast in lists.

### Edit a catalog entry

Set `JFRS_ADMIN=1` only for a trusted `JFRS_USER`. That account can use `POST /Items/{id}` to update titles, dates, overviews, ratings, credits, genres, tags, studios, and provider IDs. Omitted fields keep their values. Jelly stores edits in SQLite and leaves media and NFO files untouched. The edited record takes precedence over future NFO changes. To discard the override, use `POST /Items/{id}/Refresh?replaceAllMetadata=true`. This rescans the library and resets only the selected entry. Without `JFRS_ADMIN=1`, all accounts have read-only access to these metadata fields.

## Add subtitles

Place UTF-8 SRT or WebVTT files next to a movie or episode. Use the same filename stem, optionally followed by a language code and flags. For example, `A film.spa.forced.srt` and `A film.eng.vtt` belong to `A film.mp4`. Refresh the library after adding, removing, or renaming files.

Jelly lists sidecars in playback info and supports basic cue conversion and time ranges. The limit is 2 MiB per subtitle file. Conversion does not preserve every styling or positioning directive. Embedded subtitle extraction, subtitle uploads, and provider downloads are not implemented.

## Search behavior

`/Items` and `/Search/Hints` share the same title index. The scanner normalizes case, accents, and separators. SQLite FTS5 indexes overlapping three-character sequences. Shorter queries check normalized strings directly. Punctuation alone produces an empty search, not a wildcard expression. Prefix matches rank first. Default sorting ignores the leading English articles `a`, `an`, and `the`.

Rust counts all matches before pagination. In a 14-movie fixture, Jellyfin 12.4 returned a count of 3 for `river` with `limit=1`. Rust returned 6. Both returned `River` first. Later pages and rankings can differ. This is title search, not a search of cast, studios, or external metadata.
