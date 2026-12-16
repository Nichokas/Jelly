"""Check server identity and administrator setup across a restart."""
import secrets


def run(check, directory):
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    system = '/System/Configuration'
    encoding = system + '/encoding'
    defaults = dict(MinResumePct=5, MaxResumePct=90, MinResumeDurationSeconds=300,
                    MinAudiobookResume=5, MaxAudiobookResume=5)
    startup = '/Startup/Configuration'
    public = '/System/Info/Public'
    settings = {'JFRS_ADMIN': '1', 'JFRS_SETUP': '1'}
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert not check.request(address, public)['StartupWizardCompleted']
        for path in ['/Startup/FirstUser', '/Startup/User']:
            assert check.request(address, path, admin) == {'Name': 'viewer'}
        managed = secrets.token_urlsafe()
        check.request(address, "/Startup/User", admin, data={"Name": "Operator", "Password": managed}, status=204)
        assert check.request(address, "/Startup/User", admin) == {"Name": "Operator"}
        operator = check.login(address, managed, "Operator")
        assert check.request(address, "/Users/Me", operator)["Policy"]["IsAdministrator"]
        network = system + '/network'
        check.request(address, '/Startup/RemoteAccess', admin, data={'EnableRemoteAccess': False}, status=204)
        form = check.request(address, network, admin)
        assert form['EnableRemoteAccess'] is False and form['EnableIPv4'] and not form['EnableHttps']
        assert form['InternalHttpPort'] == int(address.rsplit(':', 1)[1])
        for change in [dict(EnableHttps=True), dict(BaseUrl='/other'), dict(InternalHttpPort=0)]:
            check.request(address, network, admin, data=dict(form, EnableRemoteAccess=True, **change), status=400)
        assert check.request(address, network, admin) == form
        check.request(address, network, admin, data=dict(form, EnableRemoteAccess=True), status=204)
        assert check.request(address, network, admin)['EnableRemoteAccess']
        initial = check.request(address, startup, admin)
        assert initial['ServerName'] == 'Jelly'
        assert defaults.keys().isdisjoint(initial)
        options = check.request(address, encoding, admin)
        assert options['H264Crf'] == 23 and options['HardwareAccelerationType'] == 'none'
        saved = dict(options, EncoderPreset='fast', H264Crf=19, EncodingThreadCount=2, MaxMuxingQueueSize=1024)
        check.request(address, encoding, admin, data=dict(saved, H264Crf='19'), status=204)
        for invalid in [{'EncoderPreset': 'unknown'}, {'H264Crf': 52}, {'EncodingThreadCount': -2},
                        {'MaxMuxingQueueSize': 0}, {'HardwareAccelerationType': 'vaapi'}]:
            check.request(address, encoding, admin, data=invalid, status=400)
        assert check.request(address, encoding, admin) == saved
        initial.update(ServerName='Casa', UICulture='es-ES', PreferredMetadataLanguage='es', MetadataCountryCode='ES')
        check.request(address, startup, admin, data=initial, status=204)
        assert check.request(address, startup, admin) == initial
        assert check.request(address, public)['ServerName'] == 'Casa'
        check.request(address, '/Startup/Complete', admin, method='POST', status=204)
        assert check.request(address, public)['StartupWizardCompleted']
        assert check.request(address, system, admin) == dict(initial, IsStartupWizardCompleted=True, QuickConnectAvailable=False, **defaults)
        check.request(address, system, admin, data={'ServerName': 'Sala'}, status=204)
        assert check.request(address, '/System/Info', admin)['ServerName'] == 'Sala'
        check.request(address, system, admin, data={'ServerName': ' '}, status=400)
        check.request(address, system, admin, data={'Unsupported': True}, status=400)
        check.request(address, system, admin, data={'ActivityLogRetentionDays': -1}, status=400)
        # The dashboard's general page saves the whole configuration it was shown plus its form.
        shown = check.request(address, system, admin)
        assert shown['QuickConnectAvailable'] is False
        form = dict(shown, ServerName='Form', CachePath='', MetadataPath='', LibraryScanFanoutConcurrency=0,
                    ParallelImageEncodingLimit=0)
        check.request(address, system, admin, data=form, status=204)
        assert check.request(address, system, admin) == dict(shown, ServerName='Form')
        for unsupported in [{'QuickConnectAvailable': True}, {'CachePath': '/tmp'},
                            {'ParallelImageEncodingLimit': 2}]:
            check.request(address, system, admin, data=unsupported, status=400)
        check.request(address, system, admin, data={'ServerName': 'Sala'}, status=204)
        check.request(address, system, admin, data={'ActivityLogRetentionDays': 14}, status=204)
        assert check.request(address, system, admin)['ActivityLogRetentionDays'] == 14
        check.request(address, system, admin, data={'ActivityLogRetentionDays': None}, status=204)
        options = check.request(address, "/Libraries/AvailableOptions?libraryContentType=tvshows", admin)
        assert {t["Type"] for t in options["TypeOptions"]} == {"Series", "Season", "Episode"}
        assert options["MetadataReaders"] == [{"Name": "Nfo", "DefaultEnabled": True}]
        assert check.request(address, system + '/MetadataOptions/Default', admin)['LocalMetadataReaderOrder'] == ['Nfo']

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        assert check.request(address, encoding, check.login(address, password)) == saved

    with check.server(directory, password, settings={'JFRS_SETUP': '1'}) as (address, _):
        reader = check.login(address, password)
        assert check.request(address, public)['StartupWizardCompleted']
        check.request(address, encoding, reader, status=403)
        check.request(address, encoding, reader, data={'H264Crf': 25}, status=403)
        config = check.request(address, system, reader)
        assert config == dict(initial, ServerName='Sala', IsStartupWizardCompleted=True, QuickConnectAvailable=False, **defaults)
        check.request(address, startup, reader, status=403)
        check.request(address, system, reader, data=initial, status=403)
        check.request(address, '/Startup/Complete', reader, method='POST', status=403)

    # The browser wizard has no token until setup creates the first managed administrator.
    fresh = directory / 'wizard'
    (fresh / 'media').mkdir(parents=True)
    with check.server(fresh, password, settings=settings) as (address, _):
        origin = 'http://' + address
        check.request(address, system, status=401)
        check.request(address, '/Library/VirtualFolders', status=401)
        check.request(address, startup, Origin='https://other.invalid', status=401)
        check.request(address, startup, Host='other.invalid', status=401)
        check.request(address, startup, status=401, **{'X-Forwarded-For': '127.0.0.1'})
        check.request(address, startup, 'invalid', status=401)
        check.request(address, startup, data={'IsStartupWizardCompleted': True}, status=400)
        for catalog in ('Options', 'Countries', 'Cultures'):
            assert check.request(address, '/Localization/' + catalog)
        form = check.request(address, startup)
        assert set(form) == {'ServerName', 'UICulture', 'MetadataCountryCode', 'PreferredMetadataLanguage'}
        check.request(address, startup, data=dict(form, ServerName='Wizard'), Origin=origin, status=204)
        assert check.request(address, '/Startup/User') == {'Name': 'viewer'}
        account = {'Name': 'Owner', 'Password': managed}
        check.request(address, '/Startup/User', data=account, Origin=origin, status=204)
        check.request(address, '/Startup/User', data=account, status=409)
        check.request(address, '/Startup/RemoteAccess', data={'EnableRemoteAccess': False}, status=204)
        check.request(address, '/Startup/Complete', method='POST', Origin=origin, status=204)
        assert check.request(address, public)['StartupWizardCompleted']
        for path in (startup, '/Startup/User', '/Localization/Options'):
            check.request(address, path, status=401)
        check.request(address, '/Startup/User', data=account, status=401)
        owner = check.login(address, managed, 'Owner')
        assert check.request(address, '/Users/Me', owner)['Policy']['IsAdministrator']
        check.request(address, system, owner, data={'IsStartupWizardCompleted': False}, status=204)
        check.request(address, startup, status=401)

    # A restart with the opt-in flags must not reopen anonymous access to an existing database.
    with check.server(fresh, password, settings=settings) as (address, _):
        assert not check.request(address, public)['StartupWizardCompleted']
        check.request(address, startup, status=401)
        check.request(address, '/Startup/User', data=account, status=401)
        check.request(address, '/Startup/Complete', check.login(address, password), method='POST', status=204)
    print('PASS: local first-run setup, managed administrator, completion and restart')
