"""Exercise Matroska attachments on a temporary server."""

import secrets
import subprocess
from uuid import UUID


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    movie = media / 'Embedded.mkv'
    font = directory / 'Outside.ttf'
    note = directory / 'note.txt'
    font.write_bytes(bytes(range(256)) * 512)
    note.write_bytes(b'Embedded note\x00\r\n')
    expected = [font.read_bytes(), note.read_bytes()]
    subprocess.run([
        'ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'color=s=32x32',
        '-frames:v', '1', '-c:v', 'libx264',
        '-attach', font, '-metadata:s:t:0', 'filename=../Outside.ttf',
        '-metadata:s:t:0', 'mimetype=application/x-truetype-font',
        '-attach', note, '-metadata:s:t:1', 'filename=note.txt',
        '-metadata:s:t:1', 'mimetype=text/plain', movie,
    ], check=True)
    font.write_bytes(b'Never read from this path')
    movie.with_suffix('.srt').write_text('1\n00:00:00,000 --> 00:00:01,000\nHello\n')
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, status=200):
            return check.request(address, path, token, status=status)

        item, = get('/Items?includeItemTypes=Movie&fields=MediaSources')['Items']
        video = item['Id']
        source, = item['MediaSources']
        tracks = source['MediaStreams']
        # The external subtitle precedes video. Attachments keep FFmpeg's
        # original indices in their separate endpoint.
        assert [(s['Type'], s['Index']) for s in tracks] == [('Subtitle', 0), ('Video', 1)]
        assert b'Hello' in get(check.subtitle_url(video, tracks[0]))[1]
        entries = source['MediaAttachments']
        assert [(a['Index'], a['FileName'], a['MimeType']) for a in entries] == [
            (1, 'Outside.ttf', 'application/x-truetype-font'), (2, 'note.txt', 'text/plain')]
        assert entries[0]['Codec'] == 'ttf'
        base = f'/Videos/{video}/{video}/Attachments/'
        # As in Jellyfin, players fetch attachments without credentials.
        assert check.request(address, base + '1')[1] == check.request(address, base + '1?api_key=wrong')[1] == expected[0]
        for index, entry in enumerate(entries, 1):
            url = entry['DeliveryUrl']
            assert url == base + str(index)
            headers, body = get(url)
            assert headers.get_content_type() == 'application/octet-stream'
            assert headers['X-Content-Type-Options'] == 'nosniff'
            assert body == expected[index - 1]
        assert check.request(address, base + '2?api_key=' + token)[1] == expected[1]
        dashed = str(UUID(video))
        assert get(f'/Videos/{dashed}/{video}/Attachments/1')[1] == expected[0]
        for index in ['0', '-1', '3', '128']:
            get(base + index, 404)
        for index in ['bad', '2147483648', '1%2F..']:
            get(base + index, 400)
        get(f'/Videos/{video}/wrong/Attachments/1', 404)
        other = '0' * 32
        get(f'/Videos/{video}/{other}/Attachments/1', 404)
        get(f'/Videos/{other}/{other}/Attachments/1', 404)
        get(f'/Videos/bad/{video}/Attachments/1', 400)

        outside = directory / 'Moved.mkv'
        movie.rename(outside)
        assert get(f'/Items/{video}')['MediaSources'][0]['MediaAttachments'] == entries
        assert get(f'/Items/{video}/PlaybackInfo')['MediaSources'][0]['MediaAttachments'] == entries
        get(base + '1', 404)
        movie.symlink_to(outside)
        get(base + '1', 404)
        movie.unlink()
        movie.write_bytes(b'Changed after scan')
        get(base + '1', 404)
    print('PASS: Matroska attachment metadata, stream indices, auth, bytes and file safety')
