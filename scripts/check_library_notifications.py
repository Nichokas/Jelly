"""Verify scan notifications after the server's 30-second batching window."""
import secrets
import tempfile
import time
from pathlib import Path

from check_client_flows import WebSocket


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={"JFRS_ADMIN": "1"}) as (address, _):
        token = check.login(address, password)
        guest = check.request(address, '/Users/New', token, data={'Name': 'limited', 'Password': password})
        policy = dict(guest['Policy'], EnableAllFolders=False, EnabledFolders=[])
        check.request(address, f'/Users/{guest["Id"]}/Policy', token, data=policy, status=204)
        restricted = check.login(address, password, 'limited')
        limited = WebSocket(address, '/socket', {'X-Emby-Token': restricted})
        assert limited.status == 101
        items = check.request(address, '/Items?recursive=true&includeItemTypes=Movie,Audio', token)['Items']
        initial = {item['Type']: item['Id'] for item in items}
        socket = WebSocket(address, '/socket', {'X-Emby-Token': token})
        assert socket.status == 101
        audio.unlink()
        (media / 'Added.mp4').hardlink_to(movie)
        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        added, = check.request(address, '/Items?recursive=true&searchTerm=Added', token)['Items']
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            changes = [msg['Data'] for _, msg in socket.messages if msg.get('MessageType') == 'LibraryChanged']
            if any(added['Id'] in event['ItemsAdded'] for event in changes):
                break
            time.sleep(.2)
        socket.close()
        limited.send({'MessageType': 'KeepAlive'})
        time.sleep(.5)
        limited.close()
        assert any(msg.get('MessageType') == 'KeepAlive' for _, msg in limited.messages)
        assert not any(msg.get('MessageType') == 'LibraryChanged' for _, msg in limited.messages)
        update, = [event for event in changes if added['Id'] in event['ItemsAdded']]
        assert update['ItemsRemoved'] == [initial['Audio']], update
        assert update['FoldersAddedTo'] and update['FoldersRemovedFrom'], update
        assert initial['Movie'] not in update['ItemsAdded']
        print('PASS: committed library additions and deletions over WebSocket')


if __name__ == '__main__':
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
