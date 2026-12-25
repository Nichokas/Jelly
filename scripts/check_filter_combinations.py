"""Model valid /Items filters combined with deterministic ordering and pagination."""

import hashlib
import secrets
import subprocess
import unicodedata
from dataclasses import dataclass
from functools import cmp_to_key
from urllib.parse import urlencode
from uuid import NAMESPACE_OID, NAMESPACE_URL, UUID, uuid5

MOVIES = '7a0c5a42c34541b1b27f3dc265cad5f5'
MUSIC = 'e4154292798a47a1ac722fa43491b0c9'
TV = 'ec1ead8482a75a4496be39c1a4cbed9f'


def uuid5_bytes(namespace, data):
    digest = bytearray(hashlib.sha1(namespace.bytes + data).digest()[:16])
    digest[6] = digest[6] & 0x0F | 0x50
    digest[8] = digest[8] & 0x3F | 0x80
    return UUID(bytes=bytes(digest)).hex


def file_id(path):
    return uuid5(NAMESPACE_URL, path).hex


def entity_id(kind, name):
    return uuid5(NAMESPACE_URL, f'jelly:{kind}:{name.lower()}').hex


def album_id(artist, album):
    return entity_id('MusicAlbum', f'{artist}\0{album}')


SERIES_ID = uuid5(NAMESPACE_OID, 'Program').hex
SEASON_ID = uuid5_bytes(UUID(SERIES_ID), (1).to_bytes(8, 'big', signed=True))


def genre(name):
    return name, entity_id('Genre', name)


def music_genre(name):
    return name, entity_id('MusicGenre', name)


def studio(name):
    return name, entity_id('Studio', name)


def person(name, kind):
    return name, kind, entity_id('Person', name)


def artist(name):
    return name, entity_id('MusicArtist', name)


def album(artist_name, album_name):
    return album_name, album_id(artist_name, album_name)


@dataclass(frozen=True)
class Row:
    key: str
    id: str
    path: str
    name: str
    kind: str
    media_type: str
    parent: str
    years: tuple = ()
    production_year: int | None = None
    premiere: str | None = None
    rating: float | None = None
    official_rating: str | None = None
    genres: tuple = ()
    tags: tuple = ()
    studios: tuple = ()
    people: tuple = ()
    artists: tuple = ()
    album_artists: tuple = ()
    albums: tuple = ()
    audio_languages: tuple = ()
    subtitle_languages: tuple = ()
    duration: float | None = None
    series: str | None = None
    season_number: int | None = None
    episode_number: int | None = None
    track: int | None = None
    disc: int | None = None
    has_trailer: bool = False
    has_theme_song: bool = False
    has_theme_video: bool = False
    has_special_feature: bool = False
    display: str | None = None


@dataclass(frozen=True)
class State:
    favorite: bool = False
    played: bool = False
    position: int = 0
    last_played: str | None = None


def video(key, path, duration, language, year, premiere, rating, official, genres, tags, studios,
          people, **extra):
    return Row(key, file_id(path), path, 'Catalog ' + key, 'Movie', 'Video', MOVIES,
               (year,), year, premiere, rating, official, tuple(genres), tuple(tags), tuple(studios),
               tuple(people), audio_languages=(language,), duration=duration,
               **extra)


def rows():
    alpha = video('Alpha', 'Catalog Alpha/Catalog Alpha.mp4', 1.0, 'eng', 2001, '2001-02-03T00:00:00Z',
                  8.5, 'PG', [genre('Drama'), genre('Mystery')], ['Ensemble', 'Award'],
                  [studio('North Studio')], [person('Ada Lane', 'Actor'), person('Dana North', 'Director')],
                  has_trailer=True, has_theme_song=True, has_theme_video=True, has_special_feature=True)
    beta = video('Beta', 'Catalog Beta.mp4', 1.4, 'spa', 2004, '2004-05-06T00:00:00Z',
                 6.5, 'PG-13', [genre('Drama')], ['Award'], [studio('North Studio')],
                 [person('Ada Lane', 'Actor'), person('Iris West', 'Writer')],
                 subtitle_languages=('eng',))
    cedar = video('Cedar', 'Catalog Cedar.mp4', 1.8, 'eng', 2001, '2001-08-09T00:00:00Z',
                  7.5, 'PG', [genre('Mystery')], ['Ensemble'], [studio('South Studio')],
                  [person('Sam Ray', 'Actor'), person('Dana North', 'Director')])
    delta = video('Delta', 'Catalog Delta.mp4', 2.2, 'spa', 2010, '2010-01-02T00:00:00Z',
                  4.5, 'R', [genre('Comedy')], ['Award'], [studio('South Studio')],
                  [person('Sam Ray', 'Actor'), person('Lee South', 'Director')],
                  subtitle_languages=('spa',))
    echo = video('Echo', 'Catalog Echo.mp4', 2.6, 'eng', 2015, '2015-07-04T00:00:00Z',
                 9.0, 'PG-13', [genre('Drama'), genre('Comedy')], ['Ensemble'],
                 [studio('North Studio')], [person('Ada Lane', 'Actor'), person('Lee South', 'Director')])
    foxtrot = video('Foxtrot', 'Catalog Foxtrot.mp4', 3.0, 'spa', 2018, None,
                    5.0, 'R', [genre('Mystery')], ['Finale'], [studio('South Studio')],
                    [person('Sam Ray', 'Actor'), person('Iris West', 'Writer')],
                    subtitle_languages=('eng',))
    series = Row('series', SERIES_ID, 'Program', 'Catalog Program', 'Series', 'Unknown', TV,
                 (2000,), 2000, '2000-01-01T00:00:00Z', 8.0, 'TV-14',
                 (genre('Drama'),), ('Ensemble',), (studio('North Studio'),),
                 (person('Ada Lane', 'Actor'), person('Dana North', 'Director')))
    season = Row('season', SEASON_ID, 'Program/Season 01', 'Catalog First Season', 'Season', 'Unknown',
                 SERIES_ID, (2002,), 2002, '2002-01-15T00:00:00Z', 7.2, 'TV-14',
                 (genre('Drama'),), ('Award',), (studio('North Studio'),),
                 (person('Ada Lane', 'Actor'), person('Dana North', 'Director')),
                 series=SERIES_ID, season_number=1)
    pilot = video('Pilot', 'Program/Season 01/S01E01 - Catalog Pilot.mp4', 3.4, 'eng', 2002,
                  '2002-03-04T00:00:00Z', 7.0, 'TV-PG', [genre('Drama')], ['Award'],
                  [studio('North Studio')], [person('Ada Lane', 'Actor'), person('Dana North', 'Director')],
                  subtitle_languages=('fra',), series=SERIES_ID, season_number=1, episode_number=1,
                  has_trailer=True)
    pilot = Row(**{**pilot.__dict__, 'kind': 'Episode', 'parent': SEASON_ID})
    finale = video('Finale', 'Program/Season 01/S01E02 - Catalog Finale.mp4', 3.8, 'spa', 2005,
                   '2005-03-04T00:00:00Z', 5.5, 'TV-14', [genre('Comedy')], ['Finale'],
                   [studio('South Studio')], [person('Sam Ray', 'Actor'), person('Lee South', 'Director')],
                   series=SERIES_ID, season_number=1, episode_number=2)
    finale = Row(**{**finale.__dict__, 'kind': 'Episode', 'parent': SEASON_ID})

    dream = music_genre('Dream Pop')
    jazz = music_genre('Jazz')
    north = artist('North Band')
    guest = artist('Guest Voice')
    south = artist('South Solo')
    first = album('North Band', 'First Lights')
    sounds = album('South Solo', 'South Sounds')

    def song(key, path, title, duration, language, year, song_artist, album_artist_name, album_ref,
             genre_ref, track, disc=1):
        return Row(key, file_id(path), path, title, 'Audio', 'Audio', MUSIC, (year,), year,
                   genres=(genre_ref,), artists=(song_artist,), album_artists=(album_artist_name,),
                   albums=(album_ref,), audio_languages=(language,), duration=duration,
                   track=track, disc=disc)

    amber = song('amber', 'Music/Catalog Amber Song.m4a', 'Catalog Amber Song', 0.8, 'eng', 2001,
                 north, north, first, dream, 1)
    beacon = song('beacon', 'Music/Catalog Beacon Song.m4a', 'Catalog Beacon Song', 1.2, 'spa', 2004,
                  guest, north, first, dream, 2, disc=2)
    cinder = song('cinder', 'Music/Catalog Cinder Song.m4a', 'Catalog Cinder Song', 1.6, 'eng', 2010,
                  south, south, sounds, jazz, 1)

    first_album = Row('album-first', first[1], '', 'First Lights', 'MusicAlbum', 'Unknown', MUSIC,
                      (2001, 2004), 2001, genres=(dream,), artists=(north, guest), album_artists=(north,),
                      albums=(first,), duration=2.0)
    south_album = Row('album-south', sounds[1], '', 'South Sounds', 'MusicAlbum', 'Unknown', MUSIC,
                      (2010,), 2010, genres=(jazz,), artists=(south,), album_artists=(south,),
                      albums=(sounds,), duration=1.6)
    north_artist = Row('artist-north', north[1], '', 'North Band', 'MusicArtist', 'Unknown', MUSIC,
                       (2001, 2004), genres=(dream,), artists=(north, guest), album_artists=(north,),
                       albums=(first,), duration=2.0)
    guest_artist = Row('artist-guest', guest[1], '', 'Guest Voice', 'MusicArtist', 'Unknown', MUSIC,
                       (2004,), genres=(dream,), artists=(guest,), album_artists=(north,),
                       albums=(first,), duration=1.2)
    south_artist = Row('artist-south', south[1], '', 'South Solo', 'MusicArtist', 'Unknown', MUSIC,
                       (2010,), genres=(jazz,), artists=(south,), album_artists=(south,),
                       albums=(sounds,), duration=1.6)
    dream_genre = Row('genre-dream', dream[1], '', 'Dream Pop', 'MusicGenre', 'Unknown', MUSIC,
                      (2001, 2004), genres=(dream,), artists=(north, guest), album_artists=(north,),
                      albums=(first,), duration=2.0)
    jazz_genre = Row('genre-jazz', jazz[1], '', 'Jazz', 'MusicGenre', 'Unknown', MUSIC,
                     (2010,), genres=(jazz,), artists=(south,), album_artists=(south,),
                     albums=(sounds,), duration=1.6)
    physical = [alpha, beta, cedar, delta, echo, foxtrot, series, season, pilot, finale,
                amber, beacon, cinder]
    virtual = [first_album, south_album, north_artist, guest_artist, south_artist, dream_genre, jazz_genre]
    trailer = Row('trailer', file_id('Catalog Alpha/Catalog Alpha-trailer.mp4'),
                  'Catalog Alpha/Catalog Alpha-trailer.mp4', 'Catalog Alpha-trailer', 'Trailer', 'Video', MOVIES,
                  audio_languages=('eng',), duration=1.0, display='Trailer')
    pilot_trailer = Row('pilot-trailer', file_id('Program/Season 01/S01E01 - Catalog Pilot-trailer.mp4'),
                        'Program/Season 01/S01E01 - Catalog Pilot-trailer.mp4', 'S01E01 - Catalog Pilot-trailer',
                        'Trailer', 'Video', SEASON_ID, audio_languages=('eng',), duration=1.0,
                        series=SERIES_ID, season_number=1, display='Trailer')
    return physical, virtual, [trailer, pilot_trailer]


PHYSICAL, VIRTUAL, TRAILERS = rows()
BY_KEY = {row.key: row for row in PHYSICAL}


def base_states():
    return {
        'Alpha': State(favorite=True, position=4_000_000),
        'Beta': State(favorite=True, played=True, last_played='2026-01-03T00:00:00Z'),
        'Cedar': State(position=7_000_000),
        'Delta': State(played=True, last_played='2026-02-04T00:00:00Z'),
        'amber': State(favorite=True, position=3_000_000),
        'beacon': State(played=True, last_played='2026-03-05T00:00:00Z'),
    }


STATES = base_states()


def xml_escape(value):
    return str(value).replace('&', '&amp;').replace('<', '&lt;').replace('>', '&gt;')


def write_nfo(path, row):
    root = {'Movie': 'movie', 'Episode': 'episodedetails', 'Series': 'tvshow', 'Season': 'season'}[row.kind]
    parts = [f'<{root}><title>{xml_escape(row.name)}</title><year>{row.years[0]}</year>',
             f'<rating>{row.rating}</rating>',
             f'<mpaa>{xml_escape(row.official_rating)}</mpaa>']
    if row.premiere:
        parts.insert(1, f'<premiered>{row.premiere[:10]}</premiered>')
    parts.extend(f'<genre>{xml_escape(name)}</genre>' for name, _ in row.genres)
    parts.extend(f'<tag>{xml_escape(name)}</tag>' for name in row.tags)
    parts.extend(f'<studio>{xml_escape(name)}</studio>' for name, _ in row.studios)
    for name, kind, _ in row.people:
        if kind == 'Actor':
            parts.append(f'<actor><name>{xml_escape(name)}</name></actor>')
        elif kind == 'Director':
            parts.append(f'<director>{xml_escape(name)}</director>')
        else:
            parts.append(f'<writer>{xml_escape(name)}</writer>')
    parts.append(f'</{root}>')
    path.write_text(''.join(parts))


def generate_media(directory):
    media = directory / 'media'
    media.mkdir()
    videos = [row for row in PHYSICAL if row.kind in ('Movie', 'Episode')]
    for row in videos:
        path = media / row.path
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi',
                        '-i', 'testsrc2=size=160x90:rate=12', '-f', 'lavfi', '-i', 'sine=frequency=440',
                        '-t', str(row.duration), '-c:v', 'libx264', '-preset', 'ultrafast',
                        '-pix_fmt', 'yuv420p', '-c:a', 'aac', '-metadata:s:a:0',
                        'language=' + row.audio_languages[0], str(path)], check=True)
    for row in PHYSICAL:
        if row.kind in ('Movie', 'Episode'):
            write_nfo((media / row.path).with_suffix('.nfo'), row)
    write_nfo(media / 'Program/tvshow.nfo', BY_KEY['series'])
    write_nfo(media / 'Program/Season 01/season.nfo', BY_KEY['season'])

    for row in [BY_KEY['amber'], BY_KEY['beacon'], BY_KEY['cinder']]:
        path = media / row.path
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440',
                        '-t', str(row.duration), '-c:a', 'aac', '-metadata', 'title=' + row.name,
                        '-metadata', 'artist=' + row.artists[0][0],
                        '-metadata', 'album_artist=' + row.album_artists[0][0],
                        '-metadata', 'album=' + row.albums[0][0],
                        '-metadata', 'genre=' + row.genres[0][0],
                        '-metadata', 'date=' + str(row.years[0]), '-metadata', 'track=' + str(row.track),
                        '-metadata', 'disc=' + str(row.disc), '-metadata:s:a:0', 'language=' + row.audio_languages[0],
                        str(path)], check=True)

    subtitles = [
        'Catalog Beta.eng.srt',
        'Catalog Delta.spa.srt',
        'Catalog Foxtrot.eng.srt',
        'Program/Season 01/S01E01 - Catalog Pilot.fra.srt',
    ]
    for sidecar in subtitles:
        target = media / sidecar
        target.write_text('1\n00:00:00,100 --> 00:00:00,800\nText\n')

    alpha = media / BY_KEY['Alpha'].path
    for extra in ['Catalog Alpha/Catalog Alpha-trailer.mp4', 'Catalog Alpha/backdrops/Loop.mp4',
                  'Catalog Alpha/extras/Behind.mp4']:
        path = media / extra
        path.parent.mkdir(parents=True, exist_ok=True)
        path.hardlink_to(alpha)
    theme = media / 'Catalog Alpha/theme.m4a'
    theme.hardlink_to(media / BY_KEY['amber'].path)
    pilot_trailer = media / 'Program/Season 01/S01E01 - Catalog Pilot-trailer.mp4'
    pilot_trailer.hardlink_to(media / BY_KEY['Pilot'].path)


def search_key(title):
    key = ''
    separator = False
    for letter in unicodedata.normalize('NFD', title):
        if unicodedata.combining(letter):
            continue
        if letter.isalnum():
            if separator and key:
                key += ' '
            key += letter.lower()
            separator = False
        else:
            separator = True
    return key


def sort_name(name):
    key = search_key(name)
    for prefix in ('the ', 'an ', 'a '):
        if key.startswith(prefix):
            return key[len(prefix):]
    return key


def split_values(params, key, *separators):
    found = []
    for name, value in params:
        if name.lower() != key.lower():
            continue
        pieces = [str(value)]
        for separator in separators:
            pieces = [piece for text in pieces for piece in text.split(separator)]
        found.extend(piece.strip() for piece in pieces if piece.strip())
    return found


def scalar(params, key, default=''):
    values = [str(value) for name, value in params if name.lower() == key.lower()]
    return values[-1] if values else default


def any_ci(values, wanted):
    return any(value.lower() == wanted.lower() for value in values)


def overlap_ci(values, wanted):
    return any(any_ci(values, item) for item in wanted)


def ref_names(refs):
    return [name for name, *_ in refs]


def ref_ids(refs):
    return [ref[-1] for ref in refs]


def facet_match(refs, names, ids):
    return ((not names or overlap_ci(ref_names(refs), names))
            and (not ids or overlap_ci(ref_ids(refs), ids)))


def normalized_id(value):
    return value.replace('-', '').lower()


def state_for(row):
    return STATES.get(row.key, State())


def family(row):
    members = [row]
    for candidate in PHYSICAL:
        if candidate.parent == row.id:
            members.extend(family(candidate))
    return members


def episode_leaves(row):
    return [member for member in family(row) if member.kind == 'Episode']


def played(row):
    state = state_for(row)
    if row.kind not in ('Series', 'Season'):
        return state.played
    episodes = episode_leaves(row)
    return bool(episodes) and all(state_for(episode).played for episode in episodes)


def resumable(row):
    state = state_for(row)
    if row.kind not in ('Series', 'Season'):
        return state.position > 0
    episodes = episode_leaves(row)
    return (any(state_for(episode).position > 0 for episode in episodes)
            or (any(state_for(episode).played for episode in episodes)
                and any(not state_for(episode).played for episode in episodes)))


def in_parent(row, parent, recursive):
    parent = normalized_id(parent)
    if parent == MOVIES:
        return row.parent == MOVIES
    if parent == MUSIC:
        return row.parent == MUSIC
    if parent == TV:
        return row.kind in ('Series', 'Season', 'Episode') if recursive else row.parent == TV
    if parent == SERIES_ID:
        return row.parent == SERIES_ID or recursive and row.series == SERIES_ID
    if parent == SEASON_ID:
        return row.parent == SEASON_ID
    music_ids = set(ref_ids(row.artists) + ref_ids(row.album_artists) + ref_ids(row.albums)
                    + ref_ids(row.genres))
    return parent in music_ids


def filter_rows(params):
    include = split_values(params, 'includeItemTypes', ',')
    exclude = split_values(params, 'excludeItemTypes', ',')
    ids = [normalized_id(value) for value in split_values(params, 'ids', ',', '|')]
    search = scalar(params, 'searchTerm')
    universe = list(PHYSICAL)
    if ids or any_ci(include, 'Trailer'):
        universe += TRAILERS
    group_kinds = ('MusicArtist', 'MusicAlbum', 'MusicGenre')
    if any(any_ci(include, kind) for kind in group_kinds) or (not include and (ids or search)):
        universe += VIRTUAL

    rows = []
    genres = split_values(params, 'genres', '|')
    genre_ids = split_values(params, 'genreIds', ',', '|')
    tags = split_values(params, 'tags', '|')
    studios = split_values(params, 'studios', '|')
    studio_ids = split_values(params, 'studioIds', ',', '|')
    years = split_values(params, 'years', ',')
    ratings = split_values(params, 'officialRatings', '|')
    people = split_values(params, 'person', '|')
    people_ids = split_values(params, 'personIds', ',', '|')
    people_types = split_values(params, 'personTypes', ',')
    excluded_people_types = split_values(params, 'excludePersonTypes', ',')
    artists = split_values(params, 'artists', '|')
    artist_ids = split_values(params, 'artistIds', ',', '|')
    contributing_ids = split_values(params, 'contributingArtistIds', ',', '|')
    album_artist_ids = split_values(params, 'albumArtistIds', ',', '|')
    albums = split_values(params, 'albums', '|')
    album_ids = split_values(params, 'albumIds', ',', '|')
    excluded_artist_ids = split_values(params, 'excludeArtistIds', ',', '|')
    media_types = split_values(params, 'mediaTypes', ',')
    subtitle_languages = split_values(params, 'subtitleLanguages', ',')
    audio_languages = split_values(params, 'audioLanguages', ',')
    excluded_ids = [normalized_id(value) for value in split_values(params, 'excludeItemIds', ',', '|')]
    flags = split_values(params, 'filters', ',')
    parent = scalar(params, 'parentId')
    recursive = scalar(params, 'recursive').lower() == 'true'
    starts_or_greater = scalar(params, 'nameStartsWithOrGreater').lower()
    less_than = scalar(params, 'nameLessThan').lower()
    starts = scalar(params, 'nameStartsWith').lower()
    has_subtitles = scalar(params, 'hasSubtitles')
    if subtitle_languages and has_subtitles.lower() == 'false':
        subtitle_languages = []

    for row in universe:
        if include and not overlap_ci([row.kind], include):
            continue
        if overlap_ci([row.kind], exclude):
            continue
        if media_types and not overlap_ci([row.media_type], media_types):
            continue
        if ids and row.id not in ids:
            continue
        if row.id in excluded_ids:
            continue
        if parent and not in_parent(row, parent, recursive):
            continue
        if genres or genre_ids:
            if not facet_match(row.genres, genres, genre_ids):
                continue
        if tags and not overlap_ci(list(row.tags), tags):
            continue
        if studios or studio_ids:
            if not facet_match(row.studios, studios, studio_ids):
                continue
        if years and not any(str(year) in years for year in row.years):
            continue
        if ratings and not any(member.official_rating is not None and any_ci(ratings, member.official_rating)
                               for member in family(row)):
            continue
        if people or people_ids:
            def matching_person():
                for name, kind, entity in row.people:
                    if people and not any_ci(people, name):
                        continue
                    if people_ids and not any_ci(people_ids, entity):
                        continue
                    if people_types and not any_ci(people_types, kind):
                        continue
                    if excluded_people_types and any_ci(excluded_people_types, kind):
                        continue
                    return True
                return False
            if not matching_person():
                continue
        song_artist_names = ref_names(row.artists) + ref_names(row.album_artists)
        song_artist_ids = ref_ids(row.artists) + ref_ids(row.album_artists)
        if artists and not overlap_ci(song_artist_names, artists):
            continue
        if artist_ids and not overlap_ci(song_artist_ids, artist_ids):
            continue
        if contributing_ids and (not overlap_ci(ref_ids(row.artists), contributing_ids)
                                 or overlap_ci(ref_ids(row.album_artists), contributing_ids)):
            continue
        if album_artist_ids and not overlap_ci(ref_ids(row.album_artists), album_artist_ids):
            continue
        if albums and not overlap_ci(ref_names(row.albums), albums):
            continue
        if album_ids and not overlap_ci(ref_ids(row.albums), album_ids):
            continue
        if excluded_artist_ids and (any_ci(excluded_artist_ids, row.id)
                                    or overlap_ci(song_artist_ids, excluded_artist_ids)):
            continue
        members = family(row)
        if subtitle_languages and not any(overlap_ci(list(member.subtitle_languages), subtitle_languages)
                                          for member in members):
            continue
        if audio_languages and not any(overlap_ci(list(member.audio_languages), audio_languages)
                                       for member in members):
            continue
        extra_mismatch = False
        for key, present in [('hasSubtitles', any(bool(member.subtitle_languages) for member in members)),
                             ('hasTrailer', any(member.has_trailer for member in members)),
                             ('hasThemeSong', any(member.has_theme_song for member in members)),
                             ('hasThemeVideo', any(member.has_theme_video for member in members)),
                             ('hasSpecialFeature', any(member.has_special_feature for member in members))]:
            wanted = scalar(params, key)
            extra_mismatch |= bool(wanted) and (wanted.lower() == 'true') != present
        if extra_mismatch:
            continue
        state = state_for(row)
        is_favorite = scalar(params, 'isFavorite')
        if is_favorite and (is_favorite.lower() == 'true') != state.favorite:
            continue
        is_played = scalar(params, 'isPlayed')
        if is_played and (is_played.lower() == 'true') != played(row):
            continue
        if any_ci(flags, 'IsFavorite') and not state.favorite:
            continue
        if any_ci(flags, 'IsPlayed') and not played(row):
            continue
        if any_ci(flags, 'IsUnplayed') and played(row):
            continue
        if any_ci(flags, 'IsResumable') and not resumable(row):
            continue
        if search:
            key = search_key(search)
            joined = search_key(row.name.replace('-', '').replace("'", '').replace('’', ''))
            if key not in search_key(row.name) and key not in joined:
                continue
        # Jellyfin 12.4 cuts the alphabet by sort name.
        lowered = sort_value(row, 'SortName').lower()
        if starts_or_greater and lowered < starts_or_greater:
            continue
        if less_than and not lowered < less_than:
            continue
        if starts and not lowered.startswith(starts):
            continue
        rows.append(row)
    return rows


def compare_none(left, right, descending):
    if left is None and right is None:
        return 0
    if left is None:
        return 1 if descending else -1
    if right is None:
        return -1 if descending else 1
    return (left > right) - (left < right) if not descending else (right > left) - (right < left)


def sort_value(row, sort_by):
    if sort_by == 'ProductionYear':
        return row.production_year
    if sort_by == 'PremiereDate':
        return row.premiere or (f'{row.production_year:04}-01-01T00:00:00Z' if row.production_year else None)
    if sort_by == 'CommunityRating':
        return row.rating
    if sort_by == 'Runtime':
        return row.duration
    if sort_by == 'DatePlayed':
        return state_for(row).last_played
    if sort_by == 'Artist':
        return row.artists[0][0].lower() if row.artists else None
    if sort_by == 'AlbumArtist':
        return row.album_artists[0][0].lower() if row.album_artists else None
    if sort_by == 'Album':
        return row.albums[0][0] if row.albums else None
    if sort_by == 'IndexNumber':
        return row.episode_number if row.kind == 'Episode' else row.track
    if sort_by == 'ParentIndexNumber':
        return row.season_number if row.kind == 'Episode' else row.disc
    # Jellyfin 12.4 sorts these by their numbers first, then by the name as it is written.
    if row.kind == 'Audio':
        numbers = [f'{number:04} - ' for number in (row.disc, row.track) if number is not None]
        return ''.join(numbers) + row.name
    if row.kind == 'Season':
        return f'{row.season_number:04}'
    if row.kind == 'Episode':
        return f'{row.season_number:03} - {row.episode_number:04} - {row.name}'
    return sort_name(row.name)


def ordered_rows(rows, params):
    sort_keys = split_values(params, 'sortBy', ',') or ['SortName']
    orders = split_values(params, 'sortOrder', ',')
    search = scalar(params, 'searchTerm')
    search = search_key(search) if search else ''

    def descending(index):
        if index < len(orders):
            return orders[index].lower() == 'descending'
        return bool(orders) and orders[0].lower() == 'descending'

    def compare(left, right):
        if search:
            left_prefix = int(not (search_key(left.name).startswith(search)))
            right_prefix = int(not (search_key(right.name).startswith(search)))
            if left_prefix != right_prefix:
                return left_prefix - right_prefix
        for index, sort_by in enumerate(sort_keys):
            result = compare_none(sort_value(left, sort_by), sort_value(right, sort_by), descending(index))
            if result:
                return result
        if sort_keys[0] == 'SortName':
            result = (left.name.lower() > right.name.lower()) - (left.name.lower() < right.name.lower())
            if result:
                return result
        # Jellyfin 12.4 breaks the ties of the other orders by the sort name.
        elif 'Name' not in sort_keys and 'SortName' not in sort_keys:
            result = compare_none(sort_value(left, 'SortName'), sort_value(right, 'SortName'), False)
            if result:
                return result
        return (left.id > right.id) - (left.id < right.id)

    return sorted(rows, key=cmp_to_key(compare))


def expected_page(params):
    rows = ordered_rows(filter_rows(params), params)
    start = int(scalar(params, 'startIndex', '0'))
    limit_text = scalar(params, 'limit')
    explicit_limit = int(limit_text) if limit_text else None
    limit = min(explicit_limit if explicit_limit is not None else 100, 500)
    end = None
    include = split_values(params, 'includeItemTypes', ',')
    if (explicit_limit and scalar(params, 'searchTerm') and len(include) == 1
            and include[0].lower() == 'movie'):
        end = explicit_limit * 3
    page_limit = limit if end is None else max(0, min(limit, end - start))
    total = len(rows) if end is None else min(len(rows), end)
    if scalar(params, 'enableTotalRecordCount').lower() == 'false':
        total = 0
    return [row.id for row in rows[start:start + page_limit]], total, start


def names(ids):
    catalog = {row.id: row.display or row.name for row in [*PHYSICAL, *VIRTUAL, *TRAILERS]}
    return [catalog.get(item, item) for item in ids]


def check_page(check, address, token, label, params, mismatches):
    query = urlencode(params)
    try:
        page = check.request(address, '/Items?' + query, token)
    except AssertionError as error:
        mismatches.append(f'{label}: /Items?{query}: valid request failed: {error}')
        return
    expected_ids, expected_total, expected_start = expected_page(params)
    actual_ids = [item['Id'] for item in page['Items']]
    actual = (page['StartIndex'], page['TotalRecordCount'], actual_ids)
    expected = (expected_start, expected_total, expected_ids)
    if actual != expected:
        mismatches.append(
            f'{label}: /Items?{query}: expected start/total/ids {expected_start}/{expected_total}/'
            f'{names(expected_ids)}, got {page["StartIndex"]}/{page["TotalRecordCount"]}/{names(actual_ids)}')


PAGE_SHAPES = [
    (('startIndex', 0), ('limit', 2)),
    (('startIndex', 1), ('limit', 2)),
    (('startIndex', 2), ('limit', 2)),
    (('startIndex', 5), ('limit', 2)),
    (('startIndex', 0), ('limit', 0)),
    (('startIndex', 20), ('limit', 2)),
]


def verify_matrix(check, address, token, label, params, mismatches,
                  sorts=('SortName',), pages=PAGE_SHAPES):
    for sort_by in sorts:
        for order in ('Ascending', 'Descending'):
            for page in pages:
                check_page(check, address, token, label,
                           [*params, ('sortBy', sort_by), ('sortOrder', order), *page], mismatches)


def merge(*parts):
    return [pair for part in parts for pair in part[1]]


def user_data_update(state):
    update = {'IsFavorite': state.favorite, 'Played': state.played,
              'PlaybackPositionTicks': state.position}
    if state.played:
        update['PlayCount'] = 1
    if state.last_played:
        update['LastPlayedDate'] = state.last_played
    return update


def run(check, directory):
    STATES.clear()
    STATES.update(base_states())
    generate_media(directory)
    password = secrets.token_urlsafe()
    mismatches = []
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        for key, state in STATES.items():
            update = user_data_update(state)
            check.request(address, f'/UserItems/{BY_KEY[key].id}/UserData', token, data=update)

        baseline = check.request(address, '/Items?recursive=true&limit=500&sortBy=SortName', token)
        expected = [row.id for row in ordered_rows(PHYSICAL, [])]
        actual = [row['Id'] for row in baseline['Items']]
        assert actual == expected, (names(actual), names(expected))

        ada = entity_id('Person', 'Ada Lane')
        drama = entity_id('Genre', 'Drama')
        north_studio = entity_id('Studio', 'North Studio')
        components = [
            ('movie', (('includeItemTypes', 'Movie'),)),
            ('drama', (('genres', 'Drama'),)),
            ('award-tag', (('tags', 'Award'),)),
            ('north-studio', (('studios', 'North Studio'),)),
            ('year-2001', (('years', '2001'),)),
            ('pg-rating', (('officialRatings', 'PG'),)),
            ('ada-actor', (('person', 'Ada Lane'), ('personTypes', 'Actor'))),
            ('favorite', (('isFavorite', 'true'),)),
            ('unplayed', (('filters', 'IsUnplayed'),)),
            ('eng-subtitles', (('subtitleLanguages', 'eng'),)),
        ]
        cases = [(name, list(params)) for name, params in components]
        for index, left in enumerate(components):
            for right in components[index + 1:]:
                cases.append((left[0] + '+' + right[0], merge(left, right)))
        for label, params in cases:
            verify_matrix(check, address, token, 'pairwise-' + label, params, mismatches,
                          sorts=('SortName', 'ProductionYear'))

        beta = BY_KEY['Beta'].id
        echo = BY_KEY['Echo'].id
        first_album = next(row for row in VIRTUAL if row.key == 'album-first')
        guest = entity_id('MusicArtist', 'Guest Voice')
        north_artist = entity_id('MusicArtist', 'North Band')
        targeted = [
            # Without filters a non-recursive /Items lists the root views, as in Jellyfin 12.4.
            ('all', [('recursive', 'true')]),
            ('audio-type', [('includeItemTypes', 'Audio')]),
            ('episode-type', [('includeItemTypes', 'Episode')]),
            ('series-season-types', [('includeItemTypes', 'Series,Season')]),
            ('unknown-media', [('mediaTypes', 'Unknown')]),
            ('exclude-audio', [('excludeItemTypes', 'Audio')]),
            ('repeated-types', [('includeItemTypes', 'Movie'), ('includeItemTypes', 'Episode')]),
            ('selected-ids', [('ids', beta + ',' + echo)]),
            ('dashed-id', [('ids', str(UUID(beta)))]),
            ('excluded-id', [('excludeItemIds', beta)]),
            ('search', [('searchTerm', 'catalog')]),
            ('movie-search', [('searchTerm', 'catalog'), ('includeItemTypes', 'Movie')]),
            ('name-range', [('nameStartsWithOrGreater', 'Catalog Bz'), ('nameLessThan', 'Catalog Ez')]),
            ('name-prefix', [('nameStartsWith', 'Catalog C')]),
            ('years-multiple', [('years', '2001,2004')]),
            ('genres-multiple', [('genres', 'Drama|Mystery')]),
            ('genres-repeated', [('genres', 'Comedy'), ('genres', 'Drama')]),
            ('genre-id', [('genreIds', drama)]),
            ('ratings-multiple', [('officialRatings', 'PG|PG-13')]),
            ('tv-rating-descendant', [('officialRatings', 'TV-PG'), ('parentId', TV), ('recursive', 'true')]),
            ('person-id', [('personIds', ada)]),
            ('person-wrong-type', [('person', 'Ada Lane'), ('personTypes', 'Director')]),
            ('studio-id', [('studioIds', north_studio)]),
            ('tags-multiple', [('tags', 'Award|Ensemble')]),
            ('has-subtitles', [('hasSubtitles', 'true')]),
            ('no-subtitles', [('hasSubtitles', 'false'), ('includeItemTypes', 'Movie')]),
            ('no-subtitles-language', [('hasSubtitles', 'false'), ('subtitleLanguages', 'eng'),
                                        ('includeItemTypes', 'Movie')]),
            ('subtitle-multiple', [('subtitleLanguages', 'eng,spa')]),
            ('subtitle-descendant', [('subtitleLanguages', 'fra')]),
            ('audio-eng', [('audioLanguages', 'eng')]),
            ('song-audio-spa', [('audioLanguages', 'spa'), ('includeItemTypes', 'Audio')]),
            ('has-trailer', [('hasTrailer', 'true')]),
            ('no-trailer-movies', [('hasTrailer', 'false'), ('includeItemTypes', 'Movie')]),
            ('has-theme-song', [('hasThemeSong', 'true')]),
            ('has-theme-video', [('hasThemeVideo', 'true')]),
            ('has-special-feature', [('hasSpecialFeature', 'true')]),
            ('played', [('isPlayed', 'true')]),
            ('not-played', [('isPlayed', 'false'), ('includeItemTypes', 'Movie')]),
            ('not-favorite', [('isFavorite', 'false'), ('includeItemTypes', 'Movie')]),
            ('filter-played', [('filters', 'IsPlayed')]),
            ('filter-resumable', [('filters', 'IsResumable')]),
            ('filter-favorite-unplayed', [('filters', 'IsFavorite,IsUnplayed')]),
            ('parent-movies', [('parentId', MOVIES)]),
            ('parent-music', [('parentId', MUSIC)]),
            ('parent-tv', [('parentId', TV)]),
            ('parent-tv-recursive', [('parentId', TV), ('recursive', 'true')]),
            ('parent-series', [('parentId', SERIES_ID)]),
            ('parent-series-recursive', [('parentId', SERIES_ID), ('recursive', 'true')]),
            ('parent-season', [('parentId', SEASON_ID)]),
            ('parent-album', [('parentId', first_album.id), ('includeItemTypes', 'Audio')]),
            ('artist-name', [('artists', 'North Band')]),
            ('artist-id', [('artistIds', north_artist)]),
            ('contributing-artist', [('contributingArtistIds', guest)]),
            ('contributing-album-artist', [('contributingArtistIds', north_artist), ('includeItemTypes', 'Audio')]),
            ('album-artist', [('albumArtistIds', north_artist)]),
            ('album-name', [('albums', 'First Lights')]),
            ('album-id', [('albumIds', first_album.id)]),
            ('exclude-artist', [('excludeArtistIds', guest), ('includeItemTypes', 'Audio')]),
            ('music-genre', [('genres', 'Dream Pop'), ('includeItemTypes', 'Audio')]),
            ('music-year', [('years', '2004'), ('includeItemTypes', 'Audio')]),
            ('virtual-albums', [('includeItemTypes', 'MusicAlbum')]),
            ('virtual-artist-guest', [('includeItemTypes', 'MusicArtist'), ('artistIds', guest)]),
            ('virtual-genre', [('includeItemTypes', 'MusicGenre'), ('genres', 'Dream Pop')]),
            ('virtual-album-id', [('ids', first_album.id)]),
            ('trailer-type', [('includeItemTypes', 'Trailer')]),
            ('no-total-count', [('includeItemTypes', 'Movie'), ('enableTotalRecordCount', 'false')]),
        ]
        for label, params in targeted:
            pages = PAGE_SHAPES if label == 'movie-search' else PAGE_SHAPES[:2]
            verify_matrix(check, address, token, 'targeted-' + label, params, mismatches, pages=pages)

        ordering_cases = [
            ('premiere-video', [('mediaTypes', 'Video')], 'PremiereDate'),
            ('runtime-video', [('mediaTypes', 'Video')], 'Runtime'),
            ('rating-video', [('mediaTypes', 'Video')], 'CommunityRating'),
            ('artist-audio', [('includeItemTypes', 'Audio')], 'Artist'),
            ('album-artist-audio', [('includeItemTypes', 'Audio')], 'AlbumArtist'),
            ('album-audio', [('includeItemTypes', 'Audio')], 'Album'),
            ('index-audio', [('includeItemTypes', 'Audio')], 'IndexNumber'),
            ('parent-index-audio', [('includeItemTypes', 'Audio')], 'ParentIndexNumber'),
            ('date-played', [('filters', 'IsPlayed')], 'DatePlayed'),
        ]
        short_pages = PAGE_SHAPES[:2]
        for label, params, sort_by in ordering_cases:
            verify_matrix(check, address, token, 'ordered-' + label, params, mismatches,
                          sorts=(sort_by,), pages=short_pages)

        for order in ('Descending,Ascending', 'Ascending,Descending'):
            for page in short_pages:
                check_page(check, address, token, 'ordered-multiple-keys',
                           [('includeItemTypes', 'Movie'), ('sortBy', 'ProductionYear,SortName'),
                            ('sortOrder', order), *page], mismatches)

        check_page(check, address, token, 'default-query', [('includeItemTypes', 'Movie')], mismatches)

        episode_updates = {
            'Pilot': {'Played': True, 'PlayCount': 1, 'LastPlayedDate': '2026-04-06T00:00:00Z'},
            'Finale': {'Played': True, 'PlayCount': 1, 'LastPlayedDate': '2026-05-07T00:00:00Z'},
        }
        for key, update in episode_updates.items():
            check.request(address, f'/UserItems/{BY_KEY[key].id}/UserData', token, data=update)
            STATES[key] = State(played=True, last_played=update['LastPlayedDate'])
        tv_scope = [('parentId', TV), ('recursive', 'true')]
        verify_matrix(check, address, token, 'folder-played', [('isPlayed', 'true'), *tv_scope],
                      mismatches, pages=PAGE_SHAPES[:1])
        verify_matrix(check, address, token, 'folder-unplayed-empty', [('filters', 'IsUnplayed'), *tv_scope],
                      mismatches, pages=PAGE_SHAPES[:1])

        check.request(address, f'/UserItems/{BY_KEY["Finale"].id}/UserData', token,
                      data={'Played': False, 'PlaybackPositionTicks': 2_000_000})
        STATES['Finale'] = State(position=2_000_000, last_played='2026-05-07T00:00:00Z')
        verify_matrix(check, address, token, 'folder-resumable', [('filters', 'IsResumable'), *tv_scope],
                      mismatches, pages=PAGE_SHAPES[:1])

    if mismatches:
        shown = mismatches[:100]
        suffix = f'\n... {len(mismatches) - len(shown)} more mismatches' if len(mismatches) > len(shown) else ''
        raise AssertionError(f'{len(mismatches)} valid-input catalog mismatches:\n' + '\n'.join(shown) + suffix)
    print('PASS: valid catalog filter combinations, deterministic ordering, pagination and totals')
