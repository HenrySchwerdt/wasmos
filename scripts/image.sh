#!/bin/sh
# Build image/ from the official Ubuntu Base tarball.
set -eu
cd "$(dirname "$0")/.."
name=ubuntu-base-26.04.1-base-riscv64.tar.gz
url=https://cdimage.ubuntu.com/ubuntu-base/releases/26.04/release
mkdir -p target/download
cd target/download
[ -f "$name" ] || curl -fsSLO "$url/$name"
curl -fsSL "$url/SHA256SUMS" | grep "$name" | sha256sum -c -
cd ../..
cargo run --release -p wasmos-cli -- mkimage "target/download/$name" image
