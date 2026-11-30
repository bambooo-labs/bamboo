#!/bin/sh
# SPDX-License-Identifier: Elastic-2.0
#
# Install the `bamboo` binary on macOS or Linux (x86_64 or arm64).
#
#   curl -fsSL https://raw.githubusercontent.com/bambooo-labs/bamboo/main/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --service        # also start it in the background
#
# Flags: --version vX.Y.Z (default: latest release), --dir PATH (default:
# ~/.local/bin), --service (run `bamboo service install` afterwards).
# Environment: BAMBOO_VERSION, BAMBOO_INSTALL_DIR, BAMBOO_DOWNLOAD_BASE (a
# mirror of the GitHub release downloads; file:// works, for testing).

set -eu

REPO="bambooo-labs/bamboo"
VERSION="${BAMBOO_VERSION:-latest}"
DIR="${BAMBOO_INSTALL_DIR:-$HOME/.local/bin}"
BASE="${BAMBOO_DOWNLOAD_BASE:-https://github.com/$REPO/releases/download}"
SERVICE=0

say() { printf '%s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
    --dir) DIR="${2:?--dir needs a value}"; shift 2 ;;
    --service) SERVICE=1; shift ;;
    -h|--help) sed -n '3,14p' "$0" 2>/dev/null || true; exit 0 ;;
    *) die "unknown option: $1" ;;
  esac
done

case "$(uname -s)" in
  Darwin) os="apple-darwin" ;;
  Linux) os="unknown-linux-gnu" ;;
  *) die "unsupported OS $(uname -s): build from source with 'cargo install --path crates/bamboo-cli'" ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch="x86_64" ;;
  arm64|aarch64) arch="aarch64" ;;
  *) die "unsupported CPU $(uname -m)" ;;
esac
target="$arch-$os"

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
  fetch_stdout() { curl -fsSL --retry 3 "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
  fetch_stdout() { wget -q -O - "$1"; }
else
  die "curl or wget is required"
fi

if [ "$VERSION" = "latest" ]; then
  VERSION="$(fetch_stdout "https://api.github.com/repos/$REPO/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$VERSION" ] || die "could not find the latest release; pass --version vX.Y.Z"
fi
case "$VERSION" in v*) ;; *) VERSION="v$VERSION" ;; esac

name="bamboo-$VERSION-$target"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Downloading $name"
fetch "$BASE/$VERSION/$name.tar.gz" "$tmp/$name.tar.gz" || die "download failed: $BASE/$VERSION/$name.tar.gz"
fetch "$BASE/$VERSION/$name.tar.gz.sha256" "$tmp/$name.tar.gz.sha256" || die "checksum download failed"

expected="$(cut -d ' ' -f 1 < "$tmp/$name.tar.gz.sha256")"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$tmp/$name.tar.gz" | cut -d ' ' -f 1)"
else
  actual="$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d ' ' -f 1)"
fi
[ -n "$expected" ] && [ "$expected" = "$actual" ] || die "checksum mismatch for $name.tar.gz (expected $expected, got $actual)"

tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
[ -f "$tmp/$name/bamboo" ] || die "the archive does not contain $name/bamboo"
mkdir -p "$DIR"
install -m 0755 "$tmp/$name/bamboo" "$DIR/bamboo"
say "Installed $DIR/bamboo ($VERSION)"

case ":$PATH:" in
  *":$DIR:"*) ;;
  *) say "Add $DIR to your PATH, e.g.: echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.profile" ;;
esac

if [ "$SERVICE" = 1 ]; then
  "$DIR/bamboo" service install
else
  say "Next: 'bamboo serve' (or 'bamboo service install' to run it in the background), then 'bamboo connect'."
fi
