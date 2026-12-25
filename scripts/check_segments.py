"""Check media segment timing, identity and type filters against a local sidecar."""

import json
import secrets
from uuid import UUID, uuid4


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    sidecar = movie.with_suffix('.segments.json')
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        film, = check.request(address, '/Items?includeItemTypes=Movie', token)['Items']
        item = film['Id']
        path = '/MediaSegments/' + item
        check.request(address, path, status=401)
        check.request(address, '/MediaSegments/' + uuid4().hex, token, status=404)

        def get(query=''):
            response = check.request(address, path + query, token)
            assert response['StartIndex'] == 0
            assert response['TotalRecordCount'] == len(response['Items'])
            return response['Items']

        assert get() == []
        intro = dict(Type='Intro', StartTicks=0, EndTicks=10000000)
        recap = dict(Type='Recap', StartTicks=10000000, EndTicks=20000000)
        outro = dict(Type='Outro', StartTicks=50000000, EndTicks=59000000)
        sidecar.write_text(json.dumps([outro, recap, intro, intro, dict(intro, EndTicks=0)]))
        rows = get()
        assert len({UUID(row['Id']) for row in rows}) == 3
        assert all(row['ItemId'] == item for row in rows)
        assert [{k: row[k] for k in intro} for row in rows] == [intro, recap, outro]
        assert get('?includeSegmentTypes=Intro&includeSegmentTypes=Outro') == rows[::2]
        assert get('?IncludeSegmentTypes=Recap&IncludeSegmentTypes=Outro') == rows[1:]
        assert get('?includeSegmentTypes=Commercial') == []
        assert get('?includeSegmentTypes=intro') == rows[:1]
        for invalid in ('', 'x', 'Intro,Invalid', 'Recap,Outro'):
            error = check.request(address, path + '?includeSegmentTypes=' + invalid, token, status=400)
            assert error['errors']['includeSegmentTypes']
        sidecar.write_text(json.dumps([recap]))
        assert get() == rows[1:2]
        sidecar.unlink()
        assert get() == []
    print('PASS: local media segments, stable IDs and filtered timing')
