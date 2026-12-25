"""Check tagged music browsing, filters, search, playback, years, artwork and instant mixes."""
import http.client
import json
from contextlib import closing
import secrets
import subprocess
import sys
import time
from urllib.parse import quote, urlencode

from check_client_flows import WebSocket


def run(check, directory):
    media = directory / 'media'
    movie, source = check.fixture(media)
    film = media / 'Film'
    film.mkdir()
    movie.rename(film / 'Film.mp4')
    (film / 'Film.nfo').write_text('<movie><year>2004</year><genre>Drama</genre></movie>')

    def track(filename, title, artist, album, album_artist, number, year=2021):
        path = media / filename
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(source), '-c', 'copy',
                        '-metadata', 'title=' + title, '-metadata', 'artist=' + artist,
                        '-metadata', 'album=' + album, '-metadata', 'album_artist=' + album_artist,
                        '-metadata', 'genre=Dream Pop', '-metadata', f'date={year}',
                        '-metadata', 'disc=1', '-metadata', f'track={number}', str(path)], check=True)
        return path

    track('One/a.flac', 'Dawn', 'Blue Sky', 'Light', 'Blue Sky', 1)
    track('One/b.flac', 'Noon', 'Guest', 'Light', 'Blue Sky', 2)
    dusk = track('Two/c.flac', 'Dusk', 'Cloud', 'Shade', 'Cloud', 1)
    track('Film/theme.flac', 'Credits', 'Composer', 'Score', 'Composer', 1, 1999)
    source.unlink()

    def picture(path):
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'color=red:s=64x96',
                        '-frames:v', '1', '-threads', '1', '-y', str(path)], check=True)

    for entity in ['Artists/Blue Sky', 'MusicGenres/Dream Pop', 'Genres/Drama']:
        picture(media / '.jelly' / entity / 'folder.png')

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        def items(path, kind):
            page = get(path)
            rows = page['Items']
            assert page['StartIndex'] == 0 and page['TotalRecordCount'] == len(rows), path
            assert all(row['Type'] == kind for row in rows), path
            ids = {row['Name']: row['Id'] for row in rows}
            assert len(ids) == len(set(ids.values())) == len(rows), (path, ids)
            return ids

        film_id, = items('/Items?includeItemTypes=Movie', 'Movie').values()
        theme, = get(f'/Items/{film_id}/ThemeSongs')['Items']
        assert theme['ExtraType'] == 'ThemeSong'
        for route in ('/Artists', '/Artists/AlbumArtists'):
            assert get(route + '?minCommunityRating=10') == get(route)
            page = get(route + '?enableTotalRecordCount=false')
            assert page['Items'] == get(route)['Items'] and page['TotalRecordCount'] == 0
        artists = items('/Artists', 'MusicArtist')
        assert set(artists) == {'Blue Sky', 'Guest', 'Cloud'}, artists
        assert items('/Artists/AlbumArtists', 'MusicArtist') == {
            name: artists[name] for name in ['Blue Sky', 'Cloud']}
        assert items('/Items?includeItemTypes=MusicArtist', 'MusicArtist') == artists
        assert not get('/Items?includeItemTypes=MusicArtist&minCommunityRating=10')['Items']
        # The bare /MusicGenres route is an extension outside the 12.4 contract.
        def genres(query):
            with closing(http.client.HTTPConnection(address, timeout=10)) as client:
                client.request('GET', '/MusicGenres' + query, headers={'X-Emby-Token': token})
                response = client.getresponse()
                assert response.status == 200
                return json.load(response)['Items']

        assert genres('?minCommunityRating=10') == genres('')
        artist = get('/Artists/Blue%20Sky')
        assert artist['Type'] == 'MusicArtist' and artist['Id'] == artists['Blue Sky']
        albums = items('/Items?includeItemTypes=MusicAlbum', 'MusicAlbum')
        assert set(albums) == {'Light', 'Shade'}, albums
        album = albums['Light']
        songs = items('/Items?includeItemTypes=Audio', 'Audio')
        assert set(songs) == {'Dawn', 'Noon', 'Dusk'}, songs
        children = f'/Items?parentId={album}&includeItemTypes=Audio'
        # Jellyfin Web asks for theme media and containing collections on album and artist pages.
        for group in [album, artists['Blue Sky']]:
            assert get(f'/Items/{group}/ThemeMedia?inheritFromParent=true')['ThemeSongsResult']['Items'] == []
            assert get(f'/Items/{group}/Collections')['Items'] == []
        light = {name: songs[name] for name in ['Dawn', 'Noon']}
        assert items(children, 'Audio') == light
        assert theme['Id'] not in songs.values()
        song = get('/Items/' + songs['Noon'])
        assert song['Album'] == 'Light' and song['AlbumId'] == album
        assert song['Artists'] == ['Guest'] and song['AlbumArtist'] == 'Blue Sky'
        assert song['ArtistItems'][0]['Id'] == artists['Guest']
        assert song['AlbumArtists'][0]['Id'] == artists['Blue Sky']
        assert song['IndexNumber'] == 2 and song['ParentIndexNumber'] == 1
        assert song['ProductionYear'] == 2021 and song['Genres'] == ['Dream Pop']
        assert song['UserData']['Key'] == 'Blue Sky-Light-0001-0002Noon'
        # An album credits everyone who performs on it, and an undated song is of the year one.
        light_album = get('/Items/' + album)
        assert light_album['Artists'] == ['Blue Sky', 'Guest'] and light_album['AlbumArtist'] == 'Blue Sky'
        assert [row['Id'] for row in light_album['ArtistItems']] == [artists['Blue Sky'], artists['Guest']]
        assert light_album['UserData']['Key'] == 'Blue Sky-Light'
        genre = get('/MusicGenres/Dream%20Pop')
        assert genre['Type'] == 'MusicGenre' and genre['Name'] == 'Dream Pop'

        # Local entity images reach artist, music genre and genre details by name and by ID.
        drama = get('/Genres/Drama')
        for prefix, entity in [('Artists', artist), ('MusicGenres', genre), ('Genres', drama)]:
            tag = entity['ImageTags']['Primary']
            assert get('/Items/' + entity['Id'])['ImageTags']['Primary'] == tag, prefix
            _, body = get(f'/{prefix}/{quote(entity["Name"])}/Images/Primary/0?tag={tag}')
            assert body.startswith(b'\x89PNG'), prefix
        assert items('/Artists?enableImages=false', 'MusicArtist') == artists
        assert 'Primary' not in get('/Artists/Cloud')['ImageTags']

        # Playback serves the tagged file unchanged.
        info = get(f'/Items/{songs["Noon"]}/PlaybackInfo')
        assert info['MediaSources'] and info['MediaSources'][0]['Id']
        _, body = get(f'/Audio/{songs["Noon"]}/stream')
        assert body == (media / 'One/b.flac').read_bytes()

        universal = f'/Audio/{songs["Noon"]}/universal'
        source_id = info['MediaSources'][0]['Id']
        compatible = (f'{universal}?mediaSourceId={source_id}&container=mp3,aac&container=FLAC%7Cflac'
                      '&maxAudioChannels=2&maxAudioSampleRate=44100&maxStreamingBitrate=1000000')
        check.request(address, universal, status=401)
        # Jellyfin Web puts the token in the audio element's URL.
        keyed = check.request(address, f'{compatible}&ApiKey={token}')[1]
        assert keyed == body
        check.request(address, f'{universal}?ApiKey=wrong', status=401)
        headers, audio_body = get(compatible)
        assert headers['Content-Type'].startswith('audio/') and audio_body == body
        head, empty = get(universal, method='HEAD')
        assert not empty and int(head['Content-Length']) == len(body)
        assert head['Content-Type'] == headers['Content-Type']
        partial, chunk = get(compatible, Range='bytes=36-52', status=206)
        assert chunk == body[36:53] and partial['Content-Range'] == f'bytes 36-52/{len(body)}'
        get(f'/Audio/{film_id}/universal', status=404)
        get(f'{universal}?mediaSourceId={songs["Dawn"]}', status=404)
        for option in ['container=mp3', 'container=flac%7Caac', 'maxStreamingBitrate=1000',
                       'maxAudioSampleRate=22050', 'maxAudioBitDepth=8', 'startTimeTicks=10000000']:
            get(f'{universal}?{option}', status=406)

        # Album and artist filters, by name and by ID.
        lead, cloud, guest = artists['Blue Sky'], artists['Cloud'], artists['Guest']
        audio = '/Items?recursive=true&includeItemTypes=Audio&'
        for query, expected in [
            (f'albumIds={album}', light),
            ('albums=Light', light),
            (f'artistIds={guest}', {'Noon'}),
            (f'contributingArtistIds={guest}', {'Noon'}),
            (f'albumArtistIds={lead}', light),
            ('artists=Cloud', {'Dusk'}),
            (f'artistIds={lead}|{cloud}', set(songs)),
            (f'excludeArtistIds={guest}', {'Dawn', 'Dusk'}),
            ('years=2021', set(songs)),
            ('years=1999', set()),
            ('genres=Dream%20Pop', set(songs)),
            (f'genreIds={genre["Id"]}', set(songs)),
        ]:
            assert set(items(audio + query, 'Audio')) == set(expected), query
        assert items(f'/Items?includeItemTypes=MusicAlbum&artistIds={cloud}', 'MusicAlbum') == {
            'Shade': albums['Shade']}
        assert items(f'/Artists?parentId={album}', 'MusicArtist') == {
            name: artists[name] for name in ['Blue Sky', 'Guest']}

        # The two tracks share an album and album artist, each counted once.
        for entity in (lead, album):
            for _ in range(2):
                assert get(f'/UserFavoriteItems/{entity}', method='POST')['IsFavorite']
            assert get(f'/Items/{entity}')['UserData']['IsFavorite']
            assert get(f'/UserItems/{entity}/UserData')['IsFavorite']
        viewer = get('/Users/Me')['Id']
        assert get(f'/Artists/Blue%20Sky?userId={viewer}')['UserData']['IsFavorite']
        for route in ('/Artists', '/Artists/AlbumArtists'):
            assert items(route + '?isFavorite=true', 'MusicArtist') == {'Blue Sky': lead}
        assert items('/Artists?isFavorite=false', 'MusicArtist') == {'Cloud': cloud, 'Guest': guest}
        album_filter = '/Items?includeItemTypes=MusicAlbum&isFavorite='
        assert items(album_filter + 'true', 'MusicAlbum') == {'Light': album}
        assert items(album_filter + 'false', 'MusicAlbum') == {'Shade': albums['Shade']}
        assert not items(audio + 'isFavorite=true', 'Audio')
        counts = get('/Items/Counts?isFavorite=true')
        assert (counts['ArtistCount'], counts['AlbumCount'], counts['ItemCount']) == (1, 1, 2), counts
        counts = get('/Items/Counts?isFavorite=false')
        assert (counts['ArtistCount'], counts['AlbumCount'], counts['SongCount']) == (2, 1, 3), counts

        # Search finds songs, albums and artists, never extras.
        for suffix in ['', '?searchTerm=', '?SearchTerm=%20']:
            error = get('/Search/Hints' + suffix, status=400)
            assert error['errors'] == {'searchTerm': ['The searchTerm field is required.']}
        hints = get('/Search/Hints?searchTerm=blue%20sky')['SearchHints']
        assert {(h['Type'], h['Name']) for h in hints} == {('MusicArtist', 'Blue Sky')}, hints
        hint, = get('/Search/Hints?searchTerm=noon')['SearchHints']
        assert hint['Album'] == 'Light' and hint['AlbumArtist'] == 'Blue Sky'
        found = get('/Items?recursive=true&searchTerm=shade')['Items']
        assert {(row['Type'], row['Name']) for row in found} == {('MusicAlbum', 'Shade')}, found
        assert get('/Search/Hints?searchTerm=credits')['SearchHints'] == []
        assert get('/Artists?searchTerm=composer')['Items'] == []

        # Audio tag years join NFO years; the theme song's year stays hidden.
        years = get('/Years')['Items']
        assert [row['Name'] for row in years] == ['2004', '2021'], years
        # A request by ID finds years and genres next to titles, in the order it names them.
        drama = get('/Genres/Drama')['Id']
        named = [years[0]['Id'], film_id, drama]
        page = get('/Items?ids=' + ','.join(named))
        assert [row['Id'] for row in page['Items']] == named and page['TotalRecordCount'] == 3, page
        assert [row['Type'] for row in page['Items']] == ['Year', 'Movie', 'Genre'], page
        assert get(f'/Items?ids={drama}&includeItemTypes=Movie')['Items'] == []
        # Jellyfin 12.4 details a year with more fields than its list row.
        year = get('/Years/2021')
        assert (year['Id'], year['Name'], year['Type']) == (years[1]['Id'], '2021', 'Year')
        assert get('/Years?includeItemTypes=Audio')['Items'] == [years[1]]
        get('/Years/1999', status=404)

        assert items(f'/Albums/{album}/Similar', 'MusicAlbum') == {'Shade': albums['Shade']}
        similar = items(f'/Artists/{lead}/Similar', 'MusicArtist')
        assert similar.get('Cloud') == artists['Cloud'] and lead not in similar.values(), similar
        seed = songs['Dawn']
        for route in ('Items', 'Songs', 'Artists', 'Albums'):
            assert get(f'/{route}/{film_id}/InstantMix') == {
                'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}
        assert items(f'/Albums/{seed}/InstantMix', 'Audio') == songs
        missing = get('/MusicGenres/InstantMix', status=400)
        assert missing['errors'] == {'id': ['The id field is required.']}
        for path in [f'/Songs/{seed}/InstantMix', f'/Albums/{album}/InstantMix',
                     f'/Artists/{lead}/InstantMix', f'/Items/{seed}/InstantMix',
                     '/MusicGenres/Dream%20Pop/InstantMix', '/MusicGenres/InstantMix?id=' + genre['Id']]:
            mix = items(path, 'Audio')
            assert mix and mix.items() <= songs.items(), (path, mix)

        # `/Artists` lists who performs a track, `/Artists/AlbumArtists` who an album is filed under.
        retagged = directory / 'retagged.flac'
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(dusk), '-c', 'copy',
                        '-metadata', 'album_artist=Ensemble', str(retagged)], check=True)
        retagged.replace(dusk)
        get('/Library/Refresh', method='POST', status=204)
        assert set(items('/Artists', 'MusicArtist')) == {'Blue Sky', 'Guest', 'Cloud'}
        assert set(items('/Artists/AlbumArtists', 'MusicArtist')) == {'Blue Sky', 'Ensemble'}

        dusk.unlink()
        get('/Library/Refresh', method='POST', status=204)
        assert items('/Items?includeItemTypes=MusicAlbum', 'MusicAlbum') == {'Light': album}
        assert set(items('/Artists', 'MusicArtist')) == {'Blue Sky', 'Guest'}
        assert items('/Items?includeItemTypes=Audio', 'Audio') == light
    print('PASS: tagged tracks, artists, albums, genres, similarity, instant mixes and refresh')
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        other_password = secrets.token_urlsafe()
        get('/Users/New', data={'Name': 'listener', 'Password': other_password})
        listener = check.login(address, other_password, 'listener')
        assert check.request(address, '/Items/Counts?isFavorite=true', listener)['ItemCount'] == 0
        listener_id = check.request(address, '/Users/Me', listener)['Id']

        def connect(key):
            return closing(WebSocket(address, f'/socket?ApiKey={key}', {}))

        def changes(socket, user_id):
            favorites = {}
            for _, event in socket.messages:
                if event.get('MessageType') == 'UserDataChanged':
                    assert event['Data']['UserId'] == user_id, event
                    for row in event['Data']['UserDataList']:
                        favorites[row['ItemId']] = row['IsFavorite']
            return favorites

        # Opposite changes to the same IDs must reach only the corresponding user's socket.
        with connect(token) as owner, connect(listener) as other:
            assert owner.status == other.status == 101
            for entity in (lead, album):
                path = f'/UserItems/{entity}/UserData'
                assert get(path)['IsFavorite']
                assert not check.request(address, path, listener)['IsFavorite']
                favorite = f'/UserFavoriteItems/{entity}'
                assert not get(favorite, method='DELETE')['IsFavorite']
                assert check.request(address, favorite, listener, method='POST')['IsFavorite']
                assert not get(path)['IsFavorite']
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                if len(changes(owner, viewer)) == len(changes(other, listener_id)) == 2:
                    break
                time.sleep(.05)
            assert changes(owner, viewer) == {lead: False, album: False}
            assert changes(other, listener_id) == {lead: True, album: True}
        assert get('/Items/Counts?isFavorite=true')['ItemCount'] == 0
        query = urlencode({'name': 'Tunes', 'collectionType': 'music', 'paths': str((media / 'One').resolve())})
        check.request(address, '/Library/VirtualFolders?' + query, token, data={'LibraryOptions': {}}, status=204)
        tunes, = [f['ItemId'] for f in check.request(address, '/Library/VirtualFolders', token)
                  if f['Name'] == 'Tunes']

        def names(path):
            return {row['Name'] for row in check.request(address, path, token)['Items']}

        # Jellyfin Web's Albums, Album Artists and Songs tabs of a library added from the dashboard.
        scope = f'parentId={tunes}&recursive=true'
        assert names(f'/Items?{scope}&includeItemTypes=MusicAlbum') == {'Light'}
        assert names(f'/Artists/AlbumArtists?{scope}') == {'Blue Sky'}
        assert names(f'/Items?{scope}&includeItemTypes=Audio') == {'Dawn', 'Noon'}
    print('PASS: albums, artists and songs of a music library added from the dashboard')
    if sys.platform == 'linux':
        with check.server(directory, password, transcode=True) as (address, _):
            token = check.login(address, password)
            # Fallback settings never override a compatible original.
            assert get(compatible + '&transcodingContainer=mp3&audioCodec=mp3')[1] == body
            mp3 = universal + ('?container=mp3&audioCodec=mp3&audioBitRate=128000'
                               '&maxStreamingBitrate=64000&maxAudioSampleRate=22050'
                               '&transcodingAudioChannels=1&startTimeTicks=10000000')
            headers, empty = get(mp3, method='HEAD')
            assert not empty and headers.get_content_type() == 'audio/mpeg'
            headers, data = get(mp3)
            assert headers.get_content_type() == 'audio/mpeg' and headers['Accept-Ranges'] == 'none'
            stream = probe(data)
            assert (stream['codec_name'], stream['channels'], stream['sample_rate']) == ('mp3', 1, '22050')
            # audioBitRate wins over maxStreamingBitrate.
            assert int(stream['bit_rate']) == 128000
            # A 1 s seek into the 2 s fixture should leave about one second of audio.
            samples = subprocess.check_output(['ffmpeg', '-nostdin', '-v', 'error', '-i', 'pipe:0',
                                               '-f', 's16le', 'pipe:1'], input=data)
            assert 0.95 < len(samples) / (2 * 22050) < 1.15
            for container, codec, mime in [('aac', 'aac', 'audio/aac'), ('m4a', 'aac', 'audio/mp4'),
                                            ('ogg', 'opus', 'audio/ogg'), ('webm', 'opus', 'audio/webm')]:
                url = universal + f'?container=mp3&transcodingContainer={container}&audioCodec={codec}'
                headers, data = get(url)
                assert headers.get_content_type() == mime
                stream = probe(data)
                assert stream['codec_name'] == codec
                if codec == 'opus':
                    assert stream['sample_rate'] == '48000'
                    get(url + '&maxAudioSampleRate=24000', status=406)
            # Home Assistant names no format. The default is MP3 at up to 128 kbit/s per channel.
            headers, data = get(universal + '?maxStreamingBitrate=140000000')
            stream = probe(data)
            assert headers.get_content_type() == 'audio/mpeg' and stream['codec_name'] == 'mp3', stream
            assert int(stream['bit_rate']) <= 128000 * stream['channels'], stream
            # Wholphin asks for AC-3 in Matroska when a receiver decodes it.
            headers, data = get(universal + '?container=mka&audioCodec=ac3&transcodingContainer=mka')
            assert headers.get_content_type() == 'audio/x-matroska' and probe(data)['codec_name'] == 'ac3'
            headers, _ = get(universal + '?container=mp3&transcodingProtocol=hls')
            assert headers.get_content_type() == 'application/vnd.apple.mpegurl'
            for option in ['audioCodec=unavailable', 'maxStreamingBitrate=1000',
                           'maxAudioChannels=0', 'maxAudioSampleRate=1000', 'startTimeTicks=20000000']:
                get(universal + '?container=mp3&' + option, status=406)
        print('PASS: direct and transcoded audio, fallback formats, bitrate, sample rate and seeking')


def probe(data):
    output = subprocess.check_output(['ffprobe', '-v', 'error', '-show_streams', '-of', 'json', 'pipe:0'],
                                     input=data)
    stream, = json.loads(output)['streams']
    assert stream['codec_type'] == 'audio'
    return stream
