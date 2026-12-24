#!/bin/sh
# Packs a release build into dist/RustCord-<version>-linux-<arch>.tar.gz with
# its .sha256. Run from the repository root after
# `cargo build --release -p rustcord`.
#
# VERSION and BINARY override Cargo.toml's version and the program packed. A
# release the updater can use needs its full version, mod number included
# (`updater::VERSION`, as in VERSION=0.4.56.8).
set -eu

version=${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)}
binary=${BINARY:-target/release/rustcord}
arch=$(uname -m)
case "$arch" in
    x86_64|aarch64) ;;
    *) echo "Unsupported architecture: $arch" >&2; exit 1 ;;
esac
name="RustCord-$version-linux-$arch"
stage="dist/$name"

rm -rf "$stage"
mkdir -p "$stage"
install -m 755 "$binary" "$stage/rustcord"
install -m 644 apps/rustcord/assets/icon-256.png "$stage/rustcord.png"
install -m 644 packaging/linux/rustcord.desktop "$stage/rustcord.desktop"
install -m 755 packaging/linux/install.sh "$stage/install.sh"
install -m 644 LICENSE "$stage/LICENSE"
install -m 644 THIRD_PARTY_NOTICES.md "$stage/THIRD_PARTY_NOTICES.md"

tar -C dist -czf "dist/$name.tar.gz" "$name"
(cd dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
rm -rf "$stage"
echo "dist/$name.tar.gz"
