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
echo "Build complete: $output"
