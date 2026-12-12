"""Check Jellyfin 12.4's default US localization catalogs over HTTP."""
import secrets


def run(check, directory):
    (directory / 'media').mkdir(parents=True)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def catalog(name, size):
            path = '/Localization/' + name
            check.request(address, path, status=401)
            rows = check.request(address, path, token)
            assert len(rows) == size, (path, len(rows))
            return rows

        countries = catalog('Countries', 140)
        assert countries[0]['Name'] == 'AF' and countries[-1]['Name'] == 'ZW'
        assert {'Name': 'US', 'DisplayName': 'United States', 'TwoLetterISORegionName': 'US',
                'ThreeLetterISORegionName': 'USA'} in countries

        cultures = catalog('Cultures', 494)
        assert {'Name': 'French', 'DisplayName': 'French', 'TwoLetterISOLanguageName': 'fr',
                'ThreeLetterISOLanguageName': 'fra', 'ThreeLetterISOLanguageNames': ['fra', 'fre']} in cultures
        assert cultures[1]['Name'] == 'Achinese' and cultures[1]['TwoLetterISOLanguageName'] == ''

        options = catalog('Options', 105)
        assert {'Name': 'English', 'Value': 'en-US'} in options
        assert {'Name': '日本語', 'Value': 'ja'} in options

        ratings = catalog('ParentalRatings', 56)
        assert ratings[0] == {'Name': 'Unrated'}
        assert {'Name': 'PG-13', 'Value': 13, 'RatingScore': {'score': 13, 'subScore': 0}} in ratings
        assert {'Name': 'TV-MA', 'Value': 17, 'RatingScore': {'score': 17, 'subScore': 1}} in ratings
        assert ratings[-1] == {'Name': 'Banned', 'Value': 1001, 'RatingScore': {'score': 1001}}
