# Build as your user, install as root:
#
#   make
#   sudo make install          # master: bblabsmasterd (+ systemd unit), bblabsmaster app, bblabsctl, bblabsagent
#   sudo make uninstall        # keeps /var/lib/bblabsmaster (the CA and database)
#   make deb                   # target/bblabsagent_<version>_amd64.deb, for the lab computers:
#                              #   scp it there, then: sudo dpkg -i bblabsagent_*.deb
#
# DESTDIR and PREFIX work as usual, e.g. for packaging:
#   make install DESTDIR=/tmp/stage PREFIX=/usr

PREFIX     ?= /usr/local
BINDIR     ?= $(PREFIX)/bin
SBINDIR    ?= $(PREFIX)/sbin
UNITDIR    ?= $(PREFIX)/lib/systemd/system
APPSDIR    ?= $(PREFIX)/share/applications
DESKTOP    := dist/org.blankonlabs.Master.desktop
DESTDIR    ?=
CARGO      ?= cargo

MUSL       := x86_64-unknown-linux-musl
MASTERD    := target/release/bblabsmasterd
BBLABSCTL     := target/release/bblabsctl
BBLABSMASTER  := target/release/bblabsmaster
# Static, so the same binary runs on any node image.
BBLABSAGENT   := target/$(MUSL)/release/bblabsagent
UNIT       := target/bblabsmasterd.service

.PHONY: all build test install uninstall clean deb

all: build

build:
	$(CARGO) build --release -p bblabsmasterd -p bblabsctl -p bblabsmaster
	$(CARGO) build --release -p bblabsagent --target $(MUSL)
	sed 's|@SBINDIR@|$(SBINDIR)|g' dist/bblabsmasterd.service.in > $(UNIT)

test:
	$(CARGO) test
	$(CARGO) clippy --all-targets

# No build step here on purpose: cargo shouldn't run as root.
install:
	@for f in $(MASTERD) $(BBLABSCTL) $(BBLABSMASTER) $(BBLABSAGENT) $(UNIT); do \
		[ -e "$$f" ] || { echo "$$f is missing: run 'make' first (as your user)"; exit 1; }; \
	done
	install -D -m 0755 $(MASTERD)  $(DESTDIR)$(SBINDIR)/bblabsmasterd
	install -D -m 0755 $(BBLABSAGENT) $(DESTDIR)$(SBINDIR)/bblabsagent
	install -D -m 0755 $(BBLABSCTL)   $(DESTDIR)$(BINDIR)/bblabsctl
	install -D -m 0755 $(BBLABSMASTER) $(DESTDIR)$(BINDIR)/bblabsmaster
	install -D -m 0644 $(DESKTOP)  $(DESTDIR)$(APPSDIR)/org.blankonlabs.Master.desktop
	install -D -m 0644 $(UNIT)     $(DESTDIR)$(UNITDIR)/bblabsmasterd.service
ifeq ($(DESTDIR),)
	@# A master installed under the old names (labmasterd, labctl, labmaster):
	@# stop it, remove its programs, and keep its CA, database and VMs.
	@if [ -e $(UNITDIR)/labmasterd.service ] || [ -d /var/lib/labmaster ]; then \
		echo "Moving from the old names (labmasterd, /var/lib/labmaster) to bblabs*"; \
		systemctl disable --now labmasterd.service 2>/dev/null || true; \
		rm -f $(SBINDIR)/labmasterd $(SBINDIR)/labagent $(BINDIR)/labctl $(BINDIR)/labmaster $(UNITDIR)/labmasterd.service; \
		if [ -d /var/lib/labmaster ] && [ ! -e /var/lib/bblabsmaster ]; then mv /var/lib/labmaster /var/lib/bblabsmaster; fi; \
		groupdel labmaster 2>/dev/null || true; \
	fi
	systemctl daemon-reload
	-update-desktop-database -q $(APPSDIR) 2>/dev/null
	systemctl try-restart bblabsmasterd.service
	@echo
	$(SBINDIR)/bblabsmasterd setup $${SUDO_USER:+--user $$SUDO_USER}
	@echo
	@echo "Open \"BlankOn Labs\" from the app menu (or run bblabsmaster)."
	@echo "If a firewall is on, open TCP 7443, TCP+UDP 7444, TCP 7445 (teachers' apps) and UDP 9100+ (multicast) to the lab network."
endif

uninstall:
ifeq ($(DESTDIR),)
	-systemctl disable --now bblabsmasterd.service
endif
	rm -f $(DESTDIR)$(SBINDIR)/bblabsmasterd $(DESTDIR)$(SBINDIR)/bblabsagent \
		$(DESTDIR)$(BINDIR)/bblabsctl $(DESTDIR)$(BINDIR)/bblabsmaster \
		$(DESTDIR)$(UNITDIR)/bblabsmasterd.service $(DESTDIR)$(APPSDIR)/org.blankonlabs.Master.desktop
ifeq ($(DESTDIR),)
	systemctl daemon-reload
	@echo "Kept /var/lib/bblabsmaster (CA and database) and the bblabsmaster group."
endif

# The agent for a lab computer, as a package: /usr/bin/bblabsagent. Installing
# it restarts a running agent (and updates the copy in /usr/local/sbin that
# computers adopted earlier run).
DEB_VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)+$(shell date +%Y%m%d%H%M)
DEB_STAGE   := target/deb/bblabsagent
DEB         := target/bblabsagent_$(DEB_VERSION)_amd64.deb

deb:
	$(CARGO) build --release -p bblabsagent --target $(MUSL)
	rm -rf $(DEB_STAGE) target/bblabsagent_*_amd64.deb
	install -D -m 0755 $(BBLABSAGENT) $(DEB_STAGE)/usr/bin/bblabsagent
	install -d -m 0755 $(DEB_STAGE)/DEBIAN
	sed 's|@VERSION@|$(DEB_VERSION)|' dist/deb/control.in > $(DEB_STAGE)/DEBIAN/control
	install -m 0755 dist/deb/postinst $(DEB_STAGE)/DEBIAN/postinst
	dpkg-deb --root-owner-group --build $(DEB_STAGE) $(DEB)
	@echo
	@echo "$(DEB)"
	@echo "On each lab computer: sudo dpkg -i $(notdir $(DEB))"

clean:
	$(CARGO) clean
