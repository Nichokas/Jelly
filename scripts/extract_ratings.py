"""Regenerate src/access/ratings.json from an unpacked Jellyfin server release.

Jellyfin scores an OfficialRating with the server country's table (US here, the
src/localization/ParentalRatings.json catalog) and then with every embedded country table in
country code order, starting with "0-prefer". This script flattens that lookup into one list of
[name, score, subScore] rows, first match winning, compared case-insensitively.

    python3 -I scripts/extract_ratings.py /path/to/jellyfin > src/access/ratings.json
"""
import json
import re
import sys
from pathlib import Path


def tables(release):
    data = (Path(release) / 'Emby.Server.Implementations.dll').read_bytes()
    decoder = json.JSONDecoder()
    found = {}
    for match in re.finditer(rb'"countryCode"', data):
        start = data.rfind(b'{', 0, match.start())
        table, _ = decoder.raw_decode(data[start:].decode('utf-8', 'ignore'))
        found.setdefault(table['countryCode'], table)
    return [found[code] for code in sorted(found)]


def main(release):
    root = Path(__file__).resolve().parent.parent
    rows, seen = [], set()

    def add(name, score):
        if score is not None and name.lower() not in seen:
            seen.add(name.lower())
            rows.append([name, score['score'], score.get('subScore')])

    for entry in json.loads((root / 'src/localization/ParentalRatings.json').read_text()):
        add(entry['Name'], entry.get('RatingScore'))
    for table in tables(release):
        for rating in table['ratings']:
            for name in rating['ratingStrings']:
                add(name, rating['ratingScore'])
    print('[' + ',\n'.join(json.dumps(row) for row in rows) + ']')


if __name__ == '__main__':
    main(sys.argv[1])
