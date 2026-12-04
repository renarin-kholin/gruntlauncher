#!/usr/bin/env bash
# Fails if a Linux release binary would not run on older distributions:
# it must not need a glibc newer than the given version, nor link the
# system OpenSSL (OpenSSL 3 is missing on many still-supported distros).
#
# Usage: scripts/check-linux-compat.sh <binary> <max-glibc-version>
set -euo pipefail

binary=$1
max_glibc=$2

needed=$(objdump -T "$binary" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/^GLIBC_//' | sort -Vu | tail -n1)
highest=$(printf '%s\n%s\n' "$needed" "$max_glibc" | sort -V | tail -n1)
if [ "$highest" != "$max_glibc" ]; then
    echo "error: $binary needs glibc $needed, newer than the supported $max_glibc" >&2
    exit 1
fi

if objdump -p "$binary" | grep -E 'NEEDED +lib(ssl|crypto)\.so' >&2; then
    echo "error: $binary links the system OpenSSL; use rustls instead" >&2
    exit 1
fi

echo "ok: $binary needs glibc $needed (max $max_glibc) and does not link OpenSSL"
