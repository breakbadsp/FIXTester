#!/usr/bin/env bash
# Fail if BINARY needs a glibc newer than MAX (default 2.28, AlmaLinux 8).
set -euo pipefail

binary=${1:?Usage: $0 BINARY [MAX_GLIBC]}
max=${2:-2.28}
found=$(objdump -T "$binary" | sed -n 's/.*(GLIBC_\([0-9.]*\)).*/\1/p' | sort -V | tail -n 1)
if [[ -z "$found" || $(printf '%s\n' "$found" "$max" | sort -V | tail -n 1) != "$max" ]]; then
    echo "$binary needs glibc ${found:-unknown}; the limit is $max." >&2
    exit 1
fi
echo "Maximum glibc symbol version: $found"
