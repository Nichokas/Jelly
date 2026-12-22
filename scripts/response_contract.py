"""Audit the wire responses in diff_params independently of its parity allowlist."""
from collections import Counter
from json import loads

from openapi_schema_validator import OAS30Validator


def issue(response, operation, validator):
    """Return a stable diagnostic without storing payloads or credentials."""
    if not response.status:
        return 'transport'
    responses = operation['responses']
    spec = responses.get(str(response.status), responses.get('default'))
    if spec is None:
        return f'undocumented status {response.status}'
    if response.status == 204 and response.body:
        return 'body on 204'
    if not spec.get('content'):
        return None
    mime = response.headers.get('content-type', '').partition(';')[0].strip().lower()
    types = {key.partition(';')[0].lower(): value for key, value in spec['content'].items()}
    match = next((types[key] for key in (mime, mime.partition('/')[0] + '/*', '*/*') if key in types), None)
    if match is None:
        return f'unexpected content type {mime or "(none)"}'
    schema = match.get('schema', {})
    if schema.get('format') == 'binary':
        return None
    if mime == 'application/json' or mime.endswith('+json'):
        try:
            value = loads(response.body)
        except (ValueError, UnicodeDecodeError):
            return 'invalid JSON'
    elif mime.startswith('text/'):
        try:
            value = response.body.decode()
        except UnicodeDecodeError:
            return 'invalid text'
    else:
        return None
    error = next(validator.evolve(schema=schema).iter_errors(value), None)
    if error is not None:
        return f'{error.json_path} failed {error.validator}'
    return None


def audit(rows, document):
    validator = OAS30Validator(document)
    operations = {op['operationId']: op for path in document['paths'].values()
                  for op in path.values() if isinstance(op, dict) and 'operationId' in op}
    findings = []
    counts = Counter(conforming=0, shared=0, jelly_only=0)
    distinct = Counter(upstream_conforming=0, upstream_5xx=0, upstream_other=0)
    for row in rows:
        result = row['result']
        case = result['case']
        operation = document['paths'].get(case.route, {}).get(case.method.lower()) or operations[case.operation]
        problems = {side: issue(result[side + '_response'], operation, validator) for side in ('jelly', 'upstream')}
        if any(problems.values()):
            findings.append({'case': case.case_id, **problems,
                             'jelly_status': result['jelly_response'].status,
                             'upstream_status': result['upstream_response'].status})
        if problems['jelly'] is None:
            counts['conforming'] += 1
        elif (problems['jelly'] == problems['upstream']
              and result['jelly_response'].status == result['upstream_response'].status):
            counts['shared'] += 1
        else:
            counts['jelly_only'] += 1
            if problems['upstream'] is None:
                distinct['upstream_conforming'] += 1
            elif 500 <= (result['upstream_response'].status or 0) < 600:
                distinct['upstream_5xx'] += 1
            else:
                distinct['upstream_other'] += 1
    return {'counts': dict(counts), 'jelly_only_by_reference': dict(distinct), 'findings': findings}
