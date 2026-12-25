"""Browse books and photo albums in explicitly configured libraries."""
import http.client
import secrets
from contextlib import closing
from urllib.parse import urlencode

from web_e2e import epub, ffmpeg


def run(check, directory):
    media = directory / 'media'
    book = media / 'Books' / 'Reading.epub'
    beach = media / 'Photos' / 'Trip' / 'Beach.png'
    book.parent.mkdir(parents=True)
    beach.parent.mkdir(parents=True)
    epub(book, 'Reading')
    ffmpeg('-f', 'lavfi', '-i', 'color=blue:s=96x64', '-frames:v', '1', '-threads', '1', beach)
    (media / 'Outside.png').write_bytes(beach.read_bytes())
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)

        def get(path, **opts):
            return check.request(address, path, token, **opts)

        for name, kind in [('Books', 'books'), ('Photos', 'homevideos')]:
            query = urlencode(dict(name=name, collectionType=kind, paths=str(media / name)))
            get('/Library/VirtualFolders?' + query, data={'LibraryOptions': {}}, status=204)
        get('/Library/Refresh', method='POST', status=204)
        views = {v['Name']: v['Id'] for v in get('/UserViews')['Items']}
        root = get('/Items/Root')['Id']
        for name, children in (('Books', 1), ('Photos', 1)):
            view = get('/Items/' + views[name])
            assert view['ParentId'] == root and view['ChildCount'] == children, view
            assert view['UserData']['ItemId'] == views[name] and view['CanDelete'] is False and view['Tags'] == []
        counts = get('/Items/Counts')
        assert counts['BookCount'] == 1 and counts['ItemCount'] == 5, counts
        volume, = get('/Items?fields=ParentId&parentId=' + views['Books'])['Items']
        album, = get('/Items?fields=ParentId&parentId=' + views['Photos'])['Items']
        photo, = get('/Items?fields=ParentId&parentId=' + album['Id'])['Items']
        scope = '/Items?fields=ParentId&parentId=' + views['Photos'] + '&recursive=true'
        assert get(scope + '&ids=' + photo['Id'])['Items'] == [photo]
        assert get(scope + '&excludeItemIds=' + photo['Id'])['Items'] == [album]
        page = get(scope + '&limit=1&startIndex=1')
        assert page['TotalRecordCount'] == 2 and page['Items'] == [album]
        assert (album['Type'], album['Name']) == ('PhotoAlbum', 'Trip')
        for item, kind, path, mime in [(volume, 'Book', book, 'application/epub+zip'),
                                       (photo, 'Photo', beach, 'image/png')]:
            assert (item['Type'], item['Name']) == (kind, path.stem)
            only, = get('/Items?recursive=true&includeItemTypes=' + kind)['Items']
            assert item['Id'] == only['Id']
            detail = '/Items/' + item['Id']
            assert get(detail)['ParentId'] == item['ParentId']
            # OpenAPI declares only audio/* and video/* for Download. Check
            # additional media types separately from operation coverage.
            with closing(http.client.HTTPConnection(address, timeout=10)) as client:
                client.request('GET', detail + '/Download', headers={'X-Emby-Token': token})
                response = client.getresponse()
                assert response.status == 200 and response.headers.get_content_type() == mime
                assert response.read() == path.read_bytes()
        image = '/Items/' + photo['Id']
        assert get(image + '/Images/Primary')[1] == beach.read_bytes()
        pw = secrets.token_urlsafe()
        reader = get('/Users/New', data={'Name': 'Reader', 'Password': pw})
        policy = dict(reader['Policy'], EnableAllFolders=False, EnabledFolders=[views['Books']],
                      EnableContentDownloading=True)
        get('/Users/' + reader['Id'] + '/Policy', data=policy, status=204)
        limited = check.login(address, pw, 'Reader')
        assert check.request(address, '/Items?includeItemTypes=Photo', limited)['TotalRecordCount'] == 0
        assert check.request(address, '/Items?includeItemTypes=Book', limited)['TotalRecordCount'] == 1
        counts = check.request(address, '/Items/Counts', limited)
        assert counts['BookCount'] == 1 and counts['ItemCount'] == 2, counts
        assert get('/Items/Counts?userId=' + reader['Id']) == counts
        assert not any(get('/Items/Counts?userId=' + reader['Id'] + '&isFavorite=true').values())
        check.request(address, '/Items/Counts?userId=' + get('/Users/Me')['Id'], limited, status=403)
        check.request(address, '/Items/Counts?userId=' + 'f' * 32, limited, status=403)
        for suffix in ['', '/Download', '/Images/Primary']:
            check.request(address, image + suffix, limited, status=404)
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert get(image)['Name'] == 'Beach'
        book.unlink()
        beach.unlink()
        get('/Library/Refresh', method='POST', status=204)
        get(image, status=404)
        assert get('/Items/Counts')['BookCount'] == 0
        assert get('/Items?parentId=' + views['Photos'])['Items'] == []
    print('PASS: book and photo browsing, downloads, library limits, restart and refresh')
