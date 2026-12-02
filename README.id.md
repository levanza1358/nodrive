# NoDrive

Personal cloud storage single-user: server Go tanpa dependency eksternal, web file manager, dan
desktop client (Tauri) dengan two-way mirror sync.

- [Tampilan](#tampilan)
- [Cara Kerja](#cara-kerja)
- [Instalasi cepat](#instalasi-cepat)
- [Instalasi manual per OS](#instalasi-manual-per-os)
- [Konfigurasi](#konfigurasi)
- [Keamanan](#keamanan)
- [Backup dan restore](#backup-dan-restore)
- [Upgrade](#upgrade)
- [Desktop client](#desktop-client)
- [Build dari source](#build-dari-source)
- [Troubleshooting](#troubleshooting)
- [Komponen dan dokumen](#komponen-dan-dokumen)

## Tampilan

Web UI, light dan dark:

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

## Cara Kerja

- Server Go melayani API, web UI statis, dan menyimpan file di `DATA_DIR`.
- Metadata, tombstone, share, dan riwayat versi disimpan terpisah di `STATE_DIR`.
- Desktop client memantau folder lokal dan melakukan sync dua arah (lihat [`sync.md`](sync.md)).
- Default listen `localhost:1325`. Untuk akses dari luar, taruh di belakang Nginx HTTPS
  (`deploy/nginx.conf.example`).

## Instalasi cepat

Script installer menangani binary, aset web, password, service (systemd/launchd), dan verifikasi
`/api/config`. Butuh: salah satu dari Go 1.22+ **atau** binary prebuilt, dan `curl`.

### Linux (systemd)

```sh
git clone --depth 1 https://git.miraya.my.id/kmzway000/nodrive.git
cd nodrive
sudo ./scripts/install.sh
```

Selesai. Server berjalan di `http://127.0.0.1:1325`, unit `nodrive` aktif dan auto-start.

Tanpa Go di server, pakai binary rilis (aset web tetap dari checkout):

```sh
sudo NODRIVE_BINARY_URL=https://git.miraya.my.id/kmzway000/nodrive/releases/download/v0.1.0/nodrive-server-linux-amd64 \
  ./scripts/install.sh --password-file /root/nodrive-pass
```

Opsi lengkap: `./scripts/install.sh --help`

| Opsi | Arti |
| --- | --- |
| `--port N` | Port listen (default `1325`, bind `127.0.0.1`) |
| `--dir PATH` | Direktori instalasi (default `/opt/nodrive`) |
| `--password VALUE` | Password login; default dibuat acak |
| `--password-file F` | Ambil password dari file (hindari jejak di shell history) |
| `--no-service` | Jangan pasang unit systemd; cetak perintah jalan manual |
| `--uninstall` | Hentikan + hapus unit, binary, dan web |
| `--purge` | Dengan `--uninstall`: hapus juga `data` dan `state` |

Env yang dibaca script: `NODRIVE_REPO`, `NODRIVE_REF` (default `master`), `NODRIVE_SRC`
(pakai checkout lokal), `NODRIVE_BINARY_URL` (binary prebuilt bila Go tidak ada).

Uninstall:

```sh
sudo ./scripts/install.sh --uninstall        # data dipertahankan
sudo ./scripts/install.sh --uninstall --purge # data dihapus
```

### macOS (launchd)

```sh
git clone --depth 1 https://git.miraya.my.id/kmzway000/nodrive.git
cd nodrive
./scripts/install.sh
```

Terpasang di `~/.local/opt/nodrive` dengan launch agent `com.nodrive.server` (auto-start saat login),
data di `~/.local/share/nodrive`. Tidak butuh `sudo`. Log: `~/.local/opt/nodrive/nodrive.log`.

### Windows (PowerShell)

```powershell
git clone --depth 1 https://git.miraya.my.id/kmzway000/nodrive.git
cd nodrive
powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1
```

Terpasang di `%LOCALAPPDATA%\NoDrive`, terdaftar sebagai scheduled task **NoDrive Server** yang
jalan saat logon. Opsi: `-Port`, `-Dir`, `-Password`, `-PasswordFile`, `-BinaryPath`, `-BinaryUrl`,
`-NoTask`, `-Uninstall`, `-Purge`.

```powershell
.\scripts\install.ps1 -Uninstall          # hentikan + hapus binary/env
.\scripts\install.ps1 -Uninstall -Purge   # hapus juga data dan state
```

Password tersimpan di `%LOCALAPPDATA%\NoDrive\nodrive.env` (ACL hanya user saat ini).

### Docker

```bash
cp .env.example .env
# edit NODRIVE_PASSWORD
docker compose up -d --build
```

Compose hanya membuka `127.0.0.1:1325`; publikasikan lewat Nginx HTTPS.

## Instalasi manual per OS

### Linux tanpa script

```sh
cd server
CGO_ENABLED=0 go build -trimpath -ldflags "-s -w" -o nodrive-server .

sudo useradd --system --home /var/lib/nodrive --shell /usr/sbin/nologin nodrive
sudo install -d -o nodrive -g nodrive -m 0700 /var/lib/nodrive/{data,state}
sudo install -d /opt/nodrive/web
sudo install -m 0755 nodrive-server /opt/nodrive/nodrive-server
sudo cp -a ../web/. /opt/nodrive/web/

# password: file root-owned 0600
sudo install -d -m 0750 /etc/nodrive
sudo sh -c 'umask 077; printf "NODRIVE_PASSWORD=%s\n" "$(openssl rand -base64 24)" > /etc/nodrive/nodrive.env'
sudo chown root:nodrive /etc/nodrive/nodrive.env

sudo cp ../deploy/nodrive.service /etc/systemd/system/nodrive.service
sudo systemctl daemon-reload
sudo systemctl enable --now nodrive
curl --fail http://127.0.0.1:1325/api/config
```

### HTTPS dengan Nginx

```sh
sudo cp deploy/nginx.conf.example /etc/nginx/conf.d/nodrive.conf
# ganti server_name + path sertifikat, lalu:
sudo nginx -t && sudo systemctl reload nginx
```

Contoh sudah memuat `client_max_body_size 0`, `proxy_request_buffering off`, dan timeout 3600s
agar upload besar tidak gagal.

## Konfigurasi

| Env | Default | Keterangan |
| --- | --- | --- |
| `LISTEN_ADDR` | `localhost:1325` | Alamat bind server |
| `DATA_DIR` | `./data` | Isi file user |
| `STATE_DIR` | `<DATA_DIR>-state` | Metadata, tombstone, share, riwayat versi. **Wajib beda dari DATA_DIR** |
| `WEB_DIR` | `../web` | Aset web UI |
| `NODRIVE_PASSWORD` | — | Password login; hanya dipakai saat state belum punya password |
| `MAX_UPLOAD_BYTES` | `0` | `0` = tanpa batas |
| `MAX_VERSIONS_PER_FILE` | `100` | Batas versi per path; `0` = tanpa batas |
| `LOGIN_RATE_LIMIT` | bawaan app | Batas percobaan login |
| `NODRIVE_PUBLIC_URL` | — | URL publik, untuk Office editing |
| `COLLABORA_URL` | — | Collabora/WOPI, opsional |

Password di state yang sudah ada tidak berubah saat env diganti.

## Keamanan

- Deployment tanpa interaksi **wajib** memakai password acak kuat dari secret env/file yang tidak
  masuk source control. File env `0600`, root-owned.
- **Jangan gunakan `AUTH_ENABLED=false`**: nilai itu menonaktifkan otorisasi.
- Bind default `127.0.0.1`; jangan buka port server langsung ke internet — pakai reverse proxy HTTPS.
- Backup tetap terenkripsi dan off-host.
- Model ancaman lengkap: [`security.md`](security.md).

## Backup dan restore

Hentikan penulis (server) dulu, lalu:

```sh
sudo deploy/backup.sh /var/backups/nodrive
```

```powershell
.\deploy\backup.ps1 -OutDir D:\backups\nodrive
```

- Enkripsi opsional via `NODRIVE_BACKUP_RECIPIENT` (GPG public key) atau
  `NODRIVE_BACKUP_PASSPHRASE_FILE`.
- Arsip disertai sidecar `.sha256`.
- Restore hanya ke direktori yang belum ada/kosong: `deploy/restore.sh`, `deploy/restore.ps1`.
- Simpan salinan off-host; arsip di mesin yang sama bukan backup.

## Upgrade

```sh
cd nodrive && git pull
sudo ./scripts/install.sh     # rebuild binary + web, restart service
```

Manual di server live: backup dulu, ganti `/opt/nodrive/nodrive-server` dan `/opt/nodrive/web`,
lalu `sudo systemctl restart nodrive`. `data/` dan `state/` tidak disentuh. Verifikasi:

```sh
curl -s http://127.0.0.1:1325/api/config
```

## Desktop client

Installer Windows di halaman **[Releases](https://git.miraya.my.id/kmzway000/nodrive/releases)** (v0.1.0):

| File | Isi |
| --- | --- |
| `NoDrive.exe` | Portable, tanpa instalasi |
| `NoDrive_0.1.0_x64-setup.exe` | Installer NSIS (per-user) |
| `NoDrive_0.1.0_x64_en-US.msi` | Installer MSI |
| `SHA256SUMS-windows.txt` | Checksum |

Linux: `dist/nodrive` (portable) atau paket `.deb` / `.rpm` dari `scripts/build-client-linux.sh`.
macOS: build sendiri via `npm run tauri -- build` (butuh Xcode Command Line Tools).

Setelah terpasang: isi URL server (`https://drive.example.com` atau `http://localhost:1325`),
folder sync lokal, dan password. Sync berjalan dua arah.

Installer dari CI belum ditandatangani, jadi SmartScreen bisa memperingatkan. Untuk menandatangani,
setel `NODRIVE_SIGN_CERT_SHA1` lalu jalankan `npm run sign:windows` di `desktop-tauri`
(lihat [`desktop-tauri/README.md`](desktop-tauri/README.md)).

## Build dari source

Server (Go 1.22+):

```sh
cd server
go build ./... && go vet ./... && go test ./...
```

Lokal dengan password dari `.env`:

```powershell
cd server
..\scripts\run-local.ps1
```

Desktop client:

```powershell
cd desktop-tauri
npm install
npm run tauri dev          # dev
.\scripts\build-client.ps1 # artefak Windows ke dist\
```

Linux: `./scripts/build-client-linux.sh` (hasil di `dist/`: binary, `.deb`, `.rpm`).

Artefak dirilis otomatis lewat GitHub Actions `.github/workflows/windows-client.yml`: jalankan
workflow manual, atau push tag `v*` untuk melampirkan installer ke draft release. Workflow yang sama
membangun binary server Linux `amd64`/`arm64` untuk `NODRIVE_BINARY_URL`.

## Troubleshooting

| Gejala | Sebab / solusi |
| --- | --- |
| Endpoint baru balas `404` | Binary Go lama; restart service setelah upgrade |
| `address already in use` | Port terpakai: `ss -ltnp \| grep 1325` (Linux), `Get-NetTCPConnection -LocalPort 1325` (Windows) |
| Web UI kosong / 404 di `/` | `WEB_DIR` salah atau `index.html` tidak ada |
| Upload besar gagal setelah proxy | `client_max_body_size 0` + `proxy_request_buffering off` di Nginx |
| Login ditolak setelah ganti password | Password state sudah tersimpan; hapus state hanya jika sengaja reset |
| Client desktop menampilkan error lama | Client lama; rebuild/install ulang |
| Server tidak mau start | `journalctl -u nodrive -n 50` (Linux), `%LOCALAPPDATA%\NoDrive` + Task Scheduler (Windows) |
| Restore gagal | Direktori tujuan harus belum ada/kosong; hentikan server dulu |

## Komponen dan dokumen

- `server/` — API dan storage Go tanpa dependency eksternal.
- `web/` — web UI statis tanpa proses build.
- `desktop-tauri/` — desktop client, Tauri 2 + Rust + TypeScript.
- Editing spreadsheet: file `.xlsx` dibuka di editor [GridCraft](https://github.com/storytold/gridcraft)
  yang dibundel di `web/office/gridcraft/` dan menyimpan lewat jalur upload biasa, jadi setiap save
  menjadi versi baru. Ikut dengan web UI, tanpa service tambahan.
- Office editing opsional: Collabora via Docker Compose profile `office`; butuh HTTPS dan hostname
  editor terpisah. Lihat [`setup.md`](setup.md).
- [`setup.md`](setup.md) — instalasi, upgrade, HTTPS, restore.
- [`agents.md`](agents.md), [`design.md`](design.md), [`rules.md`](rules.md), [`api.md`](api.md),
  [`sync.md`](sync.md), [`security.md`](security.md), [`testing.md`](testing.md).
