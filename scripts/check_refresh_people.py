"""Check the Refresh People task against a loopback fake TMDb. No request leaves loopback.

Jellyfin 12.4 refreshes people never refreshed before, and people refreshed over 30 days ago
that still lack a Primary image or an overview. Jelly fills only empty fields from TMDb, keeps
locks, ids and concurrent edits, and makes no request unless background TMDb lookups are on.
"""
import json
import secrets
import sqlite3
import threading
import time
import uuid
from contextlib import closing, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

TASK = '866456ed0d44e15468124ce33d85961e'
WEEK = {'Type': 'IntervalTrigger', 'IntervalTicks': 6048000000000}
CAST = ['Ava Ray', 'Noor Sun', 'Dana Lee', 'Wes Ink', 'Ola Pen', 'Kim Lock', 'Nobody Known', 'Edit Race']


def person_id(name):
    return uuid.uuid5(uuid.NAMESPACE_URL, 'jelly:Person:' + name.lower()).hex


def record(tmdb, name, **extra):
    return dict({'id': tmdb, 'name': name, 'biography': f'{name} from TMDb.', 'birthday': '1980-02-03',
                 'place_of_birth': 'Paris', 'imdb_id': f'nm{tmdb}', 'profile_path': f'/p{tmdb}.png',
                 'images': {'profiles': [{'file_path': f'/p{tmdb}.png'}]}}, **extra)


@contextmanager
def fake_tmdb(png, edited):
    """TMDb paths the task asks for. `edited` is set by the test once it edits Edit Race."""
    log = []
    people = {11: record(11, 'Ava Ray'), 12: record(12, 'Noor Sun'), 14: record(14, 'Kim Lock'),
              15: record(15, 'Edit Race')}

    class Handler(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *args):
            pass

        def reply(self, status, body=b'{}', kind='application/json'):
            self.send_response(status)
            self.send_header('Content-Type', kind)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            url = urlsplit(self.path)
            query = parse_qs(url.query)
            log.append((url.path, query))
            if url.path.startswith('/t/p/'):
                return self.reply(200, png, 'image/png')
            if url.path == '/3/search/person':
                name = query.get('query', [''])[0]
                hits = [{'id': 11, 'name': 'Ava Ray', 'profile_path': '/p11.png'}] if name == 'Ava Ray' else []
                return self.reply(200, json.dumps({'results': hits}).encode())
            if url.path.startswith('/3/person/'):
                tmdb = int(url.path.rsplit('/', 1)[1])
                if tmdb == 13:
                    return self.reply(500)
                if tmdb == 15:
                    # Hold the answer until the test has edited the person.
                    edited.wait(10)
                if tmdb in people:
                    return self.reply(200, json.dumps(people[tmdb]).encode())
            self.reply(404)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server.server_port, log
        finally:
            server.shutdown()
            worker.join()


def person_requests(log):
    return [path for path, _ in log if path.startswith(('/3/person/', '/3/search/person'))]


def run(check, directory):
    media = directory / 'media'
    check.fixture(media)
    poster = directory / 'art.png'
    check.make_poster(poster)
    png = poster.read_bytes()
    password = secrets.token_urlsafe()
    edited = threading.Event()
    with fake_tmdb(png, edited) as (port, log):
        manual = {'JFRS_ADMIN': '1', 'JFRS_TMDB_GATEWAY': f'127.0.0.1:{port}'}
        with check.server(directory, password, 'editor', settings=manual) as (address, _):
            token = check.login(address, password, 'editor')

            def get(path, **kwargs):
                return check.request(address, path, token, **kwargs)

            def wait_for(previous=None):
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    task = get('/ScheduledTasks/' + TASK)
                    result = task.get('LastExecutionResult')
                    if task['State'] == 'Idle' and result and result != previous:
                        assert result['Status'] == 'Completed', result
                        return result
                    time.sleep(.05)
                raise AssertionError(f'Refresh People did not finish: {task}')

            task = get('/ScheduledTasks/' + TASK)
            assert {k: task[k] for k in ('Name', 'Key', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
                'Name': 'Refresh People', 'Key': 'RefreshPeople',
                'Description': 'Updates metadata for actors and directors in your media library.',
                'Category': 'Library', 'IsHidden': False, 'Triggers': [WEEK]}, task
            assert TASK in [t['Id'] for t in get('/ScheduledTasks?isHidden=false&isEnabled=true')]
            assert TASK not in [t['Id'] for t in get('/ScheduledTasks?isEnabled=false')]
            movie, = get('/Items?includeItemTypes=Movie&recursive=true')['Items']
            get('/Items/' + movie['Id'], data={'People': [{'Name': name, 'Type': 'Actor'} for name in CAST]},
                status=204)
            edits = {
                'Noor Sun': {'Overview': 'Written by hand.', 'ProviderIds': {'Tmdb': '12'}},
                'Dana Lee': {'ProviderIds': {'Tmdb': '99'}},
                'Wes Ink': {'ProviderIds': {'Tmdb': '13'}},
                'Ola Pen': {'LockData': True, 'ProviderIds': {'Tmdb': '11'}},
                'Kim Lock': {'LockedFields': ['Overview'], 'ProviderIds': {'Tmdb': '14'}},
                'Edit Race': {'ProviderIds': {'Tmdb': '15'}},
            }
            for name, fields in edits.items():
                get('/Items/' + person_id(name), data=fields, status=204)
            # TMDb without background lookups stays manual: the task completes without a request.
            get('/ScheduledTasks/Running/' + TASK, method='POST', status=204)
            wait_for()
            assert person_requests(log) == [], log

        auto = dict(manual, JFRS_TMDB_AUTO='1')
        with check.server(directory, password, 'editor', settings=auto) as (address, _):
            token = check.login(address, password, 'editor')

            def person(name):
                found = get('/Items/' + person_id(name))
                return {key: found.get(key) or None for key in
                        ('Overview', 'PremiereDate', 'ProductionLocations', 'ProviderIds', 'LockData')} | {
                    'Primary': 'Primary' in (found.get('ImageTags') or {})}

            first = get('/ScheduledTasks/' + TASK).get('LastExecutionResult')
            get('/ScheduledTasks/Running/' + TASK, method='POST', status=204)
            # Edit Race's lookup is held until it has been edited.
            deadline = time.monotonic() + 15
            while '/3/person/15' not in person_requests(log) and time.monotonic() < deadline:
                time.sleep(.05)
            assert '/3/person/15' in person_requests(log), log
            get('/Items/' + person_id('Edit Race'), data={'Overview': 'Edited during the lookup.'}, status=204)
            edited.set()
            result = wait_for(first)
            asked = person_requests(log)
            assert sorted(set(asked)) == sorted({'/3/search/person', '/3/person/11', '/3/person/12',
                                                 '/3/person/13', '/3/person/14', '/3/person/15',
                                                 '/3/person/99'}), asked
            searched = [query['query'][0] for path, query in log if path == '/3/search/person']
            assert sorted(searched) == ['Ava Ray', 'Nobody Known'], searched
            date = '1980-02-03T00:00:00.0000000Z'
            deadline = time.monotonic() + 10
            while not person('Ava Ray')['Primary'] and time.monotonic() < deadline:
                time.sleep(.05)
            assert person('Ava Ray') == {
                'Overview': 'Ava Ray from TMDb.', 'PremiereDate': date, 'ProductionLocations': ['Paris'],
                'ProviderIds': {'Tmdb': '11', 'Imdb': 'nm11'}, 'LockData': None, 'Primary': True}
            # Values already set stay. Missing ones are filled.
            noor = person('Noor Sun')
            assert noor['Overview'] == 'Written by hand.' and noor['PremiereDate'] == date, noor
            assert noor['ProviderIds'] == {'Tmdb': '12', 'Imdb': 'nm12'}, noor
            # TMDb no longer knowing an id, or failing, keeps the id and the details.
            assert person('Dana Lee')['ProviderIds'] == {'Tmdb': '99'}
            assert person('Wes Ink')['ProviderIds'] == {'Tmdb': '13'}
            assert person('Wes Ink')['Overview'] is None
            # A locked person is not looked up. A locked field stays empty.
            ola = person('Ola Pen')
            assert ola['LockData'] and ola['Overview'] is None and ola['ProviderIds'] == {'Tmdb': '11'}
            kim = person('Kim Lock')
            assert kim['Overview'] is None and kim['PremiereDate'] == date, kim
            assert person('Nobody Known')['ProviderIds'] in (None, {}), person('Nobody Known')
            # An edit made while TMDb answered wins over the answer.
            race = person('Edit Race')
            assert race['Overview'] == 'Edited during the lookup.' and race['PremiereDate'] == date, race
            with closing(sqlite3.connect(directory / 'test.db')) as db:
                refreshed = {row[0] for row in db.execute(
                    "SELECT owner FROM provider_checks WHERE provider='RefreshPeople'")}
            assert refreshed == {person_id(name) for name in CAST if name != 'Wes Ink'}, refreshed

            # The next run retries only the failed lookup.
            before = len(asked)
            get('/ScheduledTasks/Running/' + TASK, method='POST', status=204)
            wait_for(result)
            assert person_requests(log)[before:] == ['/3/person/13'], person_requests(log)[before:]
            assert person('Wes Ink')['ProviderIds'] == {'Tmdb': '13'}
    print('PASS: Refresh People metadata, weekly schedule, manual TMDb, fill-only merge, locks, kept ids, '
          'concurrent edits and retries')
