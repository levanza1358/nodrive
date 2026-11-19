# NoDrive

Personal cloud storage single-user dengan web file manager dan desktop Windows
two-way mirror sync.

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

## Menjalankan lokal

Prasyarat server: Go 1.22+. Desktop utama memerlukan Node.js, Rust, dan prasyarat Tauri 2 untuk Windows.

```powershell
cd server
..\scripts\run-local.ps1
```

Buka `http://localhost:1325`. Web UI dilayani langsung oleh server Go.

Desktop utama:

```powershell
cd desktop-tauri
npm install
npm run tauri dev
```

Masukkan URL `http://localhost:1325`, folder sync, dan password yang sama.

## Konfigurasi dan keamanan

Konfigurasi server yang didukung: `LISTEN_ADDR` (default `localhost:1325`),
`DATA_DIR`, `STATE_DIR`, `WEB_DIR`, `NODRIVE_PASSWORD`, `MAX_UPLOAD_BYTES`,
`MAX_VERSIONS_PER_FILE`, dan `LOGIN_RATE_LIMIT`.
Secara default tidak ada batas ukuran upload; setel `MAX_UPLOAD_BYTES` ke nilai
positif bila ingin membatasi, dan `0` berarti tanpa batas. Riwayat versi dibatasi
`MAX_VERSIONS_PER_FILE` (default `100` per path) agar disk state tidak penuh;
`0` berarti tanpa batas.
`STATE_DIR` wajib terpisah dari `DATA_DIR` dan menyimpan state, tombstone, share,
serta blob version history. Deployment tanpa interaksi **wajib** memberikan
password acak yang kuat melalui secret environment/file yang tidak masuk source
control. Password pada state yang sudah ada tidak berubah saat nilai env diganti.

Jangan gunakan `AUTH_ENABLED=false` pada deployment: nilai itu menonaktifkan
otorisasi. Lihat [`setup.md`](setup.md) untuk local test dan konfigurasi lengkap.

## Docker lokal / VPS

```bash
cp .env.example .env
# edit password di .env
docker compose up -d --build
```

Compose hanya membuka port ke `127.0.0.1:1325`; publikasikan melalui Nginx HTTPS.
Contoh tersedia di `deploy/nginx.conf.example`. Image memiliki healthcheck lokal.

## Operasi Linux / backup

- Unit systemd hardened: `deploy/nodrive.service`
- Backup aman: `deploy/backup.sh` dan `deploy/backup.ps1`
- Restore ke direktori kosong: `deploy/restore.sh` dan `deploy/restore.ps1`

Hentikan server sebelum backup/restore dan simpan arsip secara terenkripsi serta
off-host. Instruksi instalasi, HTTPS Nginx, ownership, dan verifikasi restore ada
di [`setup.md`](setup.md).

## Komponen

- `server/`: API dan storage Go tanpa dependency eksternal.
- `web/`: web UI statis tanpa proses build.
- `desktop-tauri/`: desktop Windows utama, Tauri 2 + Rust + TypeScript.
- Office editing opsional: Collabora Online via Docker Compose profile `office`; lihat [`setup.md`](setup.md). Requires HTTPS and a dedicated editor hostname.
- `testing.md`: skenario pengujian end-to-end.
