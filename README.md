# NoDrive

Personal cloud storage single-user dengan web file manager dan desktop Windows
two-way mirror sync.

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
`DATA_DIR`, `STATE_DIR`, `WEB_DIR`, `NODRIVE_PASSWORD`, dan `MAX_UPLOAD_BYTES`.
Secara default tidak ada batas ukuran upload; setel `MAX_UPLOAD_BYTES` ke nilai
positif bila ingin membatasi, dan `0` berarti tanpa batas.
`STATE_DIR` wajib terpisah dari `DATA_DIR` dan menyimpan state, tombstone, share,
serta blob version history. Deployment tanpa interaksi **wajib** memberikan
password acak yang kuat melalui secret environment/file yang tidak masuk source
control.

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
- `desktop/`: client WPF lama.
- `testing.md`: skenario pengujian end-to-end.
