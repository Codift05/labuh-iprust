Name:           labuh
Version:        0.2.0
Release:        1%{?dist}
Summary:        Import and archive iPhone photos over USB

License:        MIT
URL:            https://github.com/yourname/labuh
Source0:        %{name}-%{version}.tar.gz
# Produced by: make vendor && tar czf labuh-vendor-%%{version}.tar.gz vendor
# Without it this package cannot be built offline.
Source1:        %{name}-vendor-%{version}.tar.gz

ExclusiveArch:  %{rust_arches}

# Fedora's own rust and cargo packages. Someone who installed Rust with rustup
# has a perfectly good toolchain that rpm cannot see, and would otherwise be
# told to install a second one. Turn these off with:
#     rpmbuild -ba --without distro_rust packaging/labuh.spec
# That is better than --nodeps, which would also stop rpm checking for libheif.
%bcond_without distro_rust
%if %{with distro_rust}
BuildRequires:  cargo
BuildRequires:  rust
%endif

BuildRequires:  gcc
BuildRequires:  make
# libheif is the only system library Labuh links against. Everything else is
# statically linked Rust.
BuildRequires:  pkgconfig(libheif)
BuildRequires:  desktop-file-utils
BuildRequires:  libxkbcommon-devel
BuildRequires:  wayland-devel

# Verified with `objdump -p`: the command line binary's only direct library
# dependency beyond glibc is libheif. usbmuxd is what makes the device visible.
Requires:       libheif
Requires:       usbmuxd
# Not required by the binaries, but the first-run pairing path and the M0
# rescue script both tell the user to run idevicepair.
Recommends:     libimobiledevice-utils

%description
Labuh imports photos and videos from an iPhone to local storage over a USB
cable. It does one thing seriously: the import is incremental and verified.

Every file is streamed to disk while its BLAKE3 hash is computed in the same
pass, the copy is checked against that hash before it counts as imported, and
only then is it recorded. A second run copies only what is new. HEIC can be
kept as-is, converted to JPEG, or both. Live Photos are kept together.

It runs entirely offline. No server, no cloud, no account.

%package gui
Summary:        Graphical interface for Labuh
Requires:       %{name}%{?_isa} = %{version}-%{release}
# Loaded with dlopen at window creation, so they are runtime requirements that
# no linker records. Taken from /proc/<pid>/maps of a running window, not from
# guesswork: without them the window fails to open on a clean machine.
Requires:       libglvnd-egl
Requires:       libwayland-client
Requires:       libwayland-egl
Requires:       libxkbcommon
Requires:       libX11
# Owns /usr/share/icons/hicolor, which this package installs into. Fedora's
# file triggers refresh the icon cache; what they cannot do is create the
# directory tree for us.
Requires:       hicolor-icon-theme

%description gui
A single window showing the attached iPhone and a virtualised grid of its
photos, with the import engine behind it.

This is separate from the base package because the command line tool needs only
libheif, while the window additionally needs EGL, Wayland and X11 at runtime. A
machine that only runs scheduled imports does not need a graphics stack.

%prep
%setup -q -a 1
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

%build
# The shared Makefile owns the build and install layout so this spec and the
# Arch PKGBUILD cannot drift apart.
%make_build build

%install
%make_install PREFIX=%{_prefix}

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/%{name}.desktop
cargo test --release --locked --workspace

%files
%license LICENSE
%doc README.md DOKUMENTASI.md
%{_bindir}/labuh

%files gui
%{_bindir}/labuh-gui
%{_datadir}/applications/%{name}.desktop
%{_datadir}/icons/hicolor/scalable/apps/%{name}.svg

%changelog
* Thu Dec 03 2026 Labuh <labuh@localhost> - 0.2.0-1
- Browse the library by collection: Everything, Photos, Videos, Screenshots
  and one entry per month. Picking one lays out only that, instead of a
  single scroll from the first photo to the last.
- Grid grouped by month, with a heading and a select button per month.
- Filter out everything already in the archive.

* Wed Dec 02 2026 Labuh <labuh@localhost> - 0.1.0-1
- First packaged release: incremental verified import, device dashboard,
  virtualised photo grid.
