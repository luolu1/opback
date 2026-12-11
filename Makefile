BIN_DIR := bin
VERSION ?= v0.1.1
CARGO   ?= cargo
GO      ?= go

# The Rust crates read OPBACK_VERSION at compile time (see build.rs).
export OPBACK_VERSION := $(VERSION)

# Agent binaries for macOS/Windows are still produced from the Go sources: the
# Rust agent needs a full cross toolchain (and a C compiler for ring) on those
# targets, whereas Go cross-compiles them with no extra packages. They are only
# served by the panel's installer, never run in this repo's CI.
LEGACY_GO_AGENTS := darwin-arm64 darwin-amd64 windows-amd64

.PHONY: all build panel agent test vet fmt clean cross cross-linux agents-legacy \
        go-build go-panel go-agent go-test go-vet

all: build

# ---- Rust (default) ------------------------------------------------------

build: panel agent

panel:
	@mkdir -p $(BIN_DIR)
	$(CARGO) build --release -p opback-panel
	cp target/release/opback-panel $(BIN_DIR)/opback-panel

agent:
	@mkdir -p $(BIN_DIR)
	$(CARGO) build --release -p opback-agent
	cp target/release/opback-agent $(BIN_DIR)/opback-agent

test:
	$(CARGO) test --workspace

vet:
	$(CARGO) check --workspace --all-targets

fmt:
	$(CARGO) fmt --all

clean:
	rm -rf $(BIN_DIR) target

# Everything the installer can serve: Rust-built Linux agents plus the
# Go-built macOS/Windows ones.
cross: cross-linux agents-legacy

# Cross-compile the agent for common Linux platforms. Requires the matching
# rustup target and a cross linker (e.g. gcc-aarch64-linux-gnu). The panel's
# installer serves the files as opback-agent-linux-<arch>.
cross-linux:
	@mkdir -p $(BIN_DIR)
	@set -eux; \
	for spec in \
	  amd64:x86_64-unknown-linux-gnu:x86_64-linux-gnu-gcc \
	  arm64:aarch64-unknown-linux-gnu:aarch64-linux-gnu-gcc \
	  arm:armv7-unknown-linux-gnueabihf:arm-linux-gnueabihf-gcc; do \
	  arch=$${spec%%:*}; rest=$${spec#*:}; target=$${rest%%:*}; cc=$${rest#*:}; \
	  rustup target add "$$target" >/dev/null 2>&1 || true; \
	  if ! command -v "$$cc" >/dev/null 2>&1; then \
	    echo "跳过 $$target：未找到交叉编译器 $$cc（Debian/Ubuntu: apt install gcc-$${cc%%-gcc}-linux-gnu）" >&2; \
	    continue; \
	  fi; \
	  envvar=$$(echo "$$target" | tr 'a-z-' 'A-Z_'); \
	  env CARGO_TARGET_$${envvar}_LINKER="$$cc" \
	    $(CARGO) build --release -p opback-agent --target "$$target"; \
	  cp "target/$$target/release/opback-agent" "$(BIN_DIR)/opback-agent-linux-$$arch"; \
	done

# macOS / Windows agents from the Go sources (pure Go, no cgo, no extra tools).
agents-legacy:
	@mkdir -p $(BIN_DIR)
	@set -eux; \
	for spec in $(LEGACY_GO_AGENTS); do \
	  os=$${spec%%-*}; arch=$${spec#*-}; \
	  case "$$os" in \
	    darwin) goarch=$$arch;; \
	    windows) goarch=$$arch;; \
	  esac; \
	  out="$(BIN_DIR)/opback-agent-$$os-$$arch"; \
	  [ "$$os" = windows ] && out="$$out.exe"; \
	  echo "构建 $$out"; \
	  CGO_ENABLED=0 GOOS=$$os GOARCH=$$goarch $(GO) build -trimpath \
	    -ldflags "-s -w -X opback/internal/agent.Version=$(VERSION)" \
	    -o "$$out" ./cmd/agent; \
	done

# ---- Legacy Go build (kept for rollback until the Rust port is signed off) --

go-build: go-panel go-agent

go-panel:
	@mkdir -p $(BIN_DIR)
	CGO_ENABLED=0 $(GO) build -trimpath -ldflags "-s -w -X main.version=$(VERSION)" \
	  -o $(BIN_DIR)/opback-panel-go ./cmd/panel

go-agent:
	@mkdir -p $(BIN_DIR)
	CGO_ENABLED=0 $(GO) build -trimpath -ldflags "-s -w -X opback/internal/agent.Version=$(VERSION)" \
	  -o $(BIN_DIR)/opback-agent-go ./cmd/agent

go-test:
	$(GO) test ./...

go-vet:
	$(GO) vet ./...
