"""Offline tests for the OpenAPI coverage accounting in check.py.

Run: python scripts/check_coverage_test.py (needs openapi-schema-validator).
Uses the pinned contract at $JFRS_CONTRACT, else /tmp/jfrs-contract.json, and a stub HTTP server.
"""

import contextlib
import io
import json
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

import check

SPEC = Path(os.getenv('JFRS_CONTRACT', '/tmp/jfrs-contract.json'))
CONTRACT = check.Contract(SPEC) if SPEC.exists() else None
COUNTS = {'MovieCount': 1, 'SeriesCount': 0}


class Stub(BaseHTTPRequestHandler):
    reply = (200, None, b'')

    def respond(self):
        status, content_type, body = Stub.reply
        self.send_response(status)
        if content_type:
            self.send_header('Content-Type', content_type)
        if status != 204:
            self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        if self.command != 'HEAD' and status != 204:
            self.wfile.write(body)

    do_GET = do_POST = do_HEAD = do_DELETE = respond

    def log_message(self, *args):
        pass


@unittest.skipUnless(CONTRACT, f'{SPEC} not found')
class Coverage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.httpd = ThreadingHTTPServer(('127.0.0.1', 0), Stub)
        threading.Thread(target=cls.httpd.serve_forever, daemon=True).start()
        cls.address = '%s:%d' % cls.httpd.server_address

    @classmethod
    def tearDownClass(cls):
        cls.httpd.shutdown()
        cls.httpd.server_close()

    def setUp(self):
        CONTRACT.seen = set()
        patcher = mock.patch.object(check, 'contract', CONTRACT)
        patcher.start()
        self.addCleanup(patcher.stop)

    def serve(self, status, content_type=None, body=b''):
        Stub.reply = (status, content_type, body if isinstance(body, bytes) else json.dumps(body).encode())

    def credited(self, method, path, status=200, payload=None):
        CONTRACT.seen = set()
        CONTRACT.check(method, path, status, payload)
        (key,) = CONTRACT.seen
        return key

    # Matching

    def test_literal_route_beats_parameter_route(self):
        self.assertEqual(self.credited('GET', '/Items/Counts', payload=COUNTS), ('GET', '/Items/Counts'))
        self.assertEqual(self.credited('GET', '/Artists/AlbumArtists', payload={}), ('GET', '/Artists/AlbumArtists'))
        self.assertEqual(self.credited('GET', '/MusicGenres/InstantMix', payload={}),
                         ('GET', '/MusicGenres/InstantMix'))
        self.assertEqual(self.credited('GET', '/Items/abc', payload={}), ('GET', '/Items/{itemId}'))

    def test_every_literal_path_credits_its_own_operation(self):
        for method, route in CONTRACT.operations:
            if '{' in route:
                continue
            chosen = next(key for key in CONTRACT.routes
                          if key[0] == method and CONTRACT.operations[key][0].fullmatch(route))
            self.assertEqual(chosen, (method, route))

    def test_head_and_get_are_separate_operations(self):
        path = '/Items/abc/Images/Primary'
        self.assertEqual(self.credited('HEAD', path), ('HEAD', '/Items/{itemId}/Images/{imageType}'))
        self.assertEqual(self.credited('GET', path), ('GET', '/Items/{itemId}/Images/{imageType}'))
        with self.assertRaises(AssertionError):
            CONTRACT.check('HEAD', '/Users/Me', 200, None)

    def test_unofficial_legacy_alias_is_not_credited(self):
        for path in ['/Users/u/Items/i', '/Users/u/Items', '/Users/u/Items/i/Intros', '/Items/', '/items/Counts']:
            with self.assertRaises(AssertionError, msg=path):
                CONTRACT.check('GET', path, 200, {})
        self.assertEqual(CONTRACT.seen, set())

    def test_web_dashboard_uses_contract_but_assets_are_ignored(self):
        self.serve(200, 'text/html', b'<html></html>')
        check.request(self.address, '/web/index.html')
        self.assertEqual(CONTRACT.seen, set())
        check.request(self.address, '/web/ConfigurationPage?name=example')
        self.assertEqual(CONTRACT.seen, {('GET', '/web/ConfigurationPage')})
        self.serve(404)
        with self.assertRaisesRegex(AssertionError, 'OpenAPI mismatch'):
            check.request(self.address, '/web/ConfigurationPages')

    def test_network_configuration_validates_decoded_json(self):
        self.serve(200, 'application/json', {'EnableRemoteAccess': 'yes'})
        with self.assertRaisesRegex(AssertionError, 'OpenAPI mismatch'):
            check.request(self.address, '/System/Configuration/network')
        self.assertEqual(CONTRACT.seen, set())

    def test_query_and_duplicate_arrays_do_not_change_the_operation(self):
        CONTRACT.check('GET', '/Items/Counts?isFavorite=true&ids=a&ids=b&ids=a', 200, COUNTS)
        CONTRACT.check('GET', '/Items/Counts', 200, COUNTS)
        self.assertEqual(CONTRACT.seen, {('GET', '/Items/Counts')})

    # Status and payload

    def test_undeclared_success_status_is_rejected(self):
        with self.assertRaises(KeyError):
            CONTRACT.check('GET', '/Items/Counts', 204, None)
        with self.assertRaises(KeyError):
            CONTRACT.check('POST', '/Sessions/Logout', 200, None)
        self.assertEqual(CONTRACT.seen, set())

    def test_schema_violation_is_not_credited(self):
        with self.assertRaises(Exception):
            CONTRACT.check('GET', '/Items/Counts', 200, {'MovieCount': 'one'})
        self.assertEqual(CONTRACT.seen, set())

    # request() end to end

    def test_204_is_credited(self):
        self.serve(204)
        check.request(self.address, '/Sessions/Logout', method='POST', status=204)
        self.assertEqual(CONTRACT.seen, {('POST', '/Sessions/Logout')})

    def test_declared_binary_media_is_credited(self):
        self.serve(200, 'image/png', b'\x89PNG')
        check.request(self.address, '/Items/abc/Images/Primary')
        check.request(self.address, '/Items/abc/Images/Primary', method='HEAD')
        self.assertEqual(CONTRACT.seen, {('GET', '/Items/{itemId}/Images/{imageType}'),
                                         ('HEAD', '/Items/{itemId}/Images/{imageType}')})

    def test_binary_response_must_match_declared_media_range(self):
        self.serve(200, 'text/plain', b'not an image')
        with self.assertRaisesRegex(AssertionError, 'OpenAPI mismatch'):
            check.request(self.address, '/Items/abc/Images/Primary')
        self.assertEqual(CONTRACT.seen, set())

    def test_json_validated_through_request(self):
        self.serve(200, 'application/json; charset=utf-8', {'MovieCount': 'one'})
        with self.assertRaisesRegex(AssertionError, 'OpenAPI mismatch'):
            check.request(self.address, '/Items/Counts')
        self.assertEqual(CONTRACT.seen, set())

    def test_missing_route_fails_instead_of_status_mismatch(self):
        for status in (404, 405):
            self.serve(status, 'text/plain', b'no')
            with self.assertRaisesRegex(AssertionError, 'OpenAPI mismatch'):
                check.request(self.address, '/Items/Counts')
        self.assertEqual(CONTRACT.seen, set())

    def test_non_json_body_for_json_only_operation_is_not_credited(self):
        self.serve(200, 'text/plain; charset=utf-8', b'Jellyfin Server')
        with self.assertRaises(AssertionError):
            check.request(self.address, '/System/Ping')
        self.assertEqual(CONTRACT.seen, set())

    def test_empty_body_for_json_only_operation_is_not_credited(self):
        self.serve(200, 'application/json', b'')
        with self.assertRaises(AssertionError):
            check.request(self.address, '/Items/Counts')
        self.assertEqual(CONTRACT.seen, set())

    def test_null_and_wrong_media_type_cannot_bypass_string_schema(self):
        for media, body in [('application/json', b'null'), ('application/jsonp', b'"Jellyfin Server"')]:
            self.serve(200, media, body)
            with self.assertRaises(AssertionError):
                check.request(self.address, '/System/Ping')
        self.assertEqual(CONTRACT.seen, set())

    # Report

    def test_report_matches_seen_operations(self):
        CONTRACT.check('GET', '/Items/Counts', 200, COUNTS)
        CONTRACT.check('HEAD', '/Items/abc/Images/Primary', 200, None)
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(io.StringIO()) as out, \
                mock.patch.dict(os.environ, JFRS_COVERAGE=f'{folder}/coverage.tsv'):
            CONTRACT.report()
            rows = Path(folder, 'coverage.tsv').read_text().splitlines()[1:]
        self.assertEqual(out.getvalue().strip(), f'OpenAPI: 2/{len(CONTRACT.operations)} operations exercised successfully')
        self.assertEqual(len(rows), len(CONTRACT.operations))
        observed = {tuple(row.split('\t')[:2]) for row in rows if row.endswith('\tyes')}
        self.assertEqual(observed, {('GET', '/Items/Counts'), ('HEAD', '/Items/{itemId}/Images/{imageType}')})


if __name__ == '__main__':
    unittest.main()
