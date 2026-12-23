#!/bin/sh
# Installs or updates claudeconnect on macOS or Linux and registers it with Claude Code.
#   curl -fsSL https://raw.githubusercontent.com/nx01-600/claudeconnect/main/install.sh | sh
# From a clone of the repository it builds that code (needs Rust), or downloads the latest
# release if it can't:
#   sh install.sh
set -eu
repo=nx01-600/claudeconnect

command -v claude >/dev/null 2>&1 || { echo "Claude Code (claude) is not on PATH. Install it first: https://code.claude.com"; exit 1; }

# Update an existing copy where it is, so an old one never stays ahead on PATH.
dir="$HOME/.claudeconnect/bin"
current=$(command -v claudeconnect || true)
if [ -n "$current" ] && [ -w "$(dirname "$current")" ]; then dir=$(dirname "$current"); fi
mkdir -p "$dir"
new="$dir/claudeconnect.download"

built=
case "$0" in
  *install.sh)
    src=$(cd "$(dirname "$0")" && pwd)
    if [ -f "$src/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
      echo "Building from $src (a few minutes the first time)"
      if cargo build --release --locked --manifest-path "$src/Cargo.toml" --target-dir "$src/target"; then
        cp "$src/target/release/claudeconnect" "$new"
        built=1
      else
        echo "The build failed, downloading the latest release instead."
      fi
    fi ;;
esac

if [ -z "$built" ]; then
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) asset=claudeconnect-macos-aarch64 ;;
    Darwin-x86_64) asset=claudeconnect-macos-x86_64 ;;
    Linux-x86_64) asset=claudeconnect-linux-x86_64 ;;
    *) echo "No prebuilt binary for $(uname -s) $(uname -m). Build from source: cargo install --git https://github.com/$repo"; exit 1 ;;
  esac
  echo "Downloading $asset"
  curl -fsSL "https://github.com/$repo/releases/latest/download/$asset" -o "$new"
fi
chmod +x "$new"
mv -f "$new" "$dir/claudeconnect"

"$dir/claudeconnect" install
