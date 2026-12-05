# NoDrive: migrasi total server Go → Rust

Dokumen ini adalah spesifikasi dan urutan kerja untuk memindahkan `server/` (Go, 5.911 baris
produksi + 3.443 baris test) ke Rust, tanpa mengubah satu pun kontrak yang sudah dipakai klien
desktop, web, atau deployment. `api.md`, `sync.md`, `security.md` tetap menjadi deskripsi perilaku
yang harus dipertahankan; dokumen ini hanya menyebut *bagaimana* dan *dalam urutan apa*.

## Keputusan yang sudah tetap

- **Tidak ada Laravel.** Laravel adalah framework PHP; tidak ada padanannya di Rust dan tidak
  diperlukan di sini. Yang dibutuhkan hanyalah HTTP server, serde untuk JSON, dan beberapa crate
  kecil — semuanya sudah terpasang di mesin ini (lihat *Crate*).
- **Tidak ada framework "batteries-included".** Tidak ada Diesel/SeaORM, tidak ada SQLite. Server
  ini menyimpan metadata di satu `state.json` dan isi file di filesystem; itu tetap dipertahankan
  apa adanya supaya `state.json` dari server Go bisa dibuka Rust tanpa migrasi data.
- **Bukan rewrite dari nol.** Setiap fungsi Go dipindahkan satu per satu dengan perilaku yang sama,
  termasuk kuirknya. Kalau sebuah kuirk ternyata salah, itu diperbaiki di commit terpisah dengan
  test yang gagal dulu — bukan disembunyikan di dalam commit migrasi.
- **Nama biner, env var, dan layout direktori tidak berubah.** `nodrive-server`, `DATA_DIR`,
  `STATE_DIR`, `WEB_DIR`, `LISTEN_ADDR`, `NODRIVE_PASSWORD`, `AUTH_ENABLED`, `COLLABORA_URL`,
  `NODRIVE_PUBLIC_URL`, `LOGIN_RATE_LIMIT`, `MAX_UPLOAD_BYTES`, `MAX_VERSIONS_PER_FILE`. Deployment,
  `deploy/nodrive.service`, `scripts/install.sh`, dan `scripts/verify-*.sh` harus jalan tanpa diubah.

## Kenapa Rust

Alasan yang jujur, bukan selera:

1. **Satu bahasa untuk server dan klien.** `sync.rs` di klien sudah memuat separuh protokol (hash
   blok, baseline, last-writer-wins, `.nodrive-part`). Dengan server di Rust, tipe `fileState`,
   `change`, `blockSession`, dan aturan prekondisi bisa dibagi lewat satu crate bersama, bukan
   ditulis dua kali dalam dua bahasa dan diverifikasi dengan dua test suite yang berbeda.
2. **Tidak ada GC pause pada permintaan besar.** Server memegang `s.mu` (RWMutex) jauh lebih lama
   ketika memarshal `state.json` 8 MB sambil menunggu GC. Rust memindahkan biaya itu ke `Drop`.
3. **Satu toolchain untuk build.** Hari ini rilis butuh `go` di runner server dan `cargo` di runner
   klien. Setelah migrasi cukup `cargo`; CI dan prasyarat VPS menyusut.
4. **Keamanan memori pada parser.** `preview.go` dan `content.go` membuka ZIP/DOCX/XLSX/ODF/PDF dari
   input pengguna. Rust memberi batas bawah yang lebih tinggi untuk kelas bug ini.

Yang **bukan** alasan: performa throughput (Go sudah cukup), atau "Rust lebih modern".

## Crate (sudah diverifikasi bisa di-fetch dan di-build di mesin ini)

| Kebutuhan | Crate | Versi terkunci | Menggantikan |
|---|---|---|---|
| HTTP server | `axum` (+ `tower-http` `fs`, `set-header`) | 0.8.9 / 0.6.11 | `net/http`, `http.ServeMux`, `http.ServeFile` |
| Runtime async | `tokio` (`full`) | 1.54.1 | goroutine |
| JSON | `serde`, `serde_json` | 1.0.229 / 1.0.154 | `encoding/json` |
| SHA-256 | `sha2` | 0.10.9 | `crypto/sha256` |
| HMAC (token bearer) | `hmac` | 0.12.1 | `crypto/hmac` |
| Perbandingan waktu-konstan | `subtle` | 2.6.1 | `crypto/subtle` |
| Base64 | `base64` | 0.22.1 | `encoding/base64` |
| Waktu | `chrono` | 0.4.45 | `time` |
| Hex | `hex` | 0.4.3 | `encoding/hex` |
| ZIP (docx/xlsx/preview/zip-download) | `zip` | 2.6.1 | `archive/zip` |
| Inflate (stream PDF) | `flate2` | 1.1.11 | `compress/zlib` |
| XML (docx/odf/WOPI discovery) | `quick-xml` | 0.37.5 | `encoding/xml` |
| Acak (secret, token sesi) | `rand` | 0.8.8 | `crypto/rand` |
| Klien HTTP keluar (Collabora, Craft) | `reqwest` (`blocking`, `json`, `rustls-tls`) | 0.12.28 | `net/http.Client` |
| URL | `url` | 2 | `net/url` |

Catatan penting:

- **`multipart` 0.18 jangan dipakai.** Ia menarik `buf_redux`/`typemap` yang ditandai *future
  incompatible*. Pakai `axum`'s `multipart` feature (di atas `multer`), yang sudah ikut `axum`.
- **`reqwest` blocking** dipakai untuk panggilan keluar yang jarang (discovery Collabora, unduh
  paket Craft), dijalankan lewat `tokio::task::spawn_blocking`. Jangan menyusun dua runtime.
- **`rustls`, bukan OpenSSL**, supaya tidak ada `openssl-devel` di prasyarat Fedora (yang sekarang
  ada di `agents.md` hanya karena Tauri).

## Layout hasil migrasi

```
server-rs/
  Cargo.toml            # [[bin]] name = "nodrive-server"
  src/
    main.rs             # baca env, buat AppState, bind, graceful shutdown
    routes.rs           # tabel rute (padanan routes() di main.go)
    http/
      mod.rs            # middleware: headers, cors, auth, asset versioning, static cache
      errors.rs         # errorJSON / preconditionErrorJSON / writeJSON
    state.rs            # Metadata, FileState, DirectoryState, Change, load/save atomik
    paths.rs            # cleanPath, safePath, canonical, caseCollision, recase
    case.rs             # collapseCaseDuplicates, mergeCase*, pruneCaseDuplicates
    auth.rs             # passwordHash/verifyPassword (pbkdf2-sha256), token, rate limit
    v1.rs               # v1File, v1Rename, v1Folder, changes, manifest, meta
    uploads.rs          # resumableUpload, cleanupUploads
    blocks.rs           # delta upload: sesi, blockstore, commit
    files.rs            # list, upload (multipart), download, downloadZip, delete, batchDelete
    recycle.rs          # recycle, restoreSubtree, purgeSubtree, migrateTrash
    versions.rs         # archive, prune, restore
    search.rs           # search (nama + konten), index cache
    content.rs          # extractSearchText, pdfText
    preview.rs          # docx/pptx/odt/odp/xlsx/ods → JSON
    starred.rs          # starred, recent
    comments.rs         # comments, resolve, delete
    shares.rs           # shares, publicShare, password
    events.rs           # SSE hub
    office.rs           # WOPI + Collabora discovery
    craft.rs            # katalog, install/uninstall, serving /office/<app>/
    stats.rs            # storageStats, activity, security
    integrity.rs        # reconcileDisk, pruneTombstones, pruneMeta, registerMissingDirs
    password_store.rs   # STATE_DIR/password (format sama)
  tests/                # 105 test padanan, nama sama dengan versi Go
```

`web/` **tidak disentuh**. `desktop-tauri/` hanya menyentuh `Cargo.toml` kalau crate bersama jadi
dipakai; kalau tidak, nol perubahan.

## Kontrak yang harus identik

Ini daftar yang tidak boleh bergeser sedikit pun. Semuanya sudah tertulis di `api.md` dan
`sync.md`; di sini diulang sebagai *acceptance checklist*.

### Data di disk

- `STATE_DIR/state.json`: nama field JSON sama persis (`secret`, `next_change_id`, `changes`,
  `files`, `directories`, `versions`, `shares`, `starred`, `comments`, `login_rate_limit`), dengan
  `omitempty` yang sama. **`state.json` yang ditulis server Go harus bisa dibaca server Rust dan
  sebaliknya, bolak-balik, tanpa kehilangan field.** Ini test pertama yang harus lulus.
- Marshal harus **kompak** (tanpa indentasi), ditulis ke `state.json.tmp` lalu `rename`.
- `STATE_DIR/versions/<version>-<hash>`, `STATE_DIR/uploads/<id>.json|.data`,
  `STATE_DIR/blocks/<id>.json`, `STATE_DIR/blockstore/<sha256>`, `STATE_DIR/index/<hex>` — nama file
  sama, sehingga cache lama tetap terpakai.
- Password login: `STATE_DIR/password` berisi `pbkdf2-sha256$<iter>$<salt-b64-raw>$<hash-b64-raw>`
  (iterasi 100000) atau bentuk lama `<hex(sha256(password))>`. **Verify harus menerima keduanya**;
  hash baru selalu pbkdf2.
- Password share: `pbkdf2-sha256$<hash-b64-std>` dengan salt di `password_salt`, ditambah jalur lama
  `hex(sha256(salt + "\x00" + password))`.
- Token bearer: `base64url("nodrive") + "." + exp_unix + "." + base64url(hmac_sha256(secret, head.body))`,
  berlaku 24 jam, `secret` dari `state.json`.

Satu beda yang sudah diukur dan **diterima**: Go menulis waktu sebagai RFC3339Nano dengan trailing
zero dibuang (`…:50.5Z`, `…:50.582193485Z`), sedangkan `chrono` membulatkan digit pecahan ke grup 3,
6, atau 9 (`…:50.500Z`, `…:50.582193485Z`). Artinya nilai waktunya sama tetapi string-nya bisa beda
satu karakter nol punggung. Tidak ada klien yang membandingkan timestamp sebagai string — semuanya
mem-parse lalu membandingkan `DateTime`. Uji diferensial menormalisasi digit pecahan; uji
kompatibilitas `state.json` membandingkan **nilai** waktu, bukan byte-nya.

### HTTP

- Kode status dan nama error sama: `invalid_path`, `invalid_json`, `not_found`,
  `precondition_required` (428), `upload_too_large` (413), `blocks_missing` (409, dengan `missing`),
  `hash_mismatch`, `block_mismatch`, `invalid_blocks`, `too_many_starred`, `too_many_comments`,
  `comment_too_long`, `invalid_body`, `rate_limited`, `too_many_streams`, `unauthorized`.
- Bentuk error `{"error","message","code"}`.
- Header: `ETag: "VERSION"` (dengan tanda kutip), `Cache-Control: no-cache` pada semua download,
  `public, max-age=31536000, immutable` hanya untuk aset editor ber-hash, `X-Frame-Options`,
  `Referrer-Policy`, dan CSP yang string-nya **persis** sama (termasuk hash
  `sha256-4CSI9ceHsCVvXWdqHyWKwhX4BMK4HWAukkhiSB4WQvk=`).
- `Range` dan `If-Range` pada download tetap didukung (`Accept-Ranges: bytes`), sama seperti
  `http.ServeFile`. Ini yang dipakai klien untuk melanjutkan unduhan `.nodrive-part`.
- `If-None-Match` pada `GET /v1/files/{path}` → 304.
- SSE `/api/v1/events`: `event: change`, `data: <id>`, `: keepalive` tiap 20 s, batas 8 stream.
- `index.html` ditulis ulang per request: `/app.js` dan `/styles.css` mendapat `?v=<sha256[:12]>`.
- `/api/files/list` menggabungkan state + isi disk dan membuang duplikat case-insensitive.
- `404` untuk share yang invalid/expired/habis/password salah/file terhapus — semuanya sama.

### Perilaku yang mudah hilang

Ini bagian yang paling sering rusak saat port. Setiap baris punya test yang sudah ada di Go dan wajib
dipindahkan dengan nama yang sama.

1. **Case funneling.** `PUT "/v1/files/REPORT.txt"` ke path tersimpan `report.txt` harus mendarat di
   ejaan tersimpan dan membalas `path` tersimpan. `DELETE` menerima case apa pun.
2. **Case-only rename** memindahkan key state, riwayat versi, anak-anak, dan file di disk bersamaan;
   tujuan yang sudah dipakai dengan ejaan berbeda → `412`.
3. **Startup case repair:** gabungkan direktori duplikat, buang file duplikat identik, pertahankan
   duplikat yang isinya berbeda, dan pilih ejaan disk saat menggabungkan tombstone.
4. **Tombstone pruning** hanya membuang baris yang tidak diumumkan change log, tidak punya blob,
   bukan recycle, dan lebih tua dari 24 jam — dan tidak membuang folder yang fisiknya masih ada.
5. **`reconcileDisk`** mengembalikan file dari blob versi; kalau isinya tidak ada di mana pun, baris
   menjadi tombstone.
6. **`batchDelete`** memvalidasi *semua* path sebelum satu pun diubah, dan rollback mengembalikan
   item pertama yang sempat diarsipkan (bukan seluruh daftar).
7. **Folder delete** memberi recycle eksplisit hanya pada folder; anak-anaknya implisit, sehingga
   Trash menampilkan satu baris.
8. **Purge** menghapus arsip subtree, komentar, dan entri index sekaligus.
9. **Upload parent directory** mendaftarkan direktori induk dengan versi sendiri.
10. **`registerMissingDirectories`** memberi entri direktori pada folder yang punya file hidup,
    syarat agar `DELETE /v1/folders` punya `If-Match`.
11. **Cursor:** `truncated` benar untuk cursor yang terlalu tua, log kosong, dan cursor di depan
    server; `oldest_change_id` ikut dilaporkan.
12. **Versi terbatas** membuang entri tertua beserta blob-nya, kecuali blob yang menjadi satu-satunya
    salinan file hidup.
13. **Path guard:** `..`, backslash, path absolut, symlink (baik yang ada maupun di tengah jalan),
    dan nama berawalan `.nodrive` ditolak.
14. **Rate limit login** hanya untuk alamat remote; loopback bebas; `X-Forwarded-For` dibaca dari
    entri **terakhir**.
15. **Delta upload** membalas `missing` yang benar, menolak daftar blok yang panjangnya salah,
    menolak blok yang hash-nya tidak cocok, dan commit yang sudah selesai tidak bisa diulang.
16. **Activity/`pruneMeta`** memotong change log pada 5000 entri.

## Rencana kerja

Delapan fase. Setiap fase berakhir dengan `cargo test` hijau dan **satu commit yang bisa dibangun**;
tidak ada fase yang meninggalkan repository dalam keadaan tidak bisa dilayani.

### Fase 0 — Kerangka dan bukti kompatibilitas (½ hari)

1. `server-rs/` dibuat, `[[bin]] name = "nodrive-server"`, `cargo build --release` hijau.
2. `State` load/save diporting **lebih dulu**, tanpa HTTP. Test: baca `state.json` hasil server Go
   (fixture yang diambil dari produksi dengan path diacak), marshal ulang, bandingkan dengan
   `serde_json` kanonik. Test dua arah dengan file yang ditulis Rust lalu dibaca Go (jalankan lewat
   container `golang:1.22`, atau simpan fixture hasil Go).
3. Gate: `cargo test` lulus; tidak ada field yang hilang atau berubah tipe.

### Fase 1 — HTTP inti dan auth (1 hari)

`main.rs`, `routes.rs`, `http/`, `paths.rs`, `auth.rs`, `versions.rs` (arsip saja), `v1.rs` untuk
`meta`/`manifest`/`changes`/`files`. Endpoint yang hidup di akhir fase:
`/api/health`, `/api/config`, `/api/login`, `/api/password`, `/api/v1/meta`, `/api/v1/manifest`,
`/api/v1/changes`, `/api/v1/files/**` (GET/PUT/DELETE), `/api/security`.

Gate: 20 test pertama padanan (test Go 16–46) hijau; `curl` manual ke semua endpoint di atas
menghasilkan body dan header yang sama dengan server Go pada dataset kecil.

### Fase 2 — Web file API (1 hari)

`files.rs` (list, multipart upload, download dengan Range, downloadZip, delete, batchDelete),
`recycle.rs`, `versions.rs` lengkap, `stats.rs`.

Gate: test 44–67 hijau. `scripts/verify-trash-folder.ps1`, `verify-stale-delete.ps1`,
`verify-case-delete.ps1`, `verify-case-sync.ps1`, `verify-case-merge.ps1` jalan terhadap biner Rust
dan mencetak `VERIFY_OK`.

### Fase 3 — Upload besar, search, preview (1½ hari)

`uploads.rs` (resumable), `blocks.rs` (delta), `search.rs`, `content.rs`, `preview.rs`.

Gate: test 4–6, 10–15, 61–63, 66–67 hijau. Uji langsung: file 9 MiB → `missing:[0,1,2]`, edit 1 MiB
→ `missing:[2]`, identik → `[]`.

### Fase 4 — Fitur server-state (½ hari)

`starred.rs`, `comments.rs`, `shares.rs`, `events.rs`.

Gate: test 1–3, 81, 99–105 hijau. SSE diuji dengan dua klien paralel dan satunya memutus koneksi.

### Fase 5 — Integrasi eksternal (1 hari)

`office.rs` (WOPI + discovery, dengan `reqwest` blocking di `spawn_blocking`), `craft.rs`
(katalog, verifikasi SHA-256, ekstrak, serve `/office/<app>/`).

Gate: test 7–9, 34–39 hijau. Install GridCraft nyata dari upstream dan buka lewat web.

### Fase 6 — Integritas dan pembersihan berkala (½ hari)

`integrity.rs`, pekerjaan per jam (`cleanupUploads`, `cleanupBlocks`, `cleanupIndex`), purge trash
saat start.

Gate: test 75–80, 91–98 hijau, ditambah uji restart: matikan server, hapus satu file dari disk,
hidupkan lagi, file kembali dari blob; hapus juga blob-nya, baris menjadi tombstone.

### Fase 7 — Penerapan dan rilis (½ hari)

1. `nodrive-server` versi Rust masuk `dist/`, nama artefak tetap `nodrive-server-linux-amd64`.
2. `deploy/nodrive.service` membaca `Environment=...` yang sama; **tidak ada perubahan unit file**.
3. `scripts/verify-two-way-sync.sh` (14 pemeriksaan) dengan `SERVER_BIN` = biner Rust.
4. Deploy ke VPS: `install` biner baru, `systemctl restart nodrive`, cek `/api/config` melaporkan
   versi baru dan `auth_enabled: true`.
5. Rilis Forgejo dengan 7 aset seperti biasa.

## Verifikasi migrasi: cara membuktikan tanpa menebak

Tiga lapis, dan semuanya dijalankan sebelum `server/` dihapus:

1. **Test paritas.** 105 test Go dipindahkan dengan nama yang sama. Rasio yang diterima: 105/105
   hijau. Test yang tidak bisa diporting (mis. yang memanggil fungsi internal Go) diganti test HTTP
   dengan cakupan yang sama, dan alasannya ditulis di komentar test tersebut.
2. **Uji diferensial.** Skrip menjalankan server Go di port A dengan `DATA_DIR`/`STATE_DIR`
   sementara, server Rust di port B dengan salinan direktori yang identik, lalu mengirim urutan
   request yang sama ke keduanya (login, PUT, GET, manifest, changes, rename, delete, restore,
   upload sesi, blok, komentar, share, SSE) dan membandingkan **status + header + body**, dengan
   normalisasi hanya pada field waktu (`modified_at`, `created_at`, `timestamp`) dan nilai acak
   (token, id sesi). Skrip ini tinggal di `scripts/verify-rust-parity.sh` dan mencetak
   `PARITY_OK`. Uji ini yang menjadi bukti utama bahwa "100% sama" bukan klaim.
3. **Produksi.** Server Rust dijalankan **berdampingan** dulu: port berbeda, salinan data, dipakai
   satu klien desktop sekali jalan penuh. Setelah itu baru ditukar.

Urutan penghentian Go: `server/` **tidak dihapus** sampai lapis 1–3 lulus dan rilis Rust dipakai
minimal satu siklus. Setelah itu `server/` dihapus dalam satu commit khusus bersama
`scripts/test-local.ps1`, `agents.md`, `testing.md`, dan `setup.md`, sehingga riwayat tetap jelas.

## Perubahan pendukung yang wajib, bukan opsional

| File | Perubahan |
|---|---|
| `scripts/test-local.ps1` | langkah 1 `go test` → `cargo test --manifest-path server-rs/Cargo.toml` |
| `scripts/install.sh` | jalur build sumber memakai `cargo build --release` |
| `.github/workflows/windows-client.yml` | job `server-linux` memakai `cargo` + `rustup target add` untuk `x86_64`/`aarch64` |
| `deploy/nodrive.service` | tidak berubah (nama biner dan env tetap) |
| `agents.md` | tabel kendali build: `server-rs/**` → `cargo build`, `cargo test` |
| `testing.md` | daftar gate mengganti perintah Go |
| `design.md`, `setup.md`, `README*.md` | "Go standard-library server" → "Rust server", prasyarat `go` dihapus |
| `rules.md` | bagian 1.2 "Go (Server)" → "Rust (Server)" |
| `sync.md`, `api.md`, `security.md` | **tidak berubah** — kontraknya tetap |

## Risiko dan penanganannya

| Risiko | Kenapa berbahaya | Penanganan |
|---|---|---|
| `state.json` tidak kompatibel | Server baru tidak bisa membaca data pengguna | Fase 0, sebelum satu baris HTTP ditulis; uji bolak-balik |
| Token lama ditolak | Semua klien ter-logout paksa saat upgrade | Uji token yang dibuat Go diterima Rust, dan sebaliknya |
| Password lama tidak terverifikasi | Pengguna terkunci dari datanya sendiri | Uji kedua format hash; test yang sudah ada dipertahankan |
| `Range`/resume rusak | Unduhan besar mengulang dari nol atau `.nodrive-part` korup | Uji `Range` dan `If-Range` eksplisit; `verify-two-way-sync.sh` |
| CSP/asset hashing bergeser | Web UI berhenti memuat skrip | Bandingkan header byte-per-byte di uji diferensial |
| Case-insensitivity hilang | Dua nama berbeda-ejaan muncul di klien Windows | 6 test startup case repair diporting apa adanya |
| Pembersihan per jam memegang lock | Upload menggantung tiap jam | Kumpulkan hasil di bawah lock, hapus file di luar lock (sudah jadi pola di Go) |
| `reqwest` blocking memblokir executor | Server diam saat Collabora lambat | Semua panggilan keluar lewat `spawn_blocking` dengan timeout |

## Non-goals

- Mengubah protokol sync, format data, atau API.
- Mengganti `state.json` dengan database.
- Multi-user, RBAC, atau audit log.
- Menulis ulang `web/` atau klien desktop.
- Membuat crate bersama server↔klien di fase ini. Itu manfaat jangka panjang dari keputusan Rust,
  tetapi dilakukan **setelah** paritas terbukti, sebagai pekerjaan terpisah dengan test sendiri.

## Definisi selesai

1. `cargo test` di `server-rs/` hijau, 105 test padanan.
2. `scripts/verify-rust-parity.sh` mencetak `PARITY_OK`.
3. `scripts/verify-two-way-sync.sh` mencetak `VERIFY_OK` dengan biner Rust.
4. Server Rust melayani VPS `nodrive.miraya.my.id` dan `/api/config` melaporkan versi rilis baru
   dengan `auth_enabled: true`.
5. `state.json` dari server Go sebelumnya dipakai apa adanya tanpa migrasi.
6. Rilis Forgejo berisi biner Linux amd64 dan arm64 dari Rust, plus klien yang sama.
7. Baru setelah itu `server/` (Go) dihapus, beserta semua penyebutan `go` di skrip dan dokumen.
