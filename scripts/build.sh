#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

env_file="$root/.env"
if [[ -f "$env_file" ]]; then
    line_number=0
    while IFS= read -r raw_line || [[ -n "$raw_line" ]]; do
        line_number=$((line_number + 1))
        line="${raw_line%$'\r'}"
        line="${line#"${line%%[![:space:]]*}"}"
        line="${line%"${line##*[![:space:]]}"}"
        [[ -z "$line" || "$line" == \#* ]] && continue
        if [[ "$line" == export[[:space:]]* ]]; then
            line="${line#export}"
            line="${line#"${line%%[![:space:]]*}"}"
        fi
        if [[ "$line" != *=* ]]; then
            echo "Invalid line $line_number in .env: expected KEY=VALUE." >&2
            exit 1
        fi
        key="${line%%=*}"
        key="${key#"${key%%[![:space:]]*}"}"
        key="${key%"${key##*[![:space:]]}"}"
        if [[ ! "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
            echo "Invalid key on line $line_number in .env: expected KEY=VALUE." >&2
            exit 1
        fi
        value="${line#*=}"
        value="${value#"${value%%[![:space:]]*}"}"
        value="${value%"${value##*[![:space:]]}"}"
        if [[ "$value" == \"* || "$value" == \'* ]]; then
            quote="${value:0:1}"
            rest="${value:1}"
            if [[ "$rest" != *"$quote"* ]]; then
                echo "Unterminated quoted value on line $line_number in .env." >&2
                exit 1
            fi
            value="${rest%%"$quote"*}"
            after="${rest#*"$quote"}"
            after="${after#"${after%%[![:space:]]*}"}"
            if [[ -n "$after" && "$after" != \#* ]]; then
                echo "Unexpected text after quoted value on line $line_number in .env." >&2
                exit 1
            fi
        else
            value="${value%%[[:space:]]#*}"
            value="${value%"${value##*[![:space:]]}"}"
        fi
        if [[ "$key" == "SU_GOOGLE_CLIENT_ID" || "$key" == "SU_GOOGLE_CLIENT_SECRET" ]]; then
            if [[ -z "${!key:-}" ]]; then
                export "$key=$value"
            fi
        fi
    done < "$env_file"
fi

missing_message="Set SU_GOOGLE_CLIENT_ID and SU_GOOGLE_CLIENT_SECRET in the environment or add KEY=VALUE lines to the gitignored .env file at the repository root (see .env.example). Never pass secrets as command-line arguments."
: "${SU_GOOGLE_CLIENT_ID:?$missing_message}"
: "${SU_GOOGLE_CLIENT_SECRET:?$missing_message}"

output="${OUTPUT:-build/screenshot-uploader}"
if [[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* || "$(uname -s)" == CYGWIN* ]]; then
    output="${OUTPUT:-build/screenshot-uploader.exe}"
fi

cd "$root"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
export CFLAGS="${CFLAGS:+$CFLAGS }-ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$rustup_home=/rustup -ffile-prefix-map=$root=."
export CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }-ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$rustup_home=/rustup -ffile-prefix-map=$root=."

if [[ ! -d node_modules ]]; then
    echo "Installing frontend dependencies..."
    npm ci
fi

echo "Building Svelte frontend..."
npm run build

# C/CMake build outputs cache absolute source paths; rebuild them with the
# current path-trimming flags so cached artifacts cannot reintroduce them.
for crate in aws-lc-sys libsqlite3-sys vswhom-sys; do
    cargo clean --manifest-path src-tauri/Cargo.toml --release -p "$crate" >/dev/null 2>&1 || true
done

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
    echo "Embedded build path detected in $output. Check trim-paths and native compiler prefix maps." >&2
    exit 1
fi
echo "Path scan passed: $output"
echo "Build complete: $output"
