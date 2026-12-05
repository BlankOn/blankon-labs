# Build as your user, install as root:
#
#   make
#   sudo make install          # master: labmasterd (+ systemd unit), labmaster app, labctl, labagent
#   sudo make uninstall        # keeps /var/lib/labmaster (the CA and database)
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

.PHONY: all build test install uninstall clean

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
	getent group labmaster >/dev/null || groupadd --system labmaster
	systemctl daemon-reload
	-update-desktop-database -q $(APPSDIR) 2>/dev/null
	@echo
	@echo "Installed. Next steps:"
	@echo "  1. Create the lab CA, naming the addresses nodes use to reach this PC:"
	@echo "       sudo labmasterd init --name <this PC's lab IP> [--name <hostname>]"
	@echo "  2. Start the master:"
	@echo "       sudo systemctl enable --now labmasterd"
	@echo "  3. Let your user run labctl without sudo (then log in again):"
	@echo "       sudo usermod -aG labmaster $${SUDO_USER:-$$USER}"
	@echo "  4. Open TCP port 7443 to the lab network if a firewall is on."
	@echo "  5. Open \"BlankOn Labs\" from the app menu (or run labmaster)."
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

clean:
	$(CARGO) clean
