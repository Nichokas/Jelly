"""Verify XMLTV provider selection, channel mapping, persistence and fallback."""
import http.client
import json
import secrets
from contextlib import closing
from datetime import datetime, timedelta, timezone


def run(check, directory):
    folder = directory / 'media' / '.jelly' / 'LiveTv'
    folder.mkdir(parents=True)
    password = secrets.token_urlsafe()
    base = '/LiveTv/ListingProviders'
    options = '/LiveTv/ChannelMappingOptions'
    mappings = '/LiveTv/ChannelMappings'
    countries = base + '/SchedulesDirect/Countries'
    mirror = folder / 'SchedulesDirectCountries.json'
    lineups = base + '/Lineups'
    path = folder / 'extra.xml'
    settings = {'JFRS_ADMIN': '1'}
    now = datetime.now(timezone.utc)
    start = (now - timedelta(minutes=10)).strftime('%Y%m%d%H%M%S +0000')
    end = (now + timedelta(hours=1)).strftime('%Y%m%d%H%M%S +0000')
    document = '<tv>'
    for key in ['One', 'Two']:
        document += f'<channel id="{key}"><display-name>{key}</display-name></channel>'
        document += f'<programme channel="{key}" start="{start}" stop="{end}"><title>Show {key}</title></programme>'

    def get(route, **kwargs):
        return check.request(address, route, token, **kwargs)

    def lineup():
        return {row['Name']: row['CurrentProgram']['Name'] for row in get('/LiveTv/Channels')['Items']}

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        info = get('/LiveTv/Info')
        assert info['IsEnabled'] and not info['EnabledUsers']
        assert info['Services'] == [{'Name': 'Emby', 'Status': 'Ok', 'IsVisible': False,
                                     'HasUpdateAvailable': False, 'Tuners': []}]
        defaults = get(base + '/Default')
        assert defaults == {
            'EnabledTuners': [], 'EnableAllTuners': True,
            'NewsCategories': ['news', 'journalism', 'documentary', 'current affairs'],
            'SportsCategories': ['sports', 'basketball', 'baseball', 'football'],
            'KidsCategories': ['kids', 'family', 'children', 'childrens', 'disney'],
            'MovieCategories': ['movie'], 'ChannelMappings': [],
        }
        provider = dict(defaults, Type='xmltv', Path=str(path))
        get(base, data=provider, status=403)
        get(options, status=403)
        get(countries, status=403)
        for suffix in ['', '?type=unknown', '?id=unknown', '?location=London']:
            headers, body = get(lineups + suffix, status=404)
            assert headers.get_content_type() == 'text/plain' and body == b'Error processing request.'
        path.write_text(document + '</tv>')
        available, = get(lineups + '?type=xmltv')
        assert available['Name'] == path.name
        assert not get(lineups + '?type=SchedulesDirect')
        get(mappings, data={}, status=403)
        get(base + '?id=unknown', method='DELETE', status=403)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        get(base, data=dict(provider, Path='.jelly/LiveTv/missing.xml'), status=400)
        selected = get(base, data=provider)
        assert get(base + '/Default') == defaults
        assert available['Id'] == selected['Id']
        assert get(lineups + '?id=' + selected['Id']) == [available]
        builtin = get(countries)
        assert any(country['shortName'] == 'USA' for country in builtin['North America'])
        assert any(country['shortName'] == 'ESP' for country in builtin['Europe'])
        mirror.write_text('[]')
        get(countries, status=503)
        data = {'Europe': [{'fullName': 'Spain', 'shortName': 'ESP', 'postalCodeExample': '28001'}]}
        mirror.write_text(json.dumps(data))
        # The contract describes the entire JSON file as a binary string.
        with closing(http.client.HTTPConnection(address, timeout=10)) as connection:
            connection.request('GET', countries, headers={'X-Emby-Token': token})
            response = connection.getresponse()
            assert response.status == 200 and response.headers.get_content_type() == 'application/json'
            body = response.read()
            assert body == mirror.read_bytes() and json.loads(body) == data
            if check.contract:
                check.contract.check('GET', countries, 200, body.decode(), is_json=True)
        assert selected['Path'] == '.jelly/LiveTv/extra.xml'
        assert get('/LiveTv/Info')['Services'][0]['Status'] == 'Ok'
        assert lineup() == {'One': 'Show One', 'Two': 'Show Two'}
        query = options + '?providerId=' + selected['Id']
        info = get(query)
        assert info['Mappings'] == []
        one, two = info['ProviderChannels']
        assert [c['Id'] for c in info['TunerChannels']] == [one['Id'], two['Id']]
        body = dict(ProviderId=selected['Id'], TunerChannelId=one['Id'], ProviderChannelId=two['Id'])
        response = get(mappings, data=body)
        assert response['Name'] == 'One' and response['ProviderChannelName'] == 'Two'
        assert get(mappings, data=body) == response
        assert lineup() == {'One': 'Show Two', 'Two': 'Show One'}
        get(base, data=dict(provider, Path='missing.xml'), status=400)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert get(query)['TunerChannels'][0] == response
        assert lineup() == {'One': 'Show Two', 'Two': 'Show One'}
        get(mappings, data=dict(body, ProviderChannelId=one['Id']))
        assert get(query)['Mappings'] == []
        assert lineup() == {'One': 'Show One', 'Two': 'Show Two'}
        (folder / 'guide.xml').write_text('<tv><channel id="Default"/></tv>')
        get(base + '?id=' + selected['Id'], method='DELETE', status=204)
        assert path.is_file()
        assert [item['Name'] for item in get(lineups)] == ['extra.xml', 'guide.xml']
        assert get('/LiveTv/Channels')['Items'][0]['Name'] == 'Default'
        get(query, status=404)
    print('PASS: XMLTV provider, guide mapping, restart and default selection')
