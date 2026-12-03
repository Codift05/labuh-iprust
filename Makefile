# Build and install Labuh.
#
# This file exists so the RPM spec and the PKGBUILD do not each carry their own
# copy of the install layout. One place decides where things go; the packages
# only decide when.

PREFIX  ?= /usr
DESTDIR ?=
CARGO   ?= cargo

# --locked so a package build uses exactly the dependency versions that were
# tested, rather than whatever is newest on the day someone builds it.
CARGO_FLAGS ?= --release --locked

BINDIR     = $(DESTDIR)$(PREFIX)/bin
APPDIR     = $(DESTDIR)$(PREFIX)/share/applications
ICONDIR    = $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps
DOCDIR     = $(DESTDIR)$(PREFIX)/share/doc/labuh

.PHONY: all build test check install install-cli install-gui uninstall clean vendor dist rpm

all: build

build:
	$(CARGO) build $(CARGO_FLAGS) --workspace

test:
	$(CARGO) test --workspace

check:
	$(CARGO) clippy --workspace --all-targets -- -D warnings
	$(CARGO) test --workspace
	desktop-file-validate packaging/labuh.desktop
	xmllint --noout packaging/labuh.svg

install: install-cli install-gui

# Split in two because the command line tool links only libheif, while the
# window additionally needs the whole EGL and Wayland stack at runtime. A
# machine that only runs scheduled backups should not have to install a
# graphics driver to do it.
install-cli:
	install -Dm0755 target/release/labuh      $(BINDIR)/labuh
	install -Dm0644 README.md                 $(DOCDIR)/README.md
	install -Dm0644 DOKUMENTASI.md            $(DOCDIR)/DOKUMENTASI.md

install-gui:
	install -Dm0755 target/release/labuh-gui  $(BINDIR)/labuh-gui
	install -Dm0644 packaging/labuh.desktop   $(APPDIR)/labuh.desktop
	install -Dm0644 packaging/labuh.svg       $(ICONDIR)/labuh.svg

uninstall:
	rm -f $(BINDIR)/labuh $(BINDIR)/labuh-gui
	rm -f $(APPDIR)/labuh.desktop
	rm -f $(ICONDIR)/labuh.svg
	rm -rf $(DOCDIR)

clean:
	$(CARGO) clean

# Vendoring the crates means a package can be built with no network, which is
# what both Fedora's and Arch's build environments expect.
vendor:
	$(CARGO) vendor --locked vendor
	@echo "Now add to .cargo/config.toml:"
	@echo "  [source.crates-io]"
	@echo "  replace-with = 'vendored-sources'"
	@echo "  [source.vendored-sources]"
	@echo "  directory = 'vendor'"

VERSION := $(shell grep -m1 '^version' Cargo.toml | cut -d'"' -f2)

# tar rather than `git archive`, so a source tarball can be made whether or
# not the tree happens to be a git checkout.
dist: vendor
	tar czf labuh-$(VERSION).tar.gz \
		--transform 's,^,labuh-$(VERSION)/,' \
		--exclude=target --exclude=vendor --exclude='*.tar.gz' \
		--exclude=.git --exclude=labuh-spike \
		Cargo.toml Cargo.lock Makefile LICENSE README.md DOKUMENTASI.md \
		m0-archive.sh labuh-core labuh-cli labuh-gui packaging
	tar czf labuh-vendor-$(VERSION).tar.gz vendor
	@echo "built labuh-$(VERSION).tar.gz and labuh-vendor-$(VERSION).tar.gz"

RPMTOP ?= $(HOME)/rpmbuild
# rpm cannot see a rustup toolchain, so when Fedora's own cargo package is not
# installed, tell the spec not to ask for it. This is narrower than --nodeps,
# which would also stop rpm checking that libheif is there.
RPMFLAGS ?= $(shell rpm -q cargo >/dev/null 2>&1 || echo --without distro_rust)

# Puts the sources where rpmbuild looks for them, which is the step that is
# easy to forget and gives a confusing error when you do.
rpm: dist
	mkdir -p $(RPMTOP)/SOURCES $(RPMTOP)/SPECS
	cp labuh-$(VERSION).tar.gz labuh-vendor-$(VERSION).tar.gz $(RPMTOP)/SOURCES/
	cp packaging/labuh.spec $(RPMTOP)/SPECS/
	# _topdir must be defined, not merely pointed at: without it rpmbuild
	# puts BUILD and BUILDROOT under ~/rpmbuild whatever path the spec was
	# read from. That is several gigabytes landing somewhere you did not
	# choose, which is exactly how this filled a disk once.
	rpmbuild --define "_topdir $(RPMTOP)" -ba $(RPMFLAGS) $(RPMTOP)/SPECS/labuh.spec
	@echo
	@ls -1 $(RPMTOP)/RPMS/*/labuh-*.rpm
