# NoDrive deployment and operations

This guide describes the server as implemented in this repository. The Go server
serves the static `web/` directory itself; Node.js, SQLite, PM2, and a separate web
deployment are not required.

## Configuration

| Variable | Default outside containers | Production value/example | Purpose |
|---|---|---|---|
| `LISTEN_ADDR` | `localhost:1325` | `127.0.0.1:1325` behind Nginx; `0.0.0.0:1325` in Docker | Go listen address |
| `DATA_DIR` | `./data` | `/var/lib/nodrive/data` or `/app/data` | Logical user files |
| `STATE_DIR` | `DATA_DIR + "-state"` | `/var/lib/nodrive/state` or `/app/state` | `state.json`, signing secret, tombstones, shares, change log, and version blobs; must be separate from `DATA_DIR` |
| `WEB_DIR` | `../web` | `/opt/nodrive/web` or `/app/web` | Directory containing `index.html` |
| `NODRIVE_PASSWORD` | interactive/file fallback | required for unattended deployment | Login secret |
| `MAX_UPLOAD_BYTES` | `0` (unlimited) | positive byte count to cap uploads | Rejects larger uploads with `413`; keep the reverse proxy limit in sync |

`NODRIVE_PASSWORD` must be a unique, long, random secret. New password state uses
PBKDF2-HMAC-SHA-256 with a random salt; legacy SHA-256 password state remains valid
until the password is changed. Do not put the real value in source control, a unit
file, an image, or shell history. For systemd, create `/etc/nodrive/nodrive.env` as root:

```bash
sudo install -d -m 0750 -o root -g nodrive /etc/nodrive
openssl rand -base64 32 | sudo awk '{print "NODRIVE_PASSWORD=" $0}' \
  | sudo tee /etc/nodrive/nodrive.env >/dev/null
sudo chown root:nodrive /etc/nodrive/nodrive.env
sudo chmod 0600 /etc/nodrive/nodrive.env
```

Do not set `AUTH_ENABLED=false` in a deployment. It bypasses authorization.

## Local test

From the repository root (PowerShell):

```powershell
$env:NODRIVE_PASSWORD = 'local-test-only-change-me'
$env:LISTEN_ADDR = 'localhost:1325'
$env:DATA_DIR = "$PWD\data"
$env:STATE_DIR = "$PWD\state"
$env:WEB_DIR = "$PWD\web"
go run .\server
```

In another terminal, verify the unauthenticated configuration endpoint:

```powershell
Invoke-RestMethod http://localhost:1325/api/config
```

Then open <http://localhost:1325>. Clear the password from the terminal when
finished: `Remove-Item Env:NODRIVE_PASSWORD`.

## Docker Compose

```bash
cp .env.example .env
# Replace NODRIVE_PASSWORD with a generated secret, then restrict the file:
chmod 600 .env
docker compose up -d --build
docker compose ps
```

The image healthcheck requests `http://127.0.0.1:1325/api/config`. Compose binds
the service only to host loopback (`127.0.0.1:1325`); keep this binding and expose
the service through HTTPS. User files persist in `./data`; metadata and retained
versions persist in `./state`.

## Native Linux service

Build and install from the repository root:

```bash
cd server-rs && cargo build --release && cd ..
sudo install -d -m 0755 /opt/nodrive/web
sudo install -m 0755 server-rs/target/release/nodrive-server /opt/nodrive/nodrive-server
sudo cp -a web/. /opt/nodrive/web/
sudo useradd --system --home /var/lib/nodrive --shell /usr/sbin/nologin nodrive 2>/dev/null || true
# Create /etc/nodrive/nodrive.env as described above.
sudo install -m 0644 deploy/nodrive.service /etc/systemd/system/nodrive.service
sudo systemctl daemon-reload
sudo systemctl enable --now nodrive
sudo systemctl status nodrive
curl --fail http://127.0.0.1:1325/api/config
```

The supplied unit binds to loopback and uses systemd hardening. Logs are in the
journal: `journalctl -u nodrive`.

### Release version

`VERSION` at the repository root holds the single release number the binary embeds; `/api/health` and `/api/config`
report it and the web sidebar shows it. `scripts/bump-version.mjs` (run by both client build scripts
and by CI) raises it together with the client version, so the two never drift apart. Edit that file
by hand only to correct a mistake.

### Upgrading a live installation

```bash
# 1. Build and verify locally
cd server-rs && cargo build --release && cd ..
cp server-rs/target/release/nodrive-server dist/nodrive-server
sha256sum dist/nodrive-server

# 2. Back up the current binary and state before replacing anything
sudo cp -a /opt/nodrive/nodrive-server /opt/nodrive/nodrive-server.bak-$(date +%Y%m%d-%H%M)
sudo systemctl stop nodrive
sudo cp -a /var/lib/nodrive/state/state.json /var/lib/nodrive/state/state.json.bak-$(date +%Y%m%d-%H%M)

# 3. Install, restart, and verify
sudo install -m 0755 dist/nodrive-server /opt/nodrive/nodrive-server
sudo cp -a web/. /opt/nodrive/web/
sudo systemctl start nodrive
systemctl is-active nodrive
curl --fail http://127.0.0.1:1325/api/health
```

Confirm the uploaded binary matches the local hash (`sha256sum` on the host)
before starting it. If the service fails to start, restore the `.bak` binary and
`state.json.bak`, then start again. Never restore a backup over a running
server.

## Bundled spreadsheet editor (GridCraft)

`web/office/gridcraft/` holds the GridCraft web build, a static wasm site that
ships with the web UI, so nothing has to be installed or started. Deploying the
directory is enough: the server then reports `capabilities.spreadsheet_editor`
in `/api/config` and the file menu offers **Edit in GridCraft** on `.xlsx`.

It is framed same-origin at `/office/gridcraft/?host=parent`; the page sends the
workbook over `postMessage` and uploads what the editor saves through
`/api/files/upload`, so saves appear in the version history like any other
upload. Responses under `/office/` therefore keep `X-Frame-Options: SAMEORIGIN`
and a CSP allowing wasm, while the rest of the app keeps `DENY`.

Two reverse proxy settings matter for the 39 MB wasm bundle:

- `application/wasm` in `gzip_types` (nginx omits it by default) — otherwise
  every visit downloads the whole file.
- Do not override `Cache-Control` for `/office/*.wasm` and `*.js`; the server
  marks the hashed bundles `immutable`.

Upgrading GridCraft means replacing the directory with a newer
`gridcraft-web-<version>.zip` release and keeping `index.html` at the root; the
asset names carry content hashes, so browsers pick the new build up at once.

## Optional Office editing (Docker Compose)

Office editing uses Collabora Online with WOPI. Configure `NODRIVE_PUBLIC_URL`
(the HTTPS NoDrive origin), `COLLABORA_URL` (the HTTPS editor origin),
`COLLABORA_WOPI_DOMAIN` and `COLLABORA_SERVER_NAME` in `.env`. Use the supplied
Nginx example with a separate `office.example.com` TLS virtual host and allow
WebSocket upgrades. Start NoDrive and Collabora with:

```bash
docker compose --profile office up -d --build
```

Both services are bound to loopback; only expose them through HTTPS reverse proxy.
Do not enable this feature over plain HTTP or publish port 9980. Collabora's WOPI
allowlist must match the NoDrive host exactly. Editing sessions expire after 24
hours; the editor refreshes locks while open. NoDrive records saves
through its versioned file mutation path. The current integration is single-user
and does not support rename from inside Collabora.

## Nginx and HTTPS

1. Point the DNS name at the server.
2. Keep NoDrive bound to `127.0.0.1:1325`; do not open port 1325 in the firewall.
3. Install Nginx and Certbot, initially obtain a certificate as appropriate for
   the host, then install `deploy/nginx.conf.example` after replacing
   `drive.example.com`.
4. Validate and reload:

```bash
sudo nginx -t
sudo systemctl reload nginx
curl --fail https://drive.example.com/api/config
```

The example redirects HTTP to HTTPS, forwards client/protocol headers, leaves the
upload body size unlimited (`client_max_body_size 0`, matching the application
default), and disables proxy request buffering for uploads. If you set
`MAX_UPLOAD_BYTES`, set `client_max_body_size` to the same value so the proxy and
the application agree. Permit inbound TCP 80/443 only as needed for Nginx and
certificate renewal.

The server serves `index.html` with content-hashed `?v=` URLs for `app.js` and
`styles.css` and marks static responses `Cache-Control: no-cache`. A CDN in
front (Cloudflare, for example) can still cache `/app.js` under its own TTL, so
after an upgrade do not be surprised by a short window where the old script is
served; the next page load requests the new hash. Purge the CDN cache for `/`
after deploying a new `web/`.

## Backup and restore

Backups must include both `DATA_DIR` and `STATE_DIR`. `STATE_DIR/state.json`
contains the token-signing secret and share metadata, while `STATE_DIR/versions`
contains retained file bytes. Protect it like user data and a credential. Store
archives encrypted, off-host, and with access limited to the operator. The scripts refuse overwrite and refuse output inside
the source tree.

Encryption is built into the scripts. Pick one mode and set it for the command only, never in a
committed file:

```bash
# Asymmetric: encrypt to a key you keep offline. Only the public key is needed here.
export NODRIVE_BACKUP_RECIPIENT='backup@example.com'   # key id, fingerprint, or uid

# Symmetric: gpg reads the passphrase from a private file, never from the command line.
install -m 600 /dev/null ~/.nodrive-backup-pass      # then write the passphrase into it
export NODRIVE_BACKUP_PASSPHRASE_FILE=~/.nodrive-backup-pass
```

An encrypted output name must end in `.gpg`. Copy the `.sha256` sidecar next to the archive; the
restore script refuses to run when it does not match.

For consistency, stop writers first:

```bash
sudo systemctl stop nodrive
NODRIVE_BACKUP_RECIPIENT=backup@example.com \
  ./deploy/backup.sh /secure/off-host/nodrive-$(date +%Y%m%dT%H%M%S).tar.gz.gpg \
  /var/lib/nodrive/data /var/lib/nodrive/state
sudo systemctl start nodrive
```

PowerShell equivalent (Gpg4win's `gpg` must be on `PATH`):

```powershell
Stop-Process -Name nodrive-server
.\deploy\backup.ps1 -Output D:\Backups\nodrive.gpg -DataDir D:\NoDrive\data `
  -StateDir D:\NoDrive\state -Recipient backup@example.com
```

Unencrypted output still works (`backup.sh` without the variables, or `-AllowUnencrypted` in
PowerShell), but the script warns and this is only acceptable for a copy that is encrypted
immediately afterwards.

Test restoration regularly on a separate host/path. Restore scripts accept only
an absent or empty destination, check archive paths before extraction, and decrypt `.gpg` input:

```bash
sudo systemctl stop nodrive
NODRIVE_BACKUP_RECIPIENT=backup@example.com \
  ./deploy/restore.sh /secure/off-host/nodrive.tar.gz.gpg /var/lib/nodrive/data /var/lib/nodrive/state
sudo chown -R nodrive:nodrive /var/lib/nodrive
sudo chmod -R u=rwX,go= /var/lib/nodrive
sudo systemctl start nodrive
```

```powershell
.\deploy\restore.ps1 -Archive D:\Backups\nodrive.gpg -DataDir D:\NoDrive\restored
```

A symmetric backup needs the passphrase file at restore time (`-PassphraseFile` or
`NODRIVE_BACKUP_PASSPHRASE_FILE`); an asymmetric one needs the private key, which is why it must not
live on the server you are backing up.

Before replacing a live installation, retain the old directory until login,
listing, download, and upload have been verified. Both scripts emit a SHA-256 sidecar.
