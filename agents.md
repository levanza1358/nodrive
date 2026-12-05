# NoDrive Agents

Dokumentasi ini menjelaskan peran dan tanggung jawab setiap agent/subagent dalam pengembangan project **NoDrive**. Setiap agent memiliki tugas spesifik untuk memastikan pengembangan berjalan efisien dan terstruktur.

## Peta dokumen

| File | Isi | Kapan dibaca |
|---|---|---|
| `agents.md` | Peran agent, skill, dan kendali build/runtime | Sebelum mulai tugas apa pun |
| `soul.md` | Visi, misi, prinsip desain produk | Saat mengambil keputusan produk/UX |
| `design.md` | Arsitektur komponen, model storage, protokol sync | Saat mengubah server atau sync engine |
| `rules.md` | Coding style, Git flow, security baseline | Sebelum menulis kode atau commit |
| `api.md` | Kontrak HTTP server | Saat menambah/mengubah endpoint |
| `sync.md` | Detail protokol sync v1 | Saat mengubah `sync.rs` |
| `security.md` | Model ancaman dan hardening | Saat menyentuh auth, share, deploy |
| `parity.md` | Target paritas Google Drive: tabel status, urutan kerja, non-goal | Saat memilih fitur berikutnya |
| `migration-rust.md` | Spesifikasi migrasi total server Go → Rust: crate, layout, kontrak, fase, definisi selesai | Sebelum menyentuh `server-rs/` |
| `testing.md` | Strategi dan perintah test | Sebelum melapor selesai |
| `setup.md`, `deploy/` | Instalasi lokal dan deployment VPS | Saat menyiapkan environment |
| `.agents/skills/` | Skill yang bisa dipanggil agent | Lihat bagian **Skill** |
| `desktop-tauri/README.md` | Prasyarat dan build client Windows/Linux | Saat menyentuh client desktop |

---

## **1. Sisyphus (Primary Agent)**
**Peran**: *Project Orchestrator*
**Tanggung Jawab**:
- Mengelola keseluruhan project, termasuk delegasi tugas ke subagent.
- Memastikan setiap komponen (server, desktop, web) berkembang sesuai roadmap.
- Mengintegrasikan hasil kerja dari semua subagent.
- Mengelola dokumentasi utama (seperti `design.md`, `roadmap.md`).
- Berkomunikasi dengan user untuk klarifikasi kebutuhan.

**Tools yang Digunakan**:
- `todowrite` untuk manajemen tugas.
- `delegate` untuk mendelegasikan tugas ke subagent.
- `edit` dan `write` untuk mengelola file dokumentasi dan kode.

---

## **2. Metis (Planning Consultant)**
**Peran**: *Requirement Analyst & Risk Assessor*
**Tanggung Jawab**:
- Menganalisis kebutuhan user dan menerjemahkannya ke dalam spesifikasi teknis.
- Mengidentifikasi ambiguitas atau risiko dalam desain sistem.
- Memberikan rekomendasi untuk keputusan desain yang kompleks.
- Memastikan roadmap dan milestone realistis dan terukur.

**Contoh Tugas**:
- Menganalisis trade-off antara performa dan keamanan dalam algoritma sync.
- Mengidentifikasi potensi bottleneck dalam arsitektur server.

---

## **3. Momus (Review Subagent)**
**Peran**: *Quality Assurance & Code Reviewer*
**Tanggung Jawab**:
- Meninjau kode dan desain untuk memastikan kualitas, keamanan, dan maintainability.
- Memastikan kode mengikuti best practice dan aturan yang telah ditetapkan di `rules.md`.
- Mengidentifikasi potensi bug atau regresi sebelum implementasi.
- Memberikan feedback konstruktif untuk perbaikan.

**Contoh Tugas**:
- Meninjau implementasi algoritma sync di desktop app.
- Memastikan API server aman dari serangan umum (e.g., SQL injection, XSS).

---

## **4. Oracle (Senior Reasoning Agent)**
**Peran**: *Architecture & Debugging Expert*
**Tanggung Jawab**:
- Memberikan solusi untuk masalah teknis yang kompleks.
- Merancang arsitektur sistem yang scalable dan efisien.
- Membantu debugging masalah yang sulit dipecahkan.
- Memberikan rekomendasi untuk optimasi performa.

**Contoh Tugas**:
- Merancang struktur database untuk metadata file.
- Mengoptimasi algoritma sync untuk file besar.

---

## **5. Sisyphus-Junior (Implementation Subagent)**
**Peran**: *Code Implementer*
**Tanggung Jawab**:
- Mengimplementasikan fitur berdasarkan spesifikasi teknis.
- Menulis kode untuk server, desktop app, dan web UI.
- Memastikan kode yang ditulis sesuai dengan desain dan aturan yang telah ditetapkan.
- Melakukan testing dasar untuk memastikan fungsionalitas.

**Contoh Tugas**:
- Mengimplementasikan endpoint `/api/files/upload` di server.
- Mengembangkan logika sync di desktop app.

---

## **6. Librarian (Research Agent)**
**Peran**: *Documentation & Reference Keeper*
**Tanggung Jawab**:
- Menyusun dan mengelola dokumentasi teknis (e.g., `api.md`, `sync.md`).
- Mencari referensi eksternal (library, tools, best practice) untuk mendukung pengembangan.
- Memastikan dokumentasi selalu up-to-date dengan perkembangan kode.

**Contoh Tugas**:
- Menulis dokumentasi untuk API server.
- Mencari library Go untuk file hashing yang efisien.

---

## **7. Multimodal-Looker (Visual QA Agent)**
**Peran**: *UI/UX & Visual Validator*
**Tanggung Jawab**:
- Memastikan UI/UX web dan desktop app intuitif dan responsif.
- Memvalidasi desain visual (layout, warna, typography) sesuai dengan prinsip desain di `soul.md`.
- Mengidentifikasi masalah aksesibilitas (e.g., kontras warna, ukuran font).
- Menegakkan `anti-slop-ui-design`: menolak hex baru, emoji sebagai ikon, radius/easing karangan,
  hero pemasaran, dan copy template.

**Contoh Tugas**:
- Memastikan file manager di web UI mudah digunakan.
- Memvalidasi desain tray icon di desktop app.
- Menjalankan gerbang verifikasi slop sebelum UI dinyatakan selesai.

---

## **Skill**

Skill adalah instruksi terpaket di `.agents/skills/<nama>/SKILL.md` yang dimuat agent saat tugasnya
cocok. Skill di workspace ini ikut versioned bersama repo, jadi semua agent membacanya.

| Skill | Dipakai saat | Wajib? |
|---|---|---|
| `senior-programmer` | Setiap perubahan/review kode, bug, refactor, tes, API, persistence, security, dan sync | **Wajib** untuk pekerjaan kode |
| `anti-slop-ui-design` | Menulis, mengubah, atau mereview markup, style, interaksi, atau copy UI di `web/` dan `desktop-tauri/src/` | **Wajib** untuk setiap perubahan UI |
| `ponytail` | Semua tugas kode: pilih perubahan terkecil yang benar-benar menyelesaikan tugas; dipakai saat user minta solusi paling sederhana/YAGNI | Disarankan |
| `unslop` | Audit/redesign layar yang terlihat AI-generated (gradient ungu, glow, emoji label, copy teriak); dipakai setelah `anti-slop-ui-design` bila perlu arah desain baru | Opsional |

Aturan pemakaian:

- Untuk setiap perubahan atau review kode, panggil `senior-programmer` sebelum implementasi; ikuti
  langkah reproduksi, minimalisme, perlindungan data, tes regresi, dan pelaporan verifikasinya.
- Kalau tugas menyentuh markup, style, interaksi, atau copy UI, panggil `anti-slop-ui-design`
  **sebelum** menulis kode, selain skill senior programmer.
- Jalankan gerbang masing-masing skill yang relevan dan laporkan hasil apa adanya.
- Menambah skill baru: buat `.agents/skills/<nama>/SKILL.md` dengan frontmatter `name` + `description`
  yang menyebut *kapan* skill dipakai, lalu daftarkan di tabel ini.
- Jangan menduplikasi isi skill ke dalam `rules.md`; `rules.md` tetap aturan gaya umum.
- `unslop` butuh Playwright + Chromium (`npm install -D playwright && npx playwright install chromium`) hanya
  untuk snapshot situs live atau story video; editing kode HTML/CSS tidak butuh keduanya.
- `unslop` dilisensikan CC BY 4.0 — kredit Damir Sokolovsky ([@heydamir](https://x.com/heydamir)) harus tetap ada
  di `SKILL.md` dan turunannya. `ponytail` MIT, sumber `DietrichGebert/ponytail`.

---

## **Kolaborasi Antar Agent**
1. **Sisyphus** mendelegasikan tugas ke subagent berdasarkan prioritas.
2. **Metis** dan **Oracle** memberikan masukan untuk desain dan arsitektur.
3. **Sisyphus-Junior** mengimplementasikan fitur berdasarkan spesifikasi.
4. **Momus** meninjau kode dan memberikan feedback.
5. **Librarian** mengelola dokumentasi.
6. **Multimodal-Looker** memastikan UI/UX sesuai standar dan menegakkan `anti-slop-ui-design`.

---

## **Cara Menggunakan Agent**
- Gunakan `delegate` untuk mendelegasikan tugas ke subagent.
- Gunakan `task` untuk menjalankan tugas kompleks secara mandiri.
- Pastikan setiap tugas memiliki deskripsi yang jelas dan terukur.

---

## **Kendali Runtime: Server dan Client**

Agent memegang kendali penuh atas siklus build dan runtime lokal. User tidak perlu
menjalankan langkah ini secara manual. Perintah di bawah tersedia dalam versi
PowerShell (Windows) dan POSIX (Linux); pilih sesuai host.

### Aturan wajib setelah setiap perubahan kode

| Bagian yang diubah | Windows | Linux |
|---|---|---|
| `server-rs/**` (Rust) | `cargo build`, `cargo test`, restart server | sama |
| `web/**` (HTML/CSS/JS) | `node --check web/app.js` (cukup reload browser) | sama |
| `desktop-tauri/src-tauri/**` (Rust) | `cargo build`, `cargo test`, `scripts/build-client.ps1` | `cargo build`, `cargo test`, `scripts/build-client-linux.sh` |
| `desktop-tauri/src/**` (TypeScript) | `npx tsc --noEmit`, `npm run build`, `scripts/build-client.ps1` | sama, lalu `scripts/build-client-linux.sh` |
| UI apa pun | jalankan skill `anti-slop-ui-design` + gerbangnya | sama |

Terakhir, selalu jalankan verifikasi menyeluruh: `scripts/test-local.ps1` di Windows, atau
`scripts/verify-two-way-sync.sh` (butuh `SERVER_BIN`) untuk putaran sync dua arah di Linux.
Untuk bukti paritas protokol, `scripts/verify-rust-parity.sh` membandingkan balasan biner Rust
dengan biner Go terakhir dan mencetak `PARITY_OK`. Kalau toolchain host tidak lengkap, jalankan
pemeriksaan yang sama lewat container seperti di `testing.md` — jangan mengklaim lulus tanpa
menjalankannya.

### Restart server (dipegang agent)

```powershell
# Windows: hentikan instance yang sedang berjalan
Get-NetTCPConnection -LocalPort 1325 -State Listen |
  ForEach-Object { Stop-Process -Id $_.OwningProcess -Force }
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\run-local.ps1
```

```sh
# Linux
fuser -k 1325/tcp 2>/dev/null
(cd server-rs && cargo run --release) &
```

Setelah restart, agent memverifikasi endpoint sebelum melapor:

```sh
curl -s --max-time 15 -o /dev/null -w '%{http_code}\n' http://localhost:1325/api/health
curl -s --max-time 15 http://localhost:1325/api/config
```

### Rebuild client desktop (dipegang agent)

| Host | Perintah | Artefak |
|---|---|---|
| Windows | `scripts\build-client.ps1` | `dist\NoDrive.exe`, `dist\NoDrive_<version>_x64-setup.exe` |
| Linux | `./scripts/build-client-linux.sh` | `dist/nodrive`, `dist/NoDrive_0.1.0_amd64.deb`, `dist/NoDrive-0.1.0-1.x86_64.rpm` |
| Tanpa host Windows | `gh workflow run windows-client.yml`, lalu `gh run download <id> -n NoDrive-windows` | trio yang sama di `dist/windows-artifact/` |

Keduanya menulis ke **satu lokasi tetap: `dist/`** di root repository, membersihkan hasil lama, dan
`dist/` di-ignore oleh Git. Skrip Linux hanya membangun `deb,rpm` karena AppImage butuh FUSE dan
mengunduh `linuxdeploy` saat build.

Prasyarat Linux (Fedora):

```sh
sudo dnf install cargo gcc gcc-c++ nodejs npm gtk3-devel webkit2gtk4.1-devel \
    libsoup3-devel libayatana-appindicator-gtk3-devel librsvg2-devel openssl-devel
```

Tanpa `sudo`, verifikasi masih bisa dilakukan lewat container rootless:

```sh
podman run --rm -v "$PWD":/src:Z -w /src fedora:41 bash -c \
  'dnf install -y cargo gcc gcc-c++ nodejs npm gtk3-devel webkit2gtk4.1-devel \
   libsoup3-devel libayatana-appindicator-gtk3-devel librsvg2-devel openssl-devel >/dev/null && \
   cd desktop-tauri && npm ci && npm run build && cargo test --manifest-path src-tauri/Cargo.toml'
```

Untuk iterasi cepat saat pengembangan gunakan `npm run tauri dev` (background). Untuk artefak yang
dipakai user, selalu skrip build di atas.

### Prinsip

- **Perubahan Go tidak berlaku sampai server di-restart.** Gejala khas: endpoint
  baru membalas `404` walau kode sudah benar.
- **Perubahan Rust/TypeScript tidak berlaku sampai client di-rebuild.** Gejala
  khas: pesan error lama masih muncul di UI desktop.
- Agent tidak pernah menyatakan pekerjaan selesai sebelum build, test, dan
  verifikasi runtime lulus.
- Agent melaporkan hasil verifikasi apa adanya: kalau sebuah langkah gagal atau
  dilewati (mis. `sudo` tidak tersedia), sebutkan — jangan diklaim lulus.
- Kredensial (`.env`, Credential Manager, file password) tidak pernah ditampilkan
  nilainya; cukup disebut nama kuncinya.