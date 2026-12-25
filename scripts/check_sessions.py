"""Check /Sessions listing, capabilities, viewing and playback state, and remote control delivered
to real WebSocket clients, across users, the administrator and disconnects."""

import base64
import hashlib
import json
import os
import secrets
import socket
import struct
import time
from uuid import UUID

GUID = b'258EAFA5-E914-47DA-95CA-C5AB0DC85B11'


def client(device):
    return f'MediaBrowser Client="Remote", Device="{device} name", DeviceId="{device}", Version="2.0"'


class Socket:
    """A minimal RFC 6455 client: masked text frames out, unfragmented frames in."""

    def __init__(self, address, path, headers=None, receive_buffer=None):
        host, port = address.split(':')
        self.sock = socket.socket()
        if receive_buffer:
            self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, receive_buffer)
        self.sock.settimeout(10)
        self.sock.connect((host, int(port)))
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [f'GET {path} HTTP/1.1', f'Host: {address}', 'Upgrade: websocket', 'Connection: Upgrade',
                 f'Sec-WebSocket-Key: {key}', 'Sec-WebSocket-Version: 13',
                 *(f'{name}: {value}' for name, value in (headers or {}).items())]
        self.sock.sendall(('\r\n'.join(lines) + '\r\n\r\n').encode())
        head = b''
        while b'\r\n\r\n' not in head:
            chunk = self.sock.recv(1)
            assert chunk, 'Connection closed during handshake'
            head += chunk
        status_line, *fields = head.decode().split('\r\n')
        self.status = int(status_line.split()[1])
        fields = dict(field.split(': ', 1) for field in fields if ': ' in field)
        if self.status == 101:
            accept = base64.b64encode(hashlib.sha1(key.encode() + GUID).digest()).decode()
            assert fields.get('sec-websocket-accept', fields.get('Sec-WebSocket-Accept')) == accept

    def exact(self, size):
        data = b''
        while len(data) < size:
            chunk = self.sock.recv(size - len(data))
            if not chunk:
                raise EOFError
            data += chunk
        return data

    def frame(self):
        first, second = self.exact(2)
        size = second & 0x7f
        if size == 126:
            size, = struct.unpack('>H', self.exact(2))
        elif size == 127:
            size, = struct.unpack('>Q', self.exact(8))
        assert first & 0x80, 'Fragmented frames are not expected'
        return first & 0x0f, self.exact(size)

    def write(self, opcode, payload):
        mask = os.urandom(4)
        size = len(payload)
        header = bytes([0x80 | opcode])
        if size < 126:
            header += bytes([0x80 | size])
        elif size < 65536:
            header += bytes([0x80 | 126]) + struct.pack('>H', size)
        else:
            header += bytes([0x80 | 127]) + struct.pack('>Q', size)
        self.sock.sendall(header + mask + bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload)))

    def send(self, message):
        self.write(1, json.dumps(message).encode())

    def receive(self):
        """The next text message as JSON, or ('close', code) for a close frame. UserDataChanged
        messages, which the playback reports here cause at any time, are skipped."""
        while True:
            opcode, payload = self.frame()
            if opcode == 1:
                message = json.loads(payload)
                if message.get('MessageType') != 'UserDataChanged':
                    return message
            if opcode == 8:
                return ('close', struct.unpack('>H', payload[:2])[0] if len(payload) >= 2 else None)
            if opcode == 9:
                self.write(10, payload)

    def closed(self):
        """Reads until the server ends the connection, returning the close code if one was sent."""
        while True:
            try:
                message = self.receive()
            except (EOFError, ConnectionError):
                return None
            if isinstance(message, tuple):
                return message[1]

    def close(self):
        try:
            self.write(8, struct.pack('>H', 1000))
        except OSError:
            pass
        self.sock.close()


def connect(address, token, **headers):
    sock = Socket(address, f'/socket?api_key={token}&deviceId=x', headers)
    assert sock.status == 101, sock.status
    hello = sock.receive()
    assert hello['MessageType'] == 'ForceKeepAlive' and hello['Data'] == 60, hello
    return sock


def envelope(message, message_type):
    assert message['MessageType'] == message_type, message
    assert len(message['MessageId']) == 32 and int(message['MessageId'], 16) >= 0
    return message['Data']


def run(check, directory):
    request = check.request
    check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    guest_password = secrets.token_urlsafe()

    def sign_in(address, device, username='viewer', secret=password):
        return request(address, '/Users/AuthenticateByName', data={'Username': username, 'Pw': secret},
                       Authorization=client(device))

    with check.server(directory, guest_password, 'guest') as (address, _):
        guest_login = sign_in(address, 'guest-tv', 'guest', guest_password)
        guest, guest_id = guest_login['AccessToken'], guest_login['User']['Id']
        guest_session = guest_login['SessionInfo']['Id']

    with check.server(directory, password) as (address, _):
        phone_login = sign_in(address, 'phone')
        phone, viewer_id = phone_login['AccessToken'], phone_login['User']['Id']
        phone_session = phone_login['SessionInfo']['Id']
        tv_login = sign_in(address, 'tv')
        info = tv_login['SessionInfo']
        assert 'DeviceType' not in info and 'PlaylistItemId' not in info
        assert 'AppStoreUrl' not in info['Capabilities'] and 'PositionTicks' not in info['PlayState']
        tv, tv_session = tv_login['AccessToken'], tv_login['SessionInfo']['Id']
        movie = request(address, '/Items?includeItemTypes=Movie&Recursive=true', phone)['Items'][0]['Id']

        # The socket authenticates like any request and belongs to the token's session.
        assert Socket(address, '/socket').status == 401
        assert Socket(address, '/socket?api_key=wrong').status == 401
        tv_socket = connect(address, tv)
        tv_socket.send({'MessageType': 'KeepAlive'})
        keep_alive = tv_socket.receive()
        assert keep_alive['MessageType'] == 'KeepAlive' and 'Data' not in keep_alive, keep_alive
        guest_socket = Socket(address, '/socket', {'X-Emby-Token': guest})
        assert guest_socket.status == 101 and guest_socket.receive()['MessageType'] == 'ForceKeepAlive'

        # Capabilities: Jellyfin 12.4 refuses a body with a value it does not know.
        request(address, '/Sessions/Capabilities/Full', tv, status=400, data={
            'PlayableMediaTypes': ['Video', 'Hologram']})
        request(address, '/Sessions/Capabilities/Full', tv, status=204, data={
            'PlayableMediaTypes': ['Video', 'audio'],
            'supportedCommands': ['DisplayMessage', 'SetVolume'], 'SupportsMediaControl': True})
        request(address, '/Sessions/Capabilities?playableMediaTypes=Audio&supportedCommands=VolumeUp,VolumeDown'
                         '&supportsMediaControl=false', phone, method='POST', status=204)
        request(address, f'/Sessions/Capabilities?id={tv_session}', phone, method='POST', status=403)
        request(address, f'/Sessions/Capabilities/Full?id={guest_session}', phone, data={}, status=403)
        request(address, '/Sessions/Capabilities/Full', phone, data=[1], status=400)

        # Listing: each user sees only their own sessions.
        listing = {session['Id']: session for session in request(address, '/Sessions', phone)}
        assert set(listing) == {phone_session, tv_session}, listing.keys()
        tv_info = listing[tv_session]
        assert (tv_info['UserId'], tv_info['UserName'], tv_info['DeviceId'], tv_info['DeviceName'],
                tv_info['Client'], tv_info['ApplicationVersion']) == (viewer_id, 'viewer', 'tv', 'tv name',
                                                                       'Remote', '2.0')
        assert tv_info['PlayableMediaTypes'] == ['Video', 'Audio']
        assert tv_info['SupportedCommands'] == ['DisplayMessage', 'SetVolume']
        assert tv_info['SupportsMediaControl'] and tv_info['SupportsRemoteControl']
        assert tv_info['Capabilities']['SupportsMediaControl'] is True
        assert tv_info['RemoteEndPoint'] == '127.0.0.1' and tv_info.get('NowPlayingItem') is None
        phone_info = listing[phone_session]
        assert phone_info['SupportedCommands'] == ['VolumeUp', 'VolumeDown']
        assert not phone_info['SupportsRemoteControl']
        assert [s['Id'] for s in request(address, '/Sessions', guest)] == [guest_session]
        assert [s['Id'] for s in request(address, '/Sessions?deviceId=tv', phone)] == [tv_session]
        assert {s['Id'] for s in request(address, '/Sessions?activeWithinSeconds=600', phone)} == set(listing)
        controllable = request(address, f'/Sessions?controllableByUserId={UUID(viewer_id)}', phone)
        assert [s['Id'] for s in controllable] == [tv_session]
        request(address, f'/Sessions?controllableByUserId={guest_id}', phone, status=403)
        request(address, '/Sessions?controllableByUserId=nobody', phone, status=400)

        # Remote control reaches the target's socket with the caller as controlling user.
        def general(message, name, arguments=None):
            data = envelope(message, 'GeneralCommand')
            assert data == {'Name': name, 'ControllingUserId': viewer_id, 'Arguments': arguments or {}}, data

        base = f'/Sessions/{tv_session}'
        request(address, f'{base}/Command/setvolume', phone, method='POST', status=204)
        general(tv_socket.receive(), 'SetVolume')
        request(address, f'{base}/Command', phone, status=204,
                data={'Name': 'SetVolume', 'Arguments': {'Volume': '50'}, 'ControllingUserId': guest_id})
        general(tv_socket.receive(), 'SetVolume', {'Volume': '50'})
        request(address, f'/Sessions/{UUID(tv_session)}/System/GoHome', phone, method='POST', status=204)
        general(tv_socket.receive(), 'GoHome')
        request(address, f'{base}/Message', phone, status=204, data={'Text': 'Hello', 'TimeoutMs': 5000})
        general(tv_socket.receive(), 'DisplayMessage',
                {'Header': 'Message from Server', 'Text': 'Hello', 'TimeoutMs': '5000'})
        request(address, f'{base}/Viewing?itemType=movie&itemId={movie}&itemName=A%20film', phone,
                method='POST', status=204)
        general(tv_socket.receive(), 'DisplayContent', {'ItemId': movie, 'ItemName': 'A film', 'ItemType': 'Movie'})
        request(address, f'{base}/Playing?playCommand=PlayNow&itemIds={movie}&startPositionTicks=10',
                phone, method='POST', status=204)
        play = envelope(tv_socket.receive(), 'Play')
        assert play['ItemIds'] == [movie] and play['PlayCommand'] == 'PlayNow'
        assert play['StartPositionTicks'] == 10 and play['ControllingUserId'] == viewer_id
        request(address, f'{base}/Playing/Seek?seekPositionTicks=99&controllingUserId={guest_id}', phone,
                method='POST', status=204)
        assert envelope(tv_socket.receive(), 'Playstate') == {
            'Command': 'Seek', 'SeekPositionTicks': 99, 'ControllingUserId': viewer_id}

        # Invalid commands and unknown sessions are refused without delivery.
        for path, kwargs in [
            (f'{base}/Command/Explode', {'method': 'POST'}),
            (f'{base}/Command', {'data': {'Name': 'Nope'}}),
            (f'{base}/Message', {'data': {'Header': 'No text'}}),
            (f'{base}/Playing?playCommand=PlayNow', {'method': 'POST'}),
            (f'{base}/Playing?playCommand=Juggle&itemIds={movie}', {'method': 'POST'}),
            (f'{base}/Playing/Wobble', {'method': 'POST'}),
            (f'{base}/Playing/Seek?seekPositionTicks=-1', {'method': 'POST'}),
            (f'{base}/Viewing?itemType=Spaceship&itemId={movie}&itemName=x', {'method': 'POST'}),
        ]:
            request(address, path, phone, status=400, **kwargs)
        request(address, f'{base}/Playing?playCommand=PlayNow&itemIds={"0" * 32}', phone, method='POST', status=404)
        request(address, f'/Sessions/{"0" * 32}/Command/GoHome', phone, method='POST', status=404)

        # Users are isolated: neither can reach the other's session, and nothing is delivered.
        request(address, f'{base}/Command/GoHome', guest, method='POST', status=404)
        request(address, f'{base}/Playing/Stop', guest, method='POST', status=404)
        request(address, f'/Sessions/{guest_session}/Message', phone, data={'Text': 'x'}, status=404)
        request(address, f'{base}/Command/Back', phone, method='POST', status=204)
        general(tv_socket.receive(), 'Back')
        request(address, f'/Sessions/{guest_session}/Playing/Pause', guest, method='POST', status=204)
        marker = envelope(guest_socket.receive(), 'Playstate')
        assert marker == {'Command': 'Pause', 'SeekPositionTicks': None, 'ControllingUserId': guest_id}

        # Playback and viewing reports become the session's visible state.
        request(address, '/Sessions/Playing', tv, status=204, data={
            'ItemId': movie, 'PositionTicks': 1_000_000, 'CanSeek': True, 'PlayMethod': 'DirectPlay',
            'nowPlayingQueue': [{'id': movie, 'playlistItemId': 'p1'}], 'PlaylistItemId': 'p1',
            'PlaySessionId': 'abc', 'VolumeLevel': 80})
        state = request(address, '/Sessions?deviceId=tv', phone)[0]
        assert state['NowPlayingItem']['Id'] == movie and state['NowPlayingItem']['MediaType'] == 'Video'
        assert state['NowPlayingItem']['Name'] == 'A film'
        play_state = state['PlayState']
        assert (play_state['PositionTicks'], play_state['CanSeek'], play_state['IsPaused'],
                play_state['PlayMethod'], play_state['VolumeLevel'], play_state['RepeatMode']) == (
            1_000_000, True, False, 'DirectPlay', 80, 'RepeatNone')
        assert state['NowPlayingQueue'] == [{'Id': movie, 'PlaylistItemId': 'p1'}]
        assert state['PlaylistItemId'] == 'p1' and 'LastPausedDate' not in state
        request(address, '/Sessions/Playing/Progress', tv, status=204,
                data={'ItemId': movie, 'PositionTicks': 2_000_000, 'IsPaused': True})
        state = request(address, '/Sessions?deviceId=tv', phone)[0]
        assert state['PlayState']['IsPaused'] and state['PlayState']['PositionTicks'] == 2_000_000
        assert state['LastPausedDate']
        request(address, '/Sessions/Playing/Ping?playSessionId=abc', tv, method='POST', status=204)
        request(address, '/Sessions/Playing/Progress', tv, data={'ItemId': movie, 'PlayMethod': 'Teleport'},
                status=400)
        assert request(address, '/Sessions', guest)[0].get('NowPlayingItem') is None
        request(address, '/Sessions/Playing/Stopped', tv, status=204, data={'ItemId': movie, 'PositionTicks': 3})
        assert request(address, '/Sessions?deviceId=tv', phone)[0].get('NowPlayingItem') is None
        request(address, f'/Sessions/Viewing?itemId={movie}', tv, method='POST', status=204)
        assert request(address, '/Sessions?deviceId=tv', phone)[0]['NowViewingItem']['Id'] == movie
        request(address, f'/Sessions/Viewing?itemId={movie}&sessionId={phone_session}', tv,
                method='POST', status=403)
        request(address, f'/Sessions/Viewing?itemId={"0" * 32}', tv, method='POST', status=404)
        request(address, '/Sessions/Viewing', tv, method='POST', status=400)

        # A SessionsStart subscription pushes the subscriber's own visible sessions.
        watcher = connect(address, phone)
        watcher.send({'MessageType': 'SessionsStart', 'Data': '0,1000'})
        pushed = envelope(watcher.receive(), 'Sessions')
        assert {s['Id'] for s in pushed} == {phone_session, tv_session}
        assert envelope(watcher.receive(), 'Sessions')
        watcher.send({'MessageType': 'SessionsStop'})
        watcher.close()

        # Sharing: the owner adds the guest, who may then see and control the session.
        user_path = f'{base}/User/{guest_id}'
        request(address, f'/Sessions/{guest_session}/User/{viewer_id}', phone, method='POST', status=404)
        request(address, user_path, guest, method='POST', status=404)
        request(address, f'{base}/User/{viewer_id}', phone, method='POST', status=400)
        request(address, f'{base}/User/{"0" * 32}', phone, method='POST', status=404)
        request(address, user_path, phone, method='POST', status=204)
        request(address, f'{base}/User/{UUID(guest_id)}', phone, method='POST', status=204)
        shared = {s['Id']: s for s in request(address, '/Sessions', guest)}
        assert set(shared) == {guest_session, tv_session}
        assert shared[tv_session]['AdditionalUsers'] == [{'UserId': guest_id, 'UserName': 'guest'}]
        request(address, f'{base}/Command/Select', guest, method='POST', status=204)
        selected = envelope(tv_socket.receive(), 'GeneralCommand')
        assert selected['Name'] == 'Select' and selected['ControllingUserId'] == guest_id
        request(address, user_path, guest, method='DELETE', status=403)
        request(address, user_path, phone, method='DELETE', status=204)
        request(address, f'{base}/Command/Select', guest, method='POST', status=404)
        assert [s['Id'] for s in request(address, '/Sessions', guest)] == [guest_session]

        # Closing a socket stops remote control of a session with no media control.
        assert request(address, '/Sessions', guest)[0]['SupportsRemoteControl']
        guest_socket.close()
        deadline = time.monotonic() + 5
        while request(address, '/Sessions', guest)[0]['SupportsRemoteControl']:
            assert time.monotonic() < deadline, 'Disconnected socket still registered'
            time.sleep(0.05)

        # Signing out closes that session's sockets.
        laptop_login = sign_in(address, 'laptop')
        laptop, laptop_session = laptop_login['AccessToken'], laptop_login['SessionInfo']['Id']
        laptop_socket = connect(address, laptop)
        request(address, '/Sessions/Logout', laptop, method='POST', status=204)
        assert laptop_socket.closed() == 1008
        assert laptop_session not in {s['Id'] for s in request(address, '/Sessions', phone)}
        request(address, f'/Sessions/{laptop_session}/Command/GoHome', phone, method='POST', status=404)

        # Each session keeps at most four sockets; a fifth evicts the oldest.
        sockets = [connect(address, phone) for _ in range(5)]
        assert sockets[0].closed() == 1008
        request(address, f'/Sessions/{phone_session}/Command/GoHome', phone, method='POST', status=204)
        for sock in sockets[1:]:
            assert envelope(sock.receive(), 'GeneralCommand')['Name'] == 'GoHome'
            sock.close()

        # A client that stops reading is dropped once its bounded queue fills.
        slow = Socket(address, f'/socket?api_key={phone}', receive_buffer=4096)
        assert slow.status == 101
        bulky = {f'K{index}': 'x' * 8000 for index in range(7)}
        sent = 400
        for _ in range(sent):
            request(address, f'/Sessions/{phone_session}/Command', phone, status=204,
                    data={'Name': 'SendString', 'Arguments': bulky})
        received = 0
        while True:
            try:
                message = slow.receive()
            except (EOFError, ConnectionError):
                break
            if isinstance(message, tuple):
                assert message[1] == 1008
                break
            received += 1
        assert received < sent, received
        fresh = connect(address, phone)
        request(address, f'/Sessions/{phone_session}/Command/GoHome', phone, method='POST', status=204)
        assert envelope(fresh.receive(), 'GeneralCommand')['Name'] == 'GoHome'
        fresh.close()
        tv_socket.close()

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin_login = sign_in(address, 'admin-pc')
        admin = admin_login['AccessToken']
        guest_socket = connect(address, guest)
        everyone = {s['Id']: s for s in request(address, '/Sessions', admin)}
        assert {guest_session, phone_session, tv_session, admin_login['SessionInfo']['Id']} <= set(everyone)
        assert everyone[guest_session]['UserName'] == 'guest'
        assert [s['Id'] for s in request(address, f'/Sessions?controllableByUserId={guest_id}', admin)] == [
            guest_session]
        request(address, f'/Sessions/{guest_session}/Playing/Unpause', admin, method='POST', status=204)
        assert envelope(guest_socket.receive(), 'Playstate') == {
            'Command': 'Unpause', 'SeekPositionTicks': None, 'ControllingUserId': viewer_id}
        request(address, f'/Sessions/{guest_session}/User/{viewer_id}', admin, method='POST', status=204)
        assert [s['Id'] for s in request(address, '/Sessions', guest)] == [guest_session]
        guest_socket.close()


if __name__ == '__main__':
    import sys
    import tempfile
    from pathlib import Path
    sys.path.insert(0, str(Path(__file__).parent))
    import check
    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
    if check.contract:
        check.contract.report()
    print('Sessions: ok')
