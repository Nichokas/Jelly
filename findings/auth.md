# Authentication and access-control findings

Target: Jelly at commit `3ac20a7` on branch `t3/auth-access-fuzzing`.
Oracle: the official Linux amd64 Jellyfin Server 12.4.0 build. The tarball SHA-256 was `e835e224571ac9186eed1d2239eeb0e972ab31eb61ade44594289afc94c15875`.

The rerunnable check is `scripts/fuzz_auth.py`. Run it with:

```bash
export CARGO_TARGET_DIR=/scratch/cache/swe-auth/target
python3 scripts/fuzz_auth.py
```

The script exercises all 364 documented operations with missing, malformed, revoked, and default non-administrator credentials. Process-control operations run last because a regression can stop the disposable server. `/Library/Media/Updated` is tested separately for the empty-update side effect. The script also checks cross-user isolation, account policies, Quick Connect, hidden users, disabled users, deleted users, and WebSocket revocation.

At this commit the script exits 1 with 15 assertions. Those assertions map to the five findings below. The matrix produced no Jelly 5xx response, and every protected matrix operation rejected missing, malformed, and revoked credentials with 401.

The examples use these variables:

```bash
JELLY=http://127.0.0.1:18101
UPSTREAM=http://127.0.0.1:18104
AUTH="Authorization: MediaBrowser Client=\"repro\", Device=\"repro\", DeviceId=\"repro\", Version=\"1.0\", Token=\"$ALICE_TOKEN\""
ADMIN_AUTH="Authorization: MediaBrowser Client=\"repro\", Device=\"repro\", DeviceId=\"repro-admin\", Version=\"1.0\", Token=\"$ADMIN_TOKEN\""
```

`ALICE_TOKEN` is a default non-administrator token. `ADMIN_TOKEN` is an administrator token. The examples show Jelly. Repeat them against `$UPSTREAM` with a token minted by the upstream server to reproduce the oracle behavior.

## Resolution

| Finding | Status |
| --- | --- |
| AUTH-1 | Fixed. `POST /Library/Refresh` and the webhooks need an administrator or the `JFRS_USER` operator, who is not always an administrator in Jelly. An empty `Updates` list is a no-op. |
| AUTH-2 | Fixed. `sessions::reconcile` closes live sockets after password changes, disabling, device removal and account deletion. |
| AUTH-3 | Fixed. `/Library/MediaFolders` requires an administrator. |
| AUTH-4 | Fixed. Default metadata options require an administrator. |
| AUTH-5 | Open. Waiting on the client flow comparison before rejecting legacy credential headers that clients may still send. |

## AUTH-1. Medium. Any authenticated user can start full library scans

`POST /Library/Refresh` requires administrator access in Jellyfin 12.4. Jelly requires only a valid user token. The five media-update webhook aliases route to the same full scan. Even an empty update scans and indexes new files in Jelly.

Reproduction:

```bash
curl -i -X POST -H "$AUTH" "$JELLY/Library/Refresh"
```

Jelly returns `204 No Content` and starts a scan. Jellyfin 12.4 returns `403 Forbidden`.

For the webhook side effect, first copy a new media file into the library but do not scan it. Then run:

```bash
curl -i -X POST -H "$AUTH" \
	-H 'Content-Type: application/json' \
	-d '{"Updates":[]}' \
	"$JELLY/Library/Media/Updated"
```

Jelly returns `204` and indexes the new file. Jellyfin 12.4 also returns `204`, but the empty update is a no-op. In a fresh upstream server the new file count was still zero eight seconds later. The affected aliases are `/Library/Media/Updated`, `/Library/Movies/Added`, `/Library/Movies/Updated`, `/Library/Series/Added`, and `/Library/Series/Updated`.

Impact: a non-administrator can repeatedly serialize scan and `ffprobe` work, causing CPU use, disk I/O, and database writes. Upstream intentionally accepts the media-update webhook routes, but it bounds work to the reported paths. Jelly turns even an empty report into a full scan. The scan lock prevents concurrent scans but does not stop a user from keeping the server busy with successive scans. `docs/guide.md` describes refresh as available to users, so the endpoint may reflect a deliberate product choice. It is still a direct access-policy divergence from Jellyfin 12.4.

Suspected locations: `src/main.rs:89-98` runs the scan, and `src/main.rs:158-164` maps all six routes to that handler behind authentication but not administrator authorization.

## AUTH-2. Medium. WebSocket connections stay open after session revocation

Jelly removes the backing session row when an administrator resets a password, disables a user, deletes a device, or deletes a user. Existing WebSocket connections do not close promptly. They remain usable until the next 30-second session check.

`scripts/fuzz_auth.py` opens a WebSocket and then performs each revocation. Jelly leaves the socket open for more than 1.5 seconds in all four cases. Jellyfin 12.4 closes the equivalent socket within that window. Explicit logout is the positive control and closes promptly on both servers.

One parallel Jelly run measured close latencies of 29.91, 29.94, 29.97, and 30.00 seconds for password reset, user disable, device deletion, and user deletion. All four closed with code 1008. Those measurements match the implementation's 30-second tick. They are single-run samples, but the control socket closed immediately after logout.

After the victim socket is open, use these curl commands for the administrator actions:

```bash
curl -i -X POST -H "$ADMIN_AUTH" \
	-H 'Content-Type: application/json' \
	-d '{"NewPw":"replacement-password"}' \
	"$JELLY/Users/Password?userId=$VICTIM_ID"

POLICY=$(curl -sS -H "$ADMIN_AUTH" "$JELLY/Users/$VICTIM_ID" | \
	python3 -c 'import json,sys; p=json.load(sys.stdin)["Policy"]; p["IsDisabled"]=True; print(json.dumps(p))')
curl -i -X POST -H "$ADMIN_AUTH" \
	-H 'Content-Type: application/json' \
	-d "$POLICY" \
	"$JELLY/Users/$VICTIM_ID/Policy"

curl -i -X DELETE -H "$ADMIN_AUTH" \
	"$JELLY/Devices?id=$VICTIM_DEVICE_ID"

curl -i -X DELETE -H "$ADMIN_AUTH" \
	"$JELLY/Users/$VICTIM_ID"
```

The exact socket reproducer is the `expect_socket_close` block in `scripts/fuzz_auth.py`.

Impact: a revoked client keeps receiving WebSocket traffic for up to about 30 seconds. That traffic can include remote-control commands and subscribed session data. HTTP requests fail immediately because the session row is gone, so the WebSocket lifetime is inconsistent with the revocation boundary.

Suspected locations: `src/sessions/socket.rs:28-29` sets the 30-second `CHECK` interval, and `src/sessions/socket.rs:118-143` validates the session only on that tick. The revocation paths delete rows in `src/auth/users.rs:397-424`, `src/auth/users.rs:541-619`, `src/auth/users.rs:634-691`, and `src/auth/devices.rs:212-223`, but do not notify the live socket. `src/sessions/hub.rs:216` already has the notification primitive, and `src/auth.rs:684-691` uses it for logout.

## AUTH-3. Low. A non-administrator can read media folders

Reproduction:

```bash
curl -i -H "$AUTH" "$JELLY/Library/MediaFolders"
```

Jelly returns `200` with the visible collection folders. Jellyfin 12.4 returns `403` for a default non-administrator. Under Jellyfin's default policy the visible set is the whole library list, so the response discloses collection names, types, and stable identifiers to any authenticated user. Jelly does not include physical paths in this response, and much of the same data is available through `/UserViews`. The access-control mismatch is still direct.

Suspected location: `src/catalog.rs:39` registers `/Library/MediaFolders` at the same handler as user views without an administrator check.

## AUTH-4. Low. A non-administrator can read default metadata options

Reproduction:

```bash
curl -i -H "$AUTH" "$JELLY/System/Configuration/MetadataOptions/Default"
```

Jelly returns `200` with the metadata provider ordering and disabled provider configuration. Jellyfin 12.4 returns `403` for a default non-administrator. The response is not secret by itself, but it is server configuration that upstream restricts to administrators.

Suspected locations: `src/configuration.rs:13-17` registers the route without an administrator extractor, and `src/configuration.rs:115-127` returns the configuration.

## AUTH-5. Low. Deprecated and noncanonical credential carriers remain enabled

Jellyfin 12.4 disables legacy authorization mechanisms by default. Jelly accepts them whenever they contain a valid token. Jelly also accepts noncanonical capitalization and duplicate-field forms that Jellyfin 12.4 rejects.

Reproductions:

```bash
curl -i -H "X-Emby-Token: $ALICE_TOKEN" "$JELLY/Users/Me"
curl -i -H "X-MediaBrowser-Token: $ALICE_TOKEN" "$JELLY/Users/Me"
curl -i -H "X-Emby-Authorization: MediaBrowser Client=\"repro\", Device=\"repro\", DeviceId=\"repro\", Version=\"1.0\", Token=\"$ALICE_TOKEN\"" \
	"$JELLY/Users/Me"
```

Jelly returns `200` for all three forms. Jellyfin 12.4 returns `401` for all three forms.

Jelly also accepts lowercase and uppercase `Token` parameter names:

```bash
LOWERCASE_AUTH=${AUTH/Token=/token=}
curl -i -H "$LOWERCASE_AUTH" "$JELLY/Users/Me"
```

Jelly returns `200` for `token` and `TOKEN`. Jellyfin 12.4 returns `401` because the parameter name is case-sensitive.

Duplicate `Token` fields expose another parser difference:

```bash
curl -i -H "$AUTH, Token=\"bad\"" "$JELLY/Users/Me"
```

Jelly uses the first field and returns `200`. Jellyfin 12.4 uses the last field and returns `401`. In reverse order Jellyfin returns `200` and Jelly returns `401`. The security-relevant direction is the first example because Jelly accepts a form that the oracle rejects. Duplicate `Authorization` headers match upstream. Both servers use the first header.

Jelly also accepts lowercase `api_key` on the WebSocket endpoint:

```text
GET /socket?api_key=$ALICE_TOKEN&deviceId=repro
```

Jelly completes the upgrade with `101`. Jellyfin 12.4 rejects that lowercase form with `403`, while accepting `apiKey` and `ApiKey`. Do not flag lowercase `api_key` on media stream URLs. Jellyfin 12.4 accepts that stream-specific compatibility form too.

Impact: Jelly cannot enforce Jellyfin 12's modern credential policy. Deprecated header carriers remain part of the authentication surface that upstream disables. The parser differences also make Jelly accept credential forms that intermediaries or client code may interpret differently. This is a hardening and parity issue rather than proof that an attacker can mint a token.

Duplicate stream query keys and additional query-key capitalization were tested and are not counted as findings. In the tested duplicate pairs, Jellyfin 12.4 accepted the stream credential when either `apiKey` value was valid. Jellyfin also accepted other capitalizations of `apiKey`. Jelly rejected the duplicates and the other capitalizations. Jellyfin accepts `apiKey` and `ApiKey` on ordinary JSON routes, while Jelly accepts query credentials only on its media URL allowlist. Those directions are stricter than upstream.

Suspected locations: `src/auth.rs:384-405` parses both `Authorization` and `X-Emby-Authorization` as `MediaBrowser` parameter carriers, matches parameter names case-insensitively, and stops at the first repeated field. `src/auth.rs:529-542` accepts `X-Emby-Token` and `X-MediaBrowser-Token`. `src/auth.rs:466-477` accepts the snake-case query key through Serde's `api_key` field name on `/socket`.

## Behavior checked with no current divergence

The fuzz script currently passes these behaviors:

- Malformed and revoked tokens fail with 401 on protected routes.
- The matrix found no Jelly 5xx response.
- UserData, private playlists, display preferences, session control, profile images, devices, and API keys do not cross account boundaries in the tested cases.
- Content-download, audio-transcoding, and video-transcoding policy changes take effect and revocation works.
- `SyncPlayAccess=None` blocks group creation. This was a pre-merge divergence and is fixed at the merged head.
- The active-session limit rejects a second login when configured to one session.
- Quick Connect codes are single-use, device-bound, and expire before approval and before redemption.
- Hidden users leave the public list but remain authenticated. Disabled users, deleted users, deleted devices, and password resets revoke HTTP access.
- Password changes revoke other HTTP sessions while preserving the self-service session.
- Explicit logout closes its WebSocket promptly.

`/System/Restart` is intentionally not required to return 403. Jellyfin 12.4 uses its local-access-or-administrator policy there, so a loopback non-administrator receives 204 upstream. Jelly returns 403, which is stricter and is not counted as a finding. `/System/Shutdown` and `/Backup/Restore` are administrator-only upstream.

The evidence was insufficient to report stale administrator visibility on an already-open WebSocket. One upstream comparison run produced inconsistent baseline session batches, so this candidate is not counted as a finding.
