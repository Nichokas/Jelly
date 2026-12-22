"""Check the Audio Normalization task: enabled libraries, measured gains, rescans and removals.

The expected gains for the first fixture are the values Jellyfin 12.4 reported for the same
files. Later values are measured the way Jellyfin does, with FFmpeg's concat demuxer.
"""

import re
import secrets
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing
from pathlib import Path
from urllib.parse import urlencode

TASK = 'ec2f221fd8e7706b3d3afd2c4591b4d7'
MUSIC = 'e4154292798a47a1ac722fa43491b0c9'


def tone(path, frequency, volume, album, title, track, seconds=4, tags=()):
    path.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(['ffmpeg', '-y', '-nostdin', '-v', 'error', '-f', 'lavfi',
                    '-i', f'sine=frequency={frequency}:duration={seconds}', '-af', f'volume={volume}',
                    '-metadata', f'album={album}', '-metadata', 'artist=Band',
                    '-metadata', 'album_artist=Band', '-metadata', f'title={title}',
                    '-metadata', f'track={track}',
                    *(arg for tag in tags for arg in ('-metadata', tag)), str(path)], check=True)


def reference_gain(paths):
    """Jellyfin's measurement: -18 minus the integrated loudness of the files played in order."""
    with tempfile.NamedTemporaryFile('w', suffix='.concat') as listing:
        listing.writelines("file '{}'\n".format(str(p).replace("'", "'\\''")) for p in paths)
        listing.flush()
        output = subprocess.run(['ffmpeg', '-hide_banner', '-nostdin', '-f', 'concat', '-safe', '0',
                                 '-i', listing.name, '-af', 'ebur128=framelog=verbose', '-f', 'null', '-'],
                                capture_output=True, text=True, check=True).stderr
    lufs = next(float(m.group(1)) for line in output.splitlines()
                if (m := re.match(r'^\s+I:\s+(.*?)\s+LUFS', line)))
    return round(-18 - lufs, 4)


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    loud, single = media / 'Band' / 'Loud', media / 'Band' / 'Single'
    tone(loud / '01.flac', 440, '1.0', 'Loud', 'One', 1)
    tone(loud / '02.flac', 660, '0.25', 'Loud', 'Two', 2)
    tone(single / '01.flac', 550, '0.5', 'Single', 'Solo', 1)
    password = secrets.token_urlsafe()
    tasks = '/ScheduledTasks'
    detail, running = f'{tasks}/{TASK}', f'{tasks}/Running/{TASK}'
    day = {'Type': 'IntervalTrigger', 'IntervalTicks': 864000000000}

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        user = check.request(address, '/Users/Me', token)['Id']

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        def finish(previous):
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                task = get(detail)
                result = task.get('LastExecutionResult')
                if task['State'] == 'Idle' and result and result != previous:
                    assert result['Status'] == 'Completed', result
                    return result
                time.sleep(.05)
            raise AssertionError(f'Audio Normalization did not finish: {task}')

        last = None

        def normalize():
            nonlocal last
            get(running, method='POST', status=204)
            last = finish(last)

        def gains():
            rows = get('/Items?recursive=true&includeItemTypes=Audio,MusicAlbum')['Items']
            found = {}
            for row in rows:
                fields = {k: round(v, 4) for k, v in row.items() if k.endswith('NormalizationGain')}
                found[(row['Type'], row['Name'])] = fields
                # Item details carry the same fields as lists.
                one = get(f"/Items/{row['Id']}?userId={user}")
                assert {k: round(v, 4) for k, v in one.items() if k.endswith('NormalizationGain')} == fields
            return found

        def options(library, **changes):
            folder, = [f for f in get('/Library/VirtualFolders') if f['ItemId'] == library]
            get('/Library/VirtualFolders/LibraryOptions', method='POST', status=204,
                data={'Id': library, 'LibraryOptions': dict(folder['LibraryOptions'], **changes)})

        def refresh():
            get('/Library/Refresh', method='POST', status=204)

        def stored():
            with closing(sqlite3.connect(directory / 'test.db')) as db:
                return db.execute('SELECT count(*) FROM loudness').fetchone()[0]

        # Jellyfin 12.4 lists the task in every filter, with a daily schedule.
        listed = {t['Key']: t for t in get(tasks)}['AudioNormalization']
        assert {k: listed[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers', 'State')} == {
            'Id': TASK, 'Name': 'Audio Normalization', 'Description': 'Scans files for audio normalization data.',
            'Category': 'Library', 'IsHidden': False, 'Triggers': [day], 'State': 'Idle'}, listed
        assert get(tasks)[0]['Key'] == 'AudioNormalization'
        for query in ('isHidden=true', 'isHidden=false', 'isEnabled=true', 'isEnabled=false'):
            assert 'AudioNormalization' in [t['Key'] for t in get(f'{tasks}?{query}')], query
        assert get(detail) == listed

        none = {('Audio', 'One'): {}, ('Audio', 'Two'): {}, ('Audio', 'Solo'): {},
                ('MusicAlbum', 'Loud'): {}, ('MusicAlbum', 'Single'): {}}
        # Loudness scanning is off by default, so nothing is measured.
        normalize()
        assert gains() == none and stored() == 0

        # A music library added over one album scans only its tracks.
        query = urlencode({'name': 'Singles', 'collectionType': 'music', 'paths': str(single.resolve())})
        get('/Library/VirtualFolders?' + query, method='POST', status=204,
            data={'LibraryOptions': {'EnableLUFSScan': True}})
        singles, = [f['ItemId'] for f in get('/Library/VirtualFolders') if f['Name'] == 'Singles']
        normalize()
        # A one-track album gets no album gain.
        assert gains() == {**none, ('Audio', 'Solo'): {'NormalizationGain': 9.7}}

        # The built-in music library holds every track. Values match Jellyfin 12.4's.
        options(MUSIC, EnableLUFSScan=True)
        normalize()
        measured = {
            ('Audio', 'One'): {'NormalizationGain': 3.8, 'AlbumNormalizationGain': 6.5},
            ('Audio', 'Two'): {'NormalizationGain': 15.6, 'AlbumNormalizationGain': 6.5},
            ('Audio', 'Solo'): {'NormalizationGain': 9.7},
            ('MusicAlbum', 'Loud'): {'NormalizationGain': 6.5},
            ('MusicAlbum', 'Single'): {},
        }
        assert gains() == measured
        rows = get('/Items?recursive=true&includeItemTypes=Audio&searchTerm=One')['Items']
        assert rows[0]['NormalizationGain'] == 3.7999992, rows
        assert stored() == 3

        # An unchanged rescan keeps every measurement, and a rerun has nothing to measure.
        refresh()
        normalize()
        assert gains() == measured and stored() == 3

        # Measurements stay when scanning is turned off, as in Jellyfin, but a replaced file
        # and an album whose tracks changed lose theirs until they are measured again.
        options(MUSIC, EnableLUFSScan=False)
        options(singles, EnableLUFSScan=False)
        tone(single / '02.flac', 330, '0.1', 'Single', 'Duo', 2)
        tone(loud / '01.flac', 440, '0.1', 'Loud', 'One', 1, seconds=5)
        tone(loud / '03.flac', 220, '0.05', 'Loud', 'Three', 3)
        refresh()
        normalize()
        stale = {
            ('Audio', 'One'): {}, ('Audio', 'Two'): {'NormalizationGain': 15.6},
            ('Audio', 'Three'): {}, ('Audio', 'Solo'): {'NormalizationGain': 9.7}, ('Audio', 'Duo'): {},
            ('MusicAlbum', 'Loud'): {}, ('MusicAlbum', 'Single'): {},
        }
        assert gains() == stale

        options(MUSIC, EnableLUFSScan=True)
        normalize()
        album = reference_gain([loud / '01.flac', loud / '02.flac', loud / '03.flac'])
        pair = reference_gain([single / '01.flac', single / '02.flac'])
        assert pair == 9.9, pair
        remeasured = {
            ('Audio', 'One'): {'NormalizationGain': reference_gain([loud / '01.flac']), 'AlbumNormalizationGain': album},
            ('Audio', 'Two'): {'NormalizationGain': 15.6, 'AlbumNormalizationGain': album},
            ('Audio', 'Three'): {'NormalizationGain': reference_gain([loud / '03.flac']), 'AlbumNormalizationGain': album},
            ('Audio', 'Solo'): {'NormalizationGain': 9.7, 'AlbumNormalizationGain': pair},
            ('Audio', 'Duo'): {'NormalizationGain': reference_gain([single / '02.flac']), 'AlbumNormalizationGain': pair},
            ('MusicAlbum', 'Loud'): {'NormalizationGain': album},
            ('MusicAlbum', 'Single'): {'NormalizationGain': pair},
        }
        assert gains() == remeasured
        assert remeasured[('Audio', 'One')]['NormalizationGain'] == 23.8

        # Removing a track drops its measurement, and an album left with one track keeps none.
        (single / '02.flac').unlink()
        refresh()
        normalize()
        after = dict(remeasured)
        del after[('Audio', 'Duo')]
        after[('Audio', 'Solo')] = {'NormalizationGain': 9.7}
        after[('MusicAlbum', 'Single')] = {}
        assert gains() == after and stored() == 4
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            assert db.execute('SELECT count(*) FROM album_loudness').fetchone()[0] == 2

        # Jellyfin 12.4 reports tagged track gains before its task runs. Its file scanner
        # does not persist the album tag, so the album still receives a measured gain.
        tagged = media / 'Band' / 'Tagged'
        first, second = tagged / '01.flac', tagged / '02.flac'
        tone(first, 440, '1.0', 'Tagged', 'Tagged song', 1,
             tags=('REPLAYGAIN_TRACK_GAIN=-7.13 dB', 'REPLAYGAIN_ALBUM_GAIN=+2.35 DB'))
        tone(second, 660, '0.25', 'Tagged', 'Invalid gain', 2,
             tags=('replaygain_track_gain=NaN dB',))
        refresh()
        before = gains()
        assert before['Audio', 'Tagged song'] == {'NormalizationGain': -7.13}
        assert before['Audio', 'Invalid gain'] == before['MusicAlbum', 'Tagged'] == {}
        normalize()
        album_gain = reference_gain([first, second])
        normalized = gains()
        assert normalized['Audio', 'Tagged song'] == {'NormalizationGain': -7.13,
                                                       'AlbumNormalizationGain': album_gain}
        assert normalized['Audio', 'Invalid gain'] == {'NormalizationGain': reference_gain([second]),
                                                        'AlbumNormalizationGain': album_gain}
        assert normalized['MusicAlbum', 'Tagged'] == {'NormalizationGain': album_gain}
        assert stored() == 5
        # Replacing the file removes the old tag. Keep the new measured value separate.
        tone(first, 440, '1.0', 'Tagged', 'Tagged song', 1, seconds=3)
        refresh()
        assert gains()['Audio', 'Tagged song'] == {}
        normalize()
        assert gains()['Audio', 'Tagged song']['NormalizationGain'] == reference_gain([first])
        assert stored() == 6
        tone(first, 440, '1.0', 'Tagged', 'Tagged song', 1,
             tags=('replaygain_track_gain=+2.25DB',))
        refresh()
        assert gains()['Audio', 'Tagged song'] == {'NormalizationGain': 2.25}

    # Simulate upgrading a previously scanned library. The one-time reprobe also fills
    # ReplayGain tags on tracks whose files have not changed.
    with closing(sqlite3.connect(directory / 'test.db')) as db:
        db.execute("DELETE FROM settings WHERE key='replay_gain'")
        db.execute("DROP TABLE replay_gain")
        db.commit()

    # Opus stores the Vorbis comment on the stream instead of the container.
    tone(media / 'Opus.opus', 550, '0.5', 'Other', 'Opus', 1, tags=('REPLAYGAIN_TRACK_GAIN=0 dB',))
    # A corrupt track fails alone; the run completes and the rest keep their values.
    (loud / '03.flac').write_bytes(b'fLaC' + bytes(64))
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        previous = check.request(address, detail, token).get('LastExecutionResult')
        check.request(address, running, token, method='POST', status=204)
        deadline = time.monotonic() + 60
        while (task := check.request(address, detail, token))['State'] != 'Idle' or \
                task.get('LastExecutionResult') == previous:
            assert time.monotonic() < deadline, task
            time.sleep(.05)
        assert task['LastExecutionResult']['Status'] == 'Completed'
        rows = check.request(address, '/Items?recursive=true&includeItemTypes=Audio', token)['Items']
        assert next(r for r in rows if r['Name'] == 'Tagged song')['NormalizationGain'] == 2.25
        assert next(r for r in rows if r['Name'] == 'Opus')['NormalizationGain'] == 0
        assert {r['Name']: round(r.get('NormalizationGain', 0), 4) for r in rows if r['Name'] in ('One', 'Two')} == \
            {'One': 23.8, 'Two': 15.6}
    print('PASS: audio normalization task, ReplayGain, enabled libraries, track and album gains, upgrades and removals')


if __name__ == '__main__':
    import sys

    sys.path.insert(0, str(Path(__file__).parent))
    import check as harness

    with tempfile.TemporaryDirectory() as folder:
        run(harness, Path(folder))
