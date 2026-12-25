"""Verify independent per-account permissions on both negotiated and explicit conversions."""
import re
import secrets


def run(check, directory):
    movie, song = check.fixture(directory / 'media')
    admin_pw, viewer_pw = secrets.token_urlsafe(), secrets.token_urlsafe()
    audio = 'EnableAudioPlaybackTranscoding'
    video = 'EnableVideoPlaybackTranscoding'
    settings = {'JFRS_ADMIN': '1'}

    with check.server(directory, admin_pw, 'admin', transcode=True, settings=settings) as (address, _):
        admin = check.login(address, admin_pw, 'admin')
        viewer = check.request(address, '/Users/New', admin, data={'Name': 'guest', 'Password': viewer_pw})
        assert viewer['Policy'][audio] and viewer['Policy'][video]
        path = f"/Users/{viewer['Id']}/Policy"
        token = check.login(address, viewer_pw, 'guest')

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        film, = get('/Items?includeItemTypes=Movie')['Items']
        track, = get('/Items?includeItemTypes=Audio')['Items']
        info = f"/Items/{film['Id']}/PlaybackInfo"
        original = f"/Videos/{film['Id']}/stream.mp4"
        universal = f"/Audio/{track['Id']}/universal"
        mp3 = universal + '?container=mp3&transcodingContainer=mp3&audioCodec=mp3'
        convert = {'EnableDirectPlay': False, 'DeviceProfile': {'TranscodingProfiles': [
            {'Type': 'Video', 'Container': 'ts', 'VideoCodec': 'h264', 'AudioCodec': 'aac', 'Protocol': 'http'}]}}

        def offered():
            source, = get(info, data=convert)['MediaSources']
            assert not source['SupportsDirectPlay']
            url = source.get('TranscodingUrl')
            return source['SupportsTranscoding'], url and re.sub('PlaySessionId=[0-9a-f]+', '', url)

        ts = offered()[1] + '&EnableAutoStreamCopy=false'
        for allow_audio, allow_video in [(False, True), (True, False), (False, False)]:
            changes = {audio: allow_audio, video: allow_video}
            check.request(address, path, admin, data=dict(viewer['Policy'], **changes), status=204)
            current = get('/Users/Me')['Policy']
            assert current[audio] == allow_audio and current[video] == allow_video
            assert get(original)[1] == movie.read_bytes()
            assert get(universal + '?container=flac')[1] == song.read_bytes()
            assert get(info)['MediaSources'][0]['SupportsTranscoding'] == allow_video
            direct, = get(info, data={'EnableTranscoding': False})['MediaSources']
            assert direct['SupportsTranscoding'] == allow_video and 'TranscodingUrl' not in direct
            # Without a conversion profile there is nothing to offer beside the file itself.
            profiled, = get(info, data={'DeviceProfile': {
                'DirectPlayProfiles': [{'Container': 'mp4', 'Type': 'Video'}]}})['MediaSources']
            assert profiled['SupportsDirectPlay'] and not profiled['SupportsTranscoding']
            # Remuxing is still allowed, so the account gets a URL that must not encode.
            assert offered()[0] and offered()[1] + '&EnableAutoStreamCopy=false' == ts
            if allow_video:
                assert get(ts)[1]
            else:
                get(ts, status=403)
            if allow_audio:
                assert get(mp3)[1]
            else:
                get(mp3, status=403)
        assert check.request(address, info, admin, data=convert)['MediaSources']
    with check.server(directory, admin_pw, 'admin', transcode=True, settings=settings) as (address, _):
        current = check.request(address, '/Users/Me', token)['Policy']
        assert not current[audio] and not current[video]
        check.request(address, ts, token, status=403)
        check.request(address, mp3, token, status=403)
    print('PASS: per-account audio and video conversion policy, direct play and restart')
