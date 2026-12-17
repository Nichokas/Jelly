"""Negotiate multiple sources for one XMLTV channel before allocating a tuner."""
import secrets


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    folder = media / '.jelly' / 'LiveTv'
    folder.mkdir(parents=True)
    (folder / 'guide.xml').write_text('<tv><channel id="demo"><display-name>Demo</display-name></channel></tv>')
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def request(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        channel, = request('/LiveTv/Channels')['Items']
        info = '/Items/' + channel['Id'] + '/PlaybackInfo'
        assert request(info)['ErrorCode'] == 'NoCompatibleStream'
        types = request('/LiveTv/TunerHosts/Types')
        assert 'm3u' in [entry['Id'] for entry in types]
        for name in ['first-feed', 'second-feed']:
            playlist = folder / (name + '.m3u')
            playlist.write_text(f'#EXTM3U\n#EXTINF:-1 tvg-id="demo",Demo\n../../{movie.name}\n')
            found, = request('/LiveTv/Tuners/Discover?newDevicesOnly=true')
            assert found['FriendlyName'] == name
            found.update(Id=name, TunerCount=1, AllowStreamSharing=False)
            registered = request('/LiveTv/TunerHosts', data=found)
            assert registered['Url'] == found['Url']
        assert request('/LiveTv/Tuners/Discvover?newDevicesOnly=true') == []
        assert request('/LiveTv/Info')['Services'][0]['Tuners'] == ['first-feed', 'second-feed']
        sources = request(info)['MediaSources']
        assert len({s['Id'] for s in sources}) == 2
        assert request(info, data={'EnableDirectPlay': False})['ErrorCode'] == 'NoCompatibleStream'
        for source in sources:
            assert source['RequiresOpening'] and 'LiveStreamId' not in source
            selected = request(info, data={'MediaSourceId': source['Id']})
            assert selected['MediaSources'] == [source]
            body = {'OpenToken': source['OpenToken'], 'PlaySessionId': selected['PlaySessionId']}
            live = request('/LiveStreams/Open', data=body)['MediaSource']
            assert live['Id'] == source['Id'] and not live['RequiresOpening']
            assert request(live['Path'])[1] == movie.read_bytes()
            request('/LiveStreams/Open', data=body, status=409)
            request('/LiveStreams/Close?liveStreamId=' + live['LiveStreamId'], method='POST', status=204)
            request(live['Path'], status=404)
        live = request('/LiveStreams/Open', data={'ItemId': channel['Id']})['MediaSource']
        host = live['Id'].rsplit('_', 1)[0]
        request('/LiveTv/Tuners/' + host + '/Reset', method='POST', status=204)
        request(live['Path'], status=404)
        request('/LiveTv/TunerHosts?id=' + host, method='DELETE', status=204)
        remaining, = request(info)['MediaSources']
        assert remaining['Id'] != live['Id']
        assert request('/LiveTv/Info')['Services'][0]['Tuners'] == [remaining['Id'].rsplit('_', 1)[0]]
    print('PASS: channel playback negotiation, source choice, capacity and stream bytes')
