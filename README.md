# NoDrive

Personal single-user cloud storage: a dependency-free Go server, a web file manager, and a Tauri
desktop client with two-way mirror sync.

<sub>Bahasa Indonesia: [README.id.md](README.id.md)</sub>

- [Screenshots](#screenshots)
- [How it works](#how-it-works)
- [Quick install](#quick-install)
- [Per-OS manual install](#per-os-manual-install)
- [Configuration](#configuration)
- [Security](#security)
- [Backup and restore](#backup-and-restore)
- [Upgrade](#upgrade)
- [Desktop client](#desktop-client)
- [Build from source](#build-from-source)
- [Troubleshooting](#troubleshooting)
- [Components and docs](#components-and-docs)

## Screenshots

Web UI, light and dark:

| Dashboard (light) | Dashboard (dark) |
| --- | --- |
| ![Web dashboard light](docs/screenshots/dash-light.png) | ![Web dashboard dark](docs/screenshots/dash-dark.png) |

| Files (light) | Files (dark) | Sign in | Settings |
| --- | --- | --- | --- |
| ![Web files light](docs/screenshots/files-light.png) | ![Web files dark](docs/screenshots/files-dark.png) | ![Sign in](docs/screenshots/login-dark.png) | ![Settings](docs/screenshots/settings-light.png) |

Desktop client (Tauri):

| Light | Dark |
| --- | --- |
| ![Desktop light](docs/screenshots/desktop-light.png) | ![Desktop dark](docs/screenshots/desktop-dark.png) |

## How it works

- The Go server serves the API and the static web UI, and stores files under `DATA_DIR`.
- Metadata, tombstones, shares, and version history live separately in `STATE_DIR`.
- The desktop client watches a local folder and syncs both ways (see [`sync.md`](sync.md)).
- Default listen address is `localhost:1325`. For external access put it behind Nginx HTTPS
  (`deploy/nginx.conf.example`).

## Quick install

The installer handles the binary, web assets, password, service (systemd/launchd), and verifies
`/api/config`. Requirements: either Go 1.22+ **or** a prebuilt binary, plus `curl`.

### Linux (systemd)

```sh
git clone --depth 1 https://git.miraya.my.id/kmzway000/nodrive.git
cd nodrive
sudo ./scripts/install.sh
```

Done. The server runs at `http://127.0.0.1:1325`, unit `nodrive` is enabled and starts on boot.

No Go on the server? Use the release binary (web assets still come from the checkout):

```sh
sudo NODRIVE_BINARY_URL=https://git.miraya.my.id/kmzway000/nodrive/releases/download/v0.1.0/nodrive-server-linux-amd64 \
  ./scripts/install.sh --password-file /root/nodrive-pass
```

Full options: `./scripts/install.sh --help`

| Option | Meaning |
| --- | --- |
| `--port N` | Listen port (default `1325`, binds `127.0.0.1`) |
| `--dir PATH` | Install directory (default `/opt/nodrive`) |
| `--password VALUE` | Login password; generated randomly by default |
| `--password-file F` | Read the password from a file (keeps it out of shell history) |
| `--no-service` | Skip the systemd unit; prints a manual start command |
| `--uninstall` | Stop and remove the unit, binary, and web assets |
| `--purge` | With `--uninstall`: also delete `data` and `state` |

Environment variables read by the script: `NODRIVE_REPO`, `NODRIVE_REF` (default `master`),
`NODRIVE_SRC` (use a local checkout), `NODRIVE_BINARY_URL` (prebuilt binary when Go is absent).

Uninstall:

```sh
sudo ./scripts/install.sh --uninstall         # keeps data
sudo ./scripts/install.sh --uninstall --purge # deletes data
```

### macOS (launchd)

```sh
git clone --depth 1 https://git.miraya.my.id/kmzway000/nodrive.git
cd nodrive
./scripts/install.sh
```

Installs to `~/.local/opt/nodrive` with a `com.nodrive.server` launch agent (starts at login);
data lives in `~/.local/share/nodrive`. No `sudo` needed. Log: `~/.local/opt/nodrive/nodrive.log`.

### Windows (PowerShell)

```powershell
git clone --depth 1 https://git.miraya.my.id/kmzway000/nodrive.git
cd nodrive
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1
```

Installs to `%LOCALAPPDATA%\NoDrive` and registers the scheduled task **NoDrive Server**, which runs
at logon. Options: `-Port`, `-Dir`, `-Password`, `-PasswordFile`, `-BinaryPath`, `-BinaryUrl`,
`-NoTask`, `-Uninstall`, `-Purge`.

```powershell
.\scripts\install.ps1 -Uninstall          # stop and remove binary/env
.\scripts\install.ps1 -Uninstall -Purge   # also delete data and state
```

The password is stored in `%LOCALAPPDATA%\NoDrive\nodrive.env` (ACL: current user only).

### Docker

```bash
cp .env.example .env
# set NODRIVE_PASSWORD
docker compose up -d --build
```

Compose only publishes `127.0.0.1:1325`; expose it through Nginx HTTPS.

## Per-OS manual install

### Linux without the script

```sh
cd server
CGO_ENABLED=0 go build -trimpath -ldflags "-s -w" -o nodrive-server .

sudo useradd --system --home /var/lib/nodrive --shell /usr/sbin/nologin nodrive
sudo install -d -o nodrive -g nodrive -m 0700 /var/lib/nodrive/{data,state}
sudo install -d /opt/nodrive/web
sudo install -m 0755 nodrive-server /opt/nodrive/nodrive-server
sudo cp -a ../web/. /opt/nodrive/web/

# password: root-owned file, mode 0600
sudo install -d -m 0750 /etc/nodrive
sudo sh -c 'umask 077; printf "NODRIVE_PASSWORD=%s\n" "$(openssl rand -base64 24)" > /etc/nodrive/nodrive.env'
sudo chown root:nodrive /etc/nodrive/nodrive.env

sudo cp ../deploy/nodrive.service /etc/systemd/system/nodrive.service
sudo systemctl daemon-reload
sudo systemctl enable --now nodrive
curl --fail http://127.0.0.1:1325/api/config
```

### HTTPS with Nginx

```sh
sudo cp deploy/nginx.conf.example /etc/nginx/conf.d/nodrive.conf
# change server_name and certificate paths, then:
sudo nginx -t && sudo systemctl reload nginx
```

The example already sets `client_max_body_size 0`, `proxy_request_buffering off`, and a 3600s
timeout so large uploads do not fail.

## Configuration

| Env | Default | Description |
| --- | --- | --- |
| `LISTEN_ADDR` | `localhost:1325` | Server bind address |
| `DATA_DIR` | `./data` | User file contents |
| `STATE_DIR` | `<DATA_DIR>-state` | Metadata, tombstones, shares, version history. **Must differ from `DATA_DIR`** |
| `WEB_DIR` | `../web` | Web UI assets |
| `NODRIVE_PASSWORD` | — | Login password; only used when the state has no password yet |
| `MAX_UPLOAD_BYTES` | `0` | `0` = unlimited |
| `MAX_VERSIONS_PER_FILE` | `100` | Version cap per path; `0` = unlimited |
| `LOGIN_RATE_LIMIT` | app default | Login attempt limit |
| `NODRIVE_PUBLIC_URL` | — | Public URL, used for Office editing |
| `COLLABORA_URL` | — | Collabora/WOPI, optional |

Passwords already stored in the state are not changed when the env var changes.

## Security

- Unattended deployments **must** use a strong random password from a secret env/file that is never
  committed. The env file is `0600`, root-owned.
- **Never set `AUTH_ENABLED=false`**: that value disables authorization.
- The default bind is `127.0.0.1`; do not expose the server port directly to the internet — use an
  HTTPS reverse proxy.
- Keep backups encrypted and off-host.
- Full threat model: [`security.md`](security.md).

## Backup and restore

Stop the writer (the server) first, then:

```sh
sudo deploy/backup.sh /var/backups/nodrive
```

```powershell
.\deploy\backup.ps1 -OutDir D:\backups\nodrive
```

- Optional encryption via `NODRIVE_BACKUP_RECIPIENT` (GPG public key) or
  `NODRIVE_BACKUP_PASSPHRASE_FILE`.
- Each archive ships with a `.sha256` sidecar.
- Restore only into a directory that does not exist or is empty: `deploy/restore.sh`,
  `deploy/restore.ps1`.
- Keep a copy off-host; an archive on the same machine is not a backup.

## Upgrade

```sh
cd nodrive && git pull
sudo ./scripts/install.sh     # rebuild binary + web, restart the service
```

Manual on a live server: back up first, replace `/opt/nodrive/nodrive-server` and
`/opt/nodrive/web`, then `sudo systemctl restart nodrive`. `data/` and `state/` are untouched.
Verify:

```sh
curl -s http://127.0.0.1:1325/api/config
```

## Desktop client

Windows installers are on the **[Releases](https://git.miraya.my.id/kmzway000/nodrive/releases)**
page (v0.1.0):

| File | Contents |
| --- | --- |
| `NoDrive.exe` | Portable, no installation |
| `NoDrive_0.1.0_x64-setup.exe` | NSIS installer (per-user) |
| `NoDrive_0.1.0_x64_en-US.msi` | MSI installer |
| `SHA256SUMS-windows.txt` | Checksums |

Linux: `dist/nodrive` (portable) or the `.deb` / `.rpm` packages from
`scripts/build-client-linux.sh`.
macOS: build it yourself with `npm run tauri -- build` (needs Xcode Command Line Tools).

After installing: enter the server URL (`https://drive.example.com` or `http://localhost:1325`),
the local sync folder, and the password. Sync runs in both directions.

CI-built installers are unsigned, so SmartScreen may warn. To sign them, set
`NODRIVE_SIGN_CERT_SHA1` and run `npm run sign:windows` in `desktop-tauri`
(see [`desktop-tauri/README.md`](desktop-tauri/README.md)).

## Build from source

Server (Go 1.22+):

```sh
cd server
go build ./... && go vet ./... && go test ./...
```

Local run with the password from `.env`:

```powershell
cd server
..\scripts\run-local.ps1
```

Desktop client:

```powershell
cd desktop-tauri
npm install
npm run tauri dev          # dev
.\scripts\build-client.ps1 # Windows artifacts into dist\
```

Linux: `./scripts/build-client-linux.sh` (output in `dist/`: binary, `.deb`, `.rpm`).

Release artifacts are produced by the workflow in `.github/workflows/windows-client.yml`: trigger
it manually, or push a `v*` tag to attach the installers to the release. The same workflow builds the
Linux server binaries for `amd64`/`arm64` used by `NODRIVE_BINARY_URL`.

## Troubleshooting

| Symptom | Cause / fix |
| --- | --- |
| New endpoint returns `404` | Stale Go binary; restart the service after upgrading |
| `address already in use` | Port taken: `ss -ltnp \| grep 1325` (Linux), `Get-NetTCPConnection -LocalPort 1325` (Windows) |
| Empty web UI / `404` at `/` | Wrong `WEB_DIR` or missing `index.html` |
| Large upload fails behind a proxy | `client_max_body_size 0` + `proxy_request_buffering off` in Nginx |
| Login rejected after changing the password | The password is already stored in state; delete state only if you mean to reset |
| Desktop client shows an old error | Stale client; rebuild or reinstall |
| Server will not start | `journalctl -u nodrive -n 50` (Linux), `%LOCALAPPDATA%\NoDrive` + Task Scheduler (Windows) |
| Restore fails | Destination must not exist or must be empty; stop the server first |

## Components and docs

- `server/` — Go API and storage, no external dependencies.
- `web/` — static web UI, no build step.
- `desktop-tauri/` — desktop client, Tauri 2 + Rust + TypeScript.
- Spreadsheet editing: `.xlsx` files open in the bundled [GridCraft](https://github.com/storytold/gridcraft)
  editor under `web/office/gridcraft/` and save back through the normal upload path, so every save
  becomes a version. It ships with the web UI and needs no extra service.
- Optional Office editing: Collabora via the Docker Compose `office` profile; needs HTTPS and a
  separate editor hostname. See [`setup.md`](setup.md).
- [`setup.md`](setup.md) — install, upgrade, HTTPS, restore.
- [`agents.md`](agents.md), [`design.md`](design.md), [`rules.md`](rules.md), [`api.md`](api.md),
  [`sync.md`](sync.md), [`security.md`](security.md), [`testing.md`](testing.md).
