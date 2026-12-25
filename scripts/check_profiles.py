"""Exercise device restrictions against actual audio and video tracks."""

import secrets
import subprocess


def fixture(media):
    media.mkdir()
    ffmpeg = ['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i']
    subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-f', 'lavfi', '-i',
                    'sine=frequency=440', '-t', '3', '-c:v', 'libx264', '-level:v', '1.0', '-c:a', 'aac',
                    str(media / 'Profile.mp4')], check=True)
    for name, transfer in [('HLG', 'arib-std-b67'), ('PQ', 'smpte2084')]:
        subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '1', '-c:v', 'libx264',
                        '-color_primaries', 'bt2020', '-color_trc', transfer, '-colorspace', 'bt2020nc',
                        str(media / (name + '.mp4'))], check=True)
    subprocess.run([*ffmpeg, 'sine=frequency=440', '-t', '2', str(media / 'Track.flac')], check=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(media / 'Profile.mp4'),
                    '-map', '0:v', '-map', '0:a', '-map', '0:a', '-c', 'copy',
                    '-c:a:1', 'ac3', '-ac:a:1', '2', str(media / 'Alternate.mkv')], check=True)


def condition(prop, value, op='LessThanEqual', **extra):
    return dict(Property=prop, Condition=op, Value=str(value), **extra)


def video_cases():
    for prop, value, op, allowed in [
        ('Width', 159, 'LessThanEqual', False),
        ('Width', 160, 'LessThanEqual', True),
        ('Height', 91, 'GreaterThanEqual', False),
        ('Height', 90, 'GreaterThanEqual', True),
        ('Width', 160, 'NotEquals', False),
        ('Width', '128|160', 'EqualsAny', True),
        ('VideoProfile', 'main|HIGH', 'EqualsAny', True),
        ('VideoProfile', 'main,high', 'EqualsAny', False),
        ('VideoProfile', 'high', 'NotEquals', False),
        ('VideoFramerate', 11, 'LessThanEqual', False),
        ('VideoBitDepth', 8, 'Equals', True),
        ('VideoBitDepth', 7, 'LessThanEqual', False),
        ('IsInterlaced', 'true', 'Equals', False),
        ('VideoRangeType', 'SDR', 'Equals', True),
        ('VideoRangeType', 'HDR10', 'Equals', False),
        ('VideoCodecTag', 'avc1', 'Equals', True),
        ('VideoCodecTag', 'abc', 'Equals', False),
        ('VideoLevel', 10, 'Equals', True),
        ('VideoLevel', 11, 'Equals', False),
        ('IsAnamorphic', 'true', 'Equals', False),
        ('IsAnamorphic', 'false', 'Equals', True),
        ('NumStreams', 2, 'Equals', True),
        ('NumStreams', 1, 'LessThanEqual', False),
        ('AudioProfile', 'lc', 'Equals', True),
        ('AudioChannels', 0, 'LessThanEqual', False),
        ('AudioSampleRate', 44099, 'LessThanEqual', False),
        ('AudioSampleRate', 44100, 'Equals', True),
    ]:
        kind, codec = ('VideoAudio', 'aac') if prop.startswith('Audio') else ('Video', 'h264')
        yield {'CodecProfiles': [dict(Type=kind, Codec=codec, Conditions=[condition(prop, value, op)])]}, allowed

    limit = condition('Width', 159)
    for props, allowed in [
        ({'Codec': 'hevc'}, True),
        ({'Codec': 'hevc,H264'}, False),
        ({'Container': 'mkv'}, True),
        ({'ApplyConditions': [condition('Height', 89)]}, True),
        ({'ApplyConditions': [condition('Height', 90)]}, False),
        ({'Conditions': [condition('Width', 160), limit]}, False),
        ({'Conditions': [condition('VideoRotation', 0, 'Equals', IsRequired=False)]}, True),
        ({'Conditions': [condition('VideoRotation', 0, 'Equals', IsRequired=True)]}, False),
    ]:
        yield {'CodecProfiles': [dict({'Type': 'Video', 'Conditions': [limit]}, **props)]}, allowed
    yield {'ContainerProfiles': [dict(Type='Video', Container='mp4', Conditions=[limit])]}, False
    yield {'ContainerProfiles': [dict(Type='Video', Container='mkv', Conditions=[limit])]}, True
    yield {'CodecProfiles': [dict(Type='Audio', Conditions=[condition('AudioChannels', 0)])]}, True


def video_profile(**overrides):
    return dict(DirectPlayProfiles=[dict(Type='Video', Container='mp4,mkv', VideoCodec='h264', AudioCodec='aac')],
                TranscodingProfiles=[dict(Type='Video', Container='ts', VideoCodec='h264', AudioCodec='aac',
                                          Protocol='http', Context='Streaming')], **overrides)


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)
        items = check.request(address, '/Items?recursive=true&includeItemTypes=Movie,Audio', token)
        ids = {item['Name']: item['Id'] for item in items['Items']}
        paths = {item['Name']: '/Items/' + item['Id'] + '/PlaybackInfo' for item in items['Items']}

        def play(title, profile, **options):
            return check.request(address, paths[title], token, data=dict(DeviceProfile=profile, **options))

        for changes, allowed in video_cases():
            source, = play('Profile', video_profile(**changes))['MediaSources']
            assert source['SupportsDirectPlay'] is allowed, changes
            if not allowed:
                assert source['SupportsTranscoding'] and source['TranscodingUrl'].startswith('/videos/'), changes

        for name, transfer, kind in [('HLG', 'arib-std-b67', 'HLG'), ('PQ', 'smpte2084', 'HDR10')]:
            for accepted in ['SDR', kind]:
                rule = dict(Type='Video', Conditions=[condition('VideoRangeType', accepted, 'Equals')])
                source, = play(name, video_profile(CodecProfiles=[rule]))['MediaSources']
                assert source['SupportsDirectPlay'] == (kind == accepted)
                track, = source['MediaStreams']
                assert track['VideoRange'] == 'HDR' and track['VideoRangeType'] == kind
                assert track['ColorTransfer'] == transfer and track['ColorPrimaries'] == 'bt2020'
                assert track['ColorSpace'] == 'bt2020nc'
        limited = video_profile(MaxStreamingBitrate=1000)
        # Jellyfin returns a source the device cannot play, with every way to play it switched off.
        source, = play('Profile', limited)['MediaSources']
        assert not source['SupportsDirectPlay'] and 'ContainerBitrateExceedsLimit' in source['TranscodingUrl']
        assert play('Profile', limited, MaxStreamingBitrate=10000000)['MediaSources'][0]['SupportsDirectPlay']
        for index, allowed in [(1, True), (2, False)]:
            source, = play('Alternate', video_profile(), AudioStreamIndex=index, MediaSourceId=ids['Alternate'])['MediaSources']
            assert source['DefaultAudioStreamIndex'] == index and source['SupportsDirectPlay'] is allowed
        for channels, allowed in [(1, False), (2, True)]:
            profile = video_profile(CodecProfiles=[dict(Type='VideoAudio', Codec='ac3',
                                                        Conditions=[condition('AudioChannels', channels)])])
            profile['DirectPlayProfiles'][0]['AudioCodec'] = 'aac,ac3'
            source, = play('Alternate', profile, AudioStreamIndex=2, MediaSourceId=ids['Alternate'])['MediaSources']
            assert source['SupportsDirectPlay'] is allowed

        for channels, allowed in [(0, False), (1, True)]:
            result = play('Track', {
                'DirectPlayProfiles': [dict(Type='Audio', Container='flac', AudioCodec='flac')],
                'CodecProfiles': [dict(Type='Audio', Codec='flac', Conditions=[condition('AudioChannels', channels)])],
            })
            source, = result['MediaSources']
            assert source['SupportsDirectPlay'] is allowed and 'TranscodingUrl' not in source
    print('PASS: device codec and container conditions, selected audio, bitrate and transcoding fallback')


if __name__ == '__main__':
    import os
    import tempfile
    import time
    from pathlib import Path
    import check
    import upstream

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        fixture(root / 'media')
        with upstream.movie_server(Path(os.environ['JFRS_UPSTREAM']), root) as request:
            deadline = time.monotonic() + 45
            while True:
                movies = request('/Items?recursive=true&includeItemTypes=Movie')['Items']
                film = next((row for row in movies if row['Name'] == 'Profile'), None)
                if film:
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError('Reference movie scan')
                time.sleep(.25)
            path = '/Items/' + film['Id'] + '/PlaybackInfo'
            cases = list(video_cases())
            for changes, allowed in cases:
                source, = request(path, {'DeviceProfile': video_profile(**changes)})['MediaSources']
                assert source['SupportsDirectPlay'] is allowed, changes
            print(f'PASS: {len(cases)} reference device profile decisions')
    with tempfile.TemporaryDirectory() as tmp:
        run(check, Path(tmp))
