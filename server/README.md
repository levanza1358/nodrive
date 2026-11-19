# NoDrive server

CGO-free, standard-library Go file server implementing the durable NoDrive v1
sync protocol.

## Run and configuration

```sh
NODRIVE_PASSWORD="$(openssl rand -base64 32)" go run .
```

`NODRIVE_PASSWORD` is only read for a fresh state that has no
`STATE_DIR/password`. Existing `STATE_DIR/password` always takes precedence;
changing the environment variable does not rotate an existing password.

* `LISTEN_ADDR` defaults to `localhost:1325`.
* `DATA_DIR` defaults to `./data` and contains **only logical user files**.
* `STATE_DIR` defaults to `DATA_DIR + "-state"` and must differ from
  `DATA_DIR`. It contains `state.json`, the signing secret, file versions,
  tombstones, and the persistent change log. If state is absent, existing
  physical files under `DATA_DIR` are imported automatically.
* `NODRIVE_PASSWORD` bootstraps the password when `STATE_DIR/password` does not
  exist. Password changes from the dashboard are persisted in that file and
  take precedence on later starts. New passwords use PBKDF2-HMAC-SHA-256 with a
  random salt; legacy SHA-256 password files remain valid until changed.
* `MAX_UPLOAD_BYTES` defaults to `0`, meaning uploads have no size limit. Set a
  positive byte count to impose a cap; larger uploads are then rejected with
  `413` and are never stored as truncated files.
* `MAX_VERSIONS_PER_FILE` defaults to `100` retained versions per path. The oldest
  versions and their blobs are dropped first, so heavy editing cannot fill the
  state disk. `0` keeps unlimited history.
* `AUTH_ENABLED=false` disables bearer authentication (local testing only).
* `LOGIN_RATE_LIMIT` defaults to `5` failed logins before a one-minute block.
  Loopback clients are always exempt. `0` disables the block completely. A value
  saved from **Settings → Login protection** is stored in `state.json` and takes
  precedence on later starts.

The server does not provide TLS. Put non-local deployments behind HTTPS.
Login failures are rate-limited per remote address; loopback clients are exempt
so local web and desktop clients cannot lock themselves out. CORS reflects only
exact HTTP origins whose host is `localhost` or `127.0.0.1`; lookalike hosts are
not accepted.

## Authentication and health

`POST /api/login` with `{"password":"..."}` returns a 24-hour HMAC bearer
token. Send it as `Authorization: Bearer TOKEN`. After five failed attempts,
that remote address is blocked for one minute.

`POST /api/password` changes the password after verifying `current_password`.
The authenticated JSON body also requires `new_password`.

`GET /api/health` is unauthenticated and returns `{"status":"ok"}`.

## Production v1 API

All file paths are URL path suffixes and should be URL-escaped by clients.
Versions and `change_id` values are decimal strings backed by a persistent,
monotonically increasing integer.

* `GET /api/v1/meta` returns protocol name, current `change_id`, and upload
  limit.
* `GET /api/v1/manifest` returns the current `change_id` and all states keyed by
  path. Deleted entries are included with `"deleted": true` and their tombstone
  version.
* `GET /api/v1/changes?after=ID` returns changes ordered after the supplied ID,
  including durable delete tombstones. The body carries `change_id` (the cursor
  to store), `oldest_change_id`, and `truncated`. `truncated` is `true` when
  `after` predates the retained log, when the log is empty and `after` is behind
  the current id, or when `after` is ahead of the current id (a server restored
  from an older backup). Clients then rebuild from the manifest instead of
  advancing a cursor over changes they never saw.
* `PUT /api/v1/files/{path}` accepts raw request content and requires a
  precondition. Use `If-None-Match: *` only for a never-existing path, or
  `If-Match: "VERSION"` to replace a known live version or recreate from a
  known tombstone. The response includes an `ETag` with the new version.
* `DELETE /api/v1/files/{path}` requires `If-Match` for the current version and
  creates a persistent tombstone.
* `POST /api/v1/folders` and conditional `DELETE /api/v1/folders?path=...`
  persist directory states and tombstones, including empty directories.
* `POST /api/v1/uploads`, followed by `Content-Range` chunk PUT requests, provides
  durable resumable uploads. Sessions expire after 24 hours.
* `GET /api/v1/files/{path}` returns the current `ETag`; `If-Match` mismatch
  returns `412`, and matching `If-None-Match` returns `304`.

Mutations with stale preconditions return `412 Precondition Failed`, including
the current state and version when one exists. Missing mutation preconditions
return `428 Precondition Required`. Errors are JSON objects containing `error`,
`message`, and numeric `code`.

## File management features

All endpoints below except public share download require a bearer token:

* `GET /api/recycle`, `POST /api/recycle`, and `DELETE /api/recycle?path=...`
  list, restore, and permanently remove recycled files.
* `GET /api/versions?path=...` and `POST /api/versions` list and restore retained
  file versions. Version blobs are stored under `STATE_DIR/versions`.
* `GET /api/files/search?q=...` searches live files and folders case-insensitively.
* `GET /api/storage/stats` reports live, recycled, and version storage usage.
* `POST /api/files/batch-delete` validates and deletes multiple paths atomically,
  rolling files and state back if staging or persistence fails.
* `GET`, `POST`, and `DELETE /api/shares` list, create, and revoke expiring share
  links. Passwords and download limits are optional.
* `GET /api/public/share/{token}` downloads through a share without bearer auth.
  Invalid or unusable tokens return `404`.

Deleting or overwriting archives current bytes before mutation. A normal delete
also creates a durable sync tombstone and recycle entry. Restoring content creates
a new current version.

## Legacy compatibility

The original endpoint shapes remain available and mutations feed the same
versioned state and change log:

* `GET /api/files/list?path=folder/`
* `POST /api/files/upload` multipart fields `file` and `path`
* `GET /api/files/download?path=folder/file`
* `DELETE /api/files/delete?path=folder/file`
* `GET /api/sync/changes?since=RFC3339`
* `GET /api/config`

The config response retains its legacy fields and advertises v1 support under
`capabilities`, including manifest tombstones and conditional mutations.

## Static web client

When `WEB_DIR/index.html` exists, the server serves that directory at `/`. It
rewrites the `app.js` and `styles.css` references in `index.html` to
`?v=<sha256[:12]>` of the file content, so a cached or CDN copy of the page can
never pair a new page with old JavaScript. All static responses also send
`Cache-Control: no-cache`, which forces revalidation instead of a stale hit.

Every endpoint enforces its documented HTTP method. Run tests with:

```sh
go test ./...
```
