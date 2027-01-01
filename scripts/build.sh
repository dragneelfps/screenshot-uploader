#!/usr/bin/env bash
set -euo pipefail

: "${SU_GOOGLE_CLIENT_ID:?Set SU_GOOGLE_CLIENT_ID before building a distributable app}"
: "${SU_GOOGLE_CLIENT_SECRET:?Set SU_GOOGLE_CLIENT_SECRET before building a distributable app}"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
output="${OUTPUT:-build/screenshot-uploader}"
if [[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* || "$(uname -s)" == CYGWIN* ]]; then
    output="${OUTPUT:-build/screenshot-uploader.exe}"
fi

cd "$root"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
previous_rustflags="${RUSTFLAGS:-}"
c_flags="--remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$rustup_home=/rustup --remap-path-prefix=$root=."
export RUSTFLAGS="${previous_rustflags:+$previous_rustflags }$c_flags"
export CFLAGS="${CFLAGS:+$CFLAGS }-ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$rustup_home=/rustup -ffile-prefix-map=$root=."
export CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }-ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$rustup_home=/rustup -ffile-prefix-map=$root=."

if [[ ! -d node_modules ]]; then
    echo "Installing frontend dependencies..."
    npm ci
fi

echo "Building Svelte frontend..."
npm run build

echo "Building Rust/Tauri application with the bundled Google OAuth client..."
(
    cd src-tauri
    cargo build --release --features custom-protocol
)

mkdir -p "$(dirname "$output")"
binary="src-tauri/target/release/screenshot-uploader"
if [[ -f "${binary}.exe" ]]; then
    binary="${binary}.exe"
fi
cp "$binary" "$output"
if grep -a -F -q -- "$cargo_home" "$output" || grep -a -F -q -- "$root" "$output"; then
    echo "Embedded build path detected in $output. Build with --remap-path-prefix." >&2
    exit 1
fi
echo "Path scan passed: $output"
echo "Build complete: $output"
