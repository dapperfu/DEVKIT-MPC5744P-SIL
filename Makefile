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
# cargo install puts programs in ~/.cargo/bin, which is not always on PATH.
WASM_BINDGEN ?= $(shell command -v wasm-bindgen 2>/dev/null || echo $(HOME)/.cargo/bin/wasm-bindgen)
PYTHON ?= python3

RELEASE := $(subst \,/,$(or $(CARGO_TARGET_DIR),target))/release

.PHONY: all build win deb web install uninstall clean

all: build

build:
	cargo build --release
	cp $(RELEASE)/$(BIN) ./$(BIN)

# Windows program and its installer for C:\e200-toolchain, in build/win
# (needs NSIS: pacman -S mingw-w64-ucrt-x86_64-nsis)
win:
	cargo build --release --locked
	sh packaging/win.sh $(RELEASE)/$(BIN)

# Ubuntu package, in build/deb
deb:
	cargo build --release --locked
	sh packaging/deb.sh $(RELEASE)/$(BIN)

# The simulator as one HTML file, docs/sil/index.html (needs: rustup target add
# wasm32-unknown-unknown; cargo install wasm-bindgen-cli --version 0.2.129; Python 3)
web:
	@test -x "$(WASM_BINDGEN)" || { echo "wasm-bindgen not found: run 'cargo install wasm-bindgen-cli --version 0.2.129 --locked' or set WASM_BINDGEN=/path/to/it"; exit 1; }
	cd docs/wasm && cargo build --release --locked --target wasm32-unknown-unknown --target-dir target
	"$(WASM_BINDGEN)" --target no-modules --no-typescript --out-name sil --out-dir docs/wasm/target/web \
		docs/wasm/target/wasm32-unknown-unknown/release/devkit-mpc5744p-sil-web.wasm
	$(PYTHON) docs/wasm/pack.py docs/wasm/index.html docs/wasm/target/web/sil.js docs/wasm/target/web/sil_bg.wasm docs/sil/index.html

install: build
	install -Dm755 $(BIN) $(BINDIR)/$(BIN)

uninstall:
	rm -f $(BINDIR)/$(BIN)

clean:
	cargo clean
	rm -f $(BIN)
	rm -rf build/win build/deb
