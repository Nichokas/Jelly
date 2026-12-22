# Try Jelly in place of Jellyfin with jellyup

`scripts/jellyup` stops one local Jellyfin, runs Jelly on the same port, and starts Jellyfin again when the trial ends. Jelly uses its own database, so the trial does not read or change Jellyfin's data. `jellyup` needs Linux, Python 3.9 or later, and no packages outside the standard library.

## Find your Jellyfin

`jellyup detect` lists Jellyfin instances on this machine. It only reads state. Docker commands use the local socket at `/var/run/docker.sock`. Use `scripts/jellyup detect --sudo` if that socket needs root. It runs `systemctl list-units`, runs `docker ps`, and reads `/proc`.

```bash
scripts/jellyup detect
```

Each line shows an instance ID and its state.

| ID | Source | Trial support |
| --- | --- | --- |
| `systemd:<unit>` | A systemd unit whose name starts with `jellyfin` | Yes |
| `docker:<container>` | A container whose image or name contains `jellyfin` | Yes, unless started with `--rm` |
| `process:<pid>` | A `jellyfin` process outside any listed unit or container | Detect only |

`jellyup` never runs a command line that it finds. It controls an instance only with `systemctl stop`, `systemctl start`, `docker stop`, or `docker start`, followed by the unit or container name. `--json` prints the same list as JSON.

## Run a trial

Use a disposable host. The trial interrupts active playback and does not replay requests or sync watch history. Choose a fresh state directory outside the media tree and the original installation. Use a read-only test library. Jellyup disables the NFO saver even if the parent shell enables it. A service rollback cannot undo a file edit. Supply an absolute media path and the port you want Jelly to take over. A reverse proxy can still expose a loopback listener.

Build Jelly first. Then set the Jelly account and media directory, and start the trial.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
export JFRS_USER=viewer
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
scripts/jellyup trial --instance systemd:jellyfin.service \
	--jelly "${CARGO_TARGET_DIR:-target}/release/jelly" --state ~/jelly-trial \
	--bind 127.0.0.1:8096 --yes-stop-original
```

The trial runs in this order.

1. `jellyup` writes `cutover.json` in the state directory, then stops the original.
2. It waits until the port is free and starts Jelly with `JFRS_DB=<state>/jelly.db`, `JFRS_BIND`, and `JELLY_REPORT_DIR=<state>/reports`.
3. It polls `/health` until Jelly answers, for up to `--start-timeout` seconds.
4. Jelly serves clients until `--duration` seconds pass. Without `--duration`, it serves until you press Ctrl-C.
5. `jellyup` stops Jelly and starts the original. It checks the service state and, if the original answered `/health` before the trial, waits for that endpoint to return `Healthy` again before deleting `cutover.json`.

The trial needs `--yes-stop-original`. Without that flag, `jellyup` stops nothing. If systemctl or docker needs root, add `--sudo` to run them through `sudo -n`. Run `jellyup` itself as a normal user.

## What ends a trial early

Each event below stops Jelly and starts the original.

| Event | `reason` in the failure record |
| --- | --- |
| The original does not stop | `stop-original-failed` |
| The port stays busy for 15 seconds after the stop | `port-busy` |
| Jelly exits or is not healthy before `--start-timeout` | `startup-failed` |
| Jelly exits after startup | `jelly-exited` |
| Three health checks in a row fail | `health-failed` |
| Jelly writes a new `jelly-*.json` file to its report directory, after a panic or an internal 500 | `jelly-report` |
| `jellyup` itself raises an error | `jellyup-error` |
| The start command fails or the original fails its readiness check within 30 seconds | `restore-failed` |

Ctrl-C, `SIGTERM`, and `SIGHUP` end the trial normally and restore the original. They do not write a failure record.

## Read a failure record

`jellyup` writes a record only when a trial fails. It stays on this machine and is not sent anywhere. The path is `<state>/failures/jellyup-<UTC time>.json`, and the file mode is `0600`. The record holds these keys and nothing else.

```json
{
	"version": 1,
	"time": "2026-12-18T17:48:02+00:00",
	"instance": "systemd:jellyfin.service",
	"reason": "jelly-report",
	"detail": "1 new report(s)",
	"restored": true,
	"jelly_reports": ["jelly-panic.json"]
}
```

`jelly_reports` lists the names of new Jelly report files. Read those files in `<state>/reports` for the details.

## Recover after a killed trial

If `jellyup` is killed with `SIGKILL` or the machine loses power, the original can stay stopped. `cutover.json` records which instance to start. Run the restore command to stop the leftover Jelly and start the original.

```bash
scripts/jellyup restore --state ~/jelly-trial
```

The next `jellyup trial` with the same `--state` also restores the original before it does anything else. Running `restore` again is safe.

## Limits

- Jelly reads the same media, but not Jellyfin's users, watch history, or settings. Clients must sign in again with the `JFRS_USER` account.
- `--bind` must be a loopback address. A Docker Jellyfin that publishes `0.0.0.0:8096` is reachable from other machines. During the trial, only this machine can reach Jelly.
- `jellyup` cannot trial a Jellyfin that runs outside systemd and Docker, such as one started from a shell.
- A restore can fail. The marker stays in place for a retry. Correct the service problem and run `jellyup restore` with the same state directory.

## Test jellyup

`scripts/check_jellyup.py` runs every trial outcome against a fake `systemctl`, a fake `docker`, and a fake Jelly in a temporary directory. It does not touch real services.

```bash
python3 scripts/check_jellyup.py
```

To exercise both real binaries with a simulated systemd unit, run the following check. It creates a disposable library, forces an HTTP 500 in Jelly, and checks that the original Jellyfin server ID returns on the same port.

```bash
python3 scripts/check_jellyup_live.py /path/to/jellyfin "${CARGO_TARGET_DIR:-target}/release/jelly"
```
