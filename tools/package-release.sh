#!/usr/bin/env bash
# Build the release package in AlmaLinux 8 so that it runs on glibc 2.28 and later.
set -euo pipefail

cd "$(dirname "$0")/.."
out=${1:-dist}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/desktop/Cargo.toml)
name=fixtester-v$version-linux-x86_64.tar.gz
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

tools/native-smoke.sh alma "$stage/fixtester/fixtester"
tools/check-glibc.sh "$stage/fixtester/fixtester" 2.28
install -m 0755 tools/package/start.sh tools/package/kill.sh "$stage/fixtester/"
install -m 0644 README.md "$stage/fixtester/"
install -D -m 0644 -t "$stage/fixtester/LICENSES" LICENSES/*

mkdir -p "$out"
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$out/$name" fixtester
(cd "$out" && sha256sum "$name" >SHA256SUMS && cat SHA256SUMS)
