#!/usr/bin/env bash
# Fails when a Linux binary needs a newer glibc than Ubuntu 22.04 (2.35) / Debian 12 (2.36) have.
# Weak symbol versions do not count: the loader accepts a binary without them.
# Usage: check-max-glibc.sh <elf>...
set -euo pipefail

max_allowed="2.35"
[ "$#" -gt 0 ] || { echo "Usage: check-max-glibc.sh <elf>..." >&2; exit 2; }

for elf in "$@"; do
  max_glibc="$(readelf -V "$elf" \
    | awk '/Name: GLIBC_/ && !/Flags: WEAK/ { for (i = 1; i <= NF; i++) if ($i ~ /^GLIBC_/) print $i }' \
    | sed 's/^GLIBC_//' | sort -uV | tail -n1)"
  echo "$elf max non-weak GLIBC: ${max_glibc:-none}"
  if [ -n "$max_glibc" ] && ! dpkg --compare-versions "$max_glibc" le "$max_allowed"; then
    echo "$elf requires GLIBC_$max_glibc (> $max_allowed), breaking Ubuntu 22.04 / Debian 12." >&2
    exit 1
  fi
done
