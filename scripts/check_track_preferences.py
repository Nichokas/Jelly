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
                # The 12.4 score uses language rank then forced, default,
                # external support, text, and external flags in that order.
                preferred = 'spa' if lang == 'es' else lang
                same = preferred == ('eng' if default else 'spa')
                for track in source['MediaStreams']:
                    if track['Type'] != 'Subtitle':
                        assert 'Score' not in track
                        continue
                    forced = track['IsForced']
                    matches = preferred is None or preferred == track['Language']
                    scored = {
                        'None': False, 'Default': True,
                        'Always': matches and not forced,
                        'OnlyForced': matches and forced,
                        'Smart': matches and (not same or forced),
                    }[mode]
                    expected = (10111222 if preferred == track['Language'] else 111222) + 10000 * forced
                    assert track.get('Score') == (expected if scored else None), (mode, lang, track)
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

    def configure(audio_on, subtitles_on, mode='Always'):
        request('/Users/Configuration', {
            'PlayDefaultAudioTrack': True, 'SubtitleMode': mode, 'SubtitleLanguagePreference': 'eng',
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
    assert all('Score' not in t for t in request(info, {})['MediaSources'][0]['MediaStreams'])
    for mode in ('None', 'OnlyForced'):
        configure(True, True, mode)
        assert defaults() == (audio, None)
    configure(True, True)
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
        # A stream index only counts for the media source the request names.
        convert = {'EnableDirectPlay': False, 'MediaSourceId': item['Id'], 'DeviceProfile': {'TranscodingProfiles': [
            {'Type': 'Video', 'Container': 'ts', 'VideoCodec': 'h264', 'AudioCodec': 'aac', 'Protocol': 'http'}]}}
        source, = request(info + '?audioStreamIndex=4&subtitleStreamIndex=-1',
                          dict(convert, AudioStreamIndex=5))['MediaSources']
        assert [(t['Type'], t['Index']) for t in source['MediaStreams']] == [
            ('Subtitle', 0), ('Subtitle', 1), ('Subtitle', 2), ('Video', 3), ('Audio', 4), ('Audio', 5)]
        assert source['DefaultAudioStreamIndex'] == 4 and source['DefaultSubtitleStreamIndex'] == -1
        assert 'AudioStreamIndex=4' in source['TranscodingUrl']
        for index, frequency in [(4, 440), (5, 880)]:
            source, = request(info, dict(convert, AudioStreamIndex=index))['MediaSources']
            body = request(source['TranscodingUrl'])[1]
            pcm = subprocess.check_output(['ffmpeg', '-v', 'error', '-i', 'pipe:0', '-map', '0:a:0',
                                           '-ac', '1', '-ar', '8000', '-f', 'u8', 'pipe:1'], input=body)
            crossings = sum(a < 128 <= b for a, b in zip(pcm, pcm[1:]))
            assert abs(crossings * 8000 / len(pcm) - frequency) < 25
        info, audio = remember(request)
        assert request(info + '?audioStreamIndex=4', convert)['MediaSources'][0]['DefaultAudioStreamIndex'] == 4
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        saved, = request(info)['MediaSources']
        assert saved['DefaultAudioStreamIndex'] == audio and saved['DefaultSubtitleStreamIndex'] == -1
        # A new, earlier sidecar changes every embedded public index. The
        # saved audio and subtitle should still refer to the same tracks.
        spanish = next(t for t in saved['MediaStreams'] if t['Type'] == 'Subtitle'
                       and t['Language'] == 'spa' and not t['IsForced'])
        request('/Sessions/Playing/Progress', dict(ItemId=item['Id'], SubtitleStreamIndex=spanish['Index']))
        extra = directory / 'media' / 'Languages.deu.srt'
        extra.write_text('1\n00:00:00,000 --> 00:00:01,000\nHallo\n')
        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        for path in (info, '/Items/' + item['Id']):
            current, = request(path)['MediaSources']
            assert current['DefaultAudioStreamIndex'] == audio + 1
            assert current['DefaultSubtitleStreamIndex'] == spanish['Index'] + 1
            assert current['MediaStreams'][spanish['Index'] + 1]['Language'] == 'spa'
        extra.unlink()
        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        unknown, = request(info + '?userId=' + '1' * 32)['MediaSources']
        assert 'DefaultAudioStreamIndex' not in unknown and 'DefaultSubtitleStreamIndex' not in unknown
        assert all('Score' not in t for t in unknown['MediaStreams'])
        other = secrets.token_urlsafe()
        request('/Users/New', {'Name': 'alice', 'Password': other})
        token = check.login(address, other, 'alice')
        fresh, = request(info)['MediaSources']
        assert fresh['DefaultAudioStreamIndex'] == 4 and fresh.get('DefaultSubtitleStreamIndex') != -1
    print('PASS: 50 track combinations, transcoded audio and per-user selections across restart')


def verify_upstream(binary, root):
    import upstream

    fixture(root / 'media')
    with upstream.movie_server(binary, root) as request:
        verify(request)
        remember(request)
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
