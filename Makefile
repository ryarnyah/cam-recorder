# Development and packaging helpers.
#
# Debian packages are built inside a Debian Trixie container matching the target
# appliance (Raspberry Pi OS Trixie, glibc 2.41); see docker/Dockerfile.deb.
# Requires Docker (or Podman), rustup (>= 1.101) and cargo-deb on the host.

DOCKER      ?= $(shell command -v docker || command -v podman)
IMAGE       ?= camrec-deb-build:trixie
TARGET      ?= aarch64-unknown-linux-gnu
CARGO_HOME  ?= $(HOME)/.cargo
RUSTUP_HOME ?= $(HOME)/.rustup

.PHONY: all build test clippy deb-image deb deb-arm64 deb-armhf deb-amd64 clean

all: build

build:
	cargo build --release

test:
	cargo test --all-targets

clippy:
	cargo clippy --all-targets -- -D warnings

deb-image: docker/Dockerfile.deb
	$(DOCKER) build -t $(IMAGE) -f $< .

deb: deb-image
	$(DOCKER) run --rm \
		--user $(shell id -u):$(shell id -g) \
		-v "$(CURDIR):/work" \
		-v "$(CARGO_HOME):/home/build/.cargo" \
		-v "$(RUSTUP_HOME):/home/build/.rustup:ro" \
		-e HOME=/home/build \
		-e CARGO_HOME=/home/build/.cargo \
		-e RUSTUP_HOME=/home/build/.rustup \
		-w /work $(IMAGE) \
		sh -c 'export PATH="/home/build/.cargo/bin:$$PATH"; cargo deb --target $(TARGET) --multiarch foreign'

deb-arm64:
	$(MAKE) deb TARGET=aarch64-unknown-linux-gnu

deb-armhf:
	$(MAKE) deb TARGET=armv7-unknown-linux-gnueabihf

deb-amd64:
	$(MAKE) deb TARGET=x86_64-unknown-linux-gnu

clean:
	cargo clean
