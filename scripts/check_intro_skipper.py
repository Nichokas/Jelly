"""Generate a deterministic season and verify the native Intro Skipper implementation."""

import json
import math
import secrets
import sqlite3
import struct
import subprocess
import time
import wave
from array import array
from pathlib import Path

ID = 'c83d86bba1e04c35a113e2101cf4ee6b'
VERSION = '12.0.8.0'
TASK = 'eed9a58097ab2f196265820308ec2e1c'
CACHE_TASK = 'b7cabb1a9d27d0f0177c6e370ad35384'
RATE = 44100
INTRO_SECONDS = 18.0
CREDITS_SECONDS = 20.0


def tone(frequency, time, phase=0.0):
    return math.sin(2 * math.pi * frequency * time + phase)


def melody(notes, seconds):
    samples = array('h')
    for frequency, duration in notes:
        count = int(RATE * duration)
        for index in range(count):
            position = index / RATE
            envelope = min(1.0, index / (RATE * .03), (count - index) / (RATE * .05))
            value = (tone(frequency, position) + .35 * tone(frequency * 2, position)
                     + .15 * tone(frequency * 3, position)) * envelope * .32
            samples.append(int(max(-1.0, min(1.0, value)) * 32767))
    wanted = int(seconds * RATE)
    del samples[wanted:]
    return samples


def write_wave(path, samples):
    with wave.open(str(path), 'wb') as output:
        output.setnchannels(1)
        output.setsampwidth(2)
        output.setframerate(RATE)
        output.writeframes(samples.tobytes())


def write_clips(directory):
    intro = melody([(262, .45), (330, .45), (392, .45), (523, .7), (392, .45),
                    (330, .45), (262, .7), (330, .5), (392, .5), (523, .8)] * 4, INTRO_SECONDS)
    credits = melody([(523, .5), (494, .5), (440, .5), (392, .65), (330, .5),
                      (262, .8), (294, .5), (330, .9)] * 5, CREDITS_SECONDS)
    intro_path = directory / 'intro.wav'
    credits_path = directory / 'credits.wav'
    write_wave(intro_path, intro)
    write_wave(credits_path, credits)
    return intro_path, credits_path


def chapters(path, duration, intro_start, credits_start):
    intro_end = intro_start + INTRO_SECONDS
    path.write_text(f''';FFMETADATA1
[CHAPTER]
TIMEBASE=1/1000
START=0
END={int(intro_start * 1000)}
title=Cold Open
[CHAPTER]
TIMEBASE=1/1000
START={int(intro_start * 1000)}
END={int(intro_end * 1000)}
title=Opening
[CHAPTER]
TIMEBASE=1/1000
START={int(intro_end * 1000)}
END={int(credits_start * 1000)}
title=Episode
[CHAPTER]
TIMEBASE=1/1000
START={int(credits_start * 1000)}
END={int(duration * 1000)}
title=End Credits
''')


def fixture(media):
    season = media / 'Show' / 'Season 01'
    season.mkdir(parents=True)
    clips = write_clips(media)
    intro_path, credits_path = clips
    durations = [100.0, 105.0, 110.0, 115.0]
    intro_starts = [5.0, 8.0, 11.0, 6.0]
    expected = []
    for episode, (duration, intro_start) in enumerate(zip(durations, intro_starts), 1):
        credits_start = duration - CREDITS_SECONDS
        metadata = media / f'chapters{episode}.txt'
        if episode == 1:
            chapters(metadata, duration, intro_start, credits_start)
        else:
            metadata.write_text(';FFMETADATA1\n')
        output = season / f'Show - S01E{episode:02}.mp4'
        body = (f'aevalsrc=0.025*sin(2*PI*{80 + episode * 17}*t)'
                f'+0.018*sin(2*PI*{130 + episode * 23}*t):s={RATE}:d={duration}')
        video = f'testsrc2=size=320x180:rate=12:duration={duration}'
        intro_delay = int(intro_start * 1000)
        credits_delay = int(credits_start * 1000)
        filters = (f'[2:a]adelay={intro_delay}[intro];'
                   f'[3:a]adelay={credits_delay}[credits];'
                   '[1:a][intro][credits]amix=inputs=3:normalize=0[a]')
        black = f"drawbox=x=0:y=0:w=iw:h=ih:color=black:t=fill:enable='between(t,{credits_start:.3f},{duration:.3f})'"
        subprocess.run([
            'ffmpeg', '-y', '-nostdin', '-v', 'error',
            '-f', 'lavfi', '-i', video,
            '-f', 'lavfi', '-i', body,
            '-i', str(intro_path),
            '-i', str(credits_path),
            '-f', 'ffmetadata', '-i', str(metadata),
            '-map', '0:v', '-map', '[a]',
            '-map_metadata', '4', '-map_chapters', '4',
            '-vf', black, '-filter_complex', filters,
            '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-c:a', 'aac',
            '-movflags', '+faststart', '-shortest', str(output)
        ], check=True)
        metadata.unlink()
        expected.append({
            'episode': episode,
            'file': output,
            'duration': duration,
            'intro': (intro_start, intro_start + INTRO_SECONDS),
            'credits': (credits_start, credits_start + CREDITS_SECONDS),
        })
    intro_path.unlink()
    credits_path.unlink()
    return expected


def wait_for_task(request, timeout=90, task_id=TASK):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        task = request('/ScheduledTasks/' + task_id)
        if task['State'] == 'Idle' and task.get('LastExecutionResult', {}).get('Status') == 'Completed':
            return task
        time.sleep(.5)
    raise AssertionError('Intro Skipper task did not complete')


def ticks(seconds):
    return round(seconds * 10_000_000)


def close(actual, expected):
    return abs(actual - expected) <= 10_000_000


def run(check, directory):
    media = directory / 'media'
    expected = fixture(media)
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}

    def request(path, **options):
        return check.request(address, path, token, **options)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        plugin_path = '/Plugins/' + ID
        assert not [plugin for plugin in request('/Plugins') if plugin['Id'] == ID]
        native, = [package for package in request('/Packages') if package['guid'] == ID]
        assert set(native) == {'category', 'description', 'guid', 'imageUrl', 'name', 'overview', 'owner', 'versions'}
        assert native['name'] == 'Intro Skipper' and native['category'] == 'MoviesAndShows'
        assert set(native['versions'][0]) == {'version', 'VersionNumber', 'changelog', 'targetAbi', 'sourceUrl',
                                               'checksum', 'timestamp', 'repositoryName', 'repositoryUrl'}
        request('/Packages/Installed/Intro%20Skipper?assemblyGuid=' + ID, method='POST', status=204)

        plugin, = [plugin for plugin in request('/Plugins') if plugin['Id'] == ID]
        assert set(plugin) == {'Id', 'Name', 'Version', 'Description', 'CanUninstall', 'HasImage', 'Status',
                               'ConfigurationFileName'}
        assert plugin['Name'] == 'Intro Skipper' and plugin['Version'] == VERSION
        assert plugin['CanUninstall'] and plugin['HasImage'] and plugin['Status'] == 'Active'
        assert plugin['ConfigurationFileName'] == 'IntroSkipper.xml'
        headers, image = request(plugin_path + '/' + VERSION + '/Image')
        assert headers.get_content_type() == 'image/png' and image.startswith(b'\x89PNG\r\n\x1a\n')

        pages = request('/web/ConfigurationPages')
        entry, = [page for page in pages if page['PluginId'] == ID]
        assert entry == {'Name': 'Intro Skipper', 'DisplayName': 'Intro Skipper', 'PluginId': ID,
                         'EnableInMainMenu': True}
        headers, html = check.request(address, '/web/ConfigurationPage?name=Intro%20Skipper')
        assert headers.get_content_type() == 'text/html' and b'AutoDetectIntros' in html

        configuration = request(plugin_path + '/Configuration')
        assert len(configuration) == 90
        for key, value in {'AnalysisPercent': 25, 'AnalysisLengthLimit': 10, 'AnalyzeSeasonZero': False,
                           'AutoDetectIntros': True, 'UpdateMediaSegments': True, 'ScanIntroduction': True,
                           'ScanCredits': True, 'MinimumIntroDuration': 15, 'MaximumIntroDuration': 120,
                           'MinimumCreditsDuration': 15, 'MaximumCreditsDuration': 450,
                           'MaximumFingerprintPointDifferences': 6, 'MaximumTimeSkip': 3.5,
                           'BlackFrameMinimumPercentage': 85, 'BlackFrameThreshold': 28,
                           'EnableMainMenu': True}.items():
            assert configuration[key] == value, key
        request(plugin_path + '/Configuration', data=dict(configuration, AnalysisPercent=0), status=400)
        request(plugin_path + '/Configuration', data=dict(configuration, AnalysisPercent=30), status=204)
        assert request(plugin_path + '/Configuration')['AnalysisPercent'] == 30

        task, = [task for task in request('/ScheduledTasks') if task['Id'] == TASK]
        assert task['Key'] == 'IntroSkipperDetectSegmentsTask'
        assert task['Name'] == 'Detect and Analyze Media Segments'
        assert task['Category'] == 'Intro Skipper' and not task['IsHidden']
        assert task['Triggers'] == [{'Type': 'DailyTrigger', 'TimeOfDayTicks': 0}]
        cache_task, = [task for task in request('/ScheduledTasks') if task['Id'] == CACHE_TASK]
        assert cache_task['Key'] == 'CPBIntroSkipperCleanCache'
        assert cache_task['Name'] == 'Clean Intro Skipper Cache'
        assert cache_task['Category'] == 'Intro Skipper' and cache_task['Triggers'] == []
        assert cache_task['Description'] == 'Clear Intro Skipper cache of unused rows.'
        request('/ScheduledTasks/Running/' + CACHE_TASK, method='POST', status=204)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            cache_task = request('/ScheduledTasks/' + CACHE_TASK)
            if cache_task['State'] == 'Idle' and cache_task.get('LastExecutionResult', {}).get('Status') == 'Completed':
                break
            time.sleep(.2)
        assert cache_task['State'] == 'Idle'
        scan = 'f861734dd71b37f9482b52a820e39013'
        request('/ScheduledTasks/Running/' + scan, method='POST', status=204)
        assert wait_for_task(request, task_id=scan)['LastExecutionResult']['Key'] == 'TaskExtractMediaSegments'
        assert request('/MediaSegments/' + request('/Items?includeItemTypes=Episode')['Items'][0]['Id'])['Items']
        request('/ScheduledTasks/Running/' + TASK, method='POST', status=204)
        task = wait_for_task(request)
        assert task['LastExecutionResult']['Key'] == 'IntroSkipperDetectSegmentsTask'

        episodes = request('/Items?includeItemTypes=Episode&sortBy=IndexNumber')['Items']
        assert len(episodes) == 4
        episodes.sort(key=lambda item: item['IndexNumber'])
        measured = []
        for item, truth in zip(episodes, expected):
            result = request('/MediaSegments/' + item['Id'])
            assert set(result) == {'Items', 'TotalRecordCount', 'StartIndex'}
            assert result['TotalRecordCount'] == 2 and len(result['Items']) == 2
            kinds = {segment['Type']: segment for segment in result['Items']}
            assert set(kinds) == {'Intro', 'Outro'}
            intro = kinds['Intro']
            outro = kinds['Outro']
            for segment in (intro, outro):
                assert set(segment) == {'Id', 'ItemId', 'Type', 'StartTicks', 'EndTicks'}
                assert len(segment['Id']) == 32 and segment['ItemId'] == item['Id']
            measured.append({
                'episode': truth['episode'],
                'intro_start_error': intro['StartTicks'] / 10_000_000 - truth['intro'][0],
                'intro_end_error': intro['EndTicks'] / 10_000_000 - truth['intro'][1],
                'credits_start_error': outro['StartTicks'] / 10_000_000 - truth['credits'][0],
                'credits_end_error': outro['EndTicks'] / 10_000_000 - truth['credits'][1],
            })
            assert close(intro['StartTicks'], ticks(truth['intro'][0]))
            assert close(intro['EndTicks'], ticks(truth['intro'][1]))
            assert close(outro['StartTicks'], ticks(truth['credits'][0]))
            assert close(outro['EndTicks'], ticks(truth['credits'][1]))
            only_intro = request('/MediaSegments/' + item['Id'] + '?includeSegmentTypes=Intro')
            assert [segment['Type'] for segment in only_intro['Items']] == ['Intro']
        worst = max(max(abs(value) for key, value in row.items() if key != 'episode') for row in measured)
        assert worst <= 1.0

        # A restricted account must not infer segment presence through the native endpoint.
        kid = request('/Users/New', data={'Name': 'kid', 'Password': password})
        policy = request('/Users/' + kid['Id'])['Policy']
        request('/Users/' + kid['Id'] + '/Policy',
                data=dict(policy, EnableAllFolders=False, EnabledFolders=[]), status=204)
        kid_token = check.login(address, password, 'kid')
        check.request(address, '/MediaSegments/' + episodes[0]['Id'], kid_token, status=404)

        # Touching one episode changes its file version. The scan and automatic pass replace the
        # persisted fingerprint and segment rows instead of reusing evidence for the old file.
        database = directory / 'test.db'
        episode2 = expected[1]['file']
        before = sqlite3.connect(database).execute(
            'select mtime_ns,count(*) from intro_skipper_segments where item_id=?',
            (episodes[1]['Id'],)).fetchone()
        changed = int(time.time_ns()) + 1_000_000_000
        episode2.touch()
        import os
        os.utime(episode2, ns=(changed, changed))
        request('/Library/Refresh', method='POST', status=204)
        deadline = time.monotonic() + 60
        after = before
        while time.monotonic() < deadline:
            after = sqlite3.connect(database).execute(
                'select mtime_ns,count(*) from intro_skipper_segments where item_id=?',
                (episodes[1]['Id'],)).fetchone()
            if after and after[0] != before[0] and after[1] == 2:
                break
            time.sleep(.5)
        assert after and after[0] != before[0] and after[1] == 2

        # Disabling hides the plugin task; uninstalling removes both surfaces. Reinstalling is the
        # catalog path a dashboard user follows.
        request(plugin_path + '/' + VERSION + '/Disable', method='POST', status=204)
        plugin, = [plugin for plugin in request('/Plugins') if plugin['Id'] == ID]
        assert plugin['Status'] == 'Disabled'
        assert not [task for task in request('/ScheduledTasks') if task['Id'] in (TASK, CACHE_TASK)]
        request(plugin_path + '/' + VERSION + '/Enable', method='POST', status=204)
        assert [task for task in request('/ScheduledTasks') if task['Id'] == TASK]
        assert [task for task in request('/ScheduledTasks') if task['Id'] == CACHE_TASK]
        request(plugin_path, method='DELETE', status=204)
        assert not [plugin for plugin in request('/Plugins') if plugin['Id'] == ID]
        assert not [task for task in request('/ScheduledTasks') if task['Id'] in (TASK, CACHE_TASK)]
        print('PASS: Intro Skipper package, configuration, detection accuracy, persistence, access filtering and lifecycle; worst boundary error %.3fs' % worst)

    # Results remain visible from SQLite after a restart, before any manual task invocation.
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert not [plugin for plugin in request('/Plugins') if plugin['Id'] == ID]
        persisted = request('/MediaSegments/' + episodes[0]['Id'])
        assert persisted['TotalRecordCount'] == 2
