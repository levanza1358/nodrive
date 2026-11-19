# NoDrive security

## Implemented controls

- Single-user password authentication with 24-hour HMAC-signed bearer tokens.
- Account passwords use PBKDF2-HMAC-SHA-256 with a random 16-byte salt and 100,000 iterations;
  legacy SHA-256 digests remain accepted so existing instances can upgrade without resetting their
  password. Changing a password writes the PBKDF2 format.
- Authenticated password changes verify the current password and persist the replacement with restrictive permissions.
- Five failed logins from one **remote** address cause a one-minute block. Loopback clients (`127.0.0.1`, `::1`, `localhost`) are exempt so local web and desktop testing is never locked out. The threshold is configurable at startup with `LOGIN_RATE_LIMIT` and at runtime from **Settings → Login protection** (`POST /api/security`, persisted in `state.json`); `0` disables the block entirely. Disabling is reasonable for a private self-hosted instance but not for an internet-exposed server.
- Path normalization and root confinement protect file and version operations.
- Upload size is unlimited by default so large files sync without a hard ceiling. Set `MAX_UPLOAD_BYTES` to a positive value to impose a cap (`0` means unlimited); oversized requests are rejected with `413` and never stored as truncated files. On an internet-exposed instance a cap is worth setting, since an unlimited body size lets an authenticated client fill the disk.
- Sync mutations require ETag-style preconditions to reject stale writes.
- Server state files use restrictive filesystem permissions where supported.
- Desktop passwords are stored in Windows Credential Manager, or a `0600` file in the app data
  directory on Linux (no Secret Service daemon is assumed).
- Desktop rejects plain HTTP except for localhost/loopback.
- Static responses send `Cache-Control: no-cache` and the page references content-hashed
  `?v=` asset URLs, so a stale or CDN-cached script cannot be paired with a new page.
- Office editing (optional) is refused unless both `COLLABORA_URL` and `NODRIVE_PUBLIC_URL` are
  HTTPS; WOPI tokens are per-file and expire after 24 hours.

The server does not terminate TLS. Bind it to loopback and place remote deployments behind an HTTPS reverse proxy.

## Share links

Share tokens are generated from 32 cryptographically random bytes and encoded URL-safe. Every link has a positive expiration and may have a password and download limit.

Password values are not stored directly; the server stores a random salt and SHA-256-derived verifier. This is not a memory-hard password hash, so share passwords should be strong and links should remain short-lived.

Public share failures deliberately return the same `404` response for unknown, expired, exhausted, wrong-password, deleted-file, and revoked links. Send passwords with `X-Share-Password` when possible. Query-string passwords may leak through history, referrers, proxy logs, or monitoring.

Share download counts are persisted before serving content. Interrupted downloads therefore consume an attempt.

## Data and backup

- `DATA_DIR` contains current logical user files.
- `STATE_DIR/state.json` contains the signing secret, file metadata, tombstones, share metadata, and history index.
- `STATE_DIR/versions` contains previous file bytes.

`STATE_DIR` must be separate from `DATA_DIR`. Back up both while the server is stopped, encrypt archives, store them off-host, and regularly verify restoration. Recycle/version history is online recovery, not ransomware protection or backup.

## Deployment rules

- Never deploy with `AUTH_ENABLED=false`.
- Keep `.env`, state, backups, tokens, and passwords out of source control.
- Expose only HTTPS through the reverse proxy; do not expose the Go listener directly.
- Apply OS updates and restrict filesystem access to the service account.
- Configure proxy upload limits consistently with `MAX_UPLOAD_BYTES`. With the default unlimited setting, the proxy must also allow unlimited request bodies (`client_max_body_size 0` in nginx), otherwise the proxy returns `413` before the request reaches NoDrive.

## Known limitations

- No at-rest encryption is implemented by NoDrive.
- No CSRF token is implemented; bearer tokens are stored by the web client in local storage. Avoid untrusted scripts and serve only the bundled web assets.
- No general API rate limiter exists beyond failed-login blocking.
- No multi-user authorization or RBAC exists.
- Share password hashing is intentionally minimal and should not be treated like account-password storage.
- Desktop binaries/installers are not automatically code-signed. CI builds are unsigned; sign
  them with `npm run sign:windows` and a `NODRIVE_SIGN_CERT_SHA1` thumbprint before distribution.

Report security issues privately to the project owner and include reproduction steps without real user data or credentials.
