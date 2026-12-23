# WhisperTube

WhisperTube adalah aplikasi desktop local-first untuk mengubah file audio lokal dan video dari platform yang didukung menjadi transkrip menggunakan `yt-dlp`, FFmpeg, dan mesin lokal Whisper/Qwen. Audio serta proses transkripsi tetap berada di perangkat pengguna.

Dokumentasi utama: [README.md](README.md) (English). Dokumentasi Mandarin: [README_CN.md](README_CN.md).

## Pratinjau aplikasi

Lihat antarmuka desktop sebelum [mengunduh WhisperTube](https://github.com/mOdrA40/WhisperTube/releases/latest). Tangkapan layar ini menampilkan aplikasi Windows dalam bahasa Inggris; tata letak dan pilihan yang tersedia dapat berbeda menurut versi, sistem operasi, dan perangkat keras.

**Halaman transkripsi** — periksa tautan video, pilih model, bahasa, dan backend komputasi, lalu mulai transkripsi.

![Halaman transkripsi WhisperTube dengan pratinjau video serta pilihan model, bahasa, dan backend komputasi](docs/screenshots/transcribe.png)

<details>
<summary>Lihat Riwayat dan Pengaturan (4 tangkapan layar)</summary>

**Riwayat** — buka kembali hasil transkripsi tersimpan dan kelola berkasnya.

![Halaman Riwayat WhisperTube dengan hasil transkripsi tersimpan dan tindakan pengelolaan berkas](docs/screenshots/history.png)

**Pengaturan: umum, akses sumber, dan model** — pilih bahasa antarmuka, impor cookies.txt bila diperlukan, dan kelola model Whisper.

![Pengaturan WhisperTube yang menampilkan bahasa antarmuka, berkas cookies opsional, dan model Whisper](docs/screenshots/settings-general.png)

**Pengaturan: mesin komputasi** — tinjau perangkat keras yang terdeteksi, memori, dan komponen CPU/GPU yang terpasang.

![Pengaturan komputasi WhisperTube yang menampilkan GPU terdeteksi, memori, mesin CPU, serta pilihan CUDA dan Vulkan](docs/screenshots/settings-compute.png)

**Pengaturan: penyimpanan, pembaruan, dan data lokal** — tinjau pekerjaan belum selesai, periksa pembaruan, lihat status komponen eksternal, dan reset data aplikasi.

![Pengaturan WhisperTube yang menampilkan pekerjaan belum selesai, pembaruan aplikasi, komponen eksternal, dan reset data](docs/screenshots/settings-storage-updates.png)

</details>

Gunakan **Choose local audio** untuk memilih MP3, WAV, M4A, AAC, FLAC, OGG, Opus, WMA, AIFF, WebM, atau MP4, maksimal 4 GiB / 8 jam. Impor lokal memerlukan FFmpeg serta model dan mesin transkripsi terpasang; tidak memerlukan URL, cookies, yt-dlp, atau runtime JavaScript. File asli tidak dipindahkan atau dihapus. Setelah terputus, pilih kembali file yang sama dan belum berubah untuk menggunakan audio/checkpoint tersimpan.

Impor MP3 lokal dimulai dengan decoding ketat. Untuk kesalahan paket/decoder MP3 yang dikenali, pemeriksaan dan konversi otomatis mencoba ulang dengan batas kegagalan frame decoding FFmpeg sebesar 1%. Format lain, kegagalan akses, pembatalan, dan timeout tidak memicu pemulihan. Pemulihan harus tetap berhasil menghasilkan PCM WAV valid dengan durasi dalam batas. Aplikasi menampilkan peringatan pemulihan dan menyimpannya dalam hasil, history, serta cache retry; bagian rusak dapat terlewat dan timestamp dapat bergeser. Batas 1% mengukur kegagalan decoder, bukan jaminan bahwa 99% rekaman asli utuh. File yang tetap gagal perlu diekspor ulang dari aplikasi perekam.

## Penyedia model

Pilih **OpenAI · Whisper** atau **Alibaba · Qwen** melalui dropdown penyedia; daftar hanya menampilkan model dari penyedia tersebut. Qwen3-ASR-1.7B Q8 berjalan lokal melalui runtime native yang diunduh terpisah, tanpa Python atau kredensial cloud. Timestamp subtitle Qwen mengikuti potongan audio dan berupa perkiraan; gunakan Whisper untuk subtitle yang selaras dengan ucapan. Lihat [setup, perangkat, dan batasan Qwen](docs/TROUBLESHOOTING.md#qwen-installation-cuda-or-subtitle-timing).

## Cakupan saat ini

- Windows 10/11 x64 adalah target development dan testing utama.
- Bahasa antarmuka default adalah English. Bahasa Indonesia dan 中文（普通话） tersedia di Settings.
- Inferensi CPU disertakan dalam setup development.
- NVIDIA CUDA bersifat opsional dan diunduh terpisah supaya setup dasar tetap kecil.
- Aplikasi mendeteksi OS, arsitektur, dan GPU sebelum menawarkan komponen opsional.

Platform yang dicakup antara lain YouTube, TikTok, X/Twitter, Facebook, Instagram, Reddit, Twitch, Vimeo, Dailymotion, Pinterest, LinkedIn, Tumblr, Bilibili, dan VK. Dukungan mengikuti extractor yt-dlp yang terpasang dan dapat berubah saat platform memperbarui sistemnya.

**Unduh video tanpa transkripsi** — Tempel tautan, pilih **Periksa video** lalu **Unduh MP4**, dan pilih nama file baru. Model AI tidak diperlukan. Unduhan membutuhkan trek video dan audio yang dapat digabungkan dalam MP4. Batasnya 8 jam durasi media, 4 GiB per file akhir dan 2 jam waktu unduh. File sementara dapat memakai hingga sekitar 8 GiB di folder tujuan. Unduhan bisa dibatalkan dan tidak ditambahkan ke riwayat transkripsi.

### Downloader

1. Pilih **Downloader** lalu **Satu video** atau **Playlist**. Tempel URL dan pilih MP4 (360p, 480p, 720p, 1080p, 1440p, 2160p/4K) atau MP3 stereo 192 kbps. Resolusi adalah batas tinggi gambar, bukan jaminan kualitas sumber. Jika tidak ada trek di bawah atau tepat pada batas tersebut, item gagal.
2. Pilih **Tambah ke antrean**. Playlist dimuat per 100 entri. Setiap item mempertahankan format saat ditambahkan. Hapus item yang tidak diinginkan dan pilih folder tujuan.
3. Pilih 1–4 **Unduhan bersamaan** (bawaan 2), lalu tekan **Unduh**. Tiap video menampilkan progres, ukuran transfer, kecepatan, dan sisa waktu jika tersedia. Tanda ≈ berarti perkiraan. Ukuran akhir setelah penggabungan atau konversi bisa berbeda.
4. **Jeda antrean** menghentikan semua transfer aktif. Tutup aplikasi kapan saja, lalu buka **Downloader** dan tekan **Lanjutkan**. Antrean berjalan sesuai urutan dan tidak dimulai otomatis. Jika folder tujuan tidak tersedia, pilih folder baru. Untuk item gagal, pilih **Coba lagi** lalu mulai antrean.
5. SQLite lokal menyimpan URL, judul, format, urutan, status, dan folder tujuan. File parsial ada di `download-parts` dalam data aplikasi. yt-dlp memakai kembali byte atau fragmen yang tersedia bila server dan trek mendukungnya. Jika sumber berubah atau menolak permintaan rentang, unduhan bisa dimulai ulang. Konversi MP3 yang terputus diulang dari file sumber yang sudah diunduh.
6. Menghapus item antrean juga menghapus cache parsialnya. **Riwayat unduhan** terpisah dari antrean. Menghapus catatan atau mereset aplikasi tidak menghapus hasil di folder tujuan. Reset menghapus antrean dan cache parsial. Sediakan ruang untuk file sementara di drive aplikasi dan salinan akhir di drive tujuan.

Pengembang Linux dan macOS perlu menjalankan ulang skrip setup runtime untuk mengaktifkan encoder MP3.

Untuk menjaga pemakaian disk dan memori tetap terprediksi, transkripsi dibatasi pada media non-live dan replay live yang sudah selesai dengan durasi pasti maksimal 8 jam. Inferensi berjalan per bagian sekitar lima menit dengan checkpoint tervalidasi untuk melanjutkan pekerjaan yang terputus. Live stream aktif dan siaran mendatang ditolak sebelum download. Batas kualitas dan memori dijelaskan pada bagian melanjutkan transkripsi di bawah.

## Fitur

Jika durasi Instagram Reels atau post video LinkedIn publik tidak tersedia,
**Periksa video** mencoba mengunduh audio sementara tanpa mewajibkan cookies:
maksimal 32 MiB/45 detik, lalu verifikasi audio lokal maksimal 10 detik.
File sementara dibersihkan setelah pemeriksaan. Ini dapat menambah waktu dan
pemakaian bandwidth pemeriksaan; audio diunduh kembali saat transkripsi.
Media dengan durasi yang tetap tidak dapat diverifikasi ditolak dengan pesan
khusus. Pembatasan login, wilayah, dan anti-bot tetap dapat memerlukan cookies.

Installer menyertakan QuickJS-NG dan skrip EJS yt-dlp. Setelah memasang WhisperTube, pengguna bisa langsung menempel tautan YouTube tanpa memasang Node.js, Deno, atau mengatur PATH. Runtime yang sama menangani video YouTube yang disematkan di platform lain yang didukung.

- Tempel URL video yang didukung dan periksa metadata sebelum download.
- Video publik dan video yang memerlukan login melalui import `cookies.txt` format Netscape.
- Tidak meminta email atau password Google dan tidak menyalin cookies ke database aplikasi.
- Akses `cookies.txt` format Netscape dari berbagai keluarga browser.
- Download `bestaudio/best`, normalisasi FFmpeg ke WAV PCM signed 16-bit mono 16 kHz, lalu inferensi lokal whisper.cpp.
- Model: Fast (`base`, ~142 MB), Balanced (`large-v3-turbo-q5_0`, ~547 MB), dan Accurate (`large-v3-q5_0`, ~1,1 GB).
- Verifikasi checksum model, progress, cancel, timestamp, export TXT/SRT/VTT, dan history SQLite lokal.
- Progress model dan download video menampilkan byte yang sudah dipindahkan; download model dapat dibatalkan.
- Saat transkripsi, penggunaan CPU/GPU ditampilkan jika tersedia di platform, dan speed jaringan tampil saat download.
- Notifikasi sistem membedakan transkripsi berhasil, selesai dengan catatan durasi, gagal, dan dibatalkan saat jendela utama tidak aktif, untuk Whisper maupun Qwen. Pembatalan tanpa suara di Windows. Pesan mengikuti bahasa antarmuka tanpa judul video atau isi transkrip. Pengaturan OS atau Jangan Ganggu dapat menahan banner; kegagalan notifikasi tidak mengubah hasil pekerjaan.
- Workspace dapat dibersihkan dari URL, preview, dan transkrip. Riwayat dapat dihapus permanen satuan atau dalam kelompok hingga 100 item.
- Job gagal/dibatalkan menyimpan progres sementara secara otomatis. Coba transkripsi lagi dengan sumber dan pengaturan yang sama untuk melanjutkan bagian yang belum selesai.
- Setelah berhasil, WAV dihapus kecuali opsi `Simpan audio setelah selesai` dinyalakan.

### Melanjutkan transkripsi

Unduhan parsial dipertahankan untuk mekanisme resume yt-dlp jika platform/protokol mendukungnya. Konversi FFmpeg yang terputus diulang dari sumber unduhan; WAV yang sudah selesai dilewati. Inferensi memakai potongan sekitar 5 menit (maksimal 301 detik), dengan batas dekat jeda suara bila tersedia. Hasil setiap potongan disimpan atomik setelah proses berhasil dan JSON tervalidasi. Jika RAM kurang, proses dibatalkan, atau aplikasi ditutup, percobaan berikutnya menggunakan checkpoint yang valid dan mengulang hanya potongan yang terputus.

Checkpoint dicocokkan dengan SHA-256 audio, model, bahasa, backend/device, versi aplikasi, dan versi algoritma. Mengubah pengaturan inferensi memulai transkripsi baru, tetapi audio yang sesuai tetap dapat dipakai ulang. Timestamp digeser ke posisi asli untuk TXT/SRT/VTT dan history. Resume tidak memulihkan state decoder di RAM; model dimuat ulang per potongan, dan hasil di batas potongan dapat berbeda dari transkripsi satu file utuh. Kebutuhan RAM model tetap harus terpenuhi.

Cache berada di storage lokal jobs, masuk kuota 20 GiB, dan dihapus setelah hasil berhasil disimpan. Saat startup, pembersihan job yang sudah committed tetapi terputus dicoba kembali; WAV dipertahankan hanya jika hasil tersimpan menyatakan audio disimpan. Sisa job tanpa history yang berumur minimal 24 jam dibersihkan saat startup. Peringatan penghapusan history tertunda tidak menghentikan pembersihan job lain. File cookies tidak masuk checkpoint. Setelah RAM kembali cukup, klik **Transkripsi** lagi; tidak ada retry otomatis berulang.

## Setup Windows

Pasang Node.js 22+, Rust, serta Visual Studio Build Tools 2022 dengan workload **Desktop development with C++**, MSVC, dan Windows SDK.

Tes regresi Windows juga memerlukan **PowerShell 7+** (`pwsh`) pada `PATH`.
Windows PowerShell 5.1 (`powershell.exe`) tidak memenuhi prasyarat ini karena
skrip maintenance yang diuji memakai opsi encoding PowerShell 7. Pasang dengan:

```powershell
winget install --id Microsoft.PowerShell --source winget
```

Buka terminal baru, periksa `pwsh --version`, lalu jalankan `npm run test:frontend`.
Perintah tes memeriksa prasyarat sebelum Vitest berjalan dan menampilkan petunjuk
instalasi jika runner tidak tersedia; tes tidak dilewati diam-diam.

```powershell
cd D:\Projects\WhisperTube
.\scripts\setup-windows.ps1
.\scripts\run-dev.ps1
```

Jika Vite melaporkan port `1420` sedang dipakai, tutup proses development sebelumnya sebelum menjalankan ulang.

Model diunduh dari panel model di aplikasi dan disimpan di app data user, bukan di source tree.

## Akselerasi GPU

Buka **Settings → Hardware**. Aplikasi hanya menampilkan accelerator yang cocok dengan platform, arsitektur, dan GPU yang terdeteksi:

- Windows x64 + NVIDIA terdeteksi: CUDA dari release whisper.cpp resmi yang dipin.
- macOS: pack Apple Metal yang sesuai.
- Windows/Linux x64 + GPU terdeteksi: pack Vulkan yang sesuai dapat ditawarkan sebagai accelerator alternatif.
- Perangkat CPU-only tidak mendapat tombol download accelerator yang tidak relevan.

Jika ada beberapa GPU, selector compute menampilkan target terpasang seperti
`CUDA · NVIDIA RTX` atau `VULKAN · AMD Radeon (iGPU)`. Mode Auto memprioritaskan
CUDA yang siap pada Windows NVIDIA; target manual dapat memilih device CUDA atau
Vulkan tertentu.

CUDA tidak dibundel dalam setup dasar. Aplikasi mengunduhnya ke app storage user dan memvalidasi SHA-256 sebelum digunakan.

Untuk CUDA khusus development di `src-tauri/runtime-dev/windows`, jalankan
`npm run clean:dev-runtime` jika ingin menghapus runtime developer. Script ini
tidak menyentuh model atau runtime di app data user.

Di macOS atau Linux, jalankan `npm run clean:dev-runtime:unix` untuk menghapus
runtime hasil setup di `src-tauri/runtime/macos` atau `src-tauri/runtime/linux`.
Jalankan ulang script setup platform terkait sebelum development.

## Uninstall dan data lokal

WhisperTube memisahkan file aplikasi terpasang dari data user. Untuk menghapus
model, history, jobs, audio tersimpan, dan runtime yang diunduh di semua OS,
gunakan **Settings → Reset WhisperTube data** sebelum menghapus aplikasi. File
eksternal seperti `cookies.txt` pilihan user dan export di luar storage
WhisperTube tidak ikut dihapus.

- **Windows NSIS setup EXE:** uninstall dari Windows Settings atau `uninstall.exe`
  menyediakan satu checkbox penghapusan data aplikasi. Biarkan kosong untuk
  mempertahankan data saat reinstall, atau centang untuk menghapus hanya data
  yang dikelola WhisperTube di atas. WebView/konfigurasi dan file eksternal
  tetap dipertahankan. Pembaruan aplikasi selalu mempertahankan data pengguna.
- **macOS DMG/app:** memindahkan `.app` ke Trash menghapus aplikasi, tetapi
  tidak menghapus app-local-data. Gunakan reset dari dalam aplikasi jika ingin
  cleanup penuh.
- **Linux AppImage:** menghapus AppImage tidak menghapus app-local-data. Pada
  paket Debian/Ubuntu, menghapus paket juga sengaja mempertahankan data user;
  gunakan reset dari dalam aplikasi untuk cleanup penuh.
- **Mode development:** `npm run tauri:dev` tidak memiliki uninstaller OS.
  Runtime developer dapat dihapus dengan `npm run clean:dev-runtime`.

Lokasi default app-local-data adalah `%LOCALAPPDATA%/app.whispertube.local`
di Windows, `~/Library/Application Support/app.whispertube.local` di macOS,
dan `${XDG_DATA_HOME:-~/.local/share}/app.whispertube.local` di Linux.

## Alur transkripsi

1. Tempel link video yang didukung.
2. Klik **Periksa video**.
3. Pastikan metadata tampil.
4. Download dan pilih model.
5. Biarkan **Backend komputasi** pada **Auto** kecuali membutuhkan backend tertentu.
6. Pilih bahasa transkripsi atau **Deteksi otomatis**.
7. Klik **Mulai transkripsi**.

```text
Video source → yt-dlp → FFmpeg WAV 16 kHz mono → whisper.cpp
       → segments/timestamp → JSON + TXT + SRT + VTT + history
```

## Video yang memerlukan login

Login ke platform terkait terlebih dahulu. Di WhisperTube buka **Pengaturan → Akses sumber**, lalu import file `cookies.txt` format Netscape yang masih baru. Kembali ke halaman Transkripsi dan klik **Periksa video**.

WhisperTube membaca file cookies asli lalu membuat salinan sementara di storage aplikasi untuk `yt-dlp`, yang dapat memperbarui salinannya. Salinan dihapus setelah proses selesai; sisa akibat crash dibersihkan saat startup berikutnya. File asli tidak ditulis ulang. Dukungan video yang memerlukan login dapat berubah ketika platform mengubah extractor, login flow, atau sistem anti-bot.

WhisperTube hanya meneruskan salinan cookies ke proses yt-dlp lokal untuk job yang dipilih. Enkripsi browser dapat membuat ekspor cookies tidak dapat digunakan, jadi jaga file tetap baru dan rahasia.

## Build installer

```powershell
.\scripts\build-windows.ps1
```

Installer berada di sekitar `src-tauri\target\release\bundle\`. `npm run tauri:build` adalah release build penuh: compile Rust mode release, build frontend, bundling runtime, dan membuat installer.

### Batas cache kompilasi

Setelah build release Tauri lewat npm berhasil, skrip membersihkan `build`, `deps`, `incremental`, dan `.fingerprint` di `src-tauri/target/release`. File aplikasi, runtime, installer dan tanda tangan updater di luar direktori cache tetap disimpan. Kompilasi berikutnya bisa lebih lama.

Cache debug diperiksa sebelum dan sesudah `npm run tauri:dev`, serta setelah build Tauri berhasil. Jika total empat direktori cache debug melebihi **2 GiB**, semuanya dibersihkan. Ini batas saat pemeriksaan. Selama kompilasi penggunaan disk bisa lebih besar. Profil dev dan test menonaktifkan simbol debug dan kompilasi inkremental.

- Atur `$env:WHISPERTUBE_DEV_CACHE_MB = "1024"` di PowerShell untuk batas 1 GiB di sesi tersebut. Nilai 0 selalu membersihkan cache saat pemeriksaan.
- `npm run cache:trim` memeriksa batas debug secara manual, misalnya setelah menjalankan Cargo langsung. `npm run clean:build` membersihkan kedua cache tanpa batas ukuran.
- Pembersihan memakai `rustc` 1.89+ dan hanya menyasar direktori lokal standar. Perintah Cargo langsung, direktori target kustom, dan sesi yang dihentikan paksa tidak memiliki pemeriksaan otomatis saat keluar. Jika Cargo sedang memakai cache atau terdeteksi tautan, pembersihan profil tersebut ditolak. Coba lagi setelah Cargo berhenti.

## Pembaruan aplikasi

WhisperTube memiliki updater di dalam aplikasi. Aplikasi memeriksa release bertanda tangan, menampilkan banner jika versi baru tersedia, lalu mengunduh dan memasang updater dari Settings tanpa user membuka GitHub. GitHub Release tetap menjadi tempat distribusi file di belakang layar, bukan backend aplikasi.

Detail konfigurasi key, secret GitHub Actions, dan alur tag release ada di [docs/UPDATER.md](docs/UPDATER.md).

## Build macOS dan Linux dari source

Build macOS/Linux harus dijalankan di host OS masing-masing karena Tauri memakai
WebView dan toolchain native. Repository sekarang menyediakan script bootstrap
dan build native.

### macOS

Pasang Xcode Command Line Tools, Homebrew, Rust, dan Node.js, lalu jalankan dari
root repository:

```bash
xcode-select --install
chmod +x scripts/setup-macos.sh scripts/build-macos.sh
./scripts/setup-macos.sh
./scripts/build-macos.sh
```

Script setup membuat runtime CPU dan Metal secara terpisah. Bundle `.app` dan
`.dmg` berada di `src-tauri/target/release/bundle/`.

### Linux (Ubuntu/Debian)

Pasang dependency Tauri:

```bash
sudo apt-get update
sudo apt-get install libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev libssl-dev libmp3lame-dev libayatana-appindicator3-dev librsvg2-dev patchelf xdg-utils cmake pkg-config git nasm xz-utils
```

Kemudian:

```bash
chmod +x scripts/setup-linux.sh scripts/build-linux.sh
./scripts/setup-linux.sh
./scripts/build-linux.sh
```

Script Linux membangun FFmpeg statik yang dipin serta engine CPU, lalu membuat
bundle Debian dan AppImage di
`src-tauri/target/release/bundle/`. Distro lain membutuhkan padanan dependency
WebKitGTK, compiler, OpenSSL, dan dependensi pengemasan yang setara. Untuk
kompatibilitas glibc, build sebaiknya dilakukan pada base distro tertua yang
ingin didukung.

Workflow opsional `.github/workflows/build-application-bundles.yml` mengulang
build native tersebut di runner Windows, macOS, dan Linux GitHub. Jalankan
manual untuk mendapat artifact sementara, atau push tag aplikasi seperti
`v0.1.0` untuk menerbitkan installer native NSIS, DMG, Debian, dan AppImage
dalam GitHub Release. Artifact updater memiliki signature Tauri terpisah untuk
verifikasi update; Windows belum memiliki Authenticode signing dan macOS memakai
penandatanganan ad-hoc tanpa notarisasi Apple.
Setiap installer memiliki sidecar SHA-256, dan bundle aplikasi menyertakan
license project serta third-party notices.

## Accelerator release untuk maintainer

Workflow `.github/workflows/build-accelerator-packs.yml` membuat pack Metal/Vulkan dari source resmi whisper.cpp. Repository boleh private saat development/CI, tetapi release accelerator harus public sebelum EXE dibagikan karena aplikasi tidak membawa GitHub token.

Setelah release public selesai, sinkronkan checksum ke source lalu build ulang aplikasi:

```powershell
.\scripts\sync-accelerator-hashes.ps1
.\scripts\sync-accelerator-hashes.ps1 -Apply
```

Perintah pertama hanya membaca dan menampilkan hash. Opsi `-Apply` menulis hash ke katalog aplikasi agar tombol download Metal/Vulkan aktif. Review diff dan jangan mengganti asset release setelah EXE dibangun.

Repository dan tag default dibaca dari `src-tauri/src/accelerators.rs`. `-Apply` menolak repository/tag yang berbeda dari katalog; ubah identitas katalog terlebih dahulu saat berpindah release.

## Struktur dan data lokal

- `src/components/`: komponen UI.
- `src/i18n.tsx`: terjemahan English/Indonesia/Mandarin.
- `src/assets/fonts/`: font antarmuka yang dibundel.
- `src/hooks/`: state dan action aplikasi.
- `src/services/`: batas IPC Tauri.
- `src-tauri/src/`: command dan modul domain Rust.

Model, job, export, dan `whispertube.db` disimpan di app-local-data sesuai OS. Penyimpanan job memiliki batas keamanan 20 GiB dan pemakaiannya ditampilkan di Pengaturan.

Di Pengaturan, tinjau job belum selesai dan hapus cache retry tertentu untuk mengosongkan ruang. Penghapusan cache menghilangkan progres retry job tersebut, tetapi mempertahankan model terpasang dan history yang sudah tersimpan.

## Batasan

- CUDA yang dipin saat ini khusus Windows x64 dengan driver NVIDIA terdeteksi.
- Metal/Vulkan memerlukan asset release GitHub publik yang cocok.
- Video yang memerlukan login bergantung pada kompatibilitas versi yt-dlp serta perubahan keamanan browser/platform.
- Belum ada playlist/batch job, speaker diarization, word-level subtitle editing, atau auto-update runtime/model.
- Skrip native dan CI membangun paket macOS dan Linux. macOS memakai penandatanganan ad-hoc. Penandatanganan per platform, notarisasi, dan pengujian lintas distro serta perangkat masih terbatas.
- Bootstrap macOS/Linux membangun FFmpeg statik dari source archive yang dipin; distribusi ke mesin bersih tetap membutuhkan QA dependency dan lisensi per platform.

## Lisensi

Source code WhisperTube berlisensi MIT. Runtime dan font mengikuti lisensi upstream masing-masing; lihat [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
