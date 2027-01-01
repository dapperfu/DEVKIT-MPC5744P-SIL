#!/bin/sh
# Pack the Linux program into one .deb, in build/deb. `make deb` builds the
# program and runs this. Build on the oldest Ubuntu to support: a program needs
# the C library it was built with, or a newer one.
set -eu

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
cd "$root"
name=devkit-mpc5744p-sil
program=${1:-target/release/$name}

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
# A build between releases sorts before the release (~).
if [ "$(git describe --tags --exact-match 2>/dev/null)" != "v$version" ] || [ -n "$(git status --porcelain)" ]; then
    version=$version~$(date -u +%Y%m%d%H%M%S).$(git rev-parse --short HEAD)
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
pkg=$tmp/pkg
share=$pkg/usr/share/$name
install -Dm755 "$program" "$pkg/usr/bin/$name"
strip "$pkg/usr/bin/$name"
install -Dm644 README.md "$share/README.md"
# The examples name the ELF as ../Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf.
install -Dm644 docs/wasm/programs/Hello_World_FreeRTOS.elf "$share/Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf"
for f in examples/*.toml examples/*.py examples/*.m; do
    install -Dm644 "$f" "$share/$f"
done
install -Dm644 packaging/$name.desktop "$pkg/usr/share/applications/$name.desktop"

mkdir "$tmp/debian"
printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' $name $name > "$tmp/debian/control"
linked=$(cd "$tmp" && dpkg-shlibdeps -O "pkg/usr/bin/$name" | sed -n 's/^shlibs:Depends=//p')
[ -n "$linked" ] || { echo "make deb: no dependencies were found" >&2; exit 1; }
# Opened at run time, for X11, Wayland and OpenGL, so dpkg-shlibdeps cannot see
# them. The names are the same in Ubuntu 24.04 and 26.04.
opened="libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-egl1, libgl1, libegl1"

mkdir "$pkg/DEBIAN"
cat > "$pkg/DEBIAN/control" <<CONTROL
Package: $name
Version: $version
Architecture: $(dpkg --print-architecture)
Maintainer: dapperfu <dapperfu@users.noreply.github.com>
Installed-Size: $(du -sk "$pkg/usr" | cut -f1)
Depends: $linked, $opened
Recommends: xdg-desktop-portal, ffmpeg, python3
Section: devel
Priority: optional
Homepage: https://github.com/dapperfu/DEVKIT-MPC5744P-SIL
Description: board view of the NXP DEVKIT-MPC5744P on a simulator
 Runs the ELF file that you would flash on a simulated chip and board, with
 LEDs, buttons, a potentiometer, CAN over SocketCAN, plots and recordings.
CONTROL
find "$pkg" -type d -exec chmod 755 {} +

mkdir -p build/deb
out=build/deb/${name}_${version}_$(dpkg --print-architecture).deb
dpkg-deb --root-owner-group --build "$pkg" "$out" >&2
echo "$out"
