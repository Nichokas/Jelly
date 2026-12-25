#!/usr/bin/env python3
"""Write src/body/types.json, the JSON request bodies that Jellyfin 12.4 accepts.

    extract_bodies.py SPEC.json JELLYFIN_SERVER_DIR > src/body/types.json

The pinned OpenAPI document gives the properties. The XML documentation shipped with the server
gives the parameter names and full type names that Jellyfin writes in its validation errors.
"""

import json
import re
import sys
from pathlib import Path

# Bodies that may be absent. Swagger does not tell them from the required ones.
OPTIONAL = {'CreatePlaylistDto', 'PlaybackInfoDto', 'AddVirtualFolderDto', 'OpenLiveStreamDto', 'UpdatePlaylistUserDto'}
# Lists that are also read from one delimited string, which skips unknown entries.
DELIMITED = {('CreatePlaylistDto', 'Ids'), ('UpdatePlaylistDto', 'Ids'), ('ClientCapabilitiesDto', 'PlayableMediaTypes'),
             ('ClientCapabilitiesDto', 'SupportedCommands'), ('GetProgramsDto', 'ChannelIds'), ('GetProgramsDto', 'SortBy'),
             ('GetProgramsDto', 'SortOrder'), ('GetProgramsDto', 'GenreIds'), ('GetProgramsDto', 'EnableImageTypes'), ('GetProgramsDto', 'Fields')}
# C# `required` members fail while parsing. The other required ones fail validation afterwards.
KEYWORD = {('MediaPathDto', 'Name'), ('CreatePlaylistDto', 'Name'), ('ForgotPasswordPinDto', 'Pin'), ('CreateUserByName', 'Name'),
           ('ForgotPasswordDto', 'EnteredUsername')}
POLICIES = ('RequiresElevation', 'LiveTvManagement', 'SubtitleManagement')
# Numbers that no name uses, where a number is not a position in the list.
GAPS = {'ProfileConditionValue': [15], 'ImageOrientation': [0]}
# Members without a setter, so that a null leaves the default in place.
UNSET = {('GeneralCommand', 'Arguments')}
LEGACY = {'/Users/{userId}/Password': '/Users/Password', '/Users/{userId}': '/Users', '/Users/{userId}/Configuration': '/Users/Configuration',
          '/Users/{userId}/Items/{itemId}/UserData': '/UserItems/{itemId}/UserData'}
SCALARS = {('integer', 'int32'): 'int', ('integer', 'int64'): 'long', ('number', 'double'): 'double', ('number', 'float'): 'double',
           ('boolean', None): 'bool', ('string', 'uuid'): 'guid', ('string', 'date-time'): 'date', ('string', None): 'string'}


def main() -> None:
    spec = json.loads(Path(sys.argv[1]).read_text())
    schemas = spec['components']['schemas']
    documentation = '\n'.join(path.read_text() for path in sorted(Path(sys.argv[2]).glob('*.xml')) if not path.name.startswith('Emby'))
    names = {}
    for full in re.findall(r'name="T:([\w.]+)"', documentation):
        names.setdefault(full.rsplit('.', 1)[1], full)
    parameters = {}
    for match in re.finditer(r'<member name="M:Jellyfin\.Api\.Controllers\.[^"(]+\(([^"]*)\)">(.*?)</member>', documentation, re.S):
        kinds = re.sub(r'\{[^}]*\}', '', match.group(1)).split(',')
        for kind, name in zip(kinds, re.findall(r'<param name="(\w+)"', match.group(2))):
            parameters.setdefault(kind.rsplit('.', 1)[-1], name)

    types, enums = {}, {}

    def reference(schema: dict) -> str | None:
        while True:
            if '$ref' in schema:
                return schema['$ref'].rsplit('/', 1)[1]
            inner = schema.get('allOf') or schema.get('oneOf')
            if not inner or len(inner) != 1:
                return None
            schema = inner[0]

    def describe(schema: dict) -> str:
        optional = '?' if schema.get('nullable') else ''
        name = reference(schema)
        if name:
            target = schemas[name]
            if 'enum' in target:
                values = list(target['enum'])
                for gap in GAPS.get(name, []):
                    values.insert(gap, None)
                enums[name] = {'name': names.get(name, name), 'values': values}
            elif name not in types:
                types[name] = {}
                visit(name, target)
            return name + optional
        if schema.get('type') == 'array':
            return f"[{describe(schema['items'])}]{optional}"
        if isinstance(schema.get('additionalProperties'), dict):
            return '{' + describe(schema['additionalProperties']) + '}' + optional
        return SCALARS.get((schema.get('type'), schema.get('format')), 'any') + optional

    def visit(name: str, schema: dict) -> None:
        entry = types[name]
        entry['name'] = names.get(name, name)
        entry['properties'] = {}
        for key, row in schema.get('properties', {}).items():
            if not row.get('readOnly'):
                kind = describe(row)
                prefix = 'delimited' if (name, key) in DELIMITED else ''
                entry['properties'][key] = prefix + kind + ('?' if (name, key) in UNSET else '')
        required = schema.get('required', [])
        for label, wanted in (('keyword', True), ('required', False)):
            keys = [key for key in required if ((name, key) in KEYWORD) == wanted and key in entry['properties']]
            if keys:
                entry[label] = keys

    routes = {}
    for path, methods in spec['paths'].items():
        content = methods.get('post', {}).get('requestBody', {}).get('content', {})
        schema = content.get('application/json', {}).get('schema')
        if not schema or not (reference(schema) or schema.get('type') == 'array'):
            continue
        kind = describe(schema)
        bare = kind.strip('[]')
        fallback = 'query' if bare.endswith('SearchQuery') else 'request'
        row = {'type': kind, 'parameter': parameters.get(bare, fallback)}
        if bare in OPTIONAL:
            row['optional'] = True
        scopes = [scope for entry in methods['post'].get('security', []) for scope in entry['CustomAuthentication']]
        policy = next((scope for scope in scopes if scope in POLICIES), None)
        if policy:
            row['policy'] = policy
        routes[re.sub(r'\{\w+\}', '{}', path)] = row
    for path, current in LEGACY.items():
        routes[re.sub(r'\{\w+\}', '{}', path)] = routes[re.sub(r'\{\w+\}', '{}', current)]
    json.dump({'routes': routes, 'types': types, 'enums': enums}, sys.stdout, separators=(',', ':'), sort_keys=True)
    print()


if __name__ == '__main__':
    main()
