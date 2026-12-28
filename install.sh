#!/bin/sh
# Installs nullconvert to ~/.local/bin (or $NULLCONVERT_BIN).
set -eu
repo="${NULLCONVERT_REPO:-thenullfault/nullconvert}"
bin="${NULLCONVERT_BIN:-$HOME/.local/bin}"

case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) echo "No build for $(uname -m). Try: cargo install --git https://github.com/$repo" >&2; exit 1 ;;
esac
case "$(uname -s)" in
  Linux) target="$arch-unknown-linux-musl" ;;
  Darwin) target="$arch-apple-darwin" ;;
  *) echo "On Windows, use install.ps1" >&2; exit 1 ;;
esac

file="nullconvert-$target.tar.gz"
base="https://github.com/$repo/releases/latest/download"
tmp="$(mktemp -d)"
trap 'rm -r "$tmp"' EXIT
curl -fsSL "$base/$file" -o "$tmp/$file"
curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"
cd "$tmp"
grep " $file\$" SHA256SUMS > expected
if command -v sha256sum >/dev/null; then sha256sum -c expected >/dev/null; else shasum -a 256 -c expected >/dev/null; fi
tar -xzf "$file"
mkdir -p "$bin"
mv nullconvert "$bin/nullconvert"

echo "Installed $bin/nullconvert"
case ":$PATH:" in
  *":$bin:"*) echo "Run: nullconvert spotify deezer" ;;
  *) echo "Add it to your PATH: export PATH=\"$bin:\$PATH\"" ;;
esac
