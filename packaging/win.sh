#!/bin/sh
# Put the Windows program in build/win/bin and pack it into one self-extracting
# installer for C:\e200-toolchain. `make win` builds the program and runs this.
# NSIS comes from MSYS2: pacman -S mingw-w64-ucrt-x86_64-nsis
set -eu

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
cd "$root"
name=devkit-mpc5744p-sil

for tool in makensis cygpath objdump; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "make win: $tool not found. It needs Windows with Rust, MSYS2 and NSIS (pacman -S mingw-w64-ucrt-x86_64-{nsis,binutils})" >&2
        exit 1
    }
done

# MSYS2's make run from Git Bash passes no TMP on to this script; makensis then
# tries to write to C:\WINDOWS.
TMP=${TMP:-$(cygpath -w /tmp)}
TEMP=$TMP
export TMP TEMP

bin=build/win/bin
mkdir -p "$bin"
cp "${1:-target/release/$name.exe}" "$bin/$name.exe"
# Only DLLs of Windows itself: another computer may not have others.
if objdump -p "$bin/$name.exe" | grep -iE 'DLL Name: (vcruntime|msvcp|lib|hdf5|cyg|msys)'; then
    echo "make win: $name.exe does not run on its own" >&2
    exit 1
fi

version=$(tr -d '\r' < Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p' | head -n 1)
# Named like the sibling packages: <name>-<tag>_<date><time>[+dirty]-setup.exe
tag=$(git describe --tags --abbrev=0 2>/dev/null || echo "v$version")
dirty=
[ -z "$(git status --porcelain)" ] || dirty=+dirty
out=build/win/$name-${tag}_$(date +%Y%m%d%H%M%S)$dirty-setup.exe

makensis -V2 -WX \
    "-DVERSION=$version" \
    "-DBIN_DIR=$(cygpath -w "$root/$bin")" \
    "-DROOT=$(cygpath -w "$root")" \
    "-DOUT=$(cygpath -w "$root/$out")" \
    "$(cygpath -w "$root/packaging/win.nsi")"
echo "$out"
