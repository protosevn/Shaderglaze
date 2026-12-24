#!/bin/bash
# The part of build.sh that runs in the container. Reads /src, writes /out, and
# keeps downloads and compiled crates in /cache.
set -euo pipefail

RUST=1.98.0
RUNTIME=https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
RUNTIME_SHA256=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
ID=io.github.shaderglaze.Shaderglaze

# Parts of the system that have to match its graphics driver, its display server
# or its other programs. Every desktop that can run Shaderglaze has them.
SYSTEM='^(ld-linux.*|lib(c|m|dl|rt|pthread|resolv|util|stdc\+\+|gcc_s)'
SYSTEM+='|lib(GL|EGL|GLES.*|GLX|GLdispatch|OpenGL|vulkan|drm.*|gbm)'
SYSTEM+='|lib(wayland-.*|X11.*|Xau|Xdmcp|xcb|xcb-(dri.*|glx|present|sync|randr|xfixes)|xkbcommon.*|xshmfence)'
SYSTEM+='|lib(fontconfig|freetype|expat|z|zstd|ffi)'
SYSTEM+='|libpipewire-0\.3)\.so'

echo "== Tools and libraries"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -qq --no-install-recommends \
    ca-certificates curl gcc libc6-dev clang libclang-dev pkgconf rustup \
    libgtk-4-dev libadwaita-1-dev libpipewire-0.3-dev libshaderc-dev \
    librsvg2-common dconf-gsettings-backend gsettings-desktop-schemas \
    adwaita-icon-theme hicolor-icon-theme libglib2.0-bin \
    binutils patchelf squashfs-tools python3-minimal >/dev/null

echo "== Shaderglaze"
export CARGO_HOME=/cache/cargo RUSTUP_HOME=/cache/rustup CARGO_TARGET_DIR=/cache/target
rustup toolchain install --profile minimal "$RUST" >/dev/null 2>&1
cd /src
cargo "+$RUST" build --release --locked
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

app=$(mktemp -d)
chmod 755 "$app"
lib=$app/usr/lib
share=$app/usr/share
modules=/usr/lib/x86_64-linux-gnu
mkdir -p "$lib/gio"
install -Dm755 -s "$CARGO_TARGET_DIR/release/shaderglaze" "$app/usr/bin/shaderglaze"

echo "== Libraries"
install -m644 "$modules"/gdk-pixbuf-2.0/2.10.0/loaders/*svg*.so "$lib/"
install -m644 "$modules/gio/modules/libdconfsettings.so" "$lib/gio/"
libraries=$(ldd "$app/usr/bin/shaderglaze" "$lib"/*.so "$lib"/gio/*.so |
    awk '$2 == "=>" { print $3 }' | sort -u)
: >/tmp/origins
for file in $libraries "$modules"/gdk-pixbuf-2.0/2.10.0/loaders/*svg*.so \
    "$modules/gio/modules/libdconfsettings.so"; do
    name=$(basename "$file")
    [[ $name =~ $SYSTEM ]] && continue
    # Packages may list the file under its real name, or without /usr.
    real=$(realpath "$file")
    dpkg -S "$real" 2>/dev/null || dpkg -S "${real#/usr}" ||
        { echo "nobody knows where $file is from" >&2; exit 1; }
    [[ -e $lib/$name || -e $lib/gio/$name ]] || install -m644 "$real" "$lib/$name"
done | cut -d: -f1 | sort -u >/tmp/origins
strip --strip-unneeded "$lib"/*.so* "$lib"/gio/*.so
patchelf --set-rpath '$ORIGIN' "$lib"/*.so*
patchelf --set-rpath '$ORIGIN/..' "$lib"/gio/*.so
patchelf --set-rpath '$ORIGIN/../lib' "$app/usr/bin/shaderglaze"
# Without a folder, the loader is found like any other library.
"$modules/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders" "$modules"/gdk-pixbuf-2.0/2.10.0/loaders/*svg*.so |
    sed "s|\"$modules/gdk-pixbuf-2.0/2.10.0/loaders/|\"|; /^#/d" >"$lib/loaders.cache"

echo "== Data"
mkdir -p "$share/glib-2.0/schemas" "$share/icons/Adwaita" "$share/icons/hicolor"
cp /usr/share/glib-2.0/schemas/org.{gtk.gtk4,gnome.desktop}*.xml "$share/glib-2.0/schemas/"
glib-compile-schemas "$share/glib-2.0/schemas"
rm "$share"/glib-2.0/schemas/*.xml
cp -r /usr/share/icons/Adwaita/{index.theme,symbolic,scalable} "$share/icons/Adwaita/"
cp /usr/share/icons/hicolor/index.theme "$share/icons/hicolor/"
install -Dm644 "data/$ID.desktop" "$share/applications/$ID.desktop"
install -Dm644 "data/$ID.metainfo.xml" "$share/metainfo/$ID.metainfo.xml"
install -Dm644 "data/icons/$ID.svg" "$share/icons/hicolor/scalable/apps/$ID.svg"
ln -s "usr/share/applications/$ID.desktop" "$app/$ID.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$ID.svg" "$app/$ID.svg"
ln -s "$ID.svg" "$app/.DirIcon"
ln -s usr/bin/shaderglaze "$app/AppRun"

echo "== Licences"
doc=$share/doc
install -Dm644 LICENSE "$doc/shaderglaze/LICENSE"
echo adwaita-icon-theme >>/tmp/origins
echo gsettings-desktop-schemas >>/tmp/origins
{
    echo "This AppImage contains files of these Debian 13 packages. Only their debugging"
    echo "symbols and library search paths were changed. Their licences are in the"
    echo "folders next to this one. The source code of each is at"
    echo "https://snapshot.debian.org/package/SOURCE/VERSION/"
    echo
    sort -u /tmp/origins | while read -r package; do
        install -Dm644 "/usr/share/doc/$package/copyright" "$doc/$package/copyright"
        dpkg-query -W -f '${binary:Package}: ${source:Package} ${source:Version}\n' "$package" | head -1
    done
    echo
    echo "It starts with the AppImage runtime, which has the MIT licence and contains"
    echo "libfuse, squashfuse, musl, zlib and zstd:"
    echo "https://github.com/AppImage/type2-runtime"
} >"$doc/shaderglaze/libraries.txt"
cargo "+$RUST" metadata --format-version 1 --locked \
    --filter-platform x86_64-unknown-linux-gnu | python3 packaging/appimage/crates.py "$doc/shaderglaze"

echo "== AppImage"
curl -fsSL "$RUNTIME" -o /tmp/runtime
echo "$RUNTIME_SHA256  /tmp/runtime" | sha256sum -c --quiet
find "$app" -exec touch -hd "@${SOURCE_DATE_EPOCH:-0}" {} +
result=/out/Shaderglaze-$version-x86_64.AppImage
mksquashfs "$app" /tmp/files -quiet -no-progress -root-owned -noappend \
    -comp zstd -Xcompression-level 19 -mkfs-time "${SOURCE_DATE_EPOCH:-0}"
cat /tmp/runtime /tmp/files >"$result"
chmod 755 "$result"

needed=$(find "$app" -type f \( -name '*.so*' -o -name shaderglaze \) -exec objdump -T {} + |
    grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -1)
echo "$(basename "$result"): $(du -h "$result" | cut -f1), needs $needed"
ls "$lib" >/out/libraries.txt
