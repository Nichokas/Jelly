"""Exercise embedded Matroska and MOV text subtitles on a temporary server."""

import json
import os
import secrets
import sqlite3
import subprocess
from contextlib import closing

ASS = r"""[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:02.25,0:00:04.00,Default,,0,0,0,,{\i1}Hola{\i0}
"""


def mux(output, *subtitles, codec='copy', extra=()):
    inputs, maps = [], ['-map', '0:v']
    for number, path in enumerate(subtitles, 1):
        inputs += ['-i', path]
        maps += ['-map', f'{number}:s']
    subprocess.run([
        'ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'color=s=32x32:r=4:d=6',
        *inputs, *maps, '-c:v', 'libx264', '-c:s', codec, *extra, output,
    ], check=True)


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    english = directory / 'eng.srt'
    english.write_text('1\n00:00:01,500 --> 00:00:03,000\nHello\n\n'
                       '2\n00:00:04,000 --> 00:00:05,000\nGoodbye\nfriend\n')
    spanish = directory / 'spa.ass'
    spanish.write_text(ASS)
    movie = media / 'Muxed.mkv'
    mux(movie, english, spanish, extra=[
        '-metadata:s:s:0', 'language=eng', '-disposition:s:0', 'default',
        '-metadata:s:s:1', 'language=spa', '-metadata:s:s:1', 'title=Signs',
        '-disposition:s:1', 'forced'])
    for ext in ('mp4', 'm4v', 'mov'):
        mux(media / f'Quicktime {ext}.{ext}', english, codec='mov_text',
            extra=['-metadata:s:s:0', 'language=eng', '-disposition:s:0', 'default'])
    movie.with_suffix('.fre.srt').write_text('1\n00:00:00,000 --> 00:00:01,000\nBonjour\n')
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, status=200, **headers):
            return check.request(address, path, token, status=status, **headers)

        def text(path, status=200):
            return get(path, status)[1].decode()

        items = get('/Items?includeItemTypes=Movie&fields=MediaSources')['Items']
        item = next(entry for entry in items if entry['Name'] == 'Muxed')
        video = item['Id']
        tracks = item['MediaSources'][0]['MediaStreams']
        assert [(t['Type'], t['Index'], t['IsExternal']) for t in tracks] == [
            ('Video', 0, False), ('Subtitle', 1, False), ('Subtitle', 2, False), ('Subtitle', 3, True)]
        eng, spa, fre = tracks[1:]
        base = f'/Videos/{video}/{video}/Subtitles/'
        assert eng['Codec'] == 'subrip' and eng['Language'] == 'eng' and eng['IsDefault']
        assert spa['Codec'] == 'ass' and spa['Title'] == 'Signs' and spa['IsForced']
        for track in (eng, spa):
            assert track['IsTextSubtitleStream'] and track['SupportsExternalStream']
            assert track['DeliveryMethod'] == 'External' and track['IsExternalUrl'] is False
            assert track['DeliveryUrl'] == f"{base}{track['Index']}/Stream.vtt"
        assert eng['DisplayTitle'] == 'English - Default - SUBRIP'
        assert spa['DisplayTitle'] == 'Signs - Spanish - Forced - ASS'
        assert fre['DeliveryUrl'] == base + '3/Stream.vtt'
        playback = get(f'/Items/{video}/PlaybackInfo')['MediaSources'][0]['MediaStreams']
        assert playback == tracks == get(f'/Items/{video}')['MediaStreams']

        check.request(address, eng['DeliveryUrl'], status=401)
        check.request(address, eng['DeliveryUrl'] + '?api_key=wrong', status=401)
        srt = text(base + '1/Stream.srt')
        assert srt.replace('\r\n', '\n') == (
            '1\n00:00:01,500 --> 00:00:03,000\nHello\n\n'
            '2\n00:00:04,000 --> 00:00:05,000\nGoodbye\nfriend\n\n'), srt
        headers, body = get(eng['DeliveryUrl'])
        assert headers['Content-Type'].startswith('text/vtt')
        assert headers['X-Content-Type-Options'] == 'nosniff'
        assert body.decode() == ('WEBVTT\n\n00:00:01.500 --> 00:00:03.000\nHello\n\n'
                                 '00:00:04.000 --> 00:00:05.000\nGoodbye\nfriend\n\n')
        assert check.request(address, eng['DeliveryUrl'] + '?api_key=' + token)[1] == body
        events = json.loads(text(base + '1/Stream.js'))['TrackEvents']
        assert events == [
            {'Id': '1', 'Text': 'Hello', 'StartPositionTicks': 15000000, 'EndPositionTicks': 30000000},
            {'Id': '2', 'Text': 'Goodbye\nfriend', 'StartPositionTicks': 40000000, 'EndPositionTicks': 50000000}]
        assert '00:00:02.250 --> 00:00:04.000\n<i>Hola</i>\n' in text(spa['DeliveryUrl'])
        assert '<font size="20"><i>Hola</i></font>' in text(base + '2/Stream.srt')
        assert 'Bonjour' in text(fre['DeliveryUrl'])

        clipped = text(base + '1/20000000/Stream.vtt?endPositionTicks=45000000')
        assert clipped == ('WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n\n'
                           '00:00:02.000 --> 00:00:02.500\nGoodbye\nfriend\n\n'), clipped
        copied = text(base + '1/Stream.vtt?startPositionTicks=35000000&copyTimestamps=true')
        assert 'Hello' not in copied and '00:00:04.000 --> 00:00:05.000' in copied
        clipped_srt = text(base + '1/Stream.srt?startPositionTicks=20000000')
        assert clipped_srt.startswith('1\n00:00:00,000 --> 00:00:01,000\nHello\n'), clipped_srt
        get(base + '1/Stream.vtt?startPositionTicks=30000000&endPositionTicks=10000000', 400)

        headers, manifest = get(base + '1/subtitles.m3u8?segmentLength=4', Accept='application/x-mpegURL')
        assert headers['Content-Type'] == 'application/x-mpegURL'
        segments = [line for line in manifest.decode().splitlines() if line.startswith('Stream.vtt')]
        assert segments == [
            'Stream.vtt?startPositionTicks=0&endPositionTicks=40000000&copyTimestamps=true&addVttTimeMap=true',
            'Stream.vtt?startPositionTicks=40000000&endPositionTicks=60000000&copyTimestamps=true&addVttTimeMap=true']
        second = text(base + '1/' + segments[1])
        assert second.startswith('WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0\n\n')
        assert '00:00:04.000 --> 00:00:05.000\nGoodbye' in second and 'Hello' not in second

        for index in ['0', '4', '99', '2147483647']:
            get(f'{base}{index}/Stream.vtt', 404)
        get(base + '1/Stream.ass', 404)
        get(f'/Videos/{video}/{"0" * 32}/Subtitles/1/Stream.vtt', 404)
        get(f'/Videos/{"0" * 32}/{"0" * 32}/Subtitles/1/Stream.vtt', 404)

        for ext in ('mp4', 'm4v', 'mov'):
            entry = next(row for row in items if row['Name'] == f'Quicktime {ext}')
            owner = entry['Id']
            stream = f'/Videos/{owner}/{owner}/Subtitles/1/'
            track, = [t for t in entry['MediaSources'][0]['MediaStreams'] if t['Type'] == 'Subtitle']
            assert track['Codec'] == 'mov_text' and track['IsTextSubtitleStream']
            assert track['SupportsExternalStream'] and track['DeliveryMethod'] == 'External'
            assert track['DeliveryUrl'] == stream + 'Stream.vtt'
            source, = get(f'/Items/{owner}/PlaybackInfo')['MediaSources']
            assert source['DefaultSubtitleStreamIndex'] == 1
            assert source['MediaStreams'][1] == track
            video_track = source['MediaStreams'][0]
            assert video_track['IsAVC'] and video_track['CodecTag'] == 'avc1'
            assert video_track['Level'] > 0 and video_track['RefFrames'] > 0
            assert video_track['IsAnamorphic'] is False
            assert get(track['DeliveryUrl'])[1] == body
            assert text(stream + 'Stream.srt') == srt
            assert json.loads(text(stream + 'Stream.js'))['TrackEvents'] == events
            assert text(stream + '20000000/Stream.vtt?endPositionTicks=45000000') == clipped
            assert get(stream + 'subtitles.m3u8?segmentLength=4', Accept='application/x-mpegURL')[1] == manifest
            assert text(stream + segments[1]) == second
            if ext == 'mp4':
                mp4_id = owner

        # A replaced file must not be decoded until a scan indexes it again.
        english.write_text('1\n00:00:00,250 --> 00:00:00,750\nReplaced\n')
        replacement = directory / 'Replacement.mkv'
        mux(replacement, english)
        replacement.replace(movie)
        stat = movie.stat()
        os.utime(movie, ns=(stat.st_atime_ns, stat.st_mtime_ns + 1_000_000_000))
        get(base + '1/Stream.srt', 404)
        outside = directory / 'Moved.mkv'
        movie.rename(outside)
        movie.symlink_to(outside)
        get(base + '1/Stream.srt', 404)
        movie.unlink()
        outside.rename(movie)
        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        tracks = get(f'/Items/{video}')['MediaStreams']
        assert [(t['Type'], t['Index']) for t in tracks] == [('Video', 0), ('Subtitle', 1), ('Subtitle', 2)]
        assert tracks[2]['IsExternal'] and 'Bonjour' in text(tracks[2]['DeliveryUrl'])
        assert '00:00:00.250 --> 00:00:00.750\nReplaced' in text(base + '1/Stream.vtt')

    # Simulate the old scan record without changing the file or its timestamps.
    with closing(sqlite3.connect(directory / 'test.db')) as db, db:
        db.execute("DELETE FROM settings WHERE key='video_profiles'")
        tracks = json.loads(db.execute('SELECT streams FROM items WHERE id=?', (mp4_id,)).fetchone()[0])
        del tracks[0]['Level']
        tracks[1]['SupportsExternalStream'] = False
        for key in ('DeliveryMethod', 'DeliveryUrl', 'IsExternalUrl'):
            del tracks[1][key]
        db.execute('UPDATE items SET streams=? WHERE id=?', (json.dumps(tracks), mp4_id))
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        restored_video, restored = get(f'/Items/{mp4_id}')['MediaStreams']
        assert restored_video['Level'] > 0
        assert restored['SupportsExternalStream'] and get(restored['DeliveryUrl'])[1] == body
    print('PASS: embedded Matroska and MOV text subtitles, SRT/WebVTT/JSON, timing, HLS, file safety and upgrade')
