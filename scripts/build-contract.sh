#!/usr/bin/env bash
# Reproducible wasm32v1-none build of the pool payout contract.
# Unsets RUSTFLAGS so only .cargo/config.toml and build.rs supply linker flags.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$(pwd)"

unset RUSTFLAGS
unset CARGO_ENCODED_RUSTFLAGS

export CARGO_INCREMENTAL=0
target="${CARGO_TARGET_DIR:-$root/target}/pool-payout-wasm"
export CARGO_TARGET_DIR="$target"

build_once() {
  local dir="$1"
  CARGO_TARGET_DIR="$dir" cargo build --quiet --release --locked \
    --manifest-path "$root/contracts/pool-payout/Cargo.toml" \
    --target wasm32v1-none
}

build_once "$target"
wasm="$target/wasm32v1-none/release/pool_payout.wasm"
if [[ ! -f "$wasm" ]]; then
  echo "missing $wasm" >&2
  exit 1
fi

# Second independent build for byte reproducibility.
target2="${target}-repro"
rm -rf "$target2"
build_once "$target2"
wasm2="$target2/wasm32v1-none/release/pool_payout.wasm"
if ! cmp -s "$wasm" "$wasm2"; then
  echo "wasm is not byte-reproducible" >&2
  exit 1
fi

python3 - "$wasm" <<'PY'
import sys
path = sys.argv[1]
data = open(path, "rb").read()
if data[:4] != b"\x00asm":
    raise SystemExit("not a wasm module")

def leb(buf, i):
    n = 0
    s = 0
    while True:
        b = buf[i]
        i += 1
        n |= (b & 0x7f) << s
        if b < 0x80:
            return n, i
        s += 7

i = 8
max_pages = None
while i < len(data):
    sec = data[i]
    i += 1
    size, i = leb(data, i)
    end = i + size
    if sec == 5:  # memory
        count, i = leb(data, i)
        if count != 1:
            raise SystemExit(f"expected 1 memory, got {count}")
        flags, i = leb(data, i)
        initial, i = leb(data, i)
        if flags & 1 == 0:
            raise SystemExit("memory has no declared maximum")
        maximum, i = leb(data, i)
        max_pages = maximum
        if maximum > 64:
            raise SystemExit(f"memory max {maximum} pages exceeds 64")
    i = end
if max_pages is None:
    raise SystemExit("no memory section")
print(f"memory_max_pages={max_pages}")
PY

mkdir -p "$root/contracts/pool-payout/fixtures"
cp "$wasm" "$root/contracts/pool-payout/fixtures/pool_payout.wasm"

bytes=$(wc -c < "$wasm")
sha=$(sha256sum "$wasm" | cut -d' ' -f1)
code=$(python3 - "$wasm" <<'PY'
import hashlib, sys
data = open(sys.argv[1], "rb").read()
tag = b"BBC/v1/contract-code"
h = hashlib.sha3_256(bytes([len(tag)]) + tag + data).hexdigest()
print(h)
PY
)
echo "wasm_bytes=$bytes"
echo "sha256=$sha"
echo "bbc_code_hash=$code"
echo "fixture=$root/contracts/pool-payout/fixtures/pool_payout.wasm"
