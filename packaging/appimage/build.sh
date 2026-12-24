#!/bin/bash
# Builds target/appimage/Shaderglaze-VERSION-x86_64.AppImage in a container.
#
# An AppImage uses the C library of the system it runs on, which has to be at
# least as new as the one it was built with. Debian 13 is the oldest system with
# the GTK that Shaderglaze needs, so that is where it is built.
set -euo pipefail
cd "$(dirname "$0")/../.."
engine=${ENGINE:-$(command -v podman || command -v docker)}
mkdir -p target/appimage/cache
exec "$engine" run --rm \
    --security-opt label=disable \
    -v "$PWD:/src:ro" \
    -v "$PWD/target/appimage:/out" \
    -v "$PWD/target/appimage/cache:/cache" \
    docker.io/library/debian:13 /src/packaging/appimage/inside.sh
