#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
case "${1:-x86_64}" in
    x86_64) target=x86_64-unknown-linux-musl ;;
    aarch64) target=aarch64-unknown-linux-musl
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-rust-lld}" ;;
    *) echo "Usage: $0 [x86_64|aarch64]" >&2; exit 2 ;;
esac

cargo build --manifest-path "$root/guest-agent/Cargo.toml" --locked --release \
    --target "$target" --target-dir "$root/target/guest-agent"

binary="$root/target/guest-agent/$target/release/remu-guest-agent"
if readelf -l "$binary" | grep -q 'INTERP'; then
    echo "Guest agent unexpectedly requires a dynamic loader" >&2
    exit 1
fi
if readelf -d "$binary" | grep -q 'NEEDED'; then
    echo "Guest agent unexpectedly requires shared libraries" >&2
    exit 1
fi
file "$binary"
echo "$binary"
