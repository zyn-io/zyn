#!/usr/bin/env bash
# Build every example program for riscv32im and copy it where objectvm's
# tests load it (objectvm/tests/programs/<name>.elf). The ELFs are committed:
# the VM's tests run real compiled programs without needing this target.
#
#   bash programs/build.sh          build and copy
#   bash programs/build.sh --check  build and fail if a committed ELF differs
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
out="$here/../objectvm/tests/programs"
cd "$here"
rustup target list --installed | grep -qx riscv32im-unknown-none-elf || {
  echo "needs the target: rustup target add riscv32im-unknown-none-elf" >&2; exit 1; }
cargo build --release --quiet
mkdir -p "$out"
status=0
for dir in examples/*/; do
  name="$(basename "$dir")"
  elf="target/riscv32im-unknown-none-elf/release/$name"
  if [[ "${1:-}" == "--check" ]]; then
    if ! cmp -s "$elf" "$out/$name.elf"; then echo "differs: $name" >&2; status=1; fi
  else
    cp "$elf" "$out/$name.elf"
    printf '%-10s %6d bytes\n' "$name" "$(wc -c < "$elf")"
  fi
done
exit $status
