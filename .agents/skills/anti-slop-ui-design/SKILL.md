---
name: anti-slop-ui-design
description: Use when writing, changing, or reviewing any UI code in this repository — web/ (HTML/CSS/JS) or desktop-tauri/src/ (TypeScript/CSS). Enforces the NoDrive design system so generated interfaces stay consistent with the existing tokens, components, and accessibility rules instead of drifting into generic AI-generated "slop": invented colors, arbitrary radii, emoji glyphs, stock hero sections, vague marketing copy, reinvented dialogs, and light-only styling. Also use before claiming any UI change is done, because it carries the verification gate.
---

# Anti-Slop UI Design

Tujuan: setiap perubahan UI harus **terlihat seperti sudah ada di repo ini**, bukan seperti template
generik hasil generator. UI yang "slop" bukan soal selera — itu tanda bahwa agent mengarang token,
komponen, dan copy alih-alih membaca yang ada.

## Kapan skill ini dipakai

- Menambah atau mengubah markup/struktur di `web/index.html`, `web/app.js`, `desktop-tauri/src/main.ts`.
- Menambah atau mengubah aturan CSS di `web/styles.css`, `desktop-tauri/src/styles.css`.
- Menambah ikon, dialog, toast, kartu statistik, form, atau status kosong.
- Meninjau (review) perubahan UI sebelum dilaporkan selesai.

## Aturan wajib sebelum menulis satu baris CSS

1. **Baca token dulu.** Jangan mengarang nama variabel. Dua stylesheet punya set token berbeda:
   - `web/styles.css` → `--bg --panel --panel-soft --text --muted --line --accent --accent-hover
     --danger --sidebar --shadow`, dark mode lewat `:root.dark`.
   - `desktop-tauri/src/styles.css` → `--navy --blue --blue-soft --border --muted --success
     --warning --danger --surface --surface-soft --surface-input --text --text-strong --shadow
     --ease --speed`, dark mode lewat `:root[data-theme="dark"]`.
2. **Pakai ulang kelas yang ada** sebelum membuat kelas baru. Inventaris saat ini:
   - Web: `.app .sidebar .dash-* .stats-grid .file-panel .file-row .settings-* .modal .dialog-*
     .toast .alert .empty .pager .bulk-* .upload-* .share-* .conflict-* .activity-* .usage-*`.
   - Desktop: `.app-shell .sidebar .nav .nav-item .page .panel .hero-card .stat-grid .stat-card
     .list-panel .activity-item .modal .modal-backdrop .toast .alert .info-banner .empty-state
     .button .ico .switch .filter-tabs .sidebar-footer`.
3. **Ikon desktop hanya dari `desktop-tauri/src/assets/icons.ts`** (viewBox 16×16, `currentColor`,
   stroke 1.6). SVG inline baru di luar modul = pelanggaran. Web memakai `/icons/*.svg` untuk tipe
   file dan `window.ICONS` untuk glyph tipe; jangan menambah set ketiga.

## Larangan keras (semuanya pernah jadi sumber slop)

| Dilarang | Kenapa | Ganti dengan |
|---|---|---|
| **Menambah** emoji/glyph Unicode sebagai ikon | WebView me-render sebagian jadi tofu; ukuran tidak konsisten | `icon("name")` (desktop) / `/icons/*.svg` atau `window.ICONS` (web) |
| Hex warna baru di luar token | Memecah dark mode dan kontras | `var(--accent)`, `color-mix(in srgb, var(--muted) 40%, transparent)` |
| Hue aksen baru (ungu, teal, pink) | NoDrive punya satu aksen biru | `--accent` (web) / `--blue` (desktop) |
| Gradien selain `.brand-mark` | Gradien di mana-mana = ciri template | Warna solid + `var(--shadow)` |
| Easing/durasi karangan | Animasi jadi tidak konsisten | `var(--ease)`; durasi dari set yang ada: `.15s .18s .2s .25s .3s .4s` |
| `border-radius` nilai baru | Sudah ada 4–21px + 999px; menambah nilai membuat sudut tak sinkron | Kontrol `8px` (web/desktop), kartu `12px`, kartu besar `18px`, pill `999px` |
| `style="..."` inline statis di template | Melewati token & dark mode | Kelas di stylesheet |
| Hero section di halaman alat/kerja | Tool butuh kepadatan, bukan pemasaran | `.page-header` + `.panel` |
| Skeleton shimmer untuk data lokal | Menambah animasi palsu | `.empty` / `.empty-state` yang jujur |
| Copy "Seamlessly", "Effortlessly", "Unleash", "Supercharge", "Lorem" | Bunyi template, bukan produk | Label faktual: "Sync now", "Last sync 2 minutes ago" |
| Dialog/toast baru dari nol | Ada `.modal` + `.modal-backdrop` + `.confirm-field` + `.toast` | Pakai komponen yang ada |
| Font family baru | Satu stack saja: `"Segoe UI Variable", "Segoe UI", system-ui, sans-serif` | Stack yang ada |
| Satu warna untuk kedua tema | Light-only = bug | Selalu uji `:root.dark` / `[data-theme="dark"]` |

**Utang teknis yang sudah ada, jangan ditiru.** `web/app.js` masih memakai emoji di kartu dashboard
(`📄 💾 🗑 🕘 🔗 ☁`), context menu (`↩ ✕ ⇩ → 👁 ✎ ↶`), dan status upload (`✓ ✕`), serta `☾` di
`web/index.html`. Itu sisa lama, bukan pola yang sah: jangan menambah yang baru dan jangan memperluas
pemakaiannya. Kalau menyentuh baris tersebut untuk alasan lain, ganti ke ikon SVG bila tersedia dan
sebutkan di laporan.

**Inline style yang sah** hanya untuk nilai dinamis yang tidak bisa jadi kelas: lebar progress bar
(`style="width:${livePct}%"`) dan `animation-delay` bertingkat. Selain dua pola itu, pindahkan ke
stylesheet.

## Konvensi yang sudah mapan (ikuti, jangan lawan)

- **Tipografi**: body 14px / line-height 1.5. Skala yang dipakai: 10, 11, 12, 13, 14, 15, 18, 19,
  22, 23, 27, 32. Bobot: 600, 650, 700, 800. `letter-spacing` hanya di `.eyebrow` (`.14em`) dan
  heading besar (`-.035em`).
- **Tombol**: web `.primary` = min-height 41px, padding `0 17px`, radius 8px, 12px/700;
  `.secondary` = min-height 40px, padding `0 14px`, 12px/650. Desktop `.button` = min-height 40px,
  radius 8px, 12px/700, varian `.primary .secondary .danger`. Jangan bikin ukuran tombol ketiga.
- **Focus**: `:focus-visible` sudah global — outline 3px `color-mix(in srgb, var(--accent) 28%,
  transparent)`, offset 2px. Jangan menimpa dengan `outline: none` tanpa pengganti.
- **Aksesibilitas**: ikon-only wajib `aria-label`; teks hanya-baca-layar pakai `.sr-only`; kontrol
  state pakai `aria-current` / `aria-pressed`; progress pakai `aria-live="polite"` bila berubah.
- **Motion**: setiap animasi baru harus ikut dimatikan di blok `@media (prefers-reduced-motion:
  reduce)` (`web/styles.css` baris ~377, desktop baris ~259).
- **Responsif**: web punya breakpoint 1120/980/850/760/680; desktop 900. Kalau menambah layout baru,
  pastikan tidak pecah di breakpoint terdekat.
- **Bayangan**: hanya `var(--shadow)`. Jangan menambah `0 20px 60px rgba(...)`.

## Gerbang UX: alur harus benar, bukan hanya tampak rapi

Sebelum mengubah UI, ikuti satu alur pengguna yang terdampak dari pemicu sampai hasilnya. Pastikan aksi mengarah ke item/path yang benar, status yang ditampilkan berasal dari hasil nyata, dan pengguna punya jalan pulih saat gagal. Jangan menambah UI dekoratif untuk menutupi perilaku yang belum berfungsi.

Untuk setiap layar/interaksi yang disentuh, pastikan state yang memang relevan ditangani: loading (tanpa indikator palsu), empty (jelas apa yang kosong dan aksi berikutnya bila ada), error (pesan dan retry/keluar yang masuk akal), serta success (konfirmasi hasil aktual). Jangan menambah state yang tidak mungkin terjadi atau mengubah pesan gagal menjadi sukses.

Verifikasi input dan interaksi keyboard, urutan/tab focus, focus-visible setelah dialog/menu dibuka atau ditutup, nama/role/state ARIA, dan pengumuman status dinamis. Pada perubahan navigasi, tandai item aktif. Jangan mengandalkan warna atau ikon saja untuk menyampaikan status.

## Alur kerja

1. Cari komponen dan alur serupa yang sudah ada, lalu ikuti pola perilaku maupun markup-nya.
2. Tulis markup dengan kelas yang ada; tambahkan CSS hanya untuk gap yang benar-benar belum ada.
3. Uji alur yang berubah dengan mouse dan keyboard; uji light + dark serta lebar ≥1120px dan ~760px untuk web / ≥900px dan jendela sempit yang didukung untuk desktop.
4. Periksa state loading/empty/error/success yang relevan, focus/ARIA, reduced motion, dan responsivitas. Jangan menganggap pemeriksaan sintaks sebagai uji UX.
5. Jalankan gerbang verifikasi di bawah. Jangan melapor selesai sebelum lulus.

## Gerbang verifikasi (wajib)

Repositori ini sudah punya hex dan emoji lama. Karena itu audit dijalankan **pada baris yang kamu
ubah**, bukan seluruh file:

```sh
# Web: sintaks
node --check web/app.js

# Audit hanya baris baru/berubah di working tree
git diff -U0 -- web/styles.css desktop-tauri/src/styles.css \
  | grep '^+' | grep -nE '#[0-9a-fA-F]{3,8}\b'                 # hex baru?
git diff -U0 -- web desktop-tauri/src \
  | grep '^+' | grep -nE '\bstyle="[^"]*"'                      # inline style baru (kecuali width/animation-delay)
git diff -U0 -- web/styles.css desktop-tauri/src/styles.css \
  | grep '^+' | grep -nE 'transition:[^;]*(ease|linear)' | grep -v 'var(--ease)'
git diff -U0 -- web desktop-tauri/src \
  | grep '^+' | grep -nP '[\x{1F300}-\x{1FAFF}\x{2600}-\x{27BF}]'  # emoji baru?

# Kedua stylesheet tetap harus punya blok reduced-motion
grep -c 'prefers-reduced-motion' web/styles.css desktop-tauri/src/styles.css   # ≥1

# Desktop: typecheck + test
cd desktop-tauri && npx tsc --noEmit && npm run build
cargo test --manifest-path src-tauri/Cargo.toml
```

Kalau `node`/`npm` tidak ada di host, jalankan lewat container rootless (lihat `agents.md`
→ *Kendali Runtime*), dan sebutkan itu di laporan. Jangan mengklaim lulus tanpa menjalankannya.

Laporkan hasil grep apa adanya. Temuan lama di luar diff bukan tanggung jawabmu untuk diperbaiki
sekaligus; sebutkan sebagai catatan saja.

## Format laporan review UI

Untuk setiap temuan tulis tiga bagian: **gejala** (kelas/baris), **kenapa slop** (token/konvensi mana
yang dilanggar), **perbaikan minimal** (kelas pengganti). Prioritaskan: P0 rusak/tak bisa dipakai,
P1 melanggar token atau dark mode, P2 inkonsistensi visual, P3 poles.
