BIN := devkit-mpc5744p-sil
PREFIX ?= $(HOME)/.local
BINDIR := $(PREFIX)/bin

.PHONY: all build web install uninstall clean

all: build

build:
	cargo build --release
	cp target/release/$(BIN) ./$(BIN)

# Browser board view into docs/sil/ (needs: rustup target add wasm32-unknown-unknown; cargo install trunk)
web:
	cd docs/wasm && trunk build --release

install: build
	install -Dm755 $(BIN) $(BINDIR)/$(BIN)

uninstall:
	rm -f $(BINDIR)/$(BIN)

clean:
	cargo clean
	rm -f $(BIN)
