# `make`, then `make install` (as root for the default prefix), or
# `make install PREFIX=~/.local` for one user.
PREFIX ?= /usr/local
ID = io.github.shaderglaze.Shaderglaze
GAMES = io.github.shaderglaze.Gamescope
SHARE = $(DESTDIR)$(PREFIX)/share

.PHONY: all appimage install uninstall

all:
	cargo build --release --locked

appimage:
	packaging/appimage/build.sh

install:
	install -Dm755 target/release/shaderglaze $(DESTDIR)$(PREFIX)/bin/shaderglaze
	install -Dm644 data/$(ID).desktop $(SHARE)/applications/$(ID).desktop
	install -Dm644 data/$(GAMES).desktop $(SHARE)/applications/$(GAMES).desktop
	install -Dm644 data/$(ID).metainfo.xml $(SHARE)/metainfo/$(ID).metainfo.xml
	install -Dm644 data/icons/$(ID).svg $(SHARE)/icons/hicolor/scalable/apps/$(ID).svg

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/shaderglaze
	rm -f $(SHARE)/applications/$(ID).desktop
	rm -f $(SHARE)/applications/$(GAMES).desktop
	rm -f $(SHARE)/metainfo/$(ID).metainfo.xml
	rm -f $(SHARE)/icons/hicolor/scalable/apps/$(ID).svg
