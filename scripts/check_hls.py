"""Play converted video over HLS and progressive HTTP, then compare decisions with Jellyfin 12.4.

The HLS routes are not in the pinned OpenAPI document, so this suite requests them directly.
"""
import http.client
import json
import os
import secrets
import sqlite3
import struct
import subprocess
import tempfile
import time
import uuid
from array import array
from urllib.parse import parse_qsl, urljoin, urlsplit

RUNTIME = 20.0
TS_OFFSET = 10.0  # Jellyfin 12.4 MPEG-TS presentation origin, in seconds.
TONES = {1: 440, 2: 1760}


def fixture(media):
    """A 20 s H.264 and AAC Matroska file with keyframes every 3 s, two tones and a subtitle."""
    media.mkdir()
    cue = media.parent / 'cue.srt'
    cue.write_text('1\n00:00:00,000 --> 00:00:20,000\nBURNED SUBTITLE TEXT\n')
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=24',
                    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
                    '-f', 'lavfi', '-i', 'sine=frequency=1760:sample_rate=48000', '-i', str(cue),
                    '-map', '0', '-map', '1', '-map', '2', '-map', '3', '-t', str(RUNTIME),
                    '-c:v', 'libx264', '-g', '72', '-keyint_min', '72', '-sc_threshold', '0',
                    '-c:a', 'aac', '-c:s', 'srt', '-metadata:s:a:0', 'language=eng',
                    '-metadata:s:a:1', 'language=spa', str(media / 'Movie.mkv')], check=True)
    # A longer, larger file keeps the encoder busy while the lifecycle checks look at it.
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=24',
                    '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '120', '-c:v', 'libx264',
                    '-preset', 'ultrafast', '-c:a', 'aac', str(media / 'Long.mkv')], check=True)


def profile(direct=('mp4', 'hevc', 'aac'), container='ts', protocol='hls', **extra):
    return dict(DirectPlayProfiles=[dict(Type='Video', Container=direct[0], VideoCodec=direct[1],
                                         AudioCodec=direct[2])],
                TranscodingProfiles=[dict(Type='Video', Container=container, Protocol=protocol,
                                          VideoCodec='h264', AudioCodec='aac', Context='Streaming',
                                          MaxAudioChannels='2', MinSegments=1, BreakOnNonKeyFrames=True)],
                SubtitleProfiles=[dict(Format='vtt', Method='External')], **extra)


def cases(source):
    """PlaybackInfo bodies, named, for the 20 s movie with media source `source`."""
    small = [dict(Type='Video', Codec='h264', Conditions=[
        dict(Property='Height', Condition='LessThanEqual', Value='90', IsRequired=False),
        dict(Property='Width', Condition='LessThanEqual', Value='160', IsRequired=False)])]
    return {
        'remux': dict(DeviceProfile=profile(direct=('mp4', 'h264', 'aac'))),
        'transcode': dict(DeviceProfile=profile()),
        'fmp4': dict(DeviceProfile=profile(container='mp4')),
        'bitrate': dict(DeviceProfile=profile(), MaxStreamingBitrate=300000),
        'size': dict(DeviceProfile=profile(CodecProfiles=small)),
        'audio': dict(DeviceProfile=profile(), MediaSourceId=source, AudioStreamIndex=2),
        'burn': dict(DeviceProfile=dict(profile(), SubtitleProfiles=[dict(Format='pgssub', Method='Embed')]),
                     MediaSourceId=source, SubtitleStreamIndex=3),
        'embed': dict(DeviceProfile=dict(profile(direct=('mkv', 'h264', 'aac')),
                                         SubtitleProfiles=[dict(Format='pgssub', Method='Embed')]),
                      MediaSourceId=source, SubtitleStreamIndex=3),
        'progressive': dict(DeviceProfile=profile(protocol='http')),
        'direct': dict(DeviceProfile=profile(direct=('mkv', 'h264', 'aac'))),
    }


def decision(source):
    """The parts of a media source that should match Jellyfin."""
    query = dict(parse_qsl(urlsplit(source.get('TranscodingUrl') or '').query))
    url = urlsplit(source.get('TranscodingUrl') or '').path.lower()
    return dict(direct=source['SupportsDirectPlay'], transcode=source['SupportsTranscoding'],
                resource=url.rsplit('/', 1)[-1] or None,
                protocol=source.get('TranscodingSubProtocol') if url else None,
                container=source.get('TranscodingContainer'),
                **{key: query.get(key) for key in ['VideoCodec', 'AudioCodec', 'AudioStreamIndex', 'VideoBitrate',
                                                   'AudioBitrate', 'MaxWidth', 'MaxHeight', 'SegmentContainer',
                                                   'SubtitleStreamIndex', 'TranscodeReasons']},
                session=query.get('PlaySessionId') is not None, key=query.get('ApiKey') is not None,
                audio=source.get('DefaultAudioStreamIndex'), subtitle=source.get('DefaultSubtitleStreamIndex'),
                delivery=[t.get('DeliveryMethod') for t in source['MediaStreams'] if t['Type'] == 'Subtitle'])


def structure(text):
    """A playlist with query strings removed, so two servers' playlists can be compared."""
    return [line.split('?', 1)[0].replace('URI="hls1', 'hls1') for line in text.splitlines()]


def fetch(address, path, token=None, method='GET', status=200, **extra_headers):
    connection = http.client.HTTPConnection(address, timeout=120)
    headers = {'X-Emby-Token': token} if token else {}
    connection.request(method, path, headers=headers | extra_headers)
    response = connection.getresponse()
    body = response.read()
    connection.close()
    assert response.status == status, (method, path.split('?')[0], response.status, body[:200])
    return response, body


def probe(data, *entries):
    # A file, not a pipe, so FFprobe can read the end of the segment for its duration.
    with tempfile.NamedTemporaryFile() as segment:
        segment.write(data)
        segment.flush()
        output = subprocess.run(['ffprobe', '-v', 'error', '-of', 'json', *entries, '-i', segment.name],
                                capture_output=True, check=True).stdout
    return json.loads(output)


def frequency(data):
    """The dominant tone of the first audio track, from zero crossings of mono PCM."""
    pcm = subprocess.run(['ffmpeg', '-v', 'error', '-i', 'pipe:0', '-map', '0:a:0', '-ac', '1', '-ar', '48000',
                          '-f', 's16le', 'pipe:1'], input=data, capture_output=True, check=True).stdout
    samples = array('h', pcm[:len(pcm) // 2 * 2])
    crossings = sum(1 for a, b in zip(samples, samples[1:]) if (a < 0) != (b < 0))
    return crossings / 2 / (len(samples) / 48000)


def frame(data, at=0.5):
    """Raw RGB pixels of one decoded frame `at` seconds into a segment."""
    return subprocess.run(['ffmpeg', '-v', 'error', '-i', 'pipe:0', '-ss', str(at), '-frames:v', '1',
                           '-f', 'rawvideo', '-pix_fmt', 'gray', 'pipe:1'],
                          input=data, capture_output=True, check=True).stdout


def playlist_segments(address, master_url):
    """Follows a master playlist and returns the media playlist and absolute segment URLs."""
    _, master = fetch(address, master_url)
    variant = [line for line in master.decode().splitlines() if line and not line.startswith('#')]
    assert len(variant) == 1
    main_url = urljoin(master_url, variant[0])
    _, main = fetch(address, main_url)
    text = main.decode()
    urls = [urljoin(main_url, line) for line in text.splitlines() if line and not line.startswith('#')]
    init = [urljoin(main_url, line.split('"')[1]) for line in text.splitlines() if line.startswith('#EXT-X-MAP')]
    return master.decode(), text, init, urls


def children(pid):
    """FFmpeg processes started by `pid`, with their state letter."""
    found = []
    for entry in os.listdir('/proc'):
        if not entry.isdigit():
            continue
        try:
            with open(f'/proc/{entry}/stat') as handle:
                fields = handle.read().rsplit(')', 1)[1].split()
            with open(f'/proc/{entry}/comm') as handle:
                name = handle.read().strip()
        except OSError:
            continue
        if int(fields[1]) == pid and name == 'ffmpeg':
            found.append(fields[0])
    return found


def wait_for(predicate, seconds=10):
    deadline = time.monotonic() + seconds
    while not predicate():
        assert time.monotonic() < deadline, 'Timed out'
        time.sleep(.1)


KEYFRAME_TASK = 'f302d80f31bcacf76f979d277d448581'


def cached_keyframes(directory, name):
    """The keyframe cache row of a fixture file: size, modification time and times."""
    with sqlite3.connect(directory / 'test.db', timeout=10) as db:
        row = db.execute('SELECT k.size, k.mtime_ns, k.times FROM keyframes k JOIN items i ON i.id=k.item_id '
                         'WHERE i.path=?', (f'{name}.mkv',)).fetchone()
    if row:
        return row[0], row[1], list(struct.unpack(f'<{len(row[2]) // 8}d', row[2]))


def set_keyframes(directory, name, times):
    with sqlite3.connect(directory / 'test.db', timeout=10) as db:
        db.execute('UPDATE keyframes SET times=? WHERE item_id=(SELECT id FROM items WHERE path=?)',
                   (struct.pack(f'<{len(times)}d', *times), f'{name}.mkv'))


def extract_keyframes(check, address, token):
    """Runs the Keyframe Extractor by hand, as the dashboard does, and waits for it to finish."""
    detail = f'/ScheduledTasks/{KEYFRAME_TASK}'
    before = check.request(address, detail, token).get('LastExecutionResult')
    check.request(address, f'/ScheduledTasks/Running/{KEYFRAME_TASK}', token, method='POST', status=204)
    wait_for(lambda: (task := check.request(address, detail, token))['State'] == 'Idle'
             and task.get('LastExecutionResult') not in (None, before), 60)
    task = check.request(address, detail, token)
    assert task['Key'] == 'KeyframeExtraction' and task['Name'] == 'Keyframe Extractor', task
    assert task['LastExecutionResult']['Status'] == 'Completed', task['LastExecutionResult']


def keyframe_task(check, directory, password):
    """With conversion disabled, the task caches each video's keyframes, keyed by size and mtime."""
    movie = directory / 'media' / 'Movie.mkv'
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        fetch(address, f'/ScheduledTasks/Running/{KEYFRAME_TASK}', method='POST', status=401)
        assert cached_keyframes(directory, 'Movie') is None
        extract_keyframes(check, address, token)
        stat = movie.stat()
        size, mtime, times = cached_keyframes(directory, 'Movie')
        assert (size, mtime) == (stat.st_size, stat.st_mtime_ns), (size, mtime)
        assert times == [0.0, 3.0, 6.0, 9.0, 12.0, 15.0, 18.0], times
        assert cached_keyframes(directory, 'Long')[2][0] == 0.0
        # An unchanged file keeps its entry; a changed modification time replaces it.
        set_keyframes(directory, 'Movie', [0.0, 10.0])
        extract_keyframes(check, address, token)
        assert cached_keyframes(directory, 'Movie')[2] == [0.0, 10.0]
        os.utime(movie, ns=(stat.st_atime_ns, stat.st_mtime_ns + 5_000_000_000))
        extract_keyframes(check, address, token)
        size, mtime, times = cached_keyframes(directory, 'Movie')
        assert mtime == movie.stat().st_mtime_ns and times[1] == 3.0 and len(times) == 7, (mtime, times)


def hdr(check, directory):
    """A copied HDR picture comes with an SDR entry, and playlists repeat what the client wrote."""
    directory = directory / 'hdr'
    media = directory / 'media'
    media.mkdir(parents=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=24', '-t', '4',
                    '-c:v', 'libx265', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p10le', '-x265-params',
                    'log-level=none:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited',
                    '-color_primaries', 'bt2020', '-color_trc', 'smpte2084', '-colorspace', 'bt2020nc',
                    str(media / 'Bright.mkv')], check=True)
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)
        bright, = check.request(address, '/Items?recursive=true&includeItemTypes=Movie', token)['Items']
        query = f'MediaSourceId={bright["Id"]}&VideoCodec=hevc,h264&SegmentContainer=mp4&hevc-Level=153&Unknown=Kept&ApiKey={token}'
        master = fetch(address, f"/videos/{bright['Id']}/master.m3u8?{query}")[1].decode()
        first, second = [line for line in master.splitlines() if line.startswith('#EXT-X-STREAM-INF')]
        assert 'VIDEO-RANGE=PQ' in first and 'CODECS="hvc1.2.4.L' in first, master
        assert 'VIDEO-RANGE=SDR' in second and 'CODECS="avc1.' in second, master
        copied, converted = [line for line in master.splitlines() if line.startswith('main.m3u8')]
        assert copied == f'main.m3u8?{query}', copied
        assert 'VideoCodec=h264&AllowVideoStreamCopy=false' in converted and 'Unknown=Kept' in converted, converted


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
    keyframe_task(check, directory, password)
    settings = {'JFRS_TRANSCODE_LIMIT': '1', 'JFRS_TRANSCODE_IDLE_SECONDS': '3', 'JFRS_ADMIN': '1'}
    with check.server(directory, password, transcode=True, settings=settings) as (address, pid):
        token = check.login(address, password)
        items = check.request(address, '/Items?recursive=true&includeItemTypes=Movie', token)['Items']
        ids = {item['Name']: item['Id'] for item in items}
        movie = ids['Movie']
        info = f'/Items/{movie}/PlaybackInfo'

        def play(name):
            response = check.request(address, info, token, data=cases(movie)[name])
            return response, response['MediaSources'][0]

        # Decisions and URLs.
        response, source = play('transcode')
        url = source['TranscodingUrl']
        query = dict(parse_qsl(urlsplit(url).query))
        assert not source['SupportsDirectPlay'] and source['SupportsTranscoding']
        assert source['TranscodingSubProtocol'] == 'hls' and source['TranscodingContainer'] == 'ts'
        assert urlsplit(url).path == f'/videos/{uuid.UUID(movie)}/master.m3u8'
        assert query['PlaySessionId'] == response['PlaySessionId'] and query['ApiKey'] == token
        assert query['TranscodeReasons'] == 'ContainerNotSupported,VideoCodecNotSupported'
        assert query['EnableAudioVbrEncoding'] == 'true' and query['MaxFramerate'] == '24'
        assert query['MinSegments'] == '1' and query['h264-profile'] == 'high'
        # The audio keeps the rate of the original track, and the video gets the rest of the limit.
        assert int(query['VideoBitrate']) + int(query['AudioBitrate']) == 8000000
        runtime = source['RunTimeTicks'] / 1e7
        assert abs(runtime - RUNTIME) < 0.1
        assert play('direct')[1]['SupportsDirectPlay']

        # The playlists use the access key from the URL, like hls.js in Jellyfin Web.
        master, main, _, urls = playlist_segments(address, url)
        assert master.startswith('#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=')
        # 12.4 estimates both AAC tracks before scaling the remaining video
        # budget. Only the selected mono stream contributes to output audio, at most
        # 128 kbit/s for each channel.
        container_rate = int((directory / 'media/Movie.mkv').stat().st_size * 8 / runtime)
        picture = container_rate - 2 * 192000
        bandwidth = round(picture * 2.5) * 4 + min(int(query['AudioBitrate']), 128000) if picture > 0 else container_rate
        assert f'BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={bandwidth},' in master, master
        assert 'RESOLUTION=320x180' in master and 'CODECS="avc1.64' in master and 'FRAME-RATE=24' in master
        lines = main.splitlines()
        assert lines[:5] == ['#EXTM3U', '#EXT-X-PLAYLIST-TYPE:VOD', '#EXT-X-VERSION:3',
                             '#EXT-X-TARGETDURATION:6', '#EXT-X-MEDIA-SEQUENCE:0'] and lines[-1] == '#EXT-X-ENDLIST'
        lengths = [float(line[8:].split(',')[0]) for line in lines if line.startswith('#EXTINF:')]
        assert len(lengths) == len(urls) == 4 and lengths[:3] == [6.0] * 3, lengths
        assert abs(sum(lengths) - runtime) < 0.001, lengths
        fetch(address, urlsplit(urls[0]).path, status=401)

        # Every segment decodes, starts where the playlist says and the total covers the runtime.
        total, starts = b'', []
        for segment in urls:
            data = fetch(address, segment)[1]
            stream = probe(data, '-show_streams', '-show_format')
            codecs = sorted(track['codec_name'] for track in stream['streams'])
            assert codecs == ['aac', 'h264'], codecs
            starts.append(float(stream['format']['start_time']))
            end = starts[-1] + float(stream['format']['duration'])
            total += data
        partial, prefix = fetch(address, urls[0], status=206, Range='bytes=0-187')
        assert partial.getheader('Accept-Ranges') == 'bytes' and prefix == total[:188]
        expected = [TS_OFFSET + sum(lengths[:i]) for i in range(len(lengths))]
        assert all(abs(a - b) < 0.1 for a, b in zip(starts, expected)), (starts, expected)
        assert abs(end - TS_OFFSET - runtime) < 0.1, end
        assert abs(frequency(total) - TONES[1]) < 30

        # Remuxing copies the original video, so the decoded pixels match the source exactly.
        _, source = play('remux')
        assert source['TranscodingUrl'] and 'ContainerNotSupported' in source['TranscodingUrl']
        _, _, _, remuxed = playlist_segments(address, source['TranscodingUrl'])
        original = (directory / 'media' / 'Movie.mkv').read_bytes()
        assert frame(fetch(address, remuxed[1])[1], 0) == frame(original, 6.0)
        # Reusing a session with a different segment length must not reuse
        # the data previously served for the same index.
        _, _, _, shorter = playlist_segments(address, source['TranscodingUrl'] + '&SegmentLength=3')
        assert len(shorter) == 7 and frame(fetch(address, shorter[1])[1], 0) == frame(original, 3.0)
        _, _, _, uneven = playlist_segments(address, source['TranscodingUrl'] + '&SegmentLength=4')
        assert len(uneven) == 5
        for index, second in [(1, 6), (2, 9), (3, 12), (4, 18)]:
            assert frame(fetch(address, uneven[index])[1], 0) == frame(original, second)
        fetch(address, source['TranscodingUrl'] + '&SegmentLength=NaN', status=400)

        # Remuxed playlists follow the persistent keyframe cache instead of probing again.
        set_keyframes(directory, 'Movie', [0.0, 10.0])
        _, source = play('remux')
        _, cached, _, _ = playlist_segments(address, source['TranscodingUrl'])
        cached = [float(line[8:].split(',')[0]) for line in cached.splitlines() if line.startswith('#EXTINF')]
        assert cached[0] == 10.0 and len(cached) == 2 and abs(sum(cached) - runtime) < 0.001, cached
        with sqlite3.connect(directory / 'test.db', timeout=10) as db:
            db.execute('DELETE FROM keyframes')
        _, source = play('remux')
        _, _, _, probed = playlist_segments(address, source['TranscodingUrl'])
        assert len(probed) == 4 and len(cached_keyframes(directory, 'Movie')[2]) == 7

        # Seeking: a far segment restarts the encoder there, and a decoded frame shows that time.
        _, source = play('transcode')
        _, _, _, fresh = playlist_segments(address, source['TranscodingUrl'] + '&EnableAutoStreamCopy=false&SegmentLength=3')
        late = fetch(address, fresh[5])[1]
        assert abs(float(probe(late, '-show_format')['format']['start_time']) - TS_OFFSET - 15.0) < 0.1
        assert frame(late, 0) and abs(len(frame(late, 0)) - 320 * 180) == 0
        early = fetch(address, fresh[1])[1]
        assert abs(float(probe(early, '-show_format')['format']['start_time']) - TS_OFFSET - 3.0) < 0.1

        # Fragmented MP4: an initialization segment plus media segments.
        _, source = play('fmp4')
        assert source['TranscodingContainer'] == 'mp4'
        _, text, init, urls = playlist_segments(address, source['TranscodingUrl'])
        assert '#EXT-X-VERSION:7' in text and len(init) == 1 and urls[0].split('?')[0].endswith('/0.mp4')
        head = fetch(address, init[0])[1]
        joined = head + fetch(address, urls[3])[1]
        stream = probe(joined, '-show_streams', '-show_format')
        assert sorted(track['codec_name'] for track in stream['streams']) == ['aac', 'h264']
        assert abs(float(stream['format']['start_time']) - 18.0) < 0.1
        assert frame(joined, 0)

        # Caps: total bitrate and picture size.
        _, source = play('bitrate')
        query = dict(parse_qsl(urlsplit(source['TranscodingUrl']).query))
        assert int(query['VideoBitrate']) + int(query['AudioBitrate']) == 300000
        assert query['TranscodeReasons'] == 'ContainerBitrateExceedsLimit'
        _, _, _, urls = playlist_segments(address, source['TranscodingUrl'])
        size = sum(len(fetch(address, segment)[1]) for segment in urls)
        assert size * 8 / RUNTIME < 300000 * 1.5, size * 8 / RUNTIME
        # libx264 records the effective rate-control settings in its SEI message.
        encoding = '/System/Configuration/encoding'
        check.request(address, encoding, token, data={'H264Crf': 19}, status=204)
        _, source = play('size')
        assert '&MaxWidth=160&MaxHeight=90' in source['TranscodingUrl']
        master, _, _, urls = playlist_segments(address, source['TranscodingUrl'])
        assert 'RESOLUTION=160x90' in master and len(urls) == 7
        segment = fetch(address, urls[0])[1]
        assert b'crf=19.0' in segment
        video = probe(segment, '-show_streams', '-select_streams', 'v')['streams'][0]
        assert (video['width'], video['height']) == (160, 90)
        assert video['level'] == 12 and 'avc1.64000C' in master, (video['level'], master)

        # The selected audio track and a burned subtitle.
        _, source = play('audio')
        assert source['DefaultAudioStreamIndex'] == 2 and '&AudioStreamIndex=2' in source['TranscodingUrl']
        _, _, _, urls = playlist_segments(address, source['TranscodingUrl'])
        assert abs(frequency(fetch(address, urls[1])[1]) - TONES[2]) < 60
        assert play('embed')[1]['SupportsDirectPlay']
        _, source = play('burn')
        assert not source['SupportsDirectPlay'] and 'SubtitleMethod=Encode' in source['TranscodingUrl']
        track = next(t for t in source['MediaStreams'] if t['Index'] == 3)
        assert track['DeliveryMethod'] == 'Encode' and 'DeliveryUrl' not in track and 'IsExternalUrl' not in track
        _, _, _, burned = playlist_segments(address, source['TranscodingUrl'])
        _, _, _, clean = playlist_segments(address, source['TranscodingUrl'].replace('SubtitleMethod=Encode',
                                                                                     'SubtitleMethod=External'))
        drawn, plain = frame(fetch(address, burned[2])[1]), frame(fetch(address, clean[2])[1])
        assert len(drawn) == len(plain) and drawn != plain
        bottom = slice(len(plain) * 3 // 4, len(plain))
        changed = sum(1 for a, b in zip(drawn[bottom], plain[bottom]) if abs(a - b) > 40)
        assert changed > 200, changed

        # Progressive conversion over HTTP.
        check.request(address, encoding, token, data={'H264Crf': 21}, status=204)
        _, source = play('progressive')
        assert source['TranscodingSubProtocol'] == 'http' and '/stream.ts?' in source['TranscodingUrl']
        data = check.request(address, source['TranscodingUrl'] + '&MaxWidth=160', token)[1]
        assert b'crf=21.0' in data
        assert sorted(t['codec_name'] for t in probe(data, '-show_streams')['streams']) == ['aac', 'h264']

        # Lifecycle: one process per session, stopped by DELETE, by a stop report, or when idle.
        long_info = f"/Items/{ids['Long']}/PlaybackInfo"

        def start(name='transcode'):
            response = check.request(address, long_info, token, data=cases(ids['Long'])[name])
            source = response['MediaSources'][0]
            url = source['TranscodingUrl'] + '&EnableAutoStreamCopy=false&SegmentLength=3'
            _, _, _, urls = playlist_segments(address, url)
            fetch(address, urls[0])
            return response['PlaySessionId'], urls

        session, urls = start()
        assert len(children(pid)) == 1
        fetch(address, f'/Videos/ActiveEncodings?deviceId=x&playSessionId={session}', token, 'DELETE', 204)
        assert children(pid) == []
        fetch(address, '/Videos/ActiveEncodings?deviceId=x', token, 'DELETE', 400)
        session, urls = start()
        fetch(address, urls[30])
        assert len(children(pid)) == 1, 'A seek replaces the running encoder'
        check.request(address, '/Sessions/Playing/Stopped', token, status=204,
                      data={'ItemId': ids['Long'], 'PlaySessionId': session, 'PositionTicks': 0})
        wait_for(lambda: children(pid) == [])
        session, urls = start()
        wait_for(lambda: children(pid) == [], 15)
        cache = directory / 'test.db.transcodes'
        wait_for(lambda: not [p for p in cache.iterdir() if p.name.startswith('job-')], 15)
        fetch(address, urls[1])
        assert len(children(pid)) == 1, 'An expired job restarts on request'

        # A second session cannot take the only slot from one that is playing.
        busy = check.request(address, long_info, token, data=cases(ids['Long'])['transcode'])
        url = busy['MediaSources'][0]['TranscodingUrl'] + '&DeviceId=another&EnableAutoStreamCopy=false'
        _, _, _, second = playlist_segments(address, url)
        fetch(address, second[0], status=429)

        # A remux-only viewer can play the original tracks but cannot force an encode.
        user = check.request(address, '/Users/Me', token)['Id']

        def policy(video, remux):
            current = check.request(address, '/Users/Me', token)['Policy']
            check.request(address, f'/Users/{user}/Policy', token, status=204, data=current | {
                'EnableVideoPlaybackTranscoding': video, 'EnableAudioPlaybackTranscoding': video,
                'EnablePlaybackRemuxing': remux})

        policy(False, True)
        fetch(address, urls[2], status=403)
        source, = check.request(address, info, token, data=cases(movie)['size'])['MediaSources']
        fetch(address, source['TranscodingUrl'], status=403)
        _, source = play('fmp4')
        master = source['TranscodingUrl']
        _, _, init, segments = playlist_segments(address, master)
        for option in ('AllowVideoStreamCopy=false', 'AllowAudioStreamCopy=false'):
            fetch(address, segments[0] + '&' + option, status=403)
        times = cached_keyframes(directory, 'Movie')[2]
        set_keyframes(directory, 'Movie', [0.0])
        fetch(address, master, status=403)
        set_keyframes(directory, 'Movie', times)
        policy(False, False)
        fetch(address, init[0], status=403)
        source, = check.request(address, info, token, data=cases(movie)['fmp4'])['MediaSources']
        assert not source['SupportsTranscoding'] and 'TranscodingUrl' not in source
        policy(True, True)
    assert children(pid) == []
    sidecar_profiles(check, directory, password)
    print('PASS: Keyframe Extractor cache, HLS and progressive conversion, remux, seeking, caps, tracks, burn-in and encoder lifecycle')
    hdr(check, directory)


def sidecar_profiles(check, directory, password):
    """A standalone subtitle cannot use an embedded-only device profile."""
    (directory / 'media/Movie.eng.srt').write_text('1\n00:00:01,000 --> 00:00:02,000\nSidecar\n')
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)
        items = check.request(address, '/Items?recursive=true&includeItemTypes=Movie', token)['Items']
        movie = next(item['Id'] for item in items if item['Name'] == 'Movie')

        def selected(method, *formats, index=0, video='h264', convert=True, container='ts'):
            device = profile(direct=('mkv', video, 'aac'), container=container)
            device['SubtitleProfiles'] = [dict(Format=fmt, Method=method) for fmt in formats]
            body = dict(DeviceProfile=device, MediaSourceId=movie, SubtitleStreamIndex=index,
                        EnableTranscoding=convert)
            response = check.request(address, f'/Items/{movie}/PlaybackInfo', token, data=body)
            if not convert:
                source, = response['MediaSources']
                assert not source['SupportsDirectPlay'] and source['MediaStreams'][0]['DeliveryMethod'] == 'Encode'
                return
            source, = response['MediaSources']
            track = source['MediaStreams'][0]
            assert track['IsExternal'] and track['Index'] == 0 and track['Path'].endswith('.srt')
            return source, track

        # 12.4 negotiates all subtitle tracks, including those not selected.
        # An Embed profile only works for the internal track, even when both are SRT.
        selected('Embed', 'srt', convert=False)
        source, track = selected('Embed', 'srt', index=4)
        assert source['SupportsDirectPlay'] and track['DeliveryMethod'] == 'Encode'
        assert source['MediaStreams'][4]['DeliveryMethod'] == 'Embed'
        source, track = selected('Hls', 'vtt', index=-1)
        assert source['SupportsDirectPlay'] and track['DeliveryMethod'] == 'Encode'
        source, track = selected('Encode', 'srt', index=4, video='hevc')
        query = dict(parse_qsl(urlsplit(source['TranscodingUrl']).query))
        assert query['SubtitleStreamIndex'] == '4' and query['SubtitleMethod'] == 'Encode'
        assert query['TranscodeReasons'] == 'VideoCodecNotSupported,SubtitleCodecNotSupported'
        for fmt in ['srt', 'subrip', 'vtt', 'webvtt']:
            source, track = selected('External', fmt, 'vtt', 'srt')
            assert source['SupportsDirectPlay'] and track['DeliveryMethod'] == 'External'
            assert track['DeliveryUrl'].partition('?')[0].endswith(f'/0/Stream.{fmt}')
            data = fetch(address, track['DeliveryUrl'], token)[1]
            assert b'Sidecar' in data and data.startswith(b'WEBVTT') == (fmt in ['vtt', 'webvtt'])
        for method, fmt, expected in [('Embed', 'srt', 'Encode'), ('Encode', 'srt', 'Encode'), ('Hls', 'vtt', 'Hls')]:
            source, track = selected(method, fmt)
            assert not source['SupportsDirectPlay'] and track['DeliveryMethod'] == expected
            for sub in (track, source['MediaStreams'][4]):
                assert sub['DeliveryMethod'] == expected
                assert 'DeliveryUrl' not in sub and 'IsExternalUrl' not in sub
            url = source['TranscodingUrl']
            query = dict(parse_qsl(urlsplit(url).query))
            assert query['SubtitleMethod'] == expected and query['SubtitleStreamIndex'] == '0'
            master = fetch(address, url)[1].decode()
            if expected == 'Encode':
                assert '#EXT-X-MEDIA:' not in master
                continue
        # Video PTS and the WebVTT time map share an origin in both formats.
        for container, offset in [('ts', TS_OFFSET), ('mp4', 0)]:
            source, _ = selected('Hls', 'vtt', container=container)
            url = source['TranscodingUrl']
            master, _, init, urls = playlist_segments(address, url)
            assert 'SUBTITLES="subs"' in master
            video = (fetch(address, init[0])[1] if init else b'') + fetch(address, urls[0])[1]
            origin = float(probe(video, '-show_format')['format']['start_time'])
            assert abs(origin - offset) < 0.1, (container, origin)
            line, = [line for line in master.splitlines() if line.startswith('#EXT-X-MEDIA:TYPE=SUBTITLES')]
            playlist = urljoin(url, line.split('URI="')[1].split('"')[0])
            manifest = fetch(address, playlist)[1].decode()
            cue = next(line for line in manifest.splitlines() if line.startswith('stream.vtt'))
            segment = urljoin(playlist, cue)
            subtitles = fetch(address, segment)[1].decode()
            assert f'X-TIMESTAMP-MAP=MPEGTS:{int(offset * 90000)},LOCAL:00:00:00.000' in subtitles
            assert '00:00:01.000 --> 00:00:02.000\nSidecar' in subtitles
            assert b'Sidecar' in fetch(address, urlsplit(segment).path)[1]


def compare(check, directory, binary):
    """Compares PlaybackInfo decisions and playlist structure for the same profiles."""
    import upstream

    fixture(directory / 'media')
    (directory / 'media' / 'Long.mkv').unlink()
    results = {}
    with upstream.movie_server(binary, directory) as request:
        deadline = time.monotonic() + 60
        while not (items := request('/Items?recursive=true&includeItemTypes=Movie')['Items']):
            assert time.monotonic() < deadline, 'Reference scan'
            time.sleep(.25)
        token = request.__closure__[next(i for i, name in enumerate(request.__code__.co_freevars)
                                         if name == 'token')].cell_contents
        address = request.__closure__[next(i for i, name in enumerate(request.__code__.co_freevars)
                                           if name == 'address')].cell_contents
        results['upstream'] = observe(address, token, items[0]['Id'],
                                      lambda path, body: request(path, body))
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)
        movie = check.request(address, '/Items?recursive=true&includeItemTypes=Movie', token)['Items'][0]['Id']
        results['jelly'] = observe(address, token, movie,
                                   lambda path, body: check.request(address, path, token, data=body))
    mismatches = 0
    for name in results['jelly']:
        ours, theirs = results['jelly'][name], results['upstream'][name]
        for key in sorted(set(ours) | set(theirs)):
            if ours.get(key) != theirs.get(key):
                mismatches += 1
                print(f'DIFF {name}.{key}:\n  jelly    {ours.get(key)}\n  jellyfin {theirs.get(key)}')
    print(f'Compared {len(results["jelly"])} profiles with Jellyfin 12.4: {mismatches} differences')
    assert mismatches == 0, "HLS responses differ from Jellyfin 12.4"
    return results


def observe(address, token, movie, post):
    observed = {}
    for name, body in cases(movie).items():
        source = post(f'/Items/{movie}/PlaybackInfo', body)['MediaSources'][0]
        entry = {'decision': decision(source)}
        url = source.get('TranscodingUrl')
        if url and 'm3u8' in url:
            url = url.replace('/videos/', '/Videos/')
            master, main, init, urls = playlist_segments(address, url)
            entry['master'] = structure(master)
            entry['main'] = structure(main)
            segment = fetch(address, urls[1], token)[1]
            if init:
                segment = fetch(address, init[0], token)[1] + segment
            streams = probe(segment, '-show_streams', '-show_format')
            entry['segment'] = sorted((t['codec_type'], t['codec_name'], t.get('width'), t.get('height'),
                                       t.get('channels')) for t in streams['streams'])
            entry['start'] = round(float(streams['format']['start_time']))
        observed[name] = entry
    return observed


if __name__ == '__main__':
    from pathlib import Path
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
    if os.getenv('JFRS_UPSTREAM'):
        with tempfile.TemporaryDirectory() as folder:
            compare(check, Path(folder), Path(os.environ['JFRS_UPSTREAM']))
