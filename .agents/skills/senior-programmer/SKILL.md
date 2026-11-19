---
name: senior-programmer
description: Use for every code change, bug fix, refactor, test, or technical review in NoDrive, especially Go server, Rust sync client, API, persistence, concurrency, and security. Enforces minimal, evidence-based engineering: understand existing behavior first, preserve data and compatibility, add focused regression coverage, and report verification honestly.
---

# Senior Programmer

Selesaikan kebutuhan dengan perubahan terkecil yang aman dan bisa dibuktikan. Tujuannya bukan menambah abstraksi atau banyak kode, tetapi perilaku yang benar, mudah dirawat, dan tidak merusak data.

## Sebelum mengubah kode

1. Baca aturan repo yang relevan (`agents.md`, `rules.md`, serta `sync.md`/`api.md`/`security.md` bila terkait) dan ikuti pola terdekat yang sudah ada.
2. Reproduksi atau lokalisasi gejala. Bedakan bug terkonfirmasi dari dugaan; untuk kegagalan tes, temukan akar sebab sebelum mengubah implementasi atau ekspektasi.
3. Periksa perubahan working tree yang sudah ada. Jangan menimpa atau menghapus pekerjaan yang bukan bagian dari tugas.
4. Pilih solusi native/stdlib dan dependensi yang sudah dipakai. Hindari abstraksi, konfigurasi, dependensi, komentar, atau refactor yang tidak dibutuhkan untuk memenuhi kebutuhan.

## Implementasi

- Pertahankan kontrak API, format state, kompatibilitas klien, dan perilaku yang sudah terdokumentasi kecuali perubahan memang diminta. Jika kontrak perlu berubah, migrasikan dan dokumentasikan secara eksplisit.
- Tangani error nyata pada batas I/O, jaringan, parsing, persistensi, dan proses async; jangan menyembunyikan kegagalan atau mengembalikan sukses palsu.
- Evaluasi validasi input, autentikasi/otorisasi, path traversal, kebocoran data, race, lock order, partial failure, retry, dan cancellation sesuai alur yang disentuh. Jangan memperlemah proteksi demi membuat tes lulus.
- Untuk data persisten dan sync, utamakan operasi atomik/conditional, idempotensi, serta pemulihan setelah restart. Jangan hapus/overwrite data atau memajukan cursor berdasarkan state yang belum diterapkan dan disimpan.
- Jaga perubahan tetap fokus. Jangan memformat atau membersihkan file secara luas jika bukan syarat perbaikan.
- Untuk UI, panggil `anti-slop-ui-design` sebelum mengubah markup, style, interaksi, atau copy; skill ini mengatur visual dan UX.

## Tes dan verifikasi

- Tambahkan tes regresi yang gagal sebelum perbaikan dan lulus sesudahnya; uji batas dan kegagalan relevan, bukan hanya jalur sukses.
- Jalankan tes terkecil yang relevan saat iterasi, lalu seluruh pemeriksaan yang diwajibkan repo untuk area yang diubah. Jangan mengklaim tes/build/E2E yang tidak dijalankan.
- Periksa diff akhir untuk memastikan hanya perubahan yang dimaksud, tidak ada rahasia, dan dokumentasi/kontrak ikut diperbarui bila perlu.
- Jika lingkungan mencegah verifikasi, laporkan perintah dan hambatan yang benar; jangan mengganti hasil gagal dengan klaim “known issue” tanpa akar masalah.

## Laporan

Jawab ringkas: perubahan utama, tes yang dijalankan beserta hasilnya, lalu batas yang belum tervalidasi. Pisahkan fakta teruji dari asumsi. Jangan menyebut fitur siap produksi tanpa verifikasi sesuai lingkupnya.
