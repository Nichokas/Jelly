"""Smoke-test the local release with Jellyfin Web, ffmpeg and Playwright.

Run `python -m playwright install chromium` or point CHROMIUM at a local executable.
Run `python -B scripts/web_smoke.py` with JFRS_WEB pointing
to the extracted Jellyfin Web directory if not using the default location.
"""

import os
import re
import secrets
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

from playwright.sync_api import Error, sync_playwright

import check


WEB = Path(os.getenv('JFRS_WEB', '/tmp/jfrs-upstream/jellyfin/jellyfin-web'))


def redact(text):
    return re.sub(r'(?i)([?&][^&=]*(?:key|token|password|deviceid)=)[^&\s"]*', r'\1REDACTED', text)


def play(page, controls, title):
    controls.get_by_role('button', name='Play', exact=True).click()
    video = page.wait_for_function('''() => Array.from(document.querySelectorAll('video')).find(
        video => !video.paused && video.videoWidth > 0 && video.currentTime > 0.5
    )?.currentSrc''')
    path = urlsplit(video.json_value()).path
    print(f'Playing {title}: {path}', flush=True)
    return path


def open_virtual(page, title, item_id, suffixes):
    """Open a playlist or BoxSet and require Jellyfin Web's related-item requests to succeed."""
    wanted = {f'/Items/{item_id}/{suffix}' for suffix in suffixes}
    seen = {}

    def record(response):
        path = urlsplit(response.url).path
        if path in wanted:
            seen[path] = response

    page.on('response', record)
    page.get_by_text(title, exact=True).filter(visible=True).first.click()
    page.get_by_text('El jardín', exact=True).filter(visible=True).first.wait_for()
    deadline = 50
    while set(seen) != wanted and deadline:
        page.wait_for_timeout(100)
        deadline -= 1
    page.remove_listener('response', record)
    for path in sorted(wanted):
        response = seen.get(path)
        if response is None or response.status != 200:
            status = response.status if response else 'no request'
            raise SystemExit(f'{title}: expected 200 GET {path}, got {status}')
        body = response.json()
        assert isinstance(body['Items'], list) and body['TotalRecordCount'] == len(body['Items']), path


def smoke(page, origin, password, playlist, collection):
    reported = set()

    def local_only(route):
        if route.request.url.startswith(origin + '/'):
            route.continue_()
        else:
            route.abort()

    def response_log(response):
        path = response.url.removeprefix(origin)
        if path.startswith('/web/') and response.status < 400:
            return
        route = path if response.status >= 400 else path.partition('?')[0]
        entry = (response.status, response.request.method, redact(route))
        if entry in reported:
            return
        reported.add(entry)
        print(*entry, flush=True)
        if response.status == 400 and response.headers.get('content-type', '').startswith('text/plain'):
            print(redact(response.text()[:300]), flush=True)

    def client_info(message):
        if message.text.startswith('[jellyfin-web]'):
            print(message.text)

    page.route('**/*', local_only)
    page.on('console', client_info)
    page.on('response', response_log)
    page.on('pageerror', lambda error: print('Page error:', redact(str(error))))
    page.set_default_timeout(5000)
    page.goto(origin, wait_until='domcontentloaded')
    manual = page.get_by_role('button', name='Manual Login')
    username = page.locator('input[autocomplete=username]:visible')
    manual.or_(username).first.wait_for()
    if not username.is_visible():
        manual.click()
    username.fill('viewer')
    field = page.locator('input[type=password]:visible')
    field.fill(password)
    with page.expect_response(re.compile(r'/users/authenticatebyname\b', re.I)) as login:
        field.press('Enter')
    response = login.value
    if not response.ok:
        raise SystemExit(f'Login failed: {response.status} POST {redact(response.url)}')

    page.get_by_role('link', name='Search', exact=True).click()
    page.wait_for_url('**/#/search*')
    page.locator('input:visible').first.fill('ilo')
    page.get_by_text('Episodes', exact=True).filter(visible=True).first.wait_for()
    page.get_by_text('S1:E1 - S01E01 - Pilot', exact=True).filter(visible=True).first.wait_for()
    page.goto(origin + '/web/', wait_until='domcontentloaded')
    page.get_by_text('Movies', exact=True).filter(visible=True).first.click()
    page.wait_for_url('**/#/movies?*')
    with page.expect_response(lambda response: urlsplit(response.url).path.endswith('/SpecialFeatures')) as features:
        page.get_by_text('El jardín', exact=True).filter(visible=True).first.click()
    if features.value.status != 200:
        raise SystemExit(f'Special features failed: {features.value.status} GET {redact(features.value.url)}')
    page.wait_for_url('**/#/details?*')
    page.get_by_text('A & B', exact=True).filter(visible=True).first.wait_for()
    page.get_by_text('Alex Doe', exact=True).filter(visible=True).first.wait_for()
    page.get_by_text('Making of', exact=True).filter(visible=True).first.wait_for()
    page.get_by_text('Featurette', exact=True).filter(visible=True).first.wait_for()
    page.get_by_role('button', name=re.compile('trailer', re.I)).first.wait_for()
    print('PASS: movie details showed a local featurette and a trailer button')
    page.get_by_label('Subtitles', exact=True).filter(visible=True).first.select_option('0')
    movie = play(page, page.locator('.mainDetailButtons'), 'El jardín')
    page.wait_for_function('''() => Array.from(document.querySelectorAll('video')).some(video =>
        Array.from(video.textTracks).some(track =>
            Array.from(track.activeCues || []).some(cue => cue.text.includes('Hello Jelly'))))''')
    print('PASS: Jellyfin Web activated the selected external subtitle')

    page.goto(origin + '/web/', wait_until='domcontentloaded')
    page.get_by_text('TV Shows', exact=True).filter(visible=True).first.click()
    page.wait_for_url('**/#/tv?*')
    page.get_by_text('Local series', exact=True).filter(visible=True).first.click()
    page.get_by_text('Season 1', exact=True).filter(visible=True).last.click()
    episode = page.locator('.listItem[data-type=Episode]:visible').filter(has_text='Pilot')
    episode.hover()
    item_id = episode.get_attribute('data-id')
    pilot = play(page, episode, 'Pilot')
    if pilot == movie or item_id not in pilot.split('/'):
        raise SystemExit(f'Expected the selected episode {item_id}, got {pilot}')
    if not any(status == 200 and '/Images/Primary' in path for status, _, path in reported):
        raise SystemExit('Jellyfin Web did not load the show poster')
    print('PASS: Jellyfin Web loaded artwork, NFO title, plot and actor, searched and played El jardín and Pilot')
    page.goto(origin + '/web/', wait_until='domcontentloaded')
    page.get_by_text('Playlists', exact=True).filter(visible=True).first.click()
    open_virtual(page, 'Weekend', playlist, ['Collections', 'Similar'])
    print('PASS: Jellyfin Web opened a private playlist and displayed its movie')
    page.goto(origin + '/web/', wait_until='domcontentloaded')
    page.get_by_text('Collections', exact=True).filter(visible=True).first.click()
    open_virtual(page, 'Garden series', collection, ['Collections'])
    print('PASS: Jellyfin Web opened a collection and displayed its movie')
    for endpoint in ['/LiveTv/Programs', '/SyncPlay/List']:
        assert (200, 'GET', endpoint) in reported, endpoint
    for suffix in ['/ThemeMedia', '/Intros']:
        assert any(status == 200 and path.endswith(suffix) for status, _, path in reported), suffix


def main():
    if not (WEB / 'index.html').is_file():
        raise SystemExit(f'Missing Jellyfin Web assets at {WEB}')
    password = secrets.token_urlsafe()
    with tempfile.TemporaryDirectory() as tmp, sync_playwright() as playwright:
        directory = Path(tmp)
        media = directory / 'media'
        movie, audio = check.fixture(media)
        folder = media / 'Film'
        (folder / 'featurettes').mkdir(parents=True)
        movie = movie.rename(folder / movie.name)
        (folder / 'featurettes/Making of.mp4').hardlink_to(movie)
        (folder / 'A film-trailer.mp4').hardlink_to(movie)
        (folder / 'theme.flac').hardlink_to(audio)
        movie.with_suffix('.nfo').write_text(check.MOVIE_NFO)
        movie.with_suffix('.eng.srt').write_text('1\n00:00:00,000 --> 00:00:05,900\nHello Jelly\n')
        season = media / 'Example Show' / 'Season 01'
        season.mkdir(parents=True)
        check.make_poster(season.parent / 'poster.png')
        (season.parent / 'tvshow.nfo').write_text('<tvshow><title>Local series</title></tvshow>')
        (season / 'S01E01 - Pilot.mp4').hardlink_to(movie)
        with check.server(directory, password, 'curator', settings={'JFRS_ADMIN': '1'}) as (address, _):
            curator = check.login(address, password, 'curator')
            film, = check.request(address, '/Items?includeItemTypes=Movie', curator)['Items']
            collection = check.request(address, '/Collections?name=Garden%20series&ids=' + film['Id'],
                                       curator, method='POST')['Id']
        with check.server(directory, password, web=WEB) as (address, _):
            token = check.login(address, password)
            playlist = check.request(address, '/Playlists', token, data={
                'Name': 'Weekend', 'Ids': [film['Id']], 'IsPublic': False})['Id']
            origin = f'http://{address}'
            browser = playwright.chromium.launch(
                executable_path=os.getenv('CHROMIUM'), headless=True,
                args=['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1', '--no-proxy-server'])
            page = browser.new_page(locale='en-US', service_workers='block')
            try:
                smoke(page, origin, password, playlist, collection)
            except Error as error:
                print('Page:', redact(page.url), page.locator('body').inner_text()[:500])
                raise SystemExit(redact(str(error))) from error
            finally:
                browser.close()


if __name__ == '__main__':
    main()
