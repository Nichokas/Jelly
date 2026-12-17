"""Restart and stop only the process created for this test."""
import os
import secrets
import time


def run(check, directory):
    if os.name != 'posix':
        return
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        for action in ['Restart', 'Shutdown']:
            check.request(address, '/System/' + action, reader, method='POST', status=403)
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, pid):
        token = check.login(address, password)
        history = '/System/ActivityLog/Entries'
        before = check.request(address, history, token)

        def startup_time():
            return check.request(address, '/System/Logs', token)[0]['DateModified']

        started = startup_time()
        check.request(address, '/System/Restart', token, method='POST', status=204)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            try:
                if startup_time() != started:
                    break
            except OSError:
                pass
            time.sleep(.05)
        else:
            raise AssertionError('The new server did not record startup')
        assert check.request(address, history, token) == before
        check.request(address, '/System/Shutdown', token, method='POST', status=204)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT | os.WNOHANG):
                return
            time.sleep(.05)
        raise AssertionError('Server did not shut down')
