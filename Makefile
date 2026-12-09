# Build as your user, install as root:
#
#   make
#   sudo make install          # master: blankonlabs-masterd (+ systemd unit), blankonlabs app, blankonlabs-ctl, blankonlabs-agent
#   sudo make uninstall        # keeps /var/lib/blankonlabs-master (the CA and database)
#   make deb                   # target/blankonlabs-agent_<version>_amd64.deb, for the lab computers:
#                              #   scp it there, then: sudo dpkg -i blankonlabs-agent_*.deb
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
MASTERD    := target/release/blankonlabs-masterd
BLANKONLABS_CTL     := target/release/blankonlabs-ctl
BLANKONLABS_APP     := target/release/blankonlabs
# Static, so the same binary runs on any node image.
BLANKONLABS_AGENT   := target/$(MUSL)/release/blankonlabs-agent
UNIT       := target/blankonlabs-masterd.service

.PHONY: all build test install uninstall clean deb

all: build

build:
	$(CARGO) build --release -p blankonlabs-masterd -p blankonlabs-ctl -p blankonlabs
	$(CARGO) build --release -p blankonlabs-agent --target $(MUSL)
	sed 's|@SBINDIR@|$(SBINDIR)|g' dist/blankonlabs-masterd.service.in > $(UNIT)

test:
	$(CARGO) test
	$(CARGO) clippy --all-targets

# No build step here on purpose: cargo shouldn't run as root.
install:
	@for f in $(MASTERD) $(BLANKONLABS_CTL) $(BLANKONLABS_APP) $(BLANKONLABS_AGENT) $(UNIT); do \
		[ -e "$$f" ] || { echo "$$f is missing: run 'make' first (as your user)"; exit 1; }; \
	done
	install -D -m 0755 $(MASTERD)  $(DESTDIR)$(SBINDIR)/blankonlabs-masterd
	install -D -m 0755 $(BLANKONLABS_AGENT) $(DESTDIR)$(SBINDIR)/blankonlabs-agent
	install -D -m 0755 $(BLANKONLABS_CTL)   $(DESTDIR)$(BINDIR)/blankonlabs-ctl
	install -D -m 0755 $(BLANKONLABS_APP) $(DESTDIR)$(BINDIR)/blankonlabs
	@# The desktop app was briefly installed as blankonlabs-master.
	rm -f $(DESTDIR)$(BINDIR)/blankonlabs-master
	install -D -m 0644 $(DESKTOP)  $(DESTDIR)$(APPSDIR)/org.blankonlabs.Master.desktop
	install -D -m 0644 $(UNIT)     $(DESTDIR)$(UNITDIR)/blankonlabs-masterd.service
ifeq ($(DESTDIR),)
	@# A master installed under earlier names (labmasterd, then bblabsmasterd):
	@# stop it, remove its programs, and keep its CA, database and VMs.
	@for old in lab bblabs; do \
		if [ -e $(UNITDIR)/$${old}masterd.service ] || [ -d /var/lib/$${old}master ]; then \
			echo "Moving from the old names ($${old}masterd, /var/lib/$${old}master) to blankonlabs-*"; \
			systemctl disable --now $${old}masterd.service 2>/dev/null || true; \
			rm -f $(SBINDIR)/$${old}masterd $(SBINDIR)/$${old}agent $(BINDIR)/$${old}ctl $(BINDIR)/$${old}master $(UNITDIR)/$${old}masterd.service; \
			if [ -d /var/lib/$${old}master ] && [ ! -e /var/lib/blankonlabs-master ]; then mv /var/lib/$${old}master /var/lib/blankonlabs-master; fi; \
			groupdel $${old}master 2>/dev/null || true; \
		fi; \
	done
	systemctl daemon-reload
	-update-desktop-database -q $(APPSDIR) 2>/dev/null
	systemctl try-restart blankonlabs-masterd.service
	@echo
	$(SBINDIR)/blankonlabs-masterd setup $${SUDO_USER:+--user $$SUDO_USER}
	@echo
	@echo "Open \"BlankOn Labs\" from the app menu (or run blankonlabs)."
	@echo "If a firewall is on, open TCP 7443, TCP+UDP 7444, TCP 7445 (teachers' apps) and UDP 9100+ (multicast) to the lab network."
endif

uninstall:
ifeq ($(DESTDIR),)
	-systemctl disable --now blankonlabs-masterd.service
endif
	rm -f $(DESTDIR)$(SBINDIR)/blankonlabs-masterd $(DESTDIR)$(SBINDIR)/blankonlabs-agent \
		$(DESTDIR)$(BINDIR)/blankonlabs-ctl $(DESTDIR)$(BINDIR)/blankonlabs \
		$(DESTDIR)$(UNITDIR)/blankonlabs-masterd.service $(DESTDIR)$(APPSDIR)/org.blankonlabs.Master.desktop
ifeq ($(DESTDIR),)
	systemctl daemon-reload
	@echo "Kept /var/lib/blankonlabs-master (CA and database) and the blankonlabs-master group."
endif

# The agent for a lab computer, as a package: /usr/bin/blankonlabs-agent. Installing
# it restarts a running agent (and updates the copy in /usr/local/sbin that
# computers adopted earlier run).
DEB_VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)+$(shell date +%Y%m%d%H%M)
DEB_STAGE   := target/deb/blankonlabs-agent
DEB         := target/blankonlabs-agent_$(DEB_VERSION)_amd64.deb

deb:
	$(CARGO) build --release -p blankonlabs-agent --target $(MUSL)
	rm -rf $(DEB_STAGE) target/blankonlabs-agent_*_amd64.deb
	install -D -m 0755 $(BLANKONLABS_AGENT) $(DEB_STAGE)/usr/bin/blankonlabs-agent
	install -d -m 0755 $(DEB_STAGE)/DEBIAN
	sed 's|@VERSION@|$(DEB_VERSION)|' dist/deb/control.in > $(DEB_STAGE)/DEBIAN/control
	install -m 0755 dist/deb/postinst $(DEB_STAGE)/DEBIAN/postinst
	dpkg-deb --root-owner-group --build $(DEB_STAGE) $(DEB)
	@echo
	@echo "$(DEB)"
	@echo "On each lab computer: sudo dpkg -i $(notdir $(DEB))"

clean:
	$(CARGO) clean
