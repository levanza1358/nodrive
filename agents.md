# NoDrive Agents

Dokumentasi ini menjelaskan peran dan tanggung jawab setiap agent/subagent dalam pengembangan project **NoDrive**. Setiap agent memiliki tugas spesifik untuk memastikan pengembangan berjalan efisien dan terstruktur.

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

**Contoh Tugas**:
- Memastikan file manager di web UI mudah digunakan.
- Memvalidasi desain tray icon di desktop app.

---

## **Kolaborasi Antar Agent**
1. **Sisyphus** mendelegasikan tugas ke subagent berdasarkan prioritas.
2. **Metis** dan **Oracle** memberikan masukan untuk desain dan arsitektur.
3. **Sisyphus-Junior** mengimplementasikan fitur berdasarkan spesifikasi.
4. **Momus** meninjau kode dan memberikan feedback.
5. **Librarian** mengelola dokumentasi.
6. **Multimodal-Looker** memastikan UI/UX sesuai standar.

---

## **Cara Menggunakan Agent**
- Gunakan `delegate` untuk mendelegasikan tugas ke subagent.
- Gunakan `task` untuk menjalankan tugas kompleks secara mandiri.
- Pastikan setiap tugas memiliki deskripsi yang jelas dan terukur.

---

## **Kendali Runtime: Server dan Client**

Agent memegang kendali penuh atas siklus build dan runtime lokal. User tidak perlu
menjalankan langkah ini secara manual.

### Aturan wajib setelah setiap perubahan kode

| Bagian yang diubah | Yang harus dilakukan agent |
|---|---|
| `server/**` (Go) | `go build ./...`, `go vet ./...`, `go test ./...`, lalu **restart server** |
| `web/**` (HTML/CSS/JS) | `node --check web/app.js` (cukup reload browser, tanpa restart) |
| `desktop-tauri/src-tauri/**` (Rust) | `cargo build`, `cargo test`, lalu **rebuild client** (`scripts/build-client.ps1`) |
| `desktop-tauri/src/**` (TypeScript) | `npx tsc --noEmit`, `npm run build`, lalu **rebuild client** (`scripts/build-client.ps1`) |

Terakhir, selalu jalankan `scripts/test-local.ps1` sebagai verifikasi menyeluruh.

### Restart server (dipegang agent)

```powershell
# hentikan instance yang sedang berjalan
Get-NetTCPConnection -LocalPort 1325 -State Listen |
  ForEach-Object { Stop-Process -Id $_.OwningProcess -Force }
# jalankan ulang di background
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\run-local.ps1
```

Setelah restart, agent memverifikasi endpoint sebelum melapor, misalnya:

```powershell
curl.exe -s --max-time 15 -o NUL -w "%{http_code}" http://localhost:1325/api/health
curl.exe -s --max-time 15 http://localhost:1325/api/config
```

### Rebuild client desktop (dipegang agent)

```powershell
# build release lengkap + kumpulkan artefak ke satu tempat
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build-client.ps1
```

Skrip ini menghentikan client lama, menjalankan `npm run tauri build`, lalu
menyalin hasilnya ke **satu lokasi tetap: `dist/`** di root repository:

| Artefak | File |
|---|---|
| Executable portable | `dist\NoDrive.exe` |
| Installer NSIS | `dist\NoDrive_0.1.0_x64-setup.exe` |
| Installer MSI | `dist\NoDrive_0.1.0_x64_en-US.msi` |

`dist/` selalu berisi build terbaru saja (dibersihkan setiap build) dan
di-ignore oleh Git. Untuk iterasi cepat saat pengembangan gunakan
`npm run tauri dev` (background); untuk artefak yang dipakai user, selalu
`scripts/build-client.ps1`.

### Prinsip

- **Perubahan Go tidak berlaku sampai server di-restart.** Gejala khas: endpoint
  baru membalas `404` walau kode sudah benar.
- **Perubahan Rust/TypeScript tidak berlaku sampai client di-rebuild.** Gejala
  khas: pesan error lama masih muncul di UI desktop.
- Agent tidak pernah menyatakan pekerjaan selesai sebelum build, test, dan
  verifikasi runtime lulus.
- Kredensial (`.env`, keyring) tidak pernah ditampilkan nilainya; cukup
  disebut nama kuncinya.