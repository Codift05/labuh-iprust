# Labuh — catatan pengerjaan

Dokumen ini ditulis **dalam bahasa Indonesia** karena tujuannya satu: supaya kamu
paham apa yang berubah dan kenapa. Kode, komentar, dan nama variabel tetap bahasa
Inggris sesuai aturan di brief. README untuk pengguna umum dikerjakan di M5 dan
akan berbahasa Inggris.

Sumber kebenaran kebutuhan tetap `PRD-Labuh-v1.0-1.pdf`. Dokumen ini hanya
mencatat **jalannya pengerjaan**: keputusan, penyimpangan, dan temuan.

---

## 1. Status per milestone

| Tahap | Hasil | Keadaan |
|---|---|---|
| M0 | `m0-archive.sh` | Script jadi & teruji dengan fixture. **Belum dijalankan ke iPhone**, jadi "semua foto sudah di laptop" masih terbuka |
| M1 | `labuh-spike/` | **Lulus.** Dijalankan ke iPhone asli: 21 subfolder DCIM, 9.632 berkas, 27,7 GiB terbaca lewat AFC |
| M2 | `labuh-core/`, `labuh-cli/` | Jadi & teruji. Impor penuh belum pernah dijalankan |
| M3 | `labuh-gui/` | Jadi & terukur. Dashboard menampilkan data perangkat asli |
| M4 | grid di `labuh-gui/` | Jadi & terukur dengan 6.217 tile nyata dari perangkat |
| M5 | `packaging/`, `Makefile`, `README.md` | Jadi. RPM & PKGBUILD tervalidasi, tata letak pemasangan teruji |
| 0.2.0 | koleksi + pengelompokan bulan | Di luar M0-M5, atas permintaan |

---

## 2. Peta repositori

```
m0-archive.sh            Penyelamatan arsip pakai ifuse + rsync. Tidak ada Rust.
PRD-Labuh-v1.0-1.pdf     Dokumen kebutuhan.
DOKUMENTASI.md           Berkas ini.
README.md                Untuk pengguna. Bahasa Inggris.
Makefile                 Build + tata letak pemasangan. Dipakai bersama oleh
                         rpm dan PKGBUILD supaya keduanya tidak bisa berbeda.
packaging/
  labuh.desktop          Entri menu aplikasi.
  labuh.svg              Ikon: jangkar, monokrom.
  labuh.spec             Paket Fedora (rpm).
  PKGBUILD               Paket Arch.

labuh-spike/             M1. Gerbang proyek. Sengaja di luar workspace
                         karena ia barang buangan.

labuh-core/src/
  error.rs               Tipe galat. Tiap varian punya next_step().
  source.rs              Trait FileSource + LocalDirSource (fixture).
  device.rs              AFC, lockdownd, baterai. Satu-satunya yang kenal iPhone.
  manifest.rs            SQLite. Seluruh logika inkremental ada di sini.
  media.rs               Dekode HEIC sekali, tulis JPEG + thumbnail.
  thumbs.rs              Thumbnail multi-format + cache disk.
  importer.rs            Pipeline impor.
  testutil.rs            Direktori sementara untuk test (hanya cfg(test)).

labuh-cli/src/main.rs    Perintah info / scan / import / verify / status.

labuh-gui/src/
  main.rs                Titik masuk, kait pengukuran.
  app.rs                 Tata letak jendela, dashboard.
  grid.rs                Grid foto tervirtualisasi.
  worker.rs              Thread perangkat. UI tidak pernah menyentuh iPhone.
```

---

## 3. Perubahan dari rencana di PRD

Ini bagian yang paling perlu kamu baca. Setiap butir adalah keputusan yang
menyimpang dari dokumen asli, beserta alasannya.

### 3.1 Gerbang M1 ternyata lulus, rencana cadangan ifuse tidak dipakai

PRD menandai "dukungan AFC pada crate `idevice` belum matang" sebagai risiko
tertinggi, dengan jalur cadangan ifuse. Risiko itu **tidak terjadi**. AFC bekerja,
dan lebih dari sekadar bekerja: ia menyediakan `open()` + `read_n()` yang benar
benar streaming, jadi aturan "jangan pernah memuat satu berkas penuh ke memori"
bisa dipenuhi secara harfiah.

### 3.2 Trait sumber berkas berbentuk *push*, bukan *pull*

Rancangan awal saya mengembalikan sebuah reader (`open() -> impl Read`). Diganti
menjadi `copy_to(path, sink)`. Dua alasan, dan yang kedua lebih penting:

1. Mustahil tidak sengaja menampung satu berkas penuh di memori.
2. AFC **tidak** menutup file descriptor saat objeknya di-drop — hanya saat sesi
   berakhir. Dengan bentuk pull, impor 9.632 berkas akan menghabiskan FD di sisi
   perangkat. Bentuk push membuat setiap `open` punya `close` yang pasti.

### 3.3 SQLite ditautkan secara bundled

`rusqlite` dipakai dengan fitur `bundled`. Menautkan ke `libsqlite3` sistem akan
menambah **dependensi sistem kedua**, sementara brief mengizinkan tepat satu
(libheif). Konsekuensinya: butuh compiler C saat build. Nol dependensi runtime
tambahan.

### 3.4 Renderer egui dipaksa ke `glow`, bukan `wgpu`

Default eframe 0.38 sekarang `wgpu`. Itu menarik pohon dependensi jauh lebih
besar dan waktu mulainya lebih lambat — dua hal yang langsung menabrak anggaran
25 MB dan 300 ms. Dipaksa ke `glow`.

### 3.5 Anggaran "RAM idle < 80 MB" tidak bisa dipenuhi apa adanya

Terukur 146 MB RSS. Diselidiki, bukan didiamkan:

```
RSS total                   146 MB
Anonymous (memori Labuh)     38 MB
libLLVM.so (gallium Mesa)    57 MB
libnvidia-*                  27 MB
libgallium                   13 MB
```

Bukti penentunya: **`glxgears`**, demo roda berputar ~300 baris C, duduk di
**110 MB RSS** di mesin yang sama. Artinya lantai driver grafis di laptopmu
sekitar 76–100 MB, dan 80 MB berada **di bawah lantai itu** untuk GUI
berakselerasi apa pun — egui, GTK, Qt, atau program C sepele. Seluruh aplikasi
Labuh hanya menambah ~4 MB memori miliknya sendiri di atas glxgears.

Dicoba dan tidak membantu: memaksa vendor EGL ke nvidia, memaksa backend wayland,
memaksa backend x11.

**Asumsi yang sedang dipakai:** anggaran diukur sebagai *memori milik aplikasi*
(anonymous), bukan RSS mentah. Dengan definisi itu Labuh lolos dengan lapang.
Kalau kamu tidak setuju, ini yang perlu dibatalkan.

### 3.6 Thumbnail butuh dekoder PNG dan JPEG, bukan cuma HEIC

Rencana awal mengasumsikan pustaka foto iPhone berisi HEIC. Setelah memindai
perangkatmu, kenyataannya lain:

| Jenis | Jumlah |
|---|---|
| .jpg | 3.805 |
| .aae | 3.406 |
| .png | 1.608 |
| .mov | 676 |
| .mp4 | 62 |
| **.heic** | **57** |

Pustakamu didominasi JPG dan PNG — screenshot dan unduhan, bukan foto kamera.
Kalau grid hanya mendukung HEIC, 99% tile-nya kosong. Karena itu `zune-jpeg` dan
`png` ditambahkan.

Ini juga menjawab kejanggalan **"hanya 2 pasangan Live Photo"**: Live Photo butuh
pasangan gambar+video bernama sama, dan hanya ada 57 HEIC yang bisa berpasangan.
Deteksinya bekerja; pustakamu saja yang bentuknya lain.

### 3.7 Berkas `.AAE` tidak ditampilkan sebagai tile

3.406 berkas `.AAE` adalah sidecar metadata hasil edit, bukan foto. Semuanya
tetap **disalin** saat impor (tanpanya hasil editmu hilang), tapi tidak muncul di
grid — kalau muncul, fotonya akan terkubur.

### 3.8 Video tidak punya thumbnail

Thumbnail video butuh dekoder video, yang berarti menyeret ffmpeg sebagai
dependensi sistem besar. Ditolak. Tile video diberi penanda `VIDEO` dan tetap
bisa dipilih untuk diimpor.

### 3.9 Paket dipecah dua: CLI dan GUI

Awalnya satu paket. Setelah memeriksa apa yang benar-benar dimuat saat runtime,
ternyata pemisahan itu bukan kerapian melainkan kebutuhan:

- `labuh` (CLI) — dependensi pustaka langsung **hanya `libheif.so.1`** plus
  glibc. Diverifikasi dengan `objdump -p`, bukan dugaan.
- `labuh-gui` — tambahan EGL, Wayland, xkbcommon, X11, yang semuanya dimuat
  lewat `dlopen` saat jendela dibuat sehingga **tidak ada linker yang
  mencatatnya**. Daftarnya saya ambil dari `/proc/<pid>/maps` jendela yang
  sedang hidup.

Artinya mesin yang hanya menjalankan pencadangan terjadwal tidak perlu memasang
tumpukan grafis sama sekali. Ini persis yang dijanjikan aturan arsitektur di
PRD: lapisan inti hidup tanpa antarmuka.

Catatan: `ldd` menampilkan seluruh rantai, jadi sempat terlihat seolah kita
butuh brotli, sharpyuv, dan zlib. Itu milik libheif sendiri, bukan kita.

### 3.10 Grid dikelompokkan per bulan, bukan per album

Permintaanmu: "dipilah berdasarkan album". Kenyataan yang harus disampaikan
lebih dulu: **folder 100APPLE/101APPLE itu bukan album.** Itu cuma ember berisi
±1000 berkas berurutan. Album yang kamu lihat di app Photos ada di
`PhotoData/Photos.sqlite`.

Saya pastikan dengan memeriksa perangkat, bukan menebak: berkas itu **memang
terjangkau** lewat AFC — 415,7 MB, plus WAL 1,1 MB. Jadi album asli mungkin
dikerjakan. Harganya: menarik 415 MB tiap sesi sebelum grid muncul, lalu
membongkar skema internal Apple yang tidak berdokumen dan berubah antar versi
iOS. Kamu memilih per bulan; album ditunda, bukan dibatalkan.

Pengelompokan memakai **tanggal modifikasi berkas** dari AFC, yang sudah ikut
terbawa saat listing dan karena itu gratis. Membaca EXIF 9.691 berkas saat
scan berarti mengunduh 29,8 GB dulu. Apakah tanggal berkas cukup akurat? Diukur
di pustakamu sendiri: **10 dari 10 sampel cocok dengan EXIF di hari yang sama,
selisih terbesar 0 hari.** Arsip tetap disusun pakai EXIF, jadi berkas yang
kedua tanggalnya mengangkangi pergantian bulan bisa tampil di satu bulan di
grid tapi mendarat di bulan sebelahnya di disk. Jarang, dan tidak merusak apa
pun.

Teknis: header bulan dan baris ubin punya tinggi berbeda, jadi
`ScrollArea::show_rows` tidak bisa dipakai — ia mengasumsikan satu tinggi.
Rencana barisnya menyimpan offset kumulatif dan mencari baris terlihat dengan
binary search. Terukur: **61,3 fps, nol frame terjatuh** pada 6.257 ubin, malah
lebih stabil daripada grid rata sebelumnya.

### 3.11 Penjelajahan per koleksi, dan kenapa album ditolak dengan angka

Permintaan berikutnya: "masih di dalam folder folder album masing masing,
biar ga ribet liat dari awal sampe abis." Jadi masalahnya bukan pengelompokan,
melainkan **navigasi** — satu gulungan panjang tetap satu gulungan panjang
walaupun ada judul bulan di dalamnya.

Sebelum membangun, saya tarik `Photos.sqlite` 415 MB dari perangkat dan
periksa skemanya langsung:

```
aset (non-trash)        7.208      foto 6.413 · video 795
album buatan pengguna       7      hanya 6 yang ada isinya
keanggotaan album       1.175      dari 7.208 aset
```

**Hanya ~16% pustaka ada di album.** Mengelompokkan per album akan
meninggalkan ~6.000 berkas dalam satu tumpukan tanpa pembagian — persis
masalah yang mau dihilangkan. Jadi album tidak dibangun, dan penolakannya
berupa angka, bukan pendapat.

Yang dibangun: daftar koleksi di kiri. Everything, Photos, Videos,
Screenshots, lalu satu entri per bulan. Klik satu, hanya itu yang ditata.
Koleksi kosong tidak ditawarkan. "Select all" terbatas pada koleksi yang
sedang terbuka.

Screenshots dipisah karena di iOS selalu PNG, dan di pustaka ini 1.608 dari
6.257 ubin. Itu pengurangan kebisingan terbesar yang tersedia.

Catatan untuk nanti: skema Photos.sqlite ternyata mudah — `ZASSET` punya
`ZDIRECTORY` dan `ZFILENAME` yang memetakan langsung ke path AFC. Kalau 6
album itu kelak ingin muncul sebagai entri tambahan, itu pekerjaan kecil,
bukan riset.

### 3.12 Klaim yang saya koreksi sendiri

`zune-jpeg` mengekspos opsi `JpegScale` untuk dekode 1/8 ukuran. Saya sempat
menulis kode dan komentar yang mengandalkannya. **Versi 0.5.15 menerima opsi itu
lalu mengabaikannya** — test saya menangkapnya. Kodenya dikembalikan ke dekode
penuh lalu resize, dan disisakan satu test bernama
`scaled_decoding_is_not_available_yet` sebagai kawat pemicu: kalau versi
berikutnya mulai menghormatinya, test itu gagal dan saat itulah grid bisa
dipercepat.

---

## 4. Tiga bug nyata, dua ditemukan test dan satu ditemukan pengukuran

**Race nama berkas.** Dua foto berbeda bernama sama (`100APPLE/IMG_0001.JPG` dan
`101APPLE/IMG_0001.JPG`) bisa saling menimpa: kode memeriksa `exists()` lalu
menulis belakangan, dan dua worker rayon sama-sama melihat nama itu kosong.
Diperbaiki dengan `create_new`, sehingga memeriksa dan mengklaim jadi satu
operasi atomik.

**Duplikat isi disalin ulang setiap kali.** Berkas yang isinya sudah ada di arsip
dikenali lewat hash lalu dibuang, tapi tidak pernah dicatat — jadi setiap impor
berikutnya menyalin dan menghashnya lagi. Pada benchmark itu 182 berkas (±400 MB)
terulang setiap kali. Sekarang jalur duplikat ikut dicatat. Impor kedua turun
dari 0,51 s menjadi **0,01 s**.

**Grid kosong total.** Berkas yang diambil dari perangkat untuk dipratinjau
ditulis ke berkas sementara bernama `{key}.part`. Deteksi format membaca
ekstensi dari *path* itu, melihat `.part`, dan menolak **setiap** berkas sebagai
"bukan gambar". Hasilnya nol thumbnail, selamanya.

Yang membuat ini pantas dicatat: kodenya kompilasi, 68 test lolos, dan clippy
bersih. Test unit untuk pembuatan thumbnail kebetulan menamai berkas
sementaranya `photo.jpg`, jadi ia tidak pernah menyentuh kasus yang rusak.
Bug ini hanya muncul saat benar-benar diukur dengan perangkat nyata — cache di
disk berisi nol berkas setelah 50 detik.

Perbaikannya: format ditentukan dari nama berkas di perangkat, bukan dari path
sementara. Ada test baru `format_comes_from_the_device_name_not_the_scratch_path`
yang khusus menjaga kasus ini.

---

## 5. Dependensi di luar brief

Semuanya disetujui lebih dulu, kecuali dua terakhir yang ditambahkan setelah kamu
bilang "lanjut aja" dan dicatat terang-terangan di sini.

| Crate | Untuk apa |
|---|---|
| `libheif-rs` | Dekode HEIC. Disebut brief sebagai "libheif lewat pengikat Rust" |
| `jpeg-encoder` | Tulis JPEG dan thumbnail |
| `fast_image_resize` | Resize 256 px dengan SIMD |
| `nom-exif` | Baca EXIF dari HEIC/JPEG dan tanggal dari .MOV |
| `clap` | Lima subperintah CLI |
| `zune-jpeg` | Dekode JPEG untuk thumbnail (3.805 berkas) |
| `png` | Dekode PNG untuk thumbnail (1.608 berkas) |

Semuanya pure Rust. Satu-satunya dependensi sistem runtime tetap **libheif**
(plus pustaka grafis platform yang dibutuhkan GUI apa pun).

Sengaja **tidak** dipakai: crate `tempfile` untuk test — diganti helper 40 baris
di `testutil.rs` supaya daftar dependensi persis sama dengan yang disetujui.

---

## 6. Angka terukur terhadap anggaran

| Aspek | Sasaran | Terukur | |
|---|---|---|---|
| Cold start | < 300 ms | 110–130 ms hangat, 290 ms jalan pertama | lolos |
| Ukuran biner GUI | < 25 MB | 13,5 MB | lolos |
| RAM idle, perangkat tersambung | < 80 MB | 146 MB RSS / **38 MB milik aplikasi** | lihat 3.5 |
| RAM scroll, cache hangat | < 250 MB | 160 MB RSS / **50 MB milik aplikasi** | lolos |
| Scroll grid berkelompok | 60 fps | **61,3 fps, nol frame terjatuh** | lolos |
| Scroll dengan koleksi | 60 fps | **61,5 fps, frame terburuk 16,5 ms** | lolos |
| RAM saat membangun thumbnail | < 250 MB | 281 MB RSS / **169–223 MB milik aplikasi** | lolos, tapi sempit |
| Scroll grid, cache hangat | 60 fps | **59,4–60,8 fps, nol frame terjatuh** | lolos |
| Dependensi sistem | hanya libheif | libheif (+ pustaka grafis) | lihat 3.5 |

Angka mesin impor, fixture 686 berkas / 1,5 GB, disk lokal:

- Impor pertama: 1,8 s, **RAM puncak 34,9 MB saat menyalurkan 1,1 GB** — bukti
  streaming bekerja
- Impor kedua (nol berkas baru): 0,01 s
- `verify` 502 berkas / 1,1 GB: 0,16 s

Angka perangkat nyata:

- Pindai 9.632 berkas lewat USB: **2,95 s, RAM 12 MB**
- Stat per berkas lewat AFC: 0,65 ms
- Grid: 9.632 berkas disaring jadi **6.217 tile** (3.406 `.AAE` dibuang)
- Thumbnail dibangun dari perangkat: ~2,7 per detik (123 dalam 45 detik)
- Cache thumbnail: ~14 KB per berkas (237 thumbnail = 1,7 MB)

---

## 6b. Pemasangan — apa yang sebenarnya dibutuhkan

Diverifikasi di level ELF, bukan diasumsikan:

```
labuh      -> libheif.so.1, libgcc_s, libm, libc            (itu saja)
labuh-gui  -> sama, ditambah dlopen saat runtime:
              libEGL.so.1, libwayland-client.so.0,
              libwayland-egl.so.1, libxkbcommon.so.0, libX11.so.6
```

Janji "dependensi sistem hanya libheif" **tepat** untuk CLI. Untuk GUI, pustaka
grafis platform adalah syarat yang tidak bisa dihindari antarmuka grafis apa
pun, dan sudah dicantumkan sebagai dependensi paket agar mesin bersih tidak
gagal.

## 7. Cara menjalankan

```bash
# Wajib sekali saja
sudo dnf install libheif-devel ifuse

cargo test --workspace            # 68 test
cargo build --release --workspace
```

CLI:

```bash
./target/release/labuh info
./target/release/labuh scan
./target/release/labuh import --heic=both
./target/release/labuh verify
./target/release/labuh status
```

Tanpa iPhone, memakai folder apa pun sebagai sumber:

```bash
./target/release/labuh --from-dir ~/Pictures/iPhone-Archive scan
```

GUI:

```bash
./target/release/labuh-gui
```

Arsip default `~/Foto`, bisa diubah dengan `--archive` (CLI) atau
`LABUH_ARCHIVE` (GUI).

Memasang:

```bash
make build
sudo make install            # atau: make install-cli / make install-gui
make check                   # clippy -D warnings, test, validasi desktop & svg
```

Membuat paket:

```bash
make rpm                     # Fedora: tarball, salin sumber, rpmbuild
makepkg -si                  # Arch, dari packaging/PKGBUILD
```

**Jebakan kedua: ruang disk.** Membangun RPM berarti pohon `target/` KEDUA di
dalam `~/rpmbuild/BUILD`, di atas `target/` yang sudah ada di proyek. Sekali
jalan itu bisa 10 GB lebih. Disk root sempat penuh 100% karenanya. Kalau
ruangmu tipis, arahkan build ke tmpfs:

```bash
make rpm RPMTOP=/tmp/labuh-rpmbuild
```

RPM hasilnya cuma beberapa MB dan tinggal disalin keluar. Yang besar hilang
sendiri saat reboot.

Catatan halus yang sempat saya salah: mengarahkan `RPMTOP` saja **tidak cukup**.
`rpmbuild` menaruh `BUILD` dan `BUILDROOT` di `~/rpmbuild` apa pun path spec
yang diberikan, kecuali `_topdir` benar-benar didefinisikan:

```bash
rpmbuild --define "_topdir /tmp/labuh-rpmbuild" -ba ...
```

Tanpa itu, beberapa gigabyte mendarat di tempat yang tidak kamu pilih. Target
`make rpm` sekarang sudah meneruskannya.

Pembersihan rutin:

```bash
rm -rf target/debug          # hasil cargo test, dibuat ulang kapan saja
rm -rf vendor *.tar.gz       # dibuat ulang oleh make vendor / make dist
cargo clean                  # semuanya, termasuk target/release
```

**Jebakan pertama:** Rust di mesinmu dari rustup, dan rpm tidak
bisa melihatnya, jadi `rpmbuild -ba` menolak dengan "cargo is needed by
labuh". Spec sekarang punya saklar `%bcond distro_rust`, dan `make rpm`
mendeteksi sendiri lalu melewatkan `--without distro_rust`. Itu lebih sempit
daripada `--nodeps`, yang akan mematikan juga pemeriksaan libheif dan baru
gagal belakangan dengan pesan yang jauh lebih membingungkan.

Variabel lingkungan untuk mengukur, bukan untuk pemakaian sehari-hari:
`LABUH_MEASURE_STARTUP`, `LABUH_RUN_SECONDS`, `LABUH_MEASURE_SCROLL`,
`LABUH_SHOW_FPS`.

---

## 7b. Titik lemah M4 yang saya ketahui

**Membangun thumbnail mahal di memori.** Puncak 169–223 MB milik aplikasi saat
grid pertama kali diisi, melawan anggaran 250 MB. Penyebabnya bukan grid-nya
(hanya ~70 tekstur hidup berkat keep-window) melainkan **dekode penuh**: sebuah
JPEG 12 megapiksel jadi buffer RGB 36 MB sebelum diperkecil ke 256 px.
Memorinya naik lalu turun lagi (169 → 134 MB), jadi ini high-water mark
alokator, bukan kebocoran.

Setelah cache terisi, angkanya turun ke **50 MB** dan masalahnya hilang. Jadi
ini hanya soal penjelajahan pertama.

Jalan keluar bila nanti terasa mengganggu, berurutan dari yang paling murah:
HEIC sudah memakai thumbnail tertanam; JPEG bisa memakai thumbnail EXIF bila
ukurannya cukup; dan kalau `zune-jpeg` kelak menghormati `JpegScale`, dekode
1/8 akan memangkas ini delapan kali lipat.

**fps saat cache dingin belum terukur jujur.** Compositor Wayland berhenti
mengirim frame callback ketika jendela tertutup jendela lain, dan saya tidak
bisa memunculkan atau memfokuskan jendela dari sini. Angka cache hangat terukur
bersih dua kali; angka cache dingin tidak. Cara kamu mengeceknya sendiri:

```bash
LABUH_SHOW_FPS=1 ./target/release/labuh-gui
```

lalu buka tab Photos, gulir, dan baca angka fps di sidebar.

---

## 8. Yang masih menggantung

1. **Definisi anggaran RAM** — lihat 3.5. Sedang berjalan dengan asumsi
   "memori milik aplikasi".
2. **Mode HEIC** mana yang kamu pilih. Mesin memakai `both` sebagai default.
3. **Crate `uuid`** boleh ditambahkan atau tidak, supaya Labuh bisa membuat pair
   record sendiri alih-alih bergantung pada `idevicepair` dari libimobiledevice.
4. **M0 belum dijalankan** ke perangkat; fotomu belum ada di laptop.
5. **Impor penuh 29,7 GB** belum dijalankan. Butuh izinmu karena menulis puluhan
   GB ke disk dan memakan waktu nyata di kabel.
6. ~~**Jam sistem meleset setahun**~~ — **alarm palsu, saya tarik kembali.**
   Saya melihat berkas bertanggal Desember 2025 dan menyimpulkan jam laptop
   salah. Keliru: yang saya lihat adalah 20 berkas pertama dari `100APPLE`,
   yaitu ember **tertua**. Setelah grid dikelompokkan per bulan, terlihat
   pustakamu membentang Desember 2025 sampai Desember 2026 — satu tahun penuh,
   dan jam laptopmu benar.
7. **Angka AFC vs lockdownd berbeda** soal sisa ruang (2,6 GB vs 100,2 GB).
   Kejanggalan AFC yang sudah dikenal; jangan pakai angka AFC untuk keputusan
   apa pun soal ruang.
