"""Exercise Jellyfin playback history and resume state through client report sequences.

Jellyfin 12.4 counts a play at playback start, keeps resume positions only from
5% through 90% of items at least 300 seconds long, and treats a positionless
stop as another completed play.
"""

import secrets
import shutil
import subprocess


def run(check, directory):
    media = directory / 'media'
    check.fixture(media)
    source = directory / 'long-source.mp4'
    subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
                    'testsrc2=size=64x36:rate=1', '-t', '320', '-c:v', 'libx264',
                    '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', str(source)], check=True)
    names = ['Sequence start', 'Sequence boundary', 'Sequence completion', 'Sequence stop',
             'Sequence finish', 'Sequence silent stop', 'Sequence failed', 'Sequence favorite',
             'Sequence replay']
    for name in names:
        shutil.copyfile(source, media / (name + '.mp4'))
    password = secrets.token_urlsafe()
    failures = []

    def pct(runtime, percent):
        return runtime * percent // 100

    def expect_state(label, item, expected):
        state = check.request(address, f'/UserItems/{item}/UserData', token)
        for key, want in expected.items():
            got = state.get(key)
            if want == 'present':
                if got is None:
                    failures.append(f'{label}: {key} expected a value, got null')
            elif got != want:
                failures.append(f'{label}: {key} expected {want!r}, got {got!r}')

    def expect_resume(label, item, wanted):
        rows = check.request(address, '/UserItems/Resume', token)['Items']
        found = item in [row['Id'] for row in rows]
        if found != wanted:
            failures.append(f'{label}: resume presence expected {wanted}, got {found}')

    def start(item, session):
        check.request(address, '/Sessions/Playing', token, status=204, data={
            'ItemId': item, 'MediaSourceId': item, 'PlaySessionId': session,
            'CanSeek': True, 'PlayMethod': 'DirectPlay'})

    def progress(item, session, position):
        check.request(address, '/Sessions/Playing/Progress', token, status=204, data={
            'ItemId': item, 'MediaSourceId': item, 'PlaySessionId': session,
            'PositionTicks': position, 'CanSeek': True, 'PlayMethod': 'DirectPlay'})

    def stopped(item, session, position=None, failed=False):
        body = {'ItemId': item, 'MediaSourceId': item, 'PlaySessionId': session}
        if position is not None:
            body['PositionTicks'] = position
        if failed:
            body['Failed'] = True
        check.request(address, '/Sessions/Playing/Stopped', token, status=204, data=body)

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        page = check.request(address, '/Items?includeItemTypes=Movie&recursive=true&limit=100', token)
        rows = {row['Name']: row for row in page['Items']}
        missing = [name for name in ['A film', *names] if name not in rows]
        assert not missing, f'Fixture items missing after scan: {missing}'
        ids = {name: rows[name]['Id'] for name in rows}
        runtime = {name: rows[name]['RunTimeTicks'] for name in names}
        item = ids['Sequence start']
        start(item, 'start-1')
        expect_state('start report', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': 0, 'LastPlayedDate': 'present'})
        progress(item, 'start-1', pct(runtime['Sequence start'], 4))
        expect_state('progress below five percent', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': 0})
        expect_resume('progress below five percent', item, False)
        middle = pct(runtime['Sequence start'], 50)
        progress(item, 'start-1', middle)
        expect_state('progress in middle', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': middle})
        expect_resume('progress in middle', item, True)

        item = ids['Sequence boundary']
        start(item, 'boundary-1')
        low = pct(runtime['Sequence boundary'], 5)
        progress(item, 'boundary-1', low)
        expect_state('progress exactly five percent', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': low})
        high = pct(runtime['Sequence boundary'], 90)
        progress(item, 'boundary-1', high)
        expect_state('progress exactly ninety percent', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': high})
        expect_resume('progress exactly ninety percent', item, True)

        item = ids['Sequence completion']
        start(item, 'completion-1')
        progress(item, 'completion-1', pct(runtime['Sequence completion'], 91))
        expect_state('progress above ninety percent', item, {
            'PlayCount': 1, 'Played': True, 'PlaybackPositionTicks': 0, 'LastPlayedDate': 'present'})
        expect_resume('progress above ninety percent', item, False)

        item = ids['A film']
        start(item, 'short-1')
        progress(item, 'short-1', rows['A film']['RunTimeTicks'] // 2)
        expect_state('short item middle progress', item, {
            'PlayCount': 1, 'Played': True, 'PlaybackPositionTicks': 0})
        expect_resume('short item middle progress', item, False)

        item = ids['Sequence stop']
        start(item, 'stop-1')
        quarter = pct(runtime['Sequence stop'], 25)
        progress(item, 'stop-1', quarter)
        halfway = pct(runtime['Sequence stop'], 50)
        stopped(item, 'stop-1', halfway)
        expect_state('stop in middle', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': halfway})
        expect_resume('stop in middle', item, True)

        item = ids['Sequence finish']
        start(item, 'finish-1')
        stopped(item, 'finish-1', pct(runtime['Sequence finish'], 91))
        expect_state('stop above ninety percent', item, {
            'PlayCount': 1, 'Played': True, 'PlaybackPositionTicks': 0})
        expect_resume('stop above ninety percent', item, False)

        item = ids['Sequence silent stop']
        start(item, 'silent-1')
        stopped(item, 'silent-1')
        expect_state('stop without position', item, {
            'PlayCount': 2, 'Played': True, 'PlaybackPositionTicks': 0, 'LastPlayedDate': 'present'})
        expect_resume('stop without position', item, False)

        item = ids['Sequence failed']
        start(item, 'failed-1')
        failed_quarter = pct(runtime['Sequence failed'], 25)
        progress(item, 'failed-1', failed_quarter)
        stopped(item, 'failed-1', pct(runtime['Sequence failed'], 50), failed=True)
        expect_state('failed stop', item, {
            'PlayCount': 1, 'Played': False, 'PlaybackPositionTicks': failed_quarter})

        item = ids['Sequence favorite']
        favorite = check.request(address, f'/UserFavoriteItems/{item}', token, method='POST')
        if not favorite.get('IsFavorite'):
            failures.append('favorite mark: IsFavorite expected True, got False')
        start(item, 'favorite-1')
        progress(item, 'favorite-1', pct(runtime['Sequence favorite'], 50))
        expect_state('favorite after progress', item, {
            'PlayCount': 1, 'Played': False, 'IsFavorite': True,
            'PlaybackPositionTicks': pct(runtime['Sequence favorite'], 50)})
        check.request(address, f'/UserFavoriteItems/{item}', token, method='DELETE')
        check.request(address, f'/UserFavoriteItems/{item}', token, method='POST')
        expect_state('favorite remark', item, {'IsFavorite': True})

        item = ids['Sequence replay']
        check.request(address, f'/UserFavoriteItems/{item}', token, method='POST')
        start(item, 'replay-1')
        progress(item, 'replay-1', pct(runtime['Sequence replay'], 91))
        stopped(item, 'replay-1', pct(runtime['Sequence replay'], 91))
        expect_state('first replay completion', item, {
            'PlayCount': 1, 'Played': True, 'IsFavorite': True, 'PlaybackPositionTicks': 0})

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        item = ids['Sequence favorite']
        expect_state('favorite after restart', item, {
            'IsFavorite': True, 'PlaybackPositionTicks': pct(runtime['Sequence favorite'], 50)})

        item = ids['Sequence replay']
        expect_state('completed replay after restart', item, {
            'PlayCount': 1, 'Played': True, 'IsFavorite': True, 'PlaybackPositionTicks': 0})
        previous = check.request(address, f'/UserItems/{item}/UserData', token)['LastPlayedDate']
        start(item, 'replay-2')
        expect_state('opening a watched video', item, {'LastPlayedDate': previous})
        progress(item, 'replay-2', pct(runtime['Sequence replay'], 4))
        expect_state('brief replay', item, {'LastPlayedDate': previous})
        expect_state('replay start after restart', item, {
            'PlayCount': 2, 'Played': True, 'IsFavorite': True, 'PlaybackPositionTicks': 0})
        replay_middle = pct(runtime['Sequence replay'], 50)
        progress(item, 'replay-2', replay_middle)
        expect_state('replay middle after restart', item, {
            'PlayCount': 2, 'Played': True, 'IsFavorite': True, 'PlaybackPositionTicks': replay_middle})
        expect_resume('replay middle after restart', item, True)
        assert check.request(address, f'/UserItems/{item}/UserData', token)['LastPlayedDate'] != previous

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        item = ids['Sequence replay']
        expect_state('in-progress replay after second restart', item, {
            'PlayCount': 2, 'Played': True, 'IsFavorite': True, 'PlaybackPositionTicks': replay_middle})
        expect_resume('in-progress replay after second restart', item, True)
        matches = check.request(address, '/Items?isPlayed=true&isFavorite=true&recursive=true', token)
        if item not in [row['Id'] for row in matches['Items']]:
            failures.append('in-progress replay after second restart: missing from played favorite filter')

    system = '/System/Configuration'
    with check.server(directory, password, settings={'JFRS_ADMIN': '1', 'JFRS_MIN_RESUME_SECONDS': '30'}) as (address, _):
        token = check.login(address, password)
        shown = check.request(address, system, token)
        assert shown['MinResumeDurationSeconds'] == 30
        assert (shown['MinResumePct'], shown['MaxResumePct']) == (5, 90)
        assert (shown['MinAudiobookResume'], shown['MaxAudiobookResume']) == (5, 5)
        for invalid in ({'MaxResumePct': 0}, {'MinResumePct': 101}, {'MinResumeDurationSeconds': -1}):
            check.request(address, system, token, status=400, data=invalid)
        # Jellyfin Web saves the entire form. Apply new thresholds to an existing short movie.
        saved = dict(shown, MinResumePct=15, MaxResumePct=80, MinResumeDurationSeconds=0,
                     MinAudiobookResume=2, MaxAudiobookResume=3)
        check.request(address, system, token, status=204, data=saved)
        item = ids['A film']
        check.request(address, f'/UserPlayedItems/{item}', token, method='DELETE')
        start(item, 'custom')
        duration = rows['A film']['RunTimeTicks']
        for percent in (14, 15, 80):
            position = pct(duration, percent)
            progress(item, 'custom', position)
            expect_state(f'custom threshold at {percent}%', item, {
                'Played': False, 'PlaybackPositionTicks': position if percent >= 15 else 0})
            expect_resume(f'custom threshold at {percent}%', item, percent >= 15)

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        assert check.request(address, system, token) == saved
        check.request(address, system, token, data={'MinResumePct': 5}, status=403)
        start(item, 'custom-restarted')
        progress(item, 'custom-restarted', pct(duration, 80))
        expect_state('custom resume after restart', item, {'Played': False, 'PlaybackPositionTicks': pct(duration, 80)})
        stopped(item, 'custom-restarted', pct(duration, 81))
        expect_state('custom completion after restart', item, {'Played': True, 'PlaybackPositionTicks': 0})
        expect_resume('custom completion after restart', item, False)

    assert not failures, 'Jellyfin playback compatibility mismatches:\n' + '\n'.join(failures)
    print('PASS: playback history, resume thresholds, stop reports, favorites and replay after restart')
