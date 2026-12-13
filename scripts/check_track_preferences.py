"""Exercise per-user track selection with the same fixture on Jelly and Jellyfin."""
import secrets
import subprocess
import time


def fixture(media):
    media.mkdir()
    movie = media / 'Languages.mkv'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=160x90:r=12',
                    '-f', 'lavfi', '-i', 'sine=frequency=440', '-f', 'lavfi', '-i', 'sine=frequency=880',
                    '-map', '0', '-map', '1', '-map', '2', '-t', '4', '-c:v', 'libx264', '-c:a', 'aac',
                    '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=spa',
                    '-disposition:a:0', 'default', '-disposition:a:1', '0', str(movie)], check=True)
    for language in ['eng', 'spa', 'spa.forced']:
        movie.with_suffix('.' + language + '.srt').write_text('1\n00:00:01,000 --> 00:00:03,000\nHello\n')


def selections(request):
    deadline = time.monotonic() + 45
    while True:
        items = request('/Items?recursive=true&includeItemTypes=Movie')['Items']
        if items:
            break
        if time.monotonic() > deadline:
            raise TimeoutError('Movie scan')
        time.sleep(.2)
    path = '/Items/' + items[0]['Id'] + '/PlaybackInfo'
    for default in (True, False):
        for mode in ['None', 'Default', 'Always', 'OnlyForced', 'Smart']:
            for lang in LANGUAGES:
                config = dict(PlayDefaultAudioTrack=default, AudioLanguagePreference='spa',
                              SubtitleLanguagePreference=lang, SubtitleMode=mode)
                request('/Users/Configuration', config)
                source = request(path, {})['MediaSources'][0]
                def selected(kind):
                    index = source.get('Default' + kind + 'StreamIndex')
                    return next(((t.get('Language'), t.get('IsForced', False)) for t in source['MediaStreams']
                                 if t['Index'] == index and t['Type'] == kind), None)
                yield (default, mode, lang), (selected('Audio'), selected('Subtitle'))


# Jellyfin 12.4.0 reference results, one column for each language below.
LANGUAGES = ['spa', 'eng', 'fra', None, 'es']
EN = ('eng', False)
ES = ('spa', False)
FORCED = ('spa', True)


def verify(request):
    for (default, mode, lang), actual in selections(request):
        subtitles = {
            'None': [None] * 5,
            'Default': [ES, EN, FORCED, EN, ES],
            'Always': [ES, EN, None, EN, ES],
            'OnlyForced': [FORCED, None, None, FORCED, FORCED],
            'Smart': [ES, None, None, EN, ES] if default else [FORCED, EN, None, EN, FORCED],
        }[mode]
        target = (EN if default else ES, subtitles[LANGUAGES.index(lang)])
        assert actual == target, (default, mode, lang, actual, target)


def remember(request):
    item, = request('/Items?recursive=true&includeItemTypes=Movie')['Items']
    info = '/Items/' + item['Id'] + '/PlaybackInfo'

    def configure(audio_on, subtitles_on):
        request('/Users/Configuration', {
            'PlayDefaultAudioTrack': True, 'SubtitleMode': 'Always', 'SubtitleLanguagePreference': 'eng',
            'RememberAudioSelections': audio_on, 'RememberSubtitleSelections': subtitles_on,
        })

    def defaults():
        source, = request(info, {})['MediaSources']
        return source['DefaultAudioStreamIndex'], source.get('DefaultSubtitleStreamIndex')

    def report(**indices):
        request('/Sessions/Playing/Progress', dict(ItemId=item['Id'], MediaSourceId=item['Id'], **indices))

    configure(True, True)
    source, = request(info, {})['MediaSources']

    # Jellyfin numbers sidecars before embedded tracks. Resolve indices on each server.
    def spanish(kind):
        return next(t['Index'] for t in source['MediaStreams'] if t['Type'] == kind
                    and t.get('Language') == 'spa' and not t.get('IsForced'))

    original = defaults()
    audio, subtitle = spanish('Audio'), spanish('Subtitle')
    assert audio != original[0] and subtitle != original[1]
    report(AudioStreamIndex=audio, SubtitleStreamIndex=subtitle)
    assert defaults() == (audio, subtitle)
    report(AudioStreamIndex=audio)
    assert defaults() == (audio, subtitle)
    configure(True, False)
    assert defaults() == (audio, original[1])
    configure(False, True)
    assert defaults() == (original[0], subtitle)
    configure(False, False)
    assert defaults() == original
    configure(True, True)
    assert defaults() == (audio, subtitle)
    configure(False, False)
    report(AudioStreamIndex=audio, SubtitleStreamIndex=subtitle, PositionTicks=10000000)
    configure(True, True)
    assert defaults() == original
    report(AudioStreamIndex=audio, SubtitleStreamIndex=-1)
    assert defaults() == (audio, -1)
    return info, audio


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)

        def request(path, data=None):
            return check.request(address, path, token, data=data,
                                 status=204 if path in ('/Users/Configuration', '/Sessions/Playing/Progress') else 200)

        verify(request)
        item, = request('/Items?includeItemTypes=Movie')['Items']
        info = '/Items/' + item['Id'] + '/PlaybackInfo'
        source, = request(info + '?audioStreamIndex=1&subtitleStreamIndex=-1',
                          {'EnableDirectPlay': False, 'AudioStreamIndex': 2})['MediaSources']
        assert source['DefaultAudioStreamIndex'] == 1 and source.get('DefaultSubtitleStreamIndex') is None
        assert 'audioStreamIndex=1' in source['TranscodingUrl']
        for index, frequency in [(1, 440), (2, 880)]:
            source, = request(info, {'EnableDirectPlay': False, 'AudioStreamIndex': index})['MediaSources']
            body = request(source['TranscodingUrl'])[1]
            pcm = subprocess.check_output(['ffmpeg', '-v', 'error', '-i', 'pipe:0', '-map', '0:a:0',
                                           '-ac', '1', '-ar', '8000', '-f', 'u8', 'pipe:1'], input=body)
            crossings = sum(a < 128 <= b for a, b in zip(pcm, pcm[1:]))
            assert abs(crossings * 8000 / len(pcm) - frequency) < 25
        info, audio = remember(request)
        assert request(info + '?audioStreamIndex=1', {})['MediaSources'][0]['DefaultAudioStreamIndex'] == 1
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        saved, = request(info)['MediaSources']
        assert saved['DefaultAudioStreamIndex'] == audio and saved['DefaultSubtitleStreamIndex'] == -1
        other = secrets.token_urlsafe()
        request('/Users/New', {'Name': 'alice', 'Password': other})
        token = check.login(address, other, 'alice')
        fresh, = request(info)['MediaSources']
        assert fresh['DefaultAudioStreamIndex'] == 1 and fresh.get('DefaultSubtitleStreamIndex') != -1
    print('PASS: 50 track combinations, transcoded audio and per-user selections across restart')


def verify_upstream(binary, root):
    import socket
    import upstream

    media = root / 'media'
    fixture(media)
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    address = f'127.0.0.1:{port}'
    command = upstream.command(binary, root / 'upstream', port)
    with subprocess.Popen(command, cwd=root, stdout=subprocess.DEVNULL) as server:
        try:
            token = upstream.setup(address, media, secrets.token_urlsafe())

            def request(path, data=None):
                return upstream._request(address, path, data, token, method='GET' if data is None else 'POST')

            verify(request)
            remember(request)
        finally:
            server.terminate()
            server.wait(timeout=15)
    print('PASS: 50 track combinations and selection memory matched the reference server')


if __name__ == '__main__':
    import os
    import tempfile
    from pathlib import Path
    import check

    with tempfile.TemporaryDirectory() as tmp:
        verify_upstream(Path(os.environ['JFRS_UPSTREAM']), Path(tmp))
    with tempfile.TemporaryDirectory() as tmp:
        run(check, Path(tmp))
