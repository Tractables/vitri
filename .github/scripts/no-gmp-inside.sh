#!/bin/sh
# Check that a binary loads GMP and MPFR rather than carrying them inside it.
#
#     no-gmp-inside.sh <elf> [gmp-library...]
#
# GMP and MPFR are LGPL and are linked dynamically, always, so nothing built
# here may define their symbols. Two checks, and a binary has to pass both:
# no defined symbol is named like one of theirs, and, when the libraries it is
# supposed to load are given, it defines none of the symbols they export.
# Needs nm.
set -eu
export LC_ALL=C

if [ "$#" -lt 1 ]; then
  echo "usage: no-gmp-inside.sh <elf> [gmp-library...]" >&2
  exit 2
fi
elf=$1
shift

if ! command -v nm > /dev/null 2>&1; then
  echo "no-gmp-inside.sh: nm is not on PATH" >&2
  exit 1
fi
if [ ! -f "$elf" ]; then
  echo "no-gmp-inside.sh: $elf is not a regular file" >&2
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Both tables: a static archive folded into the binary leaves its symbols in
# the symbol table, a shared object exports them in the dynamic one. Either
# table may be absent (for example a stripped shared object keeps only the
# dynamic table), so collect both and fail closed if nothing could be read.
{
  nm --defined-only "$elf" 2> /dev/null || true
  nm -D --defined-only "$elf" 2> /dev/null || true
} > "$work/raw"
awk 'NF == 3 { print $3 }' "$work/raw" | sort -u > "$work/defined"
if [ ! -s "$work/defined" ]; then
  echo "no-gmp-inside.sh: could not read any defined symbols from $elf" >&2
  exit 1
fi

if grep -Eq ' [A-Za-z] (__gmp[a-z]*_|mpfr_)' "$work/raw"; then
  echo "$elf defines GMP or MPFR functions" >&2
  exit 1
fi

[ "$#" -gt 0 ] || exit 0

for library in "$@"; do
  if [ ! -f "$library" ]; then
    echo "no-gmp-inside.sh: $library is not a regular file" >&2
    exit 1
  fi
done
for library in "$@"; do
  nm -D --defined-only "$library"
done |
  awk 'NF == 3 && $2 ~ /^[TDRB]$/ && $3 !~ /^(_init|_fini|_edata|_end|__bss_start)$/ { print $3 }' |
  sort -u > "$work/exported"
if [ ! -s "$work/exported" ]; then
  echo "the given libraries export no symbols" >&2
  exit 1
fi
both=$(comm -12 "$work/exported" "$work/defined")
if [ -n "$both" ]; then
  echo "$elf defines symbols GMP exports, e.g. $(echo "$both" | head -n 3 | tr '\n' ' ')" >&2
  exit 1
fi
echo "$elf defines none of the $(wc -l < "$work/exported") symbols GMP exports"
