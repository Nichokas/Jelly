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


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)

        def request(path, data=None):
            return check.request(address, path, token, data=data,
                                 status=204 if path == '/Users/Configuration' else 200)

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
    print('PASS: 50 Jellyfin track preference combinations and transcoded audio selection')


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
        finally:
            server.terminate()
            server.wait(timeout=15)
    print('PASS: 50 track preference combinations matched the reference server')


if __name__ == '__main__':
    import os
    import tempfile
    from pathlib import Path
    import check

    with tempfile.TemporaryDirectory() as tmp:
        verify_upstream(Path(os.environ['JFRS_UPSTREAM']), Path(tmp))
    with tempfile.TemporaryDirectory() as tmp:
        run(check, Path(tmp))
