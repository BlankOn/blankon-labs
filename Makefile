# Build as your user, install as root:
#
#   make
#   sudo make install          # master: labmasterd (+ systemd unit), labmaster app, labctl, labagent
#   sudo make uninstall        # keeps /var/lib/labmaster (the CA and database)
#   make deb                   # target/labagent_<version>_amd64.deb, for the lab computers:
#                              #   scp it there, then: sudo dpkg -i labagent_*.deb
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
MASTERD    := target/release/labmasterd
LABCTL     := target/release/labctl
LABMASTER  := target/release/labmaster
# Static, so the same binary runs on any node image.
LABAGENT   := target/$(MUSL)/release/labagent
UNIT       := target/labmasterd.service

.PHONY: all build test install uninstall clean deb

all: build

build:
	$(CARGO) build --release -p labmasterd -p labctl -p labmaster
	$(CARGO) build --release -p labagent --target $(MUSL)
	sed 's|@SBINDIR@|$(SBINDIR)|g' dist/labmasterd.service.in > $(UNIT)

test:
	$(CARGO) test
	$(CARGO) clippy --all-targets

# No build step here on purpose: cargo shouldn't run as root.
install:
	@for f in $(MASTERD) $(LABCTL) $(LABMASTER) $(LABAGENT) $(UNIT); do \
		[ -e "$$f" ] || { echo "$$f is missing: run 'make' first (as your user)"; exit 1; }; \
	done
	install -D -m 0755 $(MASTERD)  $(DESTDIR)$(SBINDIR)/labmasterd
	install -D -m 0755 $(LABAGENT) $(DESTDIR)$(SBINDIR)/labagent
	install -D -m 0755 $(LABCTL)   $(DESTDIR)$(BINDIR)/labctl
	install -D -m 0755 $(LABMASTER) $(DESTDIR)$(BINDIR)/labmaster
	install -D -m 0644 $(DESKTOP)  $(DESTDIR)$(APPSDIR)/org.blankonlabs.Master.desktop
	install -D -m 0644 $(UNIT)     $(DESTDIR)$(UNITDIR)/labmasterd.service
ifeq ($(DESTDIR),)
	systemctl daemon-reload
	-update-desktop-database -q $(APPSDIR) 2>/dev/null
	systemctl try-restart labmasterd.service
	@echo
	$(SBINDIR)/labmasterd setup $${SUDO_USER:+--user $$SUDO_USER}
	@echo
	@echo "Open \"BlankOn Labs\" from the app menu (or run labmaster)."
	@echo "If a firewall is on, open TCP 7443, TCP+UDP 7444, TCP 7445 (teachers' apps) and UDP 9100+ (multicast) to the lab network."
endif

uninstall:
ifeq ($(DESTDIR),)
	-systemctl disable --now labmasterd.service
endif
	rm -f $(DESTDIR)$(SBINDIR)/labmasterd $(DESTDIR)$(SBINDIR)/labagent \
		$(DESTDIR)$(BINDIR)/labctl $(DESTDIR)$(BINDIR)/labmaster \
		$(DESTDIR)$(UNITDIR)/labmasterd.service $(DESTDIR)$(APPSDIR)/org.blankonlabs.Master.desktop
ifeq ($(DESTDIR),)
	systemctl daemon-reload
	@echo "Kept /var/lib/labmaster (CA and database) and the labmaster group."
endif

# The agent for a lab computer, as a package: /usr/bin/labagent. Installing
# it restarts a running agent (and updates the copy in /usr/local/sbin that
# computers adopted earlier run).
DEB_VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)+$(shell date +%Y%m%d%H%M)
DEB_STAGE   := target/deb/labagent
DEB         := target/labagent_$(DEB_VERSION)_amd64.deb

deb:
	$(CARGO) build --release -p labagent --target $(MUSL)
	rm -rf $(DEB_STAGE) target/labagent_*_amd64.deb
	install -D -m 0755 $(LABAGENT) $(DEB_STAGE)/usr/bin/labagent
	install -d -m 0755 $(DEB_STAGE)/DEBIAN
	sed 's|@VERSION@|$(DEB_VERSION)|' dist/deb/control.in > $(DEB_STAGE)/DEBIAN/control
	install -m 0755 dist/deb/postinst $(DEB_STAGE)/DEBIAN/postinst
	dpkg-deb --root-owner-group --build $(DEB_STAGE) $(DEB)
	@echo
	@echo "$(DEB)"
	@echo "On each lab computer: sudo dpkg -i $(notdir $(DEB))"

clean:
	$(CARGO) clean
