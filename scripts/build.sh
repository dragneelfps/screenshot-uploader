#!/usr/bin/env bash
set -euo pipefail

: "${SU_GOOGLE_CLIENT_ID:?Set SU_GOOGLE_CLIENT_ID before building a distributable app}"
: "${SU_GOOGLE_CLIENT_SECRET:?Set SU_GOOGLE_CLIENT_SECRET before building a distributable app}"

output="${OUTPUT:-build/screenshot-uploader}"
mkdir -p "$(dirname "$output")"

ldflags="-X screenshot-uploader/internal/oauthconfig.DefaultClientID=${SU_GOOGLE_CLIENT_ID} -X screenshot-uploader/internal/oauthconfig.DefaultClientSecret=${SU_GOOGLE_CLIENT_SECRET}"

echo "Building $output with the bundled Google OAuth client..."
CGO_ENABLED=1 go build -trimpath -ldflags "$ldflags" -o "$output" ./cmd/screenshot-uploader
echo "Build complete: $output"
