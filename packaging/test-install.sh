#!/bin/sh
# SPDX-License-Identifier: Elastic-2.0
# Test install.sh offline against a fake release served from file://.
set -eu
here="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

case "$(uname -s)" in Darwin) os=apple-darwin ;; *) os=unknown-linux-gnu ;; esac
case "$(uname -m)" in x86_64|amd64) arch=x86_64 ;; *) arch=aarch64 ;; esac
v=v9.9.9
name="bamboo-$v-$arch-$os"
mkdir -p "$tmp/rel/$v" "$tmp/pkg/$name"
printf '#!/bin/sh\necho "bamboo 9.9.9"\n' > "$tmp/pkg/$name/bamboo"
chmod +x "$tmp/pkg/$name/bamboo"
tar -czf "$tmp/rel/$v/$name.tar.gz" -C "$tmp/pkg" "$name"
if command -v sha256sum >/dev/null 2>&1; then sum() { sha256sum "$1"; }; else sum() { shasum -a 256 "$1"; }; fi
(cd "$tmp/rel/$v" && sum "$name.tar.gz" > "$name.tar.gz.sha256")

BAMBOO_DOWNLOAD_BASE="file://$tmp/rel" sh "$here/install.sh" --version 9.9.9 --dir "$tmp/bin"
[ "$("$tmp/bin/bamboo")" = "bamboo 9.9.9" ] || { echo "FAIL: installed binary"; exit 1; }

# A tampered archive is refused and nothing is installed.
echo "0000000000000000000000000000000000000000000000000000000000000000  $name.tar.gz" > "$tmp/rel/$v/$name.tar.gz.sha256"
if BAMBOO_DOWNLOAD_BASE="file://$tmp/rel" sh "$here/install.sh" --version v9.9.9 --dir "$tmp/bin2" 2>"$tmp/err"; then
  echo "FAIL: checksum mismatch was accepted"; exit 1
fi
grep -q "checksum mismatch" "$tmp/err" || { echo "FAIL: no checksum message"; cat "$tmp/err"; exit 1; }
[ ! -e "$tmp/bin2/bamboo" ] || { echo "FAIL: installed despite mismatch"; exit 1; }

# A missing release is explained.
if BAMBOO_DOWNLOAD_BASE="file://$tmp/rel" sh "$here/install.sh" --version v0.0.1 --dir "$tmp/bin3" 2>"$tmp/err"; then
  echo "FAIL: missing release accepted"; exit 1
fi
grep -q "download failed" "$tmp/err" || { echo "FAIL: no download message"; exit 1; }
echo "install.sh: all checks passed"
