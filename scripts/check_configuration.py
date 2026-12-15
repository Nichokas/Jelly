"""Check server identity and administrator setup across a restart."""
import secrets


def run(check, directory):
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    system = '/System/Configuration'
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
        assert check.request(address, network, admin) == {'EnableRemoteAccess': False}
        check.request(address, network, admin, data={'EnableRemoteAccess': True}, status=204)
        assert check.request(address, network, admin)['EnableRemoteAccess']
        initial = check.request(address, startup, admin)
        assert initial['ServerName'] == 'Jelly'
        initial.update(ServerName='Casa', UICulture='es-ES', PreferredMetadataLanguage='es', MetadataCountryCode='ES')
        check.request(address, startup, admin, data=initial, status=204)
        assert check.request(address, startup, admin) == initial
        assert check.request(address, public)['ServerName'] == 'Casa'
        check.request(address, '/Startup/Complete', admin, method='POST', status=204)
        assert check.request(address, public)['StartupWizardCompleted']
        assert check.request(address, system, admin) == dict(initial, IsStartupWizardCompleted=True, QuickConnectAvailable=False)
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

    with check.server(directory, password, settings={'JFRS_SETUP': '1'}) as (address, _):
        reader = check.login(address, password)
        assert check.request(address, public)['StartupWizardCompleted']
        config = check.request(address, system, reader)
        assert config == dict(initial, ServerName='Sala', IsStartupWizardCompleted=True, QuickConnectAvailable=False)
        check.request(address, startup, reader, status=403)
        check.request(address, system, reader, data=initial, status=403)
        check.request(address, '/Startup/Complete', reader, method='POST', status=403)
