BIN := devkit-mpc5744p-sil
PREFIX ?= $(HOME)/.local
BINDIR := $(PREFIX)/bin

.PHONY: all build install uninstall clean

all: build

build:
	cargo build --release
	cp target/release/$(BIN) ./$(BIN)

install: build
	install -Dm755 $(BIN) $(BINDIR)/$(BIN)

uninstall:
	rm -f $(BINDIR)/$(BIN)

clean:
	cargo clean
	rm -f $(BIN)
