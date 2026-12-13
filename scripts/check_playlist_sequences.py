"""Exercise deterministic duplicate-heavy playlist edit sequences across restarts."""

import secrets
from contextlib import ExitStack


def run(check, directory):
    request = check.request
    media = directory / 'media'
    movie, audio = check.fixture(media)
    for filename, source in {
        'Sequence Bravo.mp4': movie,
        'Sequence Charlie.mp4': movie,
        'Sequence Delta.flac': audio,
    }.items():
        (media / filename).hardlink_to(source)
    password = secrets.token_urlsafe()
    with ExitStack() as stack:
        address, _ = stack.enter_context(check.server(directory, password))
        token = check.login(address, password)
        names = {
            'F': 'A film',
            'T': 'Track',
            'B': 'Sequence Bravo',
            'C': 'Sequence Charlie',
            'D': 'Sequence Delta',
        }
        ids = {}
        for kind in ['Movie', 'Audio']:
            for row in request(address, '/Items?includeItemTypes=' + kind, token)['Items']:
                for label, name in names.items():
                    if row['Name'] == name:
                        ids[label] = row['Id']
        assert sorted(ids) == sorted(names), (ids, names)
        label_by_id = {item: label for label, item in ids.items()}
        assert len(label_by_id) == len(ids)

        def scenario(title, initial, operations):
            created = request(address, '/Playlists', token, data={
                'Name': title, 'Ids': [ids[label] for label in initial],
            })
            model = list(initial)
            playlist = '/Playlists/' + created['Id']
            route = playlist + '/Items'

            def visible():
                page = request(address, route, token)
                rows = page['Items']
                assert page['StartIndex'] == 0, (title, page)
                assert page['TotalRecordCount'] == len(model), (title, page, model)
                assert len(rows) == len(model), (title, rows, model)
                entries = []
                for row in rows:
                    assert row['Id'] in label_by_id, (title, row)
                    entries.append((label_by_id[row['Id']], row['PlaylistItemId']))
                assert len({entry for _, entry in entries}) == len(entries), (title, entries)
                return entries

            def checkpoint(step):
                observed = visible()
                observed_labels = [label for label, _ in observed]
                assert observed_labels == model, (title, step, model, observed)
                item_ids = request(address, playlist, token)['ItemIds']
                assert item_ids == [ids[label] for label in model], (title, step, model, item_ids)
                if not model:
                    return
                starts = {0, 1, len(model) // 2, max(0, len(model) - 2)}
                for start in sorted(starts):
                    if start >= len(model):
                        continue
                    page = request(address, f'{route}?startIndex={start}&limit=2', token)
                    labels = [label_by_id[row['Id']] for row in page['Items']]
                    assert page['StartIndex'] == start, (title, step, page)
                    assert page['TotalRecordCount'] == len(model), (title, step, page, model)
                    assert labels == model[start:start + 2], (title, step, model, start, labels)

            def add(step, labels, position):
                assert labels
                index = len(model) if position is None else position
                assert 0 <= index <= len(model)
                query = 'ids=' + ','.join(ids[label] for label in labels)
                if position is not None:
                    query += '&position=' + str(position)
                request(address, route + '?' + query, token, method='POST', status=204)
                model[index:index] = labels
                checkpoint(step)

            def move(step, source, destination):
                assert 0 <= source < len(model) and 0 <= destination < len(model)
                entry = visible()[source][1]
                request(address, f'{route}/{entry}/Move/{destination}', token, method='POST', status=204)
                model.insert(destination, model.pop(source))
                checkpoint(step)

            def delete(step, positions):
                assert positions and len(positions) == len(set(positions))
                current = visible()
                assert all(0 <= position < len(current) for position in positions)
                selected = [current[position][1] for position in positions]
                request(address, route + '?entryIds=' + ','.join(selected), token, method='DELETE', status=204)
                for position in sorted(positions, reverse=True):
                    del model[position]
                checkpoint(step)

            def restart(step):
                nonlocal address, token
                stack.pop_all().close()
                address, _ = stack.enter_context(check.server(directory, password))
                token = check.login(address, password)
                checkpoint(step)

            checkpoint((title, 'create'))
            for number, operation in enumerate(operations):
                step = (title, number, operation)
                kind = operation[0]
                if kind == 'add':
                    add(step, operation[1], operation[2] if len(operation) > 2 else None)
                elif kind == 'move':
                    move(step, operation[1], operation[2])
                elif kind == 'delete':
                    delete(step, operation[1])
                else:
                    assert kind == 'restart', operation
                    restart(step)

        moves = []
        for source in range(5):
            for destination in range(5):
                moves.append(('move', source, destination))
                if (source, destination) == (2, 2):
                    moves.append(('restart',))
        scenario('Sequence move matrix', ['F', 'T', 'F', 'C', 'D'], [
            *moves,
            ('add', ['F', 'F'], 1),
            ('delete', [0, 6]),
            ('add', ['T', 'F', 'T'], 3),
            ('delete', [2, 5, 7]),
            ('restart',),
            ('delete', [0, 1, 2, 3, 4]),
            ('add', ['D', 'F', 'D'], 0),
            ('restart',),
        ])
        scenario('Sequence insert boundaries', ['T'], [
            ('add', ['F', 'B'], 0),
            ('add', ['F', 'C', 'F'], 2),
            ('add', ['D', 'D']),
            ('move', 7, 0),
            ('move', 0, 7),
            ('delete', [7, 3, 0]),
            ('add', ['B'], 1),
            ('restart',),
            ('delete', [1, 2, 3]),
            ('add', ['F', 'T'], 0),
            ('move', 0, 4),
            ('move', 4, 0),
            ('move', 2, 4),
            ('move', 4, 2),
            ('restart',),
            ('delete', [0, 4]),
        ])
        scenario('Sequence duplicate occurrences', ['F', 'T', 'F', 'B', 'F', 'C'], [
            ('delete', [4, 0]),
            ('move', 1, 3),
            ('add', ['F', 'F'], 2),
            ('delete', [2, 3]),
            ('restart',),
            ('add', ['F'], 0),
            ('delete', [4]),
            ('move', 0, 3),
            ('restart',),
        ])
    print('PASS: deterministic duplicate playlist sequences, paging, move matrix, deletes and restarts')
