#!/usr/bin/env python3
"""Compare Jelly's pinned Jellyfin OpenAPI contract with the latest stable release.

Commands:
  check    Fetch the latest stable spec, diff its operations against spec/lock.json and run
           scripts/check.py with JFRS_CONTRACT against both. Writes a JSON and Markdown report.
  issue    Open, update or close the single tracking issue from a check report (uses `gh`).
  refresh  Pin the latest stable spec in spec/lock.json after a human has reviewed the drift.

Statuses: current (pinned spec is the latest stable spec and the contract check passes), behind
(a newer spec exists and the contract check still passes), incompatible (the check passes with the
pinned spec but fails twice with the latest spec), regression (repeated schema mismatch on
the pinned spec) and infra (network, invalid download, script errors). Only infra exits 2.
"""

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / 'spec/lock.json'
LATEST_URL = 'https://repo.jellyfin.org/files/openapi/jellyfin-openapi-stable.json'
PINNED_URL = 'https://repo.jellyfin.org/files/openapi/stable/jellyfin-openapi-{name}.json'
LABEL = 'spec-drift'
MARKER = 'jelly-spec-drift'
METHODS = ('get', 'put', 'post', 'delete', 'options', 'head', 'patch', 'trace')
DOC_KEYS = {'description', 'summary', 'example', 'examples', 'externalDocs'}
NAME_MAPS = {'properties', 'patternProperties', 'responses', 'content', 'headers', 'encoding'}
LIST_LIMIT = 60


class InfraError(Exception):
    """A failure that says nothing about compatibility."""


def fetch(url, attempts=3):
    request = urllib.request.Request(url, headers={'User-Agent': 'jelly-spec-drift'})
    for attempt in range(attempts):
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                return response.read(64 << 20)
        except OSError as error:
            if attempt == attempts - 1:
                raise InfraError(f'GET {url} failed: {error}') from error
            time.sleep(5 * (attempt + 1))


def load_spec(data, source):
    try:
        spec = json.loads(data)
    except ValueError as error:
        raise InfraError(f'{source} is not JSON: {error}') from error
    if not (isinstance(spec, dict) and str(spec.get('openapi', '')).startswith('3.')
            and isinstance(spec.get('info', {}).get('version'), str)
            and isinstance(spec.get('paths'), dict) and spec['paths']):
        raise InfraError(f'{source} is not an OpenAPI 3 document with paths')
    return spec


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def _digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def operations(spec):
    """Map 'METHOD /path' to a digest of its contract, including every schema it references.

    Documentation fields are ignored. Each component is hashed with its own $refs left as names,
    and an operation hashes its body plus its reachable components, so cycles and traversal order
    cannot change the result.
    """
    shallow, edges = {}, {}

    def strip(node, refs, names=False):
        if isinstance(node, dict):
            if isinstance(node.get('$ref'), str):
                refs.add(node['$ref'])
                return {'$ref': node['$ref']}
            return {key: strip(value, refs, key in NAME_MAPS and not names) for key, value in node.items()
                    if names or key not in DOC_KEYS}
        if isinstance(node, list):
            return [strip(value, refs) for value in node]
        return node

    def component(ref):
        if ref not in shallow:
            target = spec
            for part in ref.removeprefix('#/').split('/'):
                part = part.replace('~1', '/').replace('~0', '~')
                target = target.get(part) if isinstance(target, dict) else None
            refs = set()
            shallow[ref] = _digest(strip(target, refs))
            edges[ref] = refs
        return edges[ref]

    result = {}
    for path, item in spec['paths'].items():
        for method in METHODS:
            if not isinstance(item.get(method), dict):
                continue
            refs = set()
            body = strip({'parameters': item.get('parameters', []), 'operation': item[method]}, refs)
            pending, seen = list(refs), set()
            while pending:
                ref = pending.pop()
                if ref not in seen:
                    seen.add(ref)
                    pending.extend(component(ref))
            closure = sorted((ref, shallow[ref]) for ref in seen)
            result[f'{method.upper()} {path}'] = _digest([body, closure])
    return result


def diff(old, new):
    old_ops, new_ops = operations(old), operations(new)
    return {
        'added': sorted(new_ops.keys() - old_ops.keys()),
        'removed': sorted(old_ops.keys() - new_ops.keys()),
        'changed': sorted(key for key in old_ops.keys() & new_ops.keys() if old_ops[key] != new_ops[key]),
    }


def run_contract(spec_path, python=sys.executable, timeout=1200):
    """Run scripts/check.py against one schema file; return (passed, output tail)."""
    env = dict(os.environ, JFRS_CONTRACT=str(spec_path))
    if Path(spec_path).name != 'pinned.json':
        env.pop('JFRS_COVERAGE', None)
    try:
        proc = subprocess.run([python, str(ROOT / 'scripts/check.py')], check=False, cwd=ROOT, env=env,
                              capture_output=True, text=True, timeout=timeout)
        passed, output = proc.returncode == 0, proc.stdout + proc.stderr
    except subprocess.TimeoutExpired as error:
        passed, output = False, f'Timed out after {timeout}s\n{error.stdout or ""}{error.stderr or ""}'
    return passed, '\n'.join(output.strip().splitlines()[-30:])


def evaluate(lock, latest_bytes, baseline_bytes, run, workdir):
    """Classify drift. `run(path)` executes the contract check against a schema file."""
    report = {'status': 'infra', 'baseline': dict(lock), 'latest': {'url': LATEST_URL},
              'added': [], 'removed': [], 'changed': [], 'contract': {}, 'detail': ''}
    if sha256(baseline_bytes) != lock['sha256']:
        raise InfraError(f'{lock["url"]} no longer matches the sha256 in spec/lock.json')
    baseline = load_spec(baseline_bytes, lock['url'])
    latest = load_spec(latest_bytes, LATEST_URL)
    report['latest'].update(version=latest['info']['version'], sha256=sha256(latest_bytes))

    pinned_path = Path(workdir, 'pinned.json')
    pinned_path.write_bytes(baseline_bytes)
    passed, tail = run(pinned_path)
    report['contract']['pinned'] = 'pass' if passed else 'fail'
    if not passed:
        if 'AssertionError: OpenAPI mismatch:' in tail:
            passed, tail = run(pinned_path)
            if not passed and 'AssertionError: OpenAPI mismatch:' in tail:
                report['status'] = 'regression'
                report['contract']['pinned'] = 'fail, fail'
                report['detail'] = tail.splitlines()[-1]
                return report
        report['detail'] = 'Pinned check failed or was flaky. See the workflow logs.'
        print(tail, file=sys.stderr)
        return report
    if report['latest']['sha256'] == lock['sha256']:
        report['status'] = 'current'
        return report

    report.update(diff(baseline, latest))
    latest_path = Path(workdir, 'latest.json')
    latest_path.write_bytes(latest_bytes)
    runs = []
    for _ in range(2):
        passed, tail = run(latest_path)
        runs.append('pass' if passed else 'fail')
        if passed:
            break
    report['contract']['latest'] = ', '.join(runs)
    report['status'] = 'behind' if passed else 'incompatible'
    if not passed or len(runs) > 1:
        print(tail, file=sys.stderr)
        report['detail'] = next((line for line in tail.splitlines() if 'AssertionError: OpenAPI mismatch:' in line),
                                'See the workflow logs for the contract check result.')
    return report


def markdown(report, run_url=None):
    base, latest, status = report['baseline'], report['latest'], report['status']
    lines = [f'<!-- {MARKER} key={issue_key(report)} -->', f'**Status:** `{status}`', '',
             f'- Pinned: `{base.get("version")}` ({base.get("url")}, sha256 `{base.get("sha256", "")[:12]}`)',
             f'- Latest stable: `{latest.get("version", "?")}` ({latest["url"]}, '
             f'sha256 `{latest.get("sha256", "?")[:12]}`)']
    for name, result in report['contract'].items():
        lines.append(f'- `scripts/check.py` with the {name} spec: {result}')
    if status in ('behind', 'incompatible'):
        lines += ['', f'Operations: {len(report["added"])} added, {len(report["removed"])} removed, '
                      f'{len(report["changed"])} changed (documentation-only edits ignored).']
        for kind in ('added', 'removed', 'changed'):
            items = report[kind]
            if items:
                shown = '\n'.join(f'- `{item}`' for item in items[:LIST_LIMIT])
                more = f'\n- ... {len(items) - LIST_LIMIT} more' if len(items) > LIST_LIMIT else ''
                lines += ['', f'<details><summary>{kind.title()} ({len(items)})</summary>', '',
                          shown + more, '', '</details>']
    if report['detail']:
        lines += ['', '```text', report['detail'].replace('```', "'''"), '```']
    if status in ('behind', 'incompatible'):
        lines += ['', 'Next steps: review the operations above, change the server if needed, then '
                      'follow spec/README.md to refresh the pin. Nothing is accepted automatically.']
    if status == 'regression':
        lines += ['', 'Fix the mismatch with the pinned contract before refreshing it.']
    if run_url:
        lines += ['', f'Run: {run_url}']
    return '\n'.join(lines) + '\n'


def issue_key(report):
    latest = report['latest']
    return f'{latest.get("version")}/{latest.get("sha256", "")[:12]}/{report["status"]}'


def plan_issue(report, existing):
    """Return gh actions for one open tracking issue. `existing` are open issues with LABEL."""
    status = report['status']
    existing = sorted((issue for issue in existing if (issue.get('body') or '').startswith(f'<!-- {MARKER} key=')),
                      key=lambda issue: issue['number'])
    if status == 'infra':
        return []
    if status == 'current':
        note = f'Resolved: spec/lock.json pins the latest stable spec `{report["latest"]["version"]}`.'
        return [('close', issue['number'], note) for issue in existing]
    verb = 'is behind' if status == 'behind' else 'fails the contract'
    title = f'Jellyfin {report["latest"]["version"]} OpenAPI: Jelly {verb}'
    if status == 'regression':
        title = f'Jelly fails the pinned Jellyfin {report["baseline"]["version"]} contract'
    body = report['markdown']
    if not existing:
        return [('create', title, body)]
    first, *rest = existing
    actions = [('close', issue['number'], f'Duplicate of #{first["number"]}.') for issue in rest]
    if f'key={issue_key(report)} ' not in first.get('body', ''):
        actions += [('edit', first['number'], title, body),
                    ('comment', first['number'], f'Drift changed: {title}. Body updated.')]
    return actions


def gh(*args, capture=False):
    proc = subprocess.run(['gh', *args], check=True, text=True, capture_output=capture)
    return proc.stdout


def cmd_check(args):
    lock = {}
    try:
        lock = json.loads(LOCK.read_text())
        with tempfile.TemporaryDirectory() as workdir:
            latest = Path(args.latest_file).read_bytes() if args.latest_file else fetch(LATEST_URL)
            baseline = Path(args.baseline_file).read_bytes() if args.baseline_file else fetch(lock['url'])
            report = evaluate(lock, latest, baseline, lambda path: run_contract(path, args.python), workdir)
    except Exception as error:
        detail = str(error) if isinstance(error, InfraError) else traceback.format_exc()
        report = {'status': 'infra', 'baseline': lock, 'latest': {'url': LATEST_URL},
                  'added': [], 'removed': [], 'changed': [], 'contract': {}, 'detail': detail}
    server, repo, run_id = (os.getenv(name) for name in ('GITHUB_SERVER_URL', 'GITHUB_REPOSITORY', 'GITHUB_RUN_ID'))
    report['markdown'] = markdown(report, f'{server}/{repo}/actions/runs/{run_id}' if run_id else None)
    Path(args.report).parent.mkdir(parents=True, exist_ok=True)
    Path(args.report).write_text(json.dumps(report, indent=2) + '\n')
    print(report['markdown'])
    if os.getenv('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as summary:
            summary.write(report['markdown'])
    if os.getenv('GITHUB_OUTPUT'):
        with open(os.environ['GITHUB_OUTPUT'], 'a') as output:
            output.write(f'status={report["status"]}\n')
    return {'current': 0, 'behind': 1, 'incompatible': 1, 'regression': 1}.get(report['status'], 2)


def cmd_issue(args):
    report = json.loads(Path(args.report).read_text())
    if report['status'] == 'infra':
        print('Infrastructure failure: no issue changes.')
        return 0
    repo = ['--repo', args.repo] if args.repo else []
    existing = json.loads(gh('issue', 'list', *repo, '--label', LABEL, '--state', 'open',
                             '--limit', '20', '--json', 'number,body', capture=True))
    actions = plan_issue(report, existing)
    if not args.dry_run and actions and actions[0][0] == 'create':
        gh('label', 'create', LABEL, *repo, '--force', '--color', 'D93F0B',
           '--description', 'Jellyfin OpenAPI drift detected by spec_drift.py')
    for action in actions:
        print(*action[:2])
        if args.dry_run:
            continue
        if action[0] == 'create':
            gh('issue', 'create', *repo, '--label', LABEL, '--title', action[1], '--body', action[2])
        elif action[0] == 'edit':
            gh('issue', 'edit', str(action[1]), *repo, '--title', action[2], '--body', action[3])
        elif action[0] == 'comment':
            gh('issue', 'comment', str(action[1]), *repo, '--body', action[2])
        elif action[0] == 'close':
            gh('issue', 'close', str(action[1]), *repo, '--comment', action[2])
    if not actions:
        print('Tracking issue already up to date.')
    return 0


def cmd_refresh(args):
    lock = json.loads(LOCK.read_text())
    data = fetch(LATEST_URL)
    latest, digest = load_spec(data, LATEST_URL), sha256(data)
    version = latest['info']['version']
    names = dict.fromkeys([version, version.removesuffix('.0')])
    for name in names:
        url = PINNED_URL.format(name=name)
        try:
            if sha256(fetch(url, attempts=1)) == digest:
                break
        except InfraError:
            pass
    else:
        raise SystemExit(f'No immutable copy of {version} matching sha256 {digest} at {PINNED_URL}')
    baseline = load_spec(fetch(lock['url']), lock['url'])
    changes = diff(baseline, latest)
    LOCK.write_text(json.dumps({'version': version, 'url': url, 'sha256': digest}, indent=2) + '\n')
    print(f'Pinned {version}: ' + ', '.join(f'{len(v)} {k}' for k, v in changes.items()))
    print('Now run spec_drift.py check and commit spec/lock.json with any server and test changes.')
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    check = commands.add_parser('check')
    check.add_argument('--report', default='target/spec-drift.json')
    check.add_argument('--python', default=sys.executable, help='interpreter with openapi-schema-validator')
    check.add_argument('--latest-file', help='use a local spec instead of the latest download')
    check.add_argument('--baseline-file', help='use a local copy of the pinned spec (sha256 checked)')
    issue = commands.add_parser('issue')
    issue.add_argument('--report', default='target/spec-drift.json')
    issue.add_argument('--repo', default=os.getenv('GITHUB_REPOSITORY'))
    issue.add_argument('--dry-run', action='store_true')
    commands.add_parser('refresh')
    args = parser.parse_args(argv)
    return {'check': cmd_check, 'issue': cmd_issue, 'refresh': cmd_refresh}[args.command](args)


if __name__ == '__main__':
    sys.exit(main())
