#!/usr/bin/env python3
"""Write docs/routes.tsv and docs/enums.tsv: what Jellyfin 12.4 declares about every route.

The OpenAPI document leaves out the obsolete routes, the authorization policies, the numbers behind
enum names and which values may be null. This reads them from the attributes and signatures of the
decompiled controllers (ilspycmd, one directory per assembly):

    route_table.py /path/to/decompiled

Columns of docs/routes.tsv:
  method, path
  policy      the policies a request must pass, `default` for any account, `-` for no sign-in
  account     `account` when the action acts for the account in `userId`
  body        `json` when a body is required, `json?` when it may be empty, else `-`
  parameters  `name:type` in declared order, with a path parameter written `/name:type`

Types: bool int long float double guid date legacydate string dictionary version, or an enum name.
`a,` is a comma list of a, `a|` a pipe list and `a*` a repeated parameter. Then `?` marks a value
that may be null, `!` a required one, and `~container`, `~level`, `~library` or `~size` a rule to match.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TYPES = {'bool': 'bool', 'int': 'int', 'long': 'long', 'float': 'float', 'double': 'double', 'Guid': 'guid',
         'DateTime': 'date', 'string': 'string', 'Dictionary<string, string>': 'dictionary', 'Version': 'version'}
# Declared outside the decompiled assemblies.
ENUMS = {'LogLevel': 'Trace=0,Debug=1,Information=2,Warning=3,Error=4,Critical=5,None=6'}
# These manage accounts and devices for the caller, who names the account they change.
CALLER_ONLY = {'User', 'Image', 'QuickConnect', 'Devices'}


def split(text: str) -> list[str]:
    """Split at the commas outside brackets and strings."""
    parts, depth, quoted, current = [], 0, False, ''
    for character in text:
        quoted ^= character == '"'
        if not quoted:
            depth += (character in '([<{') - (character in ')]>}')
        if character == ',' and not depth and not quoted:
            parts.append(current.strip())
            current = ''
        else:
            current += character
    return [*parts, current.strip()] if current.strip() else parts


def attributes(text: str) -> tuple[list[str], str]:
    """The leading [Attributes] of a parameter and what follows them."""
    found = []
    while text.startswith('['):
        depth, quoted = 0, False
        for at, character in enumerate(text):
            quoted ^= character == '"' and text[at - 1] != '\\'
            if not quoted:
                depth += (character == '[') - (character == ']')
            if not depth:
                break
        found.append(text[1:at])
        text = text[at + 1:].strip()
    return found, text


def parameter(text: str, enums: set[str]) -> tuple[str, str] | None:
    """`(name, type)` of one parameter, or ('body', kind) for the request body."""
    marks, rest = attributes(text)
    rest = rest.split(' = ')[0]
    declared, name = rest.rsplit(' ', 1)
    if declared == 'CancellationToken':
        return None
    joined = ' '.join(marks)
    if 'FromBody' in joined:
        return 'body', 'json?' if 'EmptyBodyBehavior.Allow' in joined or declared.endswith('?') else 'json'
    nullable = declared.endswith('?')
    declared = declared.removesuffix('?')
    many = re.fullmatch(r'(?:IReadOnlyList|IEnumerable)<(.+?)\??>|(.+?)\??\[\]', declared)
    inner = next(group for group in many.groups() if group) if many else declared
    kind = TYPES.get(inner, inner)
    if inner not in TYPES:
        enums.add(inner)
    if 'LegacyDateTime' in joined:
        kind = 'legacydate'
    if many:
        kind += ',' if 'CommaDelimited' in joined else '|' if 'PipeDelimited' in joined else '*'
    required = 'BindRequired' in joined or re.search(r'\bRequired\b', joined)
    if nullable:
        kind += '?'
    if required or kind == 'string':
        kind = kind.removesuffix('?') + ('!!' if 'BindRequired' in joined else '!')
    if 'Range(' in joined:
        kind += '~size'
    if 'RegularExpression' in joined:
        kind += '~' + ('level' if '[0-9]+' in joined else 'library' if 'ErrorMessage' in joined else 'container')
    # C# writes `@static` for a name that is also one of its words.
    return ('/' if 'FromRoute' in joined else '') + name.removeprefix('@'), kind


ACTION = re.compile(r'((?:\n\t\[[^\n]+\])*)\n\tp\w+ (?:static )?(?:async )?[^\n(]+? (\w+)\(([^\n]*)\)\n\t\{\n(.*?)\n\t\}', re.S)


def acting_actions(folder: Path) -> set[str]:
    """Actions that resolve `userId`, themselves or by handing it to one that does."""
    code = {match.group(2): match.group(4) for file in folder.glob('*Controller.cs') for match in ACTION.finditer(file.read_text())}
    acting = {name for name, text in code.items() if re.search(r'RequestHelpers\.GetUserId\([\w.]+, userId\)', text)}
    while True:
        calls = re.compile(rf'\b(?:{"|".join(sorted(acting))})\([^;]*\buserId\b')
        more = {name for name, text in code.items() if calls.search(text)} - acting
        if not more:
            return acting
        acting |= more


def routes(folder: Path, enums: set[str]) -> list[tuple[str, ...]]:
    rows = []
    acting = acting_actions(folder)
    for file in sorted(folder.glob('*Controller.cs')):
        head, _, body = file.read_text().partition('\npublic class ')
        controller = file.stem.removesuffix('Controller')
        prefix = re.search(r'\[Route\("([^"]*)"\)\]', head)
        prefix = (prefix.group(1) if prefix else '[controller]').replace('[controller]', controller)
        shared = policies(head)
        for match in ACTION.finditer(body):
            marks, name, signature = match.group(1), match.group(2), match.group(3)
            verbs = re.findall(r'\[Http(\w+?)(?:\("([^"]*)"[^\n]*?\))?\]', marks)
            if not verbs:
                continue
            bound = [row for row in (parameter(text, enums) for text in split(signature)) if row]
            payload = next((kind for key, kind in bound if key == 'body'), '-')
            slots = ' '.join(f'{key}:{kind}' for key, kind in bound if key != 'body')
            policy = '-' if 'AllowAnonymous' in marks else ' '.join(dict.fromkeys(shared + policies(marks))) or '-'
            for verb, template in verbs:
                path = template if template.startswith('/') else '/' + '/'.join(part for part in (prefix, template) if part)
                inside = re.findall(r'\{(\w+)', path)
                fields = [slot if slot.startswith('/') or slot.split(':')[0] not in inside else '/' + slot for slot in slots.split(' ') if slot]
                rows.append((path, verb.upper(), policy, 'account' if name in acting and controller not in CALLER_ONLY else '-',
                             payload, ' '.join(fields)))
    return sorted(rows)


def policies(marks: str) -> list[str]:
    return [found or 'default' for found in re.findall(r'\[Authorize(?:\(Policy = "(\w+)"\))?\]', marks)]


def members(source: Path, name: str) -> str:
    if name in ENUMS:
        return ENUMS[name]
    for file in source.glob(f'*/*/{name}.cs'):
        found = re.search(rf'enum {name}\b[^{{]*\{{(.*?)\n\}}', file.read_text(), re.S)
        if not found:
            continue
        rows, number = [], 0
        lines = [line.strip().rstrip(',') for line in found.group(1).splitlines()]
        for line in lines:
            if not re.fullmatch(r'\w+(?: = -?\w+)?', line):
                continue
            label, _, value = line.partition(' = ')
            number = int(value, 0) if value else number
            rows.append(f'{label}={number}')
            number += 1
        return ','.join(rows)
    raise SystemExit(f'no definition of {name}')


def main() -> None:
    source = Path(sys.argv[1])
    enums: set[str] = set()
    rows = routes(source / 'Jellyfin.Api/Jellyfin.Api.Controllers', enums)
    if not rows:
        raise SystemExit(f'no controllers in {source}')
    header = 'method\tpath\tpolicy\taccount\tbody\tparameters'
    (ROOT / 'docs/routes.tsv').write_text('\n'.join([header, *('\t'.join((verb, path, *rest)) for path, verb, *rest in rows)]) + '\n')
    lines = [f'{name}\t{members(source, name)}' for name in sorted(enums)]
    (ROOT / 'docs/enums.tsv').write_text('\n'.join(['enum\tmembers', *lines]) + '\n')
    print(f'{len(rows)} routes, {len(enums)} enums')


if __name__ == '__main__':
    main()
