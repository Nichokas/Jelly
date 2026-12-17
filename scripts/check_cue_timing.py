"""Verify timed subtitle conversion and HLS cue boundary playback times."""

import json
import re
import secrets
from decimal import Decimal
from urllib.parse import parse_qsl, urljoin, urlsplit


def stamp(milliseconds, separator='.'):
    return (f'{milliseconds // 3600000:02}:{milliseconds // 60000 % 60:02}:'
            f'{milliseconds // 1000 % 60:02}{separator}{milliseconds % 1000:03}')


def parse_cues(body):
    rows = []
    for block in body.replace('\r\n', '\n').split('\n\n'):
        lines = block.strip().splitlines()
        for index, line in enumerate(lines):
            if ' --> ' not in line:
                continue
            start, end = line.split(' --> ', 1)
            rows.append((start, end.split()[0], '\n'.join(lines[index + 1:])))
            break
    return rows


def expected(rows, separator='.'):
    return [(stamp(start, separator), stamp(end, separator), text) for start, end, text in rows]


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    cues = [
        (250, 750, 'Before'),
        (500, 5500, 'Span'),
        (1000, 2000, 'TouchEnd'),
        (2000, 3000, 'TouchStart'),
        (3500, 4500, 'Cross'),
        (4500, 5000, 'FiveEnd'),
        (5000, 5500, 'FiveStart'),
        (5500, 6000, 'Tail'),
        (6000, 6500, 'After'),
    ]
    srt_text = '\n'.join(
        f'{number}\n{stamp(start, ",")} --> {stamp(end, ",")}\n{text}\n'
        for number, (start, end, text) in enumerate(cues, 1)
    )
    movie.with_suffix('.eng.srt').write_text(srt_text)
    movie.with_suffix('.spa.vtt').write_text(
        'WEBVTT\n\n'
        'first\n00:00:01.000 --> 00:00:03.000 align:center\nHello\nworld\n\n'
        'second\n00:00:03.000 --> 00:00:05.000 position:10%\nNext\n'
    )
    password = secrets.token_urlsafe()

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        video, = check.request(address, '/Items?includeItemTypes=Movie', token)['Items']
        playback = check.request(address, f"/Items/{video['Id']}/PlaybackInfo", token)
        source, = playback['MediaSources']
        assert source['RunTimeTicks'] == 60_000_000
        tracks = {track['Language']: track for track in source['MediaStreams']
                  if track['Type'] == 'Subtitle'}
        srt = tracks['eng']
        vtt = tracks['spa']

        def stream(track, suffix, query=''):
            url = track['DeliveryUrl'].replace('Stream.vtt', 'Stream.' + suffix)
            return check.request(address, url + query, token)[1].decode()

        clipped = '?startPositionTicks=20000000&endPositionTicks=40000000'
        relative = expected([
            (0, 2000, 'Span'),
            (0, 1000, 'TouchStart'),
            (1500, 2000, 'Cross'),
        ])
        absolute = expected([
            (2000, 4000, 'Span'),
            (2000, 3000, 'TouchStart'),
            (3500, 4000, 'Cross'),
        ])
        assert parse_cues(stream(srt, 'vtt', clipped)) == relative
        assert parse_cues(stream(srt, 'vtt', clipped + '&copyTimestamps=true')) == absolute

        converted_srt = stream(srt, 'srt', clipped)
        assert parse_cues(converted_srt) == expected([
            (0, 2000, 'Span'),
            (0, 1000, 'TouchStart'),
            (1500, 2000, 'Cross'),
        ], ',')
        assert [block.splitlines()[0] for block in converted_srt.strip().split('\n\n')] == ['1', '2', '3']

        assert stream(vtt, 'srt', clipped) == (
            '1\n00:00:00,000 --> 00:00:01,000\nHello\nworld\n\n'
            '2\n00:00:01,000 --> 00:00:02,000\nNext\n\n'
        )
        assert parse_cues(stream(vtt, 'vtt', clipped + '&copyTimestamps=true')) == [
            ('00:00:02.000', '00:00:03.000', 'Hello\nworld'),
            ('00:00:03.000', '00:00:04.000', 'Next'),
        ]

        route_start = srt['DeliveryUrl'].replace('/Stream.vtt', '/20000000/Stream.vtt')
        route_body = check.request(
            address, route_start + '?endPositionTicks=40000000&copyTimestamps=true', token
        )[1].decode()
        assert parse_cues(route_body) == absolute

        # Jellyfin 12.4 accepts positive windows shorter than one millisecond.
        # An explicit query value overrides the equivalent route parameter.
        for path in (srt['DeliveryUrl'], srt['DeliveryUrl'].replace('/Stream.', '/0/Stream.')):
            early = check.request(address, path + '?endPositionTicks=1', token)[1].decode()
            assert early.startswith('WEBVTT') and not parse_cues(early)
            assert parse_cues(check.request(address, path + '?endPositionTicks=0', token)[1].decode()) == expected(cues)
            check.request(address, path + '?format=png', token, status=400)
            unknown = '123e4567-e89b-12d3-a456-426614174000'
            check.request(address, path + '?itemId=' + unknown, token, status=400)
            check.request(address, path.replace(video['Id'], unknown, 1), token, status=400)
            override = f"?itemId={video['Id']}&mediaSourceId={source['Id']}&index={vtt['Index']}&format=srt"
            assert check.request(address, path + override, token)[1].decode() == stream(vtt, 'srt')
        override = check.request(address, route_start + '?startPositionTicks=0', token)[1].decode()
        assert parse_cues(override) == expected(cues)

        events = json.loads(stream(srt, 'js', clipped))['TrackEvents']
        assert events == [
            {'Id': '1', 'Text': 'Span', 'StartPositionTicks': 0, 'EndPositionTicks': 20_000_000},
            {'Id': '2', 'Text': 'TouchStart', 'StartPositionTicks': 0, 'EndPositionTicks': 10_000_000},
            {'Id': '3', 'Text': 'Cross', 'StartPositionTicks': 15_000_000, 'EndPositionTicks': 20_000_000},
        ]

        def playlist(track, length, expected_segments):
            playlist_url = urljoin(track['DeliveryUrl'], f'subtitles.m3u8?segmentLength={length}')
            headers, body = check.request(address, playlist_url, token, Accept='application/x-mpegURL')
            assert headers.get_content_type() == 'application/x-mpegurl'
            lines = body.decode().splitlines()
            assert lines[:5] == [
                '#EXTM3U', '#EXT-X-VERSION:3', f'#EXT-X-TARGETDURATION:{length}',
                '#EXT-X-MEDIA-SEQUENCE:0', '#EXT-X-PLAYLIST-TYPE:VOD']
            assert lines[-1] == '#EXT-X-ENDLIST'
            durations = []
            uris = []
            for line in lines[5:-1]:
                if line.startswith('#EXTINF:'):
                    durations.append(Decimal(line.removeprefix('#EXTINF:').removesuffix(',')))
                elif not line.startswith('#'):
                    uris.append(line)
            assert len(uris) == len(durations) == len(expected_segments)
            position = Decimal(0)
            segment_ticks = length * 10_000_000
            for index, (uri, duration, expected_cues) in enumerate(zip(uris, durations, expected_segments)):
                start = index * segment_ticks
                end = min(start + segment_ticks, source['RunTimeTicks'])
                assert duration == Decimal(end - start) / Decimal(10_000_000)
                position += duration
                parts = urlsplit(uri)
                assert parts.path == 'Stream.vtt'
                assert dict(parse_qsl(parts.query)) == {
                    'startPositionTicks': str(start),
                    'endPositionTicks': str(end),
                    'copyTimestamps': 'true',
                    'addVttTimeMap': 'true',
                }
                segment_headers, segment = check.request(address, urljoin(playlist_url, uri), token)
                assert segment_headers.get_content_type() == 'text/vtt'
                segment = segment.decode()
                header = segment.splitlines()[:2]
                assert header[0] == 'WEBVTT'
                assert re.fullmatch(
                    r'X-TIMESTAMP-MAP=LOCAL:\d{2,}:\d{2}:\d{2}\.\d{3},MPEGTS:\d+', header[1])
                assert parse_cues(segment) == expected(expected_cues)
            assert position == Decimal(source['RunTimeTicks']) / Decimal(10_000_000)

        playlist(srt, 2, [
            [(250, 750, 'Before'), (500, 2000, 'Span'), (1000, 2000, 'TouchEnd')],
            [(2000, 4000, 'Span'), (2000, 3000, 'TouchStart'), (3500, 4000, 'Cross')],
            [(4000, 5500, 'Span'), (4000, 4500, 'Cross'), (4500, 5000, 'FiveEnd'),
             (5000, 5500, 'FiveStart'), (5500, 6000, 'Tail')],
        ])
        playlist(srt, 5, [
            [(250, 750, 'Before'), (500, 5000, 'Span'), (1000, 2000, 'TouchEnd'),
             (2000, 3000, 'TouchStart'), (3500, 4500, 'Cross'), (4500, 5000, 'FiveEnd')],
            [(5000, 5500, 'Span'), (5000, 5500, 'FiveStart'), (5500, 6000, 'Tail')],
        ])
        playlist(vtt, 2, [
            [(1000, 2000, 'Hello\nworld')],
            [(2000, 3000, 'Hello\nworld'), (3000, 4000, 'Next')],
            [(4000, 5000, 'Next')],
        ])
    print('PASS: timed SRT/WebVTT conversion, cue ticks and playlist boundary playback times')
