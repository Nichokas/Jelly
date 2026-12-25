"""Check server identity and administrator setup across a restart."""
import secrets


def run(check, directory):
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    system = '/System/Configuration'
    encoding = system + '/encoding'
    defaults = dict(CacheSize=0, AllowClientLogUpload=True, LibraryUpdateDuration=30, ActivityLogRetentionDays=30,
                    MinResumePct=5, MaxResumePct=90, MinResumeDurationSeconds=300,
                    MinAudiobookResume=5, MaxAudiobookResume=5,
                    EnableMetrics=False, MetadataPath='', CodecsUsed=[], ContentTypes=[],
                    PathSubstitutions=[], InactiveSessionThreshold=0, CorsHosts=[],
                    LibraryScanFanoutConcurrency=0, ParallelImageEncodingLimit=0,
                    LibraryMetadataRefreshConcurrency=0,
                    SortRemoveWords=['the', 'a', 'an'], EnableLegacyAuthorization=True,
                    CastReceiverApplications=[{'Id': 'F007D354', 'Name': 'Stable'},
                                              {'Id': '6F511C87', 'Name': 'Unstable'}])
    # Jellyfin 12.4's system.xml defaults for the settings the dashboard can change.
    defaults.update(DisplaySpecialsWithinSeasons=True, EnableExternalContentInSuggestions=True,
                    EnableFolderView=False, EnableGroupingMoviesIntoCollections=False,
                    EnableGroupingShowsIntoCollections=False, RemoteClientBitrateLimit=0,
                    EnableSlowResponseWarning=True, SlowResponseThresholdMs=500,
                    DummyChapterDuration=0, ChapterImageResolution='MatchSource', LogFileRetentionDays=3,
                    TrickplayOptions=dict(EnableHwAcceleration=False, EnableHwEncoding=False,
                                          EnableKeyFrameOnlyExtraction=False, ScanBehavior='NonBlocking',
                                          ProcessPriority='BelowNormal', Interval=10000, WidthResolutions=[320],
                                          TileWidth=10, TileHeight=10, Qscale=4, JpegQuality=90, ProcessThreads=1))
    # Settings Jelly does not change. Saving a complete form back must still work.
    defaults.update(EnableNormalizedItemByNameIds=True, EnableCaseSensitiveItemIds=True, IsPortAuthorized=True,
                    DisableLiveTvChannelUserDataName=True, SkipDeserializationForBasicTypes=True,
                    SaveMetadataHidden=False, LibraryMonitorDelay=60, ImageSavingConvention='Legacy',
                    ImageExtractionTimeoutMs=0, PluginRepositories=[], SortReplaceCharacters=['.', '+', '%'],
                    SortRemoveCharacters=[',', '&', '-', '{', '}', "'"])
    kinds = ['Book', 'Movie', 'MusicVideo', 'Series', 'MusicAlbum', 'MusicArtist', 'BoxSet', 'Season', 'Episode']
    disabled = {'MusicVideo': ['The Open Movie Database'], 'MusicAlbum': ['TheAudioDB'], 'MusicArtist': ['TheAudioDB']}
    defaults['MetadataOptions'] = [dict(
        ItemType=kind, DisabledMetadataSavers=[], LocalMetadataReaderOrder=[], MetadataFetcherOrder=[],
        DisabledMetadataFetchers=disabled.get(kind, []), ImageFetcherOrder=[],
        DisabledImageFetchers=disabled[kind] if kind == 'MusicVideo' else []) for kind in kinds]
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
        assert not form['EnableUPnP'] and not form['EnablePublishedServerUriByRequest']
        assert form['VirtualInterfaceNames'] == ['veth'] and not form['IgnoreVirtualInterfaces']
        assert form['LocalNetworkAddresses'] == ['127.0.0.1']
        assert form['InternalHttpPort'] == int(address.rsplit(':', 1)[1])
        for change in [dict(EnableHttps=True), dict(BaseUrl='/other'), dict(InternalHttpPort=0),
                       dict(IgnoreVirtualInterfaces=True), dict(VirtualInterfaceNames=[])]:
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
        form = check.request(address, system, admin)
        repositories = [dict(Name='Local', Url='local://plugins.json', Enabled=True)]
        check.request(address, system, admin, data=dict(form, PluginRepositories=repositories), status=204)
        assert check.request(address, system, admin) == dict(form, PluginRepositories=repositories)
        assert check.request(address, '/Repositories', admin) == repositories
        check.request(address, system, admin, data=dict(form, PluginRepositories=[{'Url': 1}]), status=400)
        check.request(address, system, admin, data=form, status=204)
        assert check.request(address, '/Repositories', admin) == []
        check.request(address, system, admin, data={'ServerName': 'Sala'}, status=204)
        info = check.request(address, '/System/Info', admin)
        assert info['CastReceiverApplications'] == defaults['CastReceiverApplications']
        check.request(address, system, admin, data={'CastReceiverApplications': []}, status=400)
        assert info['ServerName'] == 'Sala' and info['WebSocketPortNumber'] == int(address.rsplit(':', 1)[1])
        assert info['ProgramDataPath'] == str(directory.resolve()) and info['TranscodingTempPath'] == ''
        assert 'ProgramDataPath' not in check.request(address, public)
        check.request(address, system, admin, data={'AllowClientLogUpload': False}, status=204)
        check.request(address, '/ClientLog/Document', admin, method='POST', raw=b'disabled', status=403,
                      **{'Content-Type': 'text/plain'})
        check.request(address, system, admin, data={'AllowClientLogUpload': True}, status=204)
        check.request(address, system, admin, data={'LibraryUpdateDuration': -1}, status=400)
        check.request(address, system, admin, data={'ServerName': ' '}, status=400)
        # Jellyfin 12.4 ignores fields it does not know.
        check.request(address, system, admin, data={'Unsupported': True}, status=204)
        check.request(address, system, admin, data={'ActivityLogRetentionDays': -1}, status=400)
        # The dashboard's general page saves the whole configuration it was shown plus its form.
        shown = check.request(address, system, admin)
        assert shown['QuickConnectAvailable'] is False
        form = dict(shown, ServerName='Form', CachePath='', MetadataPath='', LibraryScanFanoutConcurrency=0,
                    ParallelImageEncodingLimit=0)
        check.request(address, system, admin, data=form, status=204)
        assert check.request(address, system, admin) == dict(shown, ServerName='Form')
        for unsupported in [{'CacheSize': 800}, {'QuickConnectAvailable': 'true'}, {'CachePath': '/tmp'},
                            {'ParallelImageEncodingLimit': 2}, {'EnableMetrics': True}, {'CorsHosts': ['*']},
                            {'SortRemoveWords': []}]:
            check.request(address, system, admin, data=dict(form, ServerName='Rejected', **unsupported), status=400)
        assert check.request(address, system, admin) == dict(shown, ServerName='Form')
        check.request(address, system, admin, data={'ServerName': 'Sala'}, status=204)
        check.request(address, system, admin, data={'ActivityLogRetentionDays': 14}, status=204)
        assert check.request(address, system, admin)['ActivityLogRetentionDays'] == 14
        check.request(address, system, admin, data={'ActivityLogRetentionDays': None}, status=204)

        # Each 12.4 dashboard page reads the whole configuration, edits its fields and saves it all back.
        def dashboard(**edits):
            page = check.request(address, system, admin)
            page.update(edits)
            check.request(address, system, admin, data=page, status=204)
            assert check.request(address, system, admin) == page
            return page

        dashboard(EnableFolderView=True, DisplaySpecialsWithinSeasons=False, EnableGroupingMoviesIntoCollections=True,
                  EnableGroupingShowsIntoCollections=True, EnableExternalContentInSuggestions=False)
        dashboard(EnableSlowResponseWarning=False, SlowResponseThresholdMs=1500)
        dashboard(PreferredMetadataLanguage='fr', MetadataCountryCode='FR', DummyChapterDuration=300,
                  ChapterImageResolution='P720')
        dashboard(RemoteClientBitrateLimit=2147250000)
        trickplay = dict(defaults['TrickplayOptions'], EnableKeyFrameOnlyExtraction=True, ScanBehavior='Blocking',
                         ProcessPriority='Idle', Interval=5000, WidthResolutions=[320, 640], TileWidth=4,
                         TileHeight=4, Qscale=8, JpegQuality=80, ProcessThreads=0)
        edited = dashboard(TrickplayOptions=trickplay, LogFileRetentionDays=7)
        # A partial object keeps the other saved trickplay fields.
        check.request(address, system, admin, data={'TrickplayOptions': {'Qscale': 6}}, status=204)
        assert check.request(address, system, admin)['TrickplayOptions'] == dict(trickplay, Qscale=6)
        check.request(address, system, admin, data={'TrickplayOptions': trickplay}, status=204)
        # The trickplay form sends [0] for an empty width list. Jelly has no hardware trickplay path.
        for invalid in [dict(EnableFolderView='true'), dict(DisplaySpecialsWithinSeasons=None),
                        dict(EnableExternalContentInSuggestions=1), dict(EnableSlowResponseWarning=None),
                        dict(RemoteClientBitrateLimit=-1), dict(RemoteClientBitrateLimit=2 ** 31),
                        dict(RemoteClientBitrateLimit=1.5), dict(SlowResponseThresholdMs=-1),
                        dict(SlowResponseThresholdMs='long'), dict(DummyChapterDuration=2 ** 31),
                        dict(ChapterImageResolution='P4320'), dict(ChapterImageResolution=None),
                        dict(LogFileRetentionDays=-1), dict(LogFileRetentionDays=None),
                        dict(TrickplayOptions=None), dict(TrickplayOptions=[]),
                        *(dict(TrickplayOptions=dict(trickplay, **change)) for change in [
                            dict(Interval=0), dict(WidthResolutions=[]), dict(WidthResolutions=[0]),
                            dict(WidthResolutions='320'), dict(TileWidth=0), dict(TileHeight=-1), dict(Qscale=1),
                            dict(Qscale=32), dict(JpegQuality=0), dict(JpegQuality=101), dict(ProcessThreads=-1),
                            dict(ScanBehavior='Later'), dict(ProcessPriority='Low'),
                            dict(EnableHwAcceleration=True), dict(EnableHwEncoding=True),
                            dict(EnableKeyFrameOnlyExtraction=None)])]:
            check.request(address, system, admin, data=dict(edited, ServerName='Rejected', **invalid), status=400)
        assert check.request(address, system, admin) == edited
        available = '/Libraries/AvailableOptions'
        options = check.request(address, available, admin)
        mixed = ['Series', 'Season', 'Episode', 'Movie']
        assert [t['Type'] for t in options['TypeOptions']] == mixed
        assert options['MediaSegmentProviders'] == [] and options['MetadataSavers'] == []
        assert options['MetadataReaders'] == [{'Name': 'Nfo', 'DefaultEnabled': True}]
        series, season, episode, movie = options['TypeOptions']
        assert movie['SupportedImageTypes'] == series['SupportedImageTypes'] == ['Primary', 'Backdrop', 'Logo', 'Thumb']
        assert season['SupportedImageTypes'] == episode['SupportedImageTypes'] == ['Primary']
        assert episode['DefaultImageOptions'] == [
            {'Type': 'Backdrop', 'Limit': 0, 'MinWidth': 1280}, {'Type': 'Primary', 'Limit': 1, 'MinWidth': 0}]
        assert movie['DefaultImageOptions'][0] == {'Type': 'Backdrop', 'Limit': 1, 'MinWidth': 1280}
        assert not movie['MetadataFetchers']  # no provider credentials in this server
        for label, kinds in [('unknown', mixed), ('folders', mixed), ('tvshows', mixed[:3]), ('MOVIES', ['Movie']),
                             ('music', ['MusicArtist', 'MusicAlbum', 'Audio', 'MusicVideo']),
                             ('musicvideos', ['MusicVideo']), ('photos', ['Video', 'Photo']),
                             ('books', ['Book', 'AudioBook']), ('homevideos', ['Video', 'Photo']),
                             ('playlists', ['Playlist']), ('boxsets', ['BoxSet'])]:
            result = check.request(address, available + '?libraryContentType=' + label + '&isNewLibrary=True', admin)
            assert [t['Type'] for t in result['TypeOptions']] == kinds
            if label in ('books', 'playlists', 'boxsets'):
                assert result['MetadataReaders'] == []
        assert check.request(address, available + '?LibraryContentType=movies&IsNewLibrary=False',
                             admin)['TypeOptions'] == [movie]
        assert check.request(address, available + '?LIBRARYCONTENTTYPE=%20movies%20&ISNEWLIBRARY=false',
                             admin)['TypeOptions'] == [movie]
        for value, message in [('bogus', "The value 'bogus' is not valid."), ('', "The value '' is invalid.")]:
            error = check.request(address, available + '?isNewLibrary=' + value, admin, status=400)
            assert error['errors'] == {'isNewLibrary': [message]}
        assert check.request(address, system + '/MetadataOptions/Default', admin) == {
            'LocalMetadataReaderOrder': [], 'MetadataFetcherOrder': [], 'ImageFetcherOrder': [],
            'DisabledMetadataSavers': [], 'DisabledMetadataFetchers': [], 'DisabledImageFetchers': []}

        # Strict authorization takes effect immediately and survives a restart.
        check.request(address, system, admin, data={'EnableLegacyAuthorization': False}, status=204)
        check.request(address, '/Users/Me', admin, status=401)
        assert check.request(address, '/Users/Me', Authorization=f'MediaBrowser Token="{admin}"')

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, password)
        auth = f'MediaBrowser Token="{admin}"'
        assert check.request(address, system, Authorization=auth)['EnableLegacyAuthorization'] is False
        for name, key in [('X-Emby-Token', admin), ('X-MediaBrowser-Token', admin), ('X-Emby-Authorization', auth)]:
            check.request(address, '/Users/Me', status=401, **{name: key})
        check.request(address, system, Authorization=auth, data={'EnableLegacyAuthorization': True}, status=204)
        assert check.request(address, encoding, admin) == saved

    with check.server(directory, password, settings={'JFRS_SETUP': '1'}) as (address, _):
        reader = check.login(address, password)
        assert check.request(address, public)['StartupWizardCompleted']
        check.request(address, encoding, reader, status=403)
        check.request(address, encoding, reader, data={'H264Crf': 25}, status=403)
        private_paths = {'ProgramDataPath', 'InternalMetadataPath', 'ItemsByNamePath', 'LogPath',
                         'CachePath', 'WebPath', 'TranscodingTempPath'}
        assert private_paths.isdisjoint(check.request(address, '/System/Info', reader))
        # Every dashboard edit survives the restart.
        assert check.request(address, system, reader) == edited
        check.request(address, startup, reader, status=403)
        check.request(address, system, reader, data=initial, status=403)
        check.request(address, '/Startup/Complete', reader, method='POST', status=403)

    # The NFO saver is offered only when the operator permits media writes, with Jellyfin
    # 12.4's defaults: on for an existing library, off for a new one.
    with check.server(directory, password, settings={'JFRS_ADMIN': '1', 'JFRS_NFO_SAVER': '1'}) as (address, _):
        admin = check.login(address, password)
        nfo = [{'Name': 'Nfo', 'DefaultEnabled': True}]
        for label, savers in [('', nfo), ('movies', nfo), ('tvshows', nfo), ('mixed', nfo), ('music', nfo),
                              ('books', []), ('playlists', []), ('boxsets', []), ('homevideos', [])]:
            existing = check.request(address, available + '?libraryContentType=' + label, admin)
            new = check.request(address, available + '?libraryContentType=' + label + '&isNewLibrary=true', admin)
            assert existing['MetadataSavers'] == savers, (label, existing['MetadataSavers'])
            assert new['MetadataSavers'] == [dict(saver, DefaultEnabled=False) for saver in savers]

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
        # Fields outside the form are ignored, so the wizard stays open.
        check.request(address, startup, data={'IsStartupWizardCompleted': True}, status=204)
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
