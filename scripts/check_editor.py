"""Exercise metadata changes against a disposable database and media directory."""
import secrets
import shutil
from urllib.parse import quote


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    nfo = movie.with_suffix('.nfo')
    nfo.write_text(check.MOVIE_NFO)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        item = check.request(address, '/Items?includeItemTypes=Movie', reader)['Items'][0]['Id']
        route = '/Items/' + item
        check.request(address, route, reader, data={'Name': 'Hijacked'}, status=403)
        check.request(address, route + '/MetadataEditor', reader, status=403)
    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        token = check.login(address, password, 'editor')
        assert check.request(address, '/Users/Me', token)['Policy']['IsAdministrator']
        check.request(address, route + '/Refresh', reader, method='POST', status=403)
        info = check.request(address, route + '/MetadataEditor', token)
        # Jellyfin 12.4 offers no content type choice for items inside a typed library.
        assert 'ContentType' not in info and info['ContentTypeOptions'] == []
        assert len(info['Countries']) == 140 and len(info['Cultures']) == 494
        assert info['ParentalRatingOptions'][0] == {'Name': 'Unrated'}
        assert info['ExternalIdInfos'] == check.request(address, route + '/ExternalIdInfos', token)
        assert info['ExternalIdInfos'] == [
            {'Name': 'IMDb', 'Key': 'Imdb'}, {'Name': 'TheMovieDb', 'Key': 'Tmdb', 'Type': 'Movie'},
            {'Name': 'TheMovieDb', 'Key': 'TmdbCollection', 'Type': 'BoxSet'}]
        check.request(address, route, token, data={'LockedFields': ['Bogus']}, status=400)
        check.request(address, route, token, data={'CriticRating': 101}, status=400)
        check.request(address, route, token, status=204, data={
            'LockData': True, 'LockedFields': ['Overview', 'Cast'], 'CriticRating': 87,
            'ProviderIds': {'Imdb': 'tt0000001', 'Tmdb': '', 'TmdbCollection': None}})
        locked = check.request(address, route, token)
        assert locked['LockData'] is True and locked['LockedFields'] == ['Overview', 'Cast']
        assert locked['CriticRating'] == 87 and locked['ProviderIds'] == {'Imdb': 'tt0000001'}
        check.request(address, route, token, status=204, data={'LockData': False, 'LockedFields': [],
                                                               'CriticRating': None, 'ProviderIds': {}})
        check.request(address, route, token, status=204, data={
            'Name': 'Edited title', 'Overview': None, 'Genres': ['Adventure'], 'People': [],
            'ProductionYear': 2025, 'Id': '0' * 32, 'Type': 'Episode', 'Path': '/outside'})
        # CanDelete and CanDownload follow the caller, so compare the editor's own view.
        detail = check.request(address, route, token)
        assert check.request(address, route, reader)['Name'] == 'Edited title'
        assert detail['Id'] == item and detail['Name'] == 'Edited title' and detail['Type'] == 'Movie'
        assert detail['ProductionYear'] == 2025 and 'Overview' not in detail
        assert detail['GenreItems'][0]['Name'] == 'Adventure'
        assert check.request(address, '/Items?genres=Adventure&searchTerm=edited', reader)['TotalRecordCount'] == 1
        assert not check.request(address, '/Persons', token)['Items']
        # Jellyfin Web sends number inputs as strings.
        check.request(address, route, token, status=204, data={'ProductionYear': '2025'})
        assert check.request(address, route, reader)['ProductionYear'] == 2025
        for invalid in [{'Name': ' '}, {'ProductionYear': -1}, {'ProductionYear': 'soon'},
                        {'Name': 'Ooops', 'Genres': [{}]}]:
            check.request(address, route, token, data=invalid, status=400)
        assert check.request(address, route, token) == detail
        assert nfo.read_text() == check.MOVIE_NFO
    nfo.write_text('<movie><title>New local title</title></movie>')
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        assert check.request(address, route, token) == detail
        for field in ('metadataRefreshMode', 'imageRefreshMode'):
            for mode in ('not-a-string', '4', ''):
                problem = check.request(address, route + f'/Refresh?{field}={mode}&replaceAllMetadata=true',
                                        token, method='POST', status=400)
                # A number that names no member is `invalid`, a word is `not valid`, as ASP.NET Core says it.
                wording = 'not valid' if mode == 'not-a-string' else 'invalid'
                assert problem['errors'] == {field: [f"The value '{mode}' is {wording}."]}
        assert check.request(address, route, token) == detail
        check.request(address, route + '/Refresh?replaceAllMetadata=true&metadataRefreshMode=fullrefresh&imageRefreshMode=2',
                      token, method='POST', status=204)
        restored = check.request(address, route, token)
        # Jellyfin 12.4 item details always carry a (here empty) Genres list.
        assert restored['Name'] == 'New local title' and restored['Genres'] == []
        assert not check.request(address, '/Items?searchTerm=edited', token)['Items']
    saver(check, directory, password, settings, movie, nfo)
    music_saver(check, directory, password, settings)
    print('PASS: metadata editor permissions, updates, restart, NFO reset and search')


def saver(check, directory, password, settings, movie, nfo):
    """The opt-in NFO saver writes only its own sidecars, never through symlinks."""
    media = directory / 'media'
    outside = directory / 'outside.nfo'
    outside.write_text('outside')
    files = {}
    for folder, name in [('Saved film', 'Saved film'), ('Linked film', 'Linked film'),
                         ('Dangling film', 'Dangling film'),
                         ('Claimed film', 'Claimed film'), ('Show/Season 1', 'Show S01E02')]:
        (media / folder).mkdir(parents=True)
        files[name] = media / folder / (name + '.mp4')
        shutil.copyfile(movie, files[name])
    (media / 'Linked film' / 'Linked film.nfo').symlink_to(outside)
    (media / 'Dangling film' / 'Dangling film.nfo').symlink_to(directory / 'missing.nfo')
    claimed = media / 'Claimed film' / 'movie.nfo'
    claimed.write_text('<movie><title>Folder NFO</title></movie>')
    user_nfo = nfo.read_text()
    enabled = dict(settings, JFRS_NFO_SAVER='1')

    def edit(address, token, name, kind='Movie', **fields):
        found = check.request(address, f'/Items?recursive=true&includeItemTypes={kind}&searchTerm={quote(name)}', token)
        item, = found['Items']
        check.request(address, '/Items/' + item['Id'], token, data=dict({'Name': name + ' edited'}, **fields), status=204)
        return item['Id']

    def sidecar(name):
        return files[name].with_suffix('.nfo')

    with check.server(directory, password, 'editor', settings=enabled) as (address, _):
        token = check.login(address, password, 'editor')
        folders = {f['Name']: f for f in check.request(address, '/Library/VirtualFolders', token)}
        # Permission alone writes nothing until a library saves the saver.
        edit(address, token, 'Saved film')
        assert not sidecar('Saved film').exists()
        for library in ('Movies', 'TV Shows'):
            options = dict(folders[library]['LibraryOptions'], MetadataSavers=['Nfo'])
            check.request(address, '/Library/VirtualFolders/LibraryOptions', token, status=204,
                          data={'Id': folders[library]['ItemId'], 'LibraryOptions': options})
        saved = edit(address, token, 'Saved film', Overview='A & B', Genres=['Drama'], ProductionYear=2001,
                     ProviderIds={'Imdb': 'tt0000002'}, People=[{'Name': 'Jo', 'Type': 'Director'}])
        text = sidecar('Saved film').read_text()
        assert '<title>Saved film edited</title>' in text and '<plot>A &amp; B</plot>' in text
        assert '<imdbid>tt0000002</imdbid>' in text and '<director>Jo</director>' in text
        edit(address, token, 'Saved film', Overview='Second')
        assert '<plot>Second</plot>' in sidecar('Saved film').read_text()
        episode = edit(address, token, 'Show S01E02', kind='Episode')
        text = sidecar('Show S01E02').read_text()
        assert '<episodedetails>' in text and '<season>1</season>' in text and '<episode>2</episode>' in text
        # A user's sidecar, a symlinked sidecar and a folder movie.nfo stay untouched.
        # Their names come from the user's NFO files.
        for name in ('New local title', 'Linked film', 'Dangling film', 'Folder NFO'):
            edit(address, token, name)
        assert nfo.read_text() == user_nfo and outside.read_text() == 'outside'
        assert (media / 'Dangling film' / 'Dangling film.nfo').is_symlink() and not (directory / 'missing.nfo').exists()
        assert claimed.read_text() == '<movie><title>Folder NFO</title></movie>'
        assert not sidecar('Claimed film').exists()
        assert not list(media.rglob('*.jelly-tmp'))
    # Once a person edits Jelly's sidecar it becomes theirs.
    sidecar('Saved film').write_text(sidecar('Saved film').read_text().replace('Second', 'Mine'))
    mine = sidecar('Saved film').read_text()
    with check.server(directory, password, 'editor', settings=enabled) as (address, _):
        edit(address, token, 'Saved film', Overview='Third')
        assert sidecar('Saved film').read_text() == mine
        # A full refresh reads the saved episode back.
        check.request(address, f'/Items/{episode}/Refresh?replaceAllMetadata=true', token, method='POST', status=204)
        assert check.request(address, '/Items/' + episode, token)['Name'] == 'Show S01E02 edited'
    # Without the operator's permission the saved library option writes nothing.
    sidecar('Show S01E02').unlink()
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        edit(address, token, 'Show S01E02', kind='Episode')
        assert not sidecar('Show S01E02').exists()
        assert check.request(address, '/Items/' + saved, token)['Name'] == 'Saved film edited'


def music_saver(check, directory, password, settings):
    """Only unambiguous album and artist folders can receive a new NFO."""
    import subprocess
    from xml.etree import ElementTree

    media = directory / 'media'
    artist = media / 'Blue Sky'
    album = artist / 'Light'
    for folder, singer, record, number in [(album, 'Blue Sky', 'Light', 2), (album, 'Blue Sky', 'Light', 1),
                                            (media / 'Mixed', 'One', 'First', 1),
                                            (media / 'Mixed', 'Two', 'Second', 2)]:
        folder.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(media / 'Track.flac'), '-c', 'copy',
                        '-metadata', f'title=Track & {number}', '-metadata', 'artist=' + singer,
                        '-metadata', 'album=' + record, '-metadata', 'album_artist=' + singer,
                        '-metadata', 'date=2001', '-metadata', 'disc=1', '-metadata', f'track={number}',
                        str(folder / f'{number}.flac')], check=True)
    enabled = dict(settings, JFRS_NFO_SAVER='1')
    album_file = album / 'album.nfo'
    artist_file = artist / 'artist.nfo'
    with check.server(directory, password, 'editor', settings=enabled) as (address, _):
        token = check.login(address, password, 'editor')

        def request(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        ids = {i['Name']: i['Id'] for kind in ('MusicArtist', 'MusicAlbum')
               for i in request('/Items?includeItemTypes=' + kind)['Items']}

        def edit(name, **details):
            request('/Items/' + ids[name], data=details, status=204)

        edit('Light', Overview='Unpublished')
        assert not album_file.exists()
        music, = [f for f in request('/Library/VirtualFolders') if f['Name'] == 'Music']
        options = dict(music['LibraryOptions'], MetadataSavers=['Nfo'])
        request('/Library/VirtualFolders/LibraryOptions', status=204,
                data={'Id': music['ItemId'], 'LibraryOptions': options})
        edit('Light', Overview='A & B', ProviderIds={'MusicBrainzAlbum': 'album-id'})
        root = ElementTree.parse(album_file).getroot()
        assert root.tag == 'album' and root.findtext('review') == 'A & B'
        assert root.findtext('title') == 'Light' and root.findtext('albumartist') == 'Blue Sky'
        assert root.findtext('musicbrainzalbumid') == 'album-id'
        assert [t.findtext('title') for t in root.findall('track')] == ['Track & 1', 'Track & 2']
        assert root.findtext('track/position') == '1' and root.findtext('track/duration') == '00:02'
        edit('Blue Sky', Overview='Biography', PremiereDate='1997-01-02T00:00:00Z')
        root = ElementTree.parse(artist_file).getroot()
        assert root.tag == 'artist' and root.findtext('biography') == 'Biography'
        assert root.findtext('formed') == '1997-01-02'
        assert root.findtext('album/title') == 'Light' and root.findtext('album/year') == '2001'
        edit('First', Overview='Shared folder')
        assert not (media / 'Mixed' / 'album.nfo').exists()
        assert not (media / 'artist.nfo').exists()
        edit('Light', Overview='Revised')
        assert ElementTree.parse(album_file).findtext('review') == 'Revised'
        album_file.write_text('mine')
        edit('Light', Overview='Edited')
        assert album_file.read_text() == 'mine'
        # Sidecars are opened relative to the media root, never through symlinks.
        album_file.unlink()
        album_file.symlink_to(directory / 'outside.nfo')
        edit('Light', Overview='Link')
        assert album_file.is_symlink() and (directory / 'outside.nfo').read_text() == 'outside'
    artist_file.unlink()
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        edit('Blue Sky', Overview='Offline')
        assert not artist_file.exists()
