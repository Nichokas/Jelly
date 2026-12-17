"""Offline tests for spec_drift.py. Run: python3 scripts/spec_drift_test.py

Set JFRS_SPEC_E2E=<pinned spec file> to also run the real scripts/check.py against the pinned spec
and a mutated copy (needs a release build and openapi-schema-validator in this interpreter).
"""

import contextlib
import copy
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import spec_drift as drift

BASE = {
    'openapi': '3.0.4',
    'info': {'title': 'Jellyfin API', 'version': '12.4.0'},
    'paths': {
        '/Items': {'get': {'summary': 'Items', 'responses': {'200': {'content': {'application/json': {
            'schema': {'$ref': '#/components/schemas/Result'}}}}}}},
        '/System/Info/Public': {'get': {'responses': {'200': {'description': 'OK'}}}},
    },
    'components': {'schemas': {
        'Result': {'type': 'object', 'description': 'Page', 'properties': {
            'Items': {'type': 'array', 'items': {'$ref': '#/components/schemas/Item'}},
            'description': {'type': 'string'}}},
        'Item': {'type': 'object', 'properties': {'Name': {'type': 'string'},
                                                   'Parent': {'$ref': '#/components/schemas/Item'}}},
    }},
}


def encode(spec):
    return json.dumps(spec).encode()


def lock_for(spec):
    return {'version': spec['info']['version'], 'url': 'https://example.invalid/pinned.json',
            'sha256': drift.sha256(encode(spec))}


class DiffTest(unittest.TestCase):
    def test_identical_and_documentation_only(self):
        new = copy.deepcopy(BASE)
        new['info']['version'] = '12.5.0'
        new['paths']['/Items']['get']['summary'] = 'Reworded'
        new['components']['schemas']['Result']['description'] = 'Reworded'
        self.assertEqual(drift.diff(BASE, new), {'added': [], 'removed': [], 'changed': []})

    def test_added_removed_and_nested_changed(self):
        new = copy.deepcopy(BASE)
        new['paths']['/Items']['post'] = {'responses': {}}
        del new['paths']['/System/Info/Public']
        new['components']['schemas']['Item']['properties']['Name']['type'] = 'integer'
        self.assertEqual(drift.diff(BASE, new), {'added': ['POST /Items'],
                                                 'removed': ['GET /System/Info/Public'],
                                                 'changed': ['GET /Items']})

    def test_property_named_description_is_contract(self):
        new = copy.deepcopy(BASE)
        new['components']['schemas']['Result']['properties']['description']['type'] = 'integer'
        self.assertEqual(drift.diff(BASE, new)['changed'], ['GET /Items'])

    def test_path_level_parameters(self):
        new = copy.deepcopy(BASE)
        new['paths']['/Items']['parameters'] = [{'name': 'userId', 'in': 'query'}]
        self.assertEqual(drift.diff(BASE, new)['changed'], ['GET /Items'])


class EvaluateTest(unittest.TestCase):
    def run_eval(self, latest, outcomes, baseline=BASE, lock=None):
        calls = []

        def run(path):
            calls.append(json.loads(Path(path).read_text())['info']['version'])
            return outcomes.pop(0), 'tail'

        with tempfile.TemporaryDirectory() as workdir:
            with contextlib.redirect_stderr(io.StringIO()):
                report = drift.evaluate(lock or lock_for(BASE), encode(latest), encode(baseline), run, workdir)
        return report, calls

    def newer(self):
        new = copy.deepcopy(BASE)
        new['info']['version'] = '12.5.0'
        new['paths']['/Items']['post'] = {'responses': {}}
        return new

    def test_current(self):
        report, calls = self.run_eval(BASE, [True])
        self.assertEqual((report['status'], calls), ('current', ['12.4.0']))

    def test_behind_runs_check_against_latest_schema(self):
        report, calls = self.run_eval(self.newer(), [True, True])
        self.assertEqual((report['status'], report['added'], calls),
                         ('behind', ['POST /Items'], ['12.4.0', '12.5.0']))

    def test_incompatible_needs_two_failures(self):
        report, calls = self.run_eval(self.newer(), [True, False, False])
        self.assertEqual((report['status'], report['contract']['latest'], len(calls)),
                         ('incompatible', 'fail, fail', 3))
        report, _ = self.run_eval(self.newer(), [True, False, True])
        self.assertEqual(report['status'], 'behind')

    def test_pinned_failure_is_infra(self):
        report, calls = self.run_eval(self.newer(), [False])
        self.assertEqual((report['status'], len(calls)), ('infra', 1))

    def test_bad_downloads_are_infra(self):
        with self.assertRaises(drift.InfraError):
            self.run_eval(BASE, [], baseline=self.newer())
        with tempfile.TemporaryDirectory() as workdir:
            for junk in (b'<html>maintenance</html>', b'{"openapi": "3.0.4", "paths": {}}'):
                with self.assertRaises(drift.InfraError):
                    drift.evaluate(lock_for(BASE), junk, encode(BASE), lambda p: (True, ''), workdir)

    def test_check_command_reports_infra_without_network(self):
        with tempfile.TemporaryDirectory() as workdir:
            junk = Path(workdir, 'junk.json')
            junk.write_text('not json')
            report_path = Path(workdir, 'report.json')
            args = ['check', '--latest-file', str(junk), '--baseline-file', str(junk), '--report', str(report_path)]
            with mock.patch.dict(os.environ, {'GITHUB_STEP_SUMMARY': '', 'GITHUB_OUTPUT': ''}), \
                    contextlib.redirect_stdout(io.StringIO()):
                code = drift.main(args)
            self.assertEqual((code, json.loads(report_path.read_text())['status']), (2, 'infra'))


class IssueTest(unittest.TestCase):
    def report(self, status, version='12.5.0', digest='a' * 64):
        report = {'status': status, 'baseline': lock_for(BASE), 'latest': {
            'url': drift.LATEST_URL, 'version': version, 'sha256': digest},
            'added': [], 'removed': [], 'changed': ['GET /Items'], 'contract': {}, 'detail': ''}
        report['markdown'] = drift.markdown(report)
        return report

    def test_creates_one_issue(self):
        actions = drift.plan_issue(self.report('behind'), [])
        self.assertEqual([action[0] for action in actions], ['create'])
        self.assertIn('12.5.0', actions[0][1])

    def test_same_drift_is_silent(self):
        report = self.report('behind')
        self.assertEqual(drift.plan_issue(report, [{'number': 4, 'body': report['markdown']}]), [])

    def test_new_drift_updates_existing_and_closes_duplicates(self):
        old = self.report('behind', '12.5.0', 'b' * 64)['markdown']
        actions = drift.plan_issue(self.report('incompatible', '12.6.0'),
                                   [{'number': 9, 'body': old}, {'number': 4, 'body': old}])
        self.assertEqual([action[:2] for action in actions],
                         [('close', 9), ('edit', 4), ('comment', 4)])

    def test_current_closes_and_infra_does_nothing(self):
        existing = [{'number': 4, 'body': self.report('behind')['markdown']}, {'number': 5, 'body': 'manual'}]
        self.assertEqual([a[:2] for a in drift.plan_issue(self.report('current'), existing)], [('close', 4)])
        self.assertEqual(drift.plan_issue(self.report('infra'), existing), [])

    def test_pinned_schema_regression(self):
        run = mock.Mock(return_value=(False, 'AssertionError: OpenAPI mismatch: GET /Items'))
        with tempfile.TemporaryDirectory() as workdir:
            report = drift.evaluate(lock_for(BASE), encode(BASE), encode(BASE), run, workdir)
        self.assertEqual((run.call_count, report['status']), (2, 'regression'))
        report['markdown'] = drift.markdown(report)
        self.assertEqual(drift.plan_issue(report, [dict(number=2, body='manual')])[0][0], 'create')

    def test_dry_run_does_not_create_a_label(self):
        with tempfile.TemporaryDirectory() as workdir, mock.patch.object(drift, 'gh', return_value='[]') as gh:
            path = Path(workdir, 'report.json')
            path.write_text(json.dumps(self.report('behind')))
            with contextlib.redirect_stdout(io.StringIO()):
                drift.main(['issue', '--dry-run', '--report', str(path)])
            self.assertEqual(gh.call_count, 1)
            self.assertEqual(gh.call_args.args[:2], ('issue', 'list'))

    def test_long_lists_are_truncated(self):
        report = self.report('behind')
        report['changed'] = [f'GET /x{i}' for i in range(500)]
        self.assertLess(len(drift.markdown(report)), 10_000)


@unittest.skipUnless(os.getenv('JFRS_SPEC_E2E'), 'set JFRS_SPEC_E2E to the pinned spec file')
class ContractEndToEndTest(unittest.TestCase):
    """Runs the real scripts/check.py: a compatible spec passes, a breaking one is caught."""

    def test_real_check(self):
        pinned = Path(os.environ['JFRS_SPEC_E2E']).read_bytes()
        spec = json.loads(pinned)
        lock = {'version': spec['info']['version'], 'url': 'local',
                'sha256': drift.sha256(pinned)}
        renamed = copy.deepcopy(spec)
        renamed['info']['version'] = '99.0.0'
        broken = copy.deepcopy(renamed)
        broken['components']['schemas']['PublicSystemInfo']['properties']['Id']['type'] = 'integer'
        removed = copy.deepcopy(renamed)
        del removed['paths']['/UserViews']
        with tempfile.TemporaryDirectory() as workdir:
            for latest, status in [(pinned, 'current'), (encode(renamed), 'behind'),
                                   (encode(broken), 'incompatible'), (encode(removed), 'incompatible')]:
                with contextlib.redirect_stderr(io.StringIO()) as logs:
                    report = drift.evaluate(lock, latest, pinned, drift.run_contract, workdir)
                self.assertEqual(report['status'], status, report['detail'] + '\n' + logs.getvalue())
        self.assertEqual(report['removed'], ['GET /UserViews'])


if __name__ == '__main__':
    unittest.main()
