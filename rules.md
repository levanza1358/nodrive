# NoDrive: Rules

Aturan pengembangan, coding style, dan best practice untuk project **NoDrive**. Semua kontributor diharapkan mengikuti aturan ini untuk menjaga konsistensi dan kualitas kode.

---

## **1. Coding Style**

Untuk setiap perubahan atau review kode, ikuti `.agents/skills/senior-programmer/SKILL.md`:
reproduksi masalah, pilih perubahan terkecil yang aman, pertahankan kontrak dan data, tambahkan tes
regresi, lalu laporkan hanya verifikasi yang benar-benar dijalankan. Untuk UI, ikuti juga
`.agents/skills/anti-slop-ui-design/SKILL.md`; jangan menyalin aturan skill ke dokumen ini.

### **1.1. General**
- **Indentasi**: Gunakan **4 spasi** (tidak boleh tab).
- **Line Length**: Maksimal **100 karakter** per baris.
- **Naming Convention**: Gunakan **PascalCase** untuk class, **camelCase** untuk variabel/fungsi, dan **snake_case** untuk file/database.
- **Komentar**: Tulis komentar yang **jelas dan ringkas**. Hindari komentar yang redundan.
- **Error Handling**: Selalu tangani error dengan **tepat** (jangan di-ignore).

### **1.2. Rust (Server)**
- **Format Kode**: Gunakan `cargo fmt`; `cargo clippy` tidak boleh menambah warning baru.
- **Naming**: `snake_case` untuk fungsi/variabel/modul, `CamelCase` untuk tipe, `SCREAMING_SNAKE_CASE` untuk konstanta.
- **Error Handling**: Pakai `Result` dan `?`; jangan `unwrap()` pada jalur request. `unwrap()` hanya boleh pada hal yang sudah terbukti secara tipe (mutex yang tidak pernah poison, header statis).
- **Testing**: Setiap perilaku yang menyentuh kontrak HTTP punya test di `server-rs/tests/`; nama dan cakupannya mengikuti test Go yang diport.
- **Concurrency**: Jangan menahan `std::sync::MutexGuard` melewati `await`; pakai `tokio` untuk IO dan lepas lock sebelum operasi asinkron.

### **1.3. Web UI**
- **Stack**: Gunakan HTML, CSS, dan JavaScript statis; web tidak memiliki proses build.
- **Naming**: Gunakan **camelCase** untuk variabel/fungsi.
- **Styling**: Gunakan stylesheet yang ada; hindari inline styles kecuali diperlukan.
- **API Calls**: Gunakan `fetch`.

---

## **2. Git & Version Control**
### **2.1. Branch Strategy**
- **Main Branch**: `main` (production-ready code).
- **Development Branch**: `dev` (integrasi fitur).
- **Feature Branches**: `feature/{nama-fitur}` (contoh: `feature/sync-engine`).
- **Bugfix Branches**: `fix/{nama-bug}` (contoh: `fix/upload-failed`).

### **2.2. Commit Message**
- Gunakan format **Conventional Commits**:
  ```
  <type>(<scope>): <description>
  ```
  Contoh:
  ```
  feat(server): add file upload endpoint
  fix(desktop): conflict resolution bug
  docs: update README
  ```
- **Type**: `feat`, `fix`, `docs`, `style`, `refactor`, `test`, `chore`.
- **Scope**: Komponen yang diubah (server, desktop, web, dll).

### **2.3. Pull Request (PR)**
- **Deskripsi PR**: Jelaskan perubahan yang dilakukan dan alasan.
- **Review**: Minimal **1 approval** sebelum merge.
- **Testing**: Pastikan semua test lulus sebelum merge.
- **Squash Merge**: Gunakan squash merge untuk menjaga history Git tetap bersih.

---

## **3. Best Practice**
### **3.1. Performance**
- **Server**: Optimasi query database, gunakan caching jika perlu.
- **Desktop**: Hindari blocking UI thread, gunakan background worker.
- **Web UI**: Optimasi gambar, gunakan lazy loading.

### **3.2. Security**
- **Password**: Pertahankan kompatibilitas password storage yang ada; setiap perubahan harus
  memiliki migrasi dan test.
- **Token**: Gunakan token bearer HMAC 24 jam yang diterapkan server; jangan menggantinya tanpa
  migrasi kompatibel.
- **HTTPS**: Wajib untuk deployment remote; HTTP hanya untuk loopback lokal.
- **Input Validation**: Sanitasi semua input (terutama di web UI).

### **3.3. Testing**
- **Unit Test**: Tulis unit test untuk setiap fungsi penting.
- **Integration Test**: Uji interaksi antar komponen.
- **End-to-End Test**: Uji user flow dari awal sampai akhir.

### **3.4. Documentation**
- **Kode**: Tulis komentar untuk fungsi yang kompleks.
- **API**: Dokumentasikan semua endpoint di `api.md`.
- **Setup**: Dokumentasikan cara setup lingkungan di `setup.md`.

---

## **4. Code Review Checklist**
Sebelum merge PR, pastikan:
- [ ] Kode mengikuti coding style yang ditentukan.
- [ ] Tidak ada error atau warning.
- [ ] Semua test lulus.
- [ ] Tidak ada hardcoded secrets (password, token).
- [ ] Kode mudah dibaca dan dipelihara.
- [ ] Dokumentasi diperbarui (jika ada perubahan API atau fitur).

---

## **5. Deployment**
### **5.1. Server**
- Gunakan **Docker** untuk deployment (opsional).
- Pastikan **HTTPS** aktif (Let's Encrypt).
- Monitor log dan performa server.

### **5.2. Desktop App**
- Build artefak Windows melalui `scripts/build-client.ps1` (portable executable, NSIS, dan MSI).
- Uji pada Windows 10 dan 11.
- Pastikan code signing tersedia untuk rilis distribusi.

### **5.3. Web UI**
- Deploy di **Vercel/Netlify** atau sebagai static file di server.
- Pastikan semua API endpoint terhubung dengan benar.

---

## **6. Contribution Guidelines**
### **6.1. How to Contribute**
1. Fork repository NoDrive.
2. Buat branch baru dari `dev`.
3. Tulis kode dan test.
4. Buat PR ke branch `dev`.
5. Tunggu review dan approval.

### **6.2. Reporting Issues**
- Gunakan template issue di GitHub.
- Sertakan langkah reproduksi, log error, dan screenshot (jika ada).

### **6.3. Community**
- Diskusi di **GitHub Discussions** atau **Discord** (jika ada).
- Hormati semua kontributor dan pengguna.

---

## **7. License**
NoDrive adalah project **open-source** di bawah lisensi **MIT**. Lihat file `LICENSE` untuk detail.