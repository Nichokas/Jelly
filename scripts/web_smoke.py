"""Smoke-test the local release with Jellyfin Web, ffmpeg and Playwright.

Run `python -m playwright install chromium` or point CHROMIUM at a local executable.
Run `CARGO_TARGET_DIR=target/tv python -B scripts/web_smoke.py` with JFRS_WEB pointing
to the extracted Jellyfin Web directory if not using the default location.
"""

import os
import re
import secrets
import select
import socket
import tempfile
import threading
from contextlib import contextmanager
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from playwright.sync_api import Error, sync_playwright

import check


WEB = Path(os.getenv('JFRS_WEB', '/tmp/jfrs-upstream/jellyfin/jellyfin-web'))


def redact(text):
    return re.sub(r'(?i)([?&][^&=]*(?:key|token|password|deviceid)=)[^&\s"]*', r'\1REDACTED', text)


@contextmanager
def frontend(address):
    host, port = address.split(':')

    class Handler(SimpleHTTPRequestHandler):
        rbufsize = 0

        def log_message(self, *args):
            pass

        def serve(self):
            if self.path.startswith('/web/'):
                self.directory = str(WEB)
                self.path = self.path[4:]
                return super().do_HEAD() if self.command == 'HEAD' else super().do_GET()
            return self.proxy()

        do_GET = do_HEAD = serve

        def proxy(self):
            self.close_connection = True
            if 'Upgrade' not in self.headers:
                del self.headers['Connection']
                self.headers['Connection'] = 'close'
            with socket.create_connection((host, int(port)), timeout=10) as upstream:
                headers = ''.join(f'{name}: {value}\r\n' for name, value in self.headers.raw_items())
                upstream.sendall(self.raw_requestline + headers.encode('latin1') + b'\r\n')
                peers = {upstream: self.connection, self.connection: upstream}
                try:
                    while readable := select.select(list(peers), [], [], 15)[0]:
                        for source in readable:
                            block = source.recv(65536)
                            if not block:
                                return
                            peers[source].sendall(block)
                except (BrokenPipeError, ConnectionResetError):
                    return

        do_POST = do_DELETE = do_PUT = do_PATCH = do_OPTIONS = proxy

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            server.shutdown()
            thread.join()


def play(page, controls, title):
    controls.get_by_role('button', name='Play', exact=True).click()
    video = page.wait_for_function('''() => Array.from(document.querySelectorAll('video')).find(
        video => !video.paused && video.videoWidth > 0 && video.currentTime > 0.5
    )?.currentSrc''')
    path = urlsplit(video.json_value()).path
    print(f'Playing {title}: {path}', flush=True)
    return path


def smoke(page, origin, password):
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
    page.goto(origin + '/web/', wait_until='domcontentloaded')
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
    page.get_by_text('S1:E1 - Pilot', exact=True).filter(visible=True).first.wait_for()
    page.goto(origin + '/web/', wait_until='domcontentloaded')
    page.get_by_text('Movies', exact=True).filter(visible=True).first.click()
    page.wait_for_url('**/#/movies?*')
    page.get_by_text('A film', exact=True).filter(visible=True).first.click()
    page.wait_for_url('**/#/details?*')
    movie = play(page, page.locator('.mainDetailButtons'), 'A film')

    page.goto(origin + '/web/', wait_until='domcontentloaded')
    page.get_by_text('TV Shows', exact=True).filter(visible=True).first.click()
    page.wait_for_url('**/#/tv?*')
    page.get_by_text('Example Show', exact=True).filter(visible=True).first.click()
    page.get_by_text('Season 1', exact=True).filter(visible=True).last.click()
    episode = page.locator('.listItem[data-type=Episode]:visible').filter(has_text='Pilot')
    episode.hover()
    item_id = episode.get_attribute('data-id')
    pilot = play(page, episode, 'Pilot')
    if pilot == movie or item_id not in pilot.split('/'):
        raise SystemExit(f'Expected the selected episode {item_id}, got {pilot}')
    if not any(status == 200 and '/Images/Primary' in path for status, _, path in reported):
        raise SystemExit('Jellyfin Web did not load the show poster')
    print('PASS: Jellyfin Web signed in, searched, loaded artwork, browsed both libraries and played A film and Pilot')


def main():
    if not (WEB / 'index.html').is_file():
        raise SystemExit(f'Missing Jellyfin Web assets at {WEB}')
    password = secrets.token_urlsafe()
    with tempfile.TemporaryDirectory() as tmp, sync_playwright() as playwright:
        directory = Path(tmp)
        media = directory / 'media'
        movie, _ = check.fixture(media)
        season = media / 'Example Show' / 'Season 01'
        season.mkdir(parents=True)
        check.make_poster(season.parent / 'poster.png')
        (season / 'S01E01 - Pilot.mp4').hardlink_to(movie)
        with check.server(directory, password) as (address, _), frontend(address) as origin:
            browser = playwright.chromium.launch(
                executable_path=os.getenv('CHROMIUM'), headless=True,
                args=['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1', '--no-proxy-server'])
            page = browser.new_page(locale='en-US', service_workers='block')
            try:
                smoke(page, origin, password)
            except Error as error:
                print('Page:', redact(page.url), page.locator('body').inner_text()[:500])
                raise SystemExit(redact(str(error))) from error
            finally:
                browser.close()


if __name__ == '__main__':
    main()
