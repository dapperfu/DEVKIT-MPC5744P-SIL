BIN := devkit-mpc5744p-sil
PREFIX ?= $(HOME)/.local
BINDIR := $(PREFIX)/bin
# cargo install puts trunk in ~/.cargo/bin, which is not always on PATH.
TRUNK ?= $(shell command -v trunk 2>/dev/null || echo $(HOME)/.cargo/bin/trunk)

.PHONY: all build web install uninstall clean

all: build

build:
	cargo build --release
	cp target/release/$(BIN) ./$(BIN)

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
