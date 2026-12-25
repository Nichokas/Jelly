"""Verify the Extract Chapter Images task draws, lists and serves chapter images only while the
library enables chapter image extraction, and never writes beside the media."""
import secrets
import sqlite3
import subprocess
import time
from contextlib import closing

TASK = '4e6637c832ed644d1af3370a2506e80a'
RED, LIME, BLUE = (255, 0, 0), (0, 255, 0), (0, 0, 255)


def movie(path, metadata):
    # Ten-second red, lime and blue blocks with chapters at 0, 10 and 20 s.
    metadata.write_text(';FFMETADATA1\n'
                        '[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=10000\ntitle=Red\n'
                        '[CHAPTER]\nTIMEBASE=1/1000\nSTART=10000\nEND=20000\ntitle=00:00:10.000\n'
                        '[CHAPTER]\nTIMEBASE=1/1000\nSTART=20000\nEND=30000\ntitle=Blue\n')
    blocks = ''.join(f'color={c}:s=160x90:r=4:d=10[v{i}];' for i, c in enumerate(['red', 'lime', 'blue']))
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', blocks + '[v0][v1][v2]concat=n=3',
                    '-i', str(metadata), '-map_metadata', '1', '-map_chapters', '1', '-c:v', 'libx264',
                    '-threads', '1', '-g', '8', str(path)], check=True)


def pixel(jpeg):
    """Width, height and centre colour of a JPEG."""
    probe = subprocess.check_output(['ffprobe', '-v', 'error', '-select_streams', 'v:0', '-show_entries',
                                     'stream=width,height', '-of', 'csv=p=0', '-i', 'pipe:0'], input=jpeg)
    w, h = map(int, probe.decode().strip().split(','))
    rgb = subprocess.check_output(['ffmpeg', '-v', 'error', '-threads', '1', '-i', 'pipe:0', '-threads', '1',
                                   '-f', 'rawvideo', '-pix_fmt', 'rgb24', 'pipe:1'], input=jpeg)
    offset = 3 * ((h // 2) * w + w // 2)
    return w, h, tuple(rgb[offset:offset + 3])


def near(actual, expected):
    return all(abs(a - b) < 40 for a, b in zip(actual, expected))


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    movie(media / 'Chapters.mkv', directory / 'chapters.txt')
    before = sorted(p.name for p in media.rglob('*'))
    password = secrets.token_urlsafe()
    detail = f'/ScheduledTasks/{TASK}'
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(url, status=200, **kwargs):
            return check.request(address, url, token, status=status, **kwargs)

        task = get(detail)
        assert {k: task[k] for k in ('Id', 'Key', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': TASK, 'Key': 'RefreshChapterImages', 'Name': 'Extract Chapter Images',
            'Description': 'Creates thumbnails for videos that have chapters.', 'Category': 'Library',
            'IsHidden': False,
            'Triggers': [{'Type': 'DailyTrigger', 'TimeOfDayTicks': 72000000000, 'MaxRuntimeTicks': 144000000000}]}

        def finish(previous):
            check.request(address, '/ScheduledTasks/Running/' + TASK, token, method='POST', status=204)
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                task = get(detail)
                result = task.get('LastExecutionResult')
                if task['State'] == 'Idle' and result and result != previous:
                    assert result['Status'] == 'Completed', result
                    return result
                time.sleep(.1)
            raise AssertionError('Extract Chapter Images did not finish')

        def extraction(enabled):
            movies, = [f for f in get('/Library/VirtualFolders') if f['CollectionType'] == 'movies']
            check.request(address, '/Library/VirtualFolders/LibraryOptions', token,
                          data={'Id': movies['ItemId'], 'LibraryOptions': {'EnableChapterImageExtraction': enabled}},
                          status=204)

        def rows():
            with closing(sqlite3.connect(directory / 'test.db')) as db:
                return db.execute('SELECT idx, name, data IS NOT NULL FROM chapter_images ORDER BY idx').fetchall()

        item, = get('/Items?includeItemTypes=Movie&recursive=true&fields=Chapters')['Items']
        image = f'/Items/{item["Id"]}/Images/Chapter'
        # The chapters of the file show without pictures.
        plain = [(0, 'Red'), (100000000, 'Chapter 2'), (200000000, 'Blue')]
        assert [(c['StartPositionTicks'], c['Name']) for c in item['Chapters']] == plain
        assert not any('ImageTag' in c for c in item['Chapters'])
        # Off by default: the task stores nothing and nothing is served.
        result = finish(task.get('LastExecutionResult'))
        assert rows() == []
        get(image + '/0', status=404)

        extraction(True)
        result = finish(result)
        assert rows() == [(0, 'Red', 1), (1, 'Chapter 2', 1), (2, 'Blue', 1)]
        chapters = get(f'/Items/{item["Id"]}')['Chapters']
        assert [(c['StartPositionTicks'], c['Name']) for c in chapters] == [
            (0, 'Red'), (100000000, 'Chapter 2'), (200000000, 'Blue')]
        assert all(len(c['ImageTag']) == 32 and c['ImageDateModified'].endswith('Z') for c in chapters)
        listed, = get('/Items?includeItemTypes=Movie&recursive=true&fields=Chapters')['Items']
        assert listed['Chapters'] == chapters
        # The first chapter shows the frame 15 seconds in, the others their start.
        for index, color in enumerate([LIME, LIME, BLUE]):
            headers = {}
            _, jpeg = check.request(address, f'{image}/{index}?tag={chapters[index]["ImageTag"]}', token,
                                    response_headers=headers)
            headers = {k.lower(): v for k, v in headers.items()}
            assert headers['content-type'] == 'image/jpeg' and jpeg.startswith(b'\xff\xd8')
            w, h, centre = pixel(jpeg)
            assert (w, h) == (160, 90) and near(centre, color), (index, w, h, centre)
            etag = headers['etag']
            get(f'{image}/{index}', status=304, **{'If-None-Match': etag})
        _, small = get(f'{image}/2?maxWidth=80')
        w, h, centre = pixel(small)
        assert (w, h) == (80, 45) and near(centre, BLUE), (w, h, centre)
        get(image + '/3', status=404)
        get(f'/Items/{"0" * 32}/Images/Chapter/0', status=400)
        get(f'/Items/{"0" * 31}1/Images/Chapter/0', status=404)

        # The image is still subject to the user's library policy, even with a known tag.
        reader = get('/Users/New', data={'Name': 'Restricted', 'Password': password})
        policy = dict(reader['Policy'], EnableAllFolders=False, EnabledFolders=[])
        get(f"/Users/{reader['Id']}/Policy", data=policy, status=204)
        restricted = check.login(address, password, 'Restricted')
        check.request(address, f"{image}/0?tag={chapters[0]['ImageTag']}", restricted, status=404)

        # A later run keeps finished images.
        tags = [c['ImageTag'] for c in chapters]
        result = finish(result)
        assert [c['ImageTag'] for c in get(f'/Items/{item["Id"]}')['Chapters']] == tags

        # Disabling stops serving at once, and the next run forgets the images.
        extraction(False)
        get(image + '/0', status=404)
        assert get(f'/Items/{item["Id"]}')['Chapters'] == item['Chapters']
        finish(result)
        assert rows() == []
    assert sorted(p.name for p in media.rglob('*')) == before
    print('PASS: chapter images are opt-in, drawn at Jellyfin offsets, listed, resized, cached and forgotten')


if __name__ == '__main__':
    import sys
    import tempfile
    from pathlib import Path

    sys.path.insert(0, str(Path(__file__).parent))
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
