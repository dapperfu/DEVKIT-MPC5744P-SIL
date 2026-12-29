# On Windows, run GNU make from MSYS2; `make install` goes beside the toolchain.
WINDOWS := $(findstring _NT,$(shell uname -s))
BIN := devkit-mpc5744p-sil$(if $(WINDOWS),.exe)
PREFIX ?= $(if $(WINDOWS),C:/e200-toolchain,$(HOME)/.local)
ifdef WINDOWS
# Git Bash passes MSYS2's make no TMP; the linker then writes to C:\WINDOWS.
export TMP := $(or $(TMP),$(shell cygpath -w /tmp))
export TEMP := $(TMP)
endif
BINDIR := $(PREFIX)/bin
# cargo install puts trunk in ~/.cargo/bin, which is not always on PATH.
TRUNK ?= $(shell command -v trunk 2>/dev/null || echo $(HOME)/.cargo/bin/trunk)

RELEASE := $(subst \,/,$(or $(CARGO_TARGET_DIR),target))/release

.PHONY: all build win web install uninstall clean

all: build

build:
	cargo build --release
	cp $(RELEASE)/$(BIN) ./$(BIN)

# Windows program and its installer for C:\e200-toolchain, in build/win
# (needs NSIS: pacman -S mingw-w64-ucrt-x86_64-nsis)
win:
	cargo build --release --locked
	sh packaging/win.sh $(RELEASE)/$(BIN)

# Browser board view into docs/sil/ (needs: rustup target add wasm32-unknown-unknown; cargo install trunk)
web:
	@test -x "$(TRUNK)" || { echo "trunk not found: run 'cargo install trunk --locked' or set TRUNK=/path/to/trunk"; exit 1; }
	cd docs/wasm && "$(TRUNK)" build --release

install: build
	install -Dm755 $(BIN) $(BINDIR)/$(BIN)

uninstall:
	rm -f $(BINDIR)/$(BIN)

clean:
	cargo clean
	rm -f $(BIN)
	rm -rf build/win
