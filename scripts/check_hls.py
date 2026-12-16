"""Play converted video over HLS and progressive HTTP, then compare decisions with Jellyfin 12.4.

The HLS routes are not in the pinned OpenAPI document, so this suite requests them directly.
"""
import http.client
import json
import os
import secrets
import subprocess
import tempfile
import time
from array import array
from urllib.parse import parse_qsl, urljoin, urlsplit

RUNTIME = 20.0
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


def fetch(address, path, token=None, method='GET', status=200):
    connection = http.client.HTTPConnection(address, timeout=120)
    headers = {'X-Emby-Token': token} if token else {}
    connection.request(method, path, headers=headers)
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


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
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
        assert urlsplit(url).path == f'/Videos/{movie}/master.m3u8'
        assert query['PlaySessionId'] == response['PlaySessionId'] and query['ApiKey'] == token
        assert query['TranscodeReasons'] == 'ContainerNotSupported,VideoCodecNotSupported'
        assert query['VideoBitrate'] == '7808000' and query['AudioBitrate'] == '192000'
        runtime = source['RunTimeTicks'] / 1e7
        assert abs(runtime - RUNTIME) < 0.1
        assert play('direct')[1]['SupportsDirectPlay']

        # The playlists use the access key from the URL, like hls.js in Jellyfin Web.
        master, main, _, urls = playlist_segments(address, url)
        assert master.startswith('#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=')
        assert 'RESOLUTION=320x180' in master and 'CODECS="avc1.64' in master and 'FRAME-RATE=24' in master
        lines = main.splitlines()
        assert lines[:5] == ['#EXTM3U', '#EXT-X-PLAYLIST-TYPE:VOD', '#EXT-X-VERSION:3',
                             '#EXT-X-TARGETDURATION:3', '#EXT-X-MEDIA-SEQUENCE:0'] and lines[-1] == '#EXT-X-ENDLIST'
        lengths = [float(line[8:].split(',')[0]) for line in lines if line.startswith('#EXTINF:')]
        assert len(lengths) == len(urls) == 7 and abs(sum(lengths) - runtime) < 0.001, lengths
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
        expected = [sum(lengths[:i]) for i in range(len(lengths))]
        assert all(abs(a - b) < 0.1 for a, b in zip(starts, expected)), (starts, expected)
        assert abs(end - runtime) < 0.1, end
        assert abs(frequency(total) - TONES[1]) < 30

        # Remuxing copies the original video, so the decoded pixels match the source exactly.
        _, source = play('remux')
        assert source['TranscodingUrl'] and 'ContainerNotSupported' in source['TranscodingUrl']
        _, _, _, remuxed = playlist_segments(address, source['TranscodingUrl'])
        original = (directory / 'media' / 'Movie.mkv').read_bytes()
        assert frame(fetch(address, remuxed[2])[1], 0) == frame(original, 6.0)

        # Seeking: a far segment restarts the encoder there, and a decoded frame shows that time.
        _, source = play('transcode')
        _, _, _, fresh = playlist_segments(address, source['TranscodingUrl'] + '&EnableAutoStreamCopy=false')
        late = fetch(address, fresh[5])[1]
        assert abs(float(probe(late, '-show_format')['format']['start_time']) - 15.0) < 0.1
        assert frame(late, 0) and abs(len(frame(late, 0)) - 320 * 180) == 0
        early = fetch(address, fresh[1])[1]
        assert abs(float(probe(early, '-show_format')['format']['start_time']) - 3.0) < 0.1

        # Fragmented MP4: an initialization segment plus media segments.
        _, source = play('fmp4')
        assert source['TranscodingContainer'] == 'mp4'
        _, text, init, urls = playlist_segments(address, source['TranscodingUrl'])
        assert '#EXT-X-VERSION:7' in text and len(init) == 1 and urls[0].split('?')[0].endswith('/0.mp4')
        head = fetch(address, init[0])[1]
        joined = head + fetch(address, urls[3])[1]
        stream = probe(joined, '-show_streams', '-show_format')
        assert sorted(track['codec_name'] for track in stream['streams']) == ['aac', 'h264']
        assert frame(joined, 0)

        # Caps: total bitrate and picture size.
        _, source = play('bitrate')
        query = dict(parse_qsl(urlsplit(source['TranscodingUrl']).query))
        assert query['VideoBitrate'] == '172000' and query['AudioBitrate'] == '128000'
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
        assert 'RESOLUTION=160x90' in master
        segment = fetch(address, urls[0])[1]
        assert b'crf=19.0' in segment
        video = probe(segment, '-show_streams', '-select_streams', 'v')['streams'][0]
        assert (video['width'], video['height']) == (160, 90)

        # The selected audio track and a burned subtitle.
        _, source = play('audio')
        assert source['DefaultAudioStreamIndex'] == 2 and '&AudioStreamIndex=2' in source['TranscodingUrl']
        _, _, _, urls = playlist_segments(address, source['TranscodingUrl'])
        assert abs(frequency(fetch(address, urls[1])[1]) - TONES[2]) < 60
        assert play('embed')[1]['SupportsDirectPlay']
        _, source = play('burn')
        assert not source['SupportsDirectPlay'] and 'SubtitleMethod=Encode' in source['TranscodingUrl']
        track = next(t for t in source['MediaStreams'] if t['Index'] == 3)
        assert track['DeliveryMethod'] == 'Encode'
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
            url = source['TranscodingUrl'] + '&EnableAutoStreamCopy=false'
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

        # The video conversion permission covers HLS.
        user = check.request(address, '/Users/Me', token)['Id']
        check.request(address, f'/Users/{user}/Policy', token, data={'EnableVideoPlaybackTranscoding': False},
                      status=204)
        fetch(address, urls[2], status=403)
        assert check.request(address, info, token, data=cases(movie)['transcode'])['ErrorCode'] == 'NoCompatibleStream'
        check.request(address, f'/Users/{user}/Policy', token, data={'EnableVideoPlaybackTranscoding': True},
                      status=204)
    assert children(pid) == []
    print('PASS: HLS and progressive conversion, remux, seeking, caps, tracks, burn-in and encoder lifecycle')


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
