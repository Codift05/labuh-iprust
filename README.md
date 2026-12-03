# Labuh

Import and archive iPhone photos and videos to local storage over a USB cable,
on Linux.

Labuh does one thing seriously: **the import is incremental and verified.**
Every file is streamed to disk while its BLAKE3 hash is computed in the same
pass, the copy is checked against that hash before it counts as imported, and
only then is it recorded. Run it again and it copies only what is new.

It runs entirely offline. No server, no cloud, no account, no telemetry. The
only network access is `cargo` while building.

> **Before your first import, read [Check this first](#check-this-first).**
> It is the one thing that can quietly ruin an archive.

---

## Who this is for

Someone who uses an iPhone as their phone and Linux as their computer, and who
wants their photos on a disk they own. Comfortable with a terminal, though the
graphical window does not require it.

It is **not** a general file manager for an iPhone, and not an AirDrop
replacement. Those were considered and deliberately left out.

---

## Check this first

If your iPhone has iCloud Photos with **Optimize iPhone Storage** turned on,
the full-resolution originals are not on the device. Only small previews are.
Importing then gives you an archive of low-resolution images without telling
you so, which is the worst possible failure for a backup tool: silent.

1. On the iPhone, open **Settings → General → iPhone Storage → Photos**.
2. If it reports only a few GB while you have thousands of photos, optimization
   is on.
3. Turn on **Settings → Photos → Download and Keep Originals** and wait for
   every original to finish downloading. This needs free space on the phone and
   takes a while.
4. Only then import.

Labuh also checks this for you: it measures the average image size on the
device and warns when it looks like previews rather than originals. That is a
hint, not proof. Check the screen anyway.

---

## Installing

### Fedora

```sh
sudo dnf install libheif usbmuxd libimobiledevice-utils
sudo dnf install ./labuh-0.1.0-1.fc43.x86_64.rpm
```

### Arch

```sh
sudo pacman -S libheif usbmuxd libimobiledevice
makepkg -si          # from packaging/PKGBUILD
```

### Building the packages yourself

```sh
make rpm             # Fedora: tarballs, sources into place, rpmbuild
makepkg -si          # Arch, from packaging/PKGBUILD
```

`make rpm` exists because the two easy mistakes are forgetting to copy the
tarballs into `~/rpmbuild/SOURCES` and forgetting that **rpm cannot see a
rustup toolchain**. If you installed Rust with rustup rather than
`dnf install rust cargo`, rpm refuses the build with:

```
error: Failed build dependencies:
        cargo is needed by labuh-0.1.0-1.fc43.x86_64
        rust is needed by labuh-0.1.0-1.fc43.x86_64
```

`make rpm` detects that and passes `--without distro_rust`, which drops just
those two build requirements while still checking that libheif is installed.
By hand that is:

```sh
rpmbuild -ba --without distro_rust ~/rpmbuild/SPECS/labuh.spec
```

Prefer this over `--nodeps`, which switches off every check including libheif
and then fails much later and much less clearly.

### From source

```sh
# Fedora
sudo dnf install cargo rust gcc libheif-devel libxkbcommon-devel wayland-devel
# Arch
sudo pacman -S rust gcc libheif libxkbcommon wayland pkgconf

make build
sudo make install
```

`libheif` is the only system library Labuh links against. Everything else is
statically linked Rust.

Building without HEIC support, if you do not want `libheif-devel` at all:

```sh
cargo build --release -p labuh-cli --no-default-features --features device
cargo test  -p labuh-core --no-default-features --features device
```

The engine and its tests still work; only HEIC decoding is gone, so `.heic`
files are copied and verified but never converted to JPEG and get no
thumbnail. The `-p` is required: cargo refuses `--features` at the root of a
workspace.

---

## Using it

### The window

```sh
labuh-gui
```

Plug the iPhone in, unlock it, tap **Trust**. The device appears in the sidebar
with its model, iOS version, storage and battery. Switch to **Photos** to see
the grid, pick what you want, and press Import.

Tiles are marked `NEW` or `IN ARCHIVE`, so you can always see what is already
safe. Files already in the archive cannot be selected, because importing them
again would do nothing.

### The terminal

Everything the window does is also a command, and the engine runs headless so a
scheduled backup needs no interface at all.

```sh
labuh info                      # model, iOS, storage, battery
labuh scan                      # what would be imported, copying nothing
labuh import                    # copy everything new
labuh verify                    # re-hash the archive, catching bit rot
labuh status                    # what the manifest holds, and what failed
```

Useful options:

```sh
labuh import --heic=both        # keep HEIC and write JPEG (default)
labuh import --heic=original    # keep HEIC only
labuh import --heic=jpeg        # convert to JPEG only
labuh --archive /mnt/disk/Foto import
labuh --from-dir ~/some/DCIM scan     # a folder instead of a device
```

`--from-dir` is how you re-import an existing rsync archive into the dated
layout, with the same verification.

---

## What the archive looks like

```
~/Foto/
  2026/
    2026-11/
      IMG_1910.JPG
      IMG_1910.jpg        # converted, when --heic writes one
  .labuh/
    labuh-manifest.sqlite # what has been imported, and its hashes
    thumbnails/           # grid cache; safe to delete, costs a rebuild
    incoming/             # files mid-copy; never part of the archive
```

Photos are filed by capture date from EXIF. When a file has no EXIF date its
file timestamp is used instead, and the manifest records that it was a guess —
`labuh status` lists those so you know which dates to trust.

Nothing is ever overwritten. Two different photos that share a filename both
survive, the second gaining a `-1` suffix.

`PhotoData` is never copied. It holds caches and thumbnails and can double the
size of an archive for no benefit.

---

## If something goes wrong

Every error says what to do next. A few common ones:

**No device found.** Use a cable that carries data rather than only charge.
Unlock the phone and keep it unlocked. Tap Trust. Then:

```sh
sudo systemctl restart usbmuxd
```

**On Fedora, the `ipheth` module can take the iPhone's USB interface** and
pairing fails before it starts. If Personal Hotspot over USB is off and the
device still is not seen:

```sh
lsmod | grep ipheth          # third column is the use count
sudo modprobe -r ipheth
sudo systemctl restart usbmuxd
```

**Not paired.** Unlock the phone, then:

```sh
idevicepair pair             # tap Trust, enter the passcode
idevicepair validate
```

**An import skipped some files.** They are recorded, not merely counted:

```sh
labuh status                 # lists each skipped file and why
labuh import                 # run again to retry them
```

Interrupting an import is safe. Nothing is recorded until a file is fully
written and verified, so rerunning picks up exactly where it stopped.

---

## Rescuing an archive without Labuh

`m0-archive.sh` copies DCIM with `ifuse` and `rsync`, using no Rust at all. It
exists so the photos can be got off the phone before, or instead of, trusting
any new software.

```sh
sudo dnf install ifuse        # or: sudo pacman -S ifuse
./m0-archive.sh --help
./m0-archive.sh -n            # scan only
./m0-archive.sh ~/Pictures/iPhone-Archive
```

It is read-only towards the phone and never deletes anything.

---

## What Labuh will not do

Each of these was considered and turned down, not forgotten:

- AirDrop clones (AWDL, OWL, OpenDrop)
- A companion iOS app
- Automatic wireless sync
- Firmware flashing, sideloading, jailbreaking
- Servers, cloud, accounts, subscriptions
- A general file manager for the whole phone

---

## Licence

MIT. See `LICENSE`.
