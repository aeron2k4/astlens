#!/usr/bin/env bash
# Render docs/ using a verified public GitHub Release API response.
set -euo pipefail
release=${1:?usage: render-pages.sh RELEASE_JSON OUTPUT_DIR}
out=${2:?usage: render-pages.sh RELEASE_JSON OUTPUT_DIR}
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
tag=$(jq -er '.tag_name | select(type == "string" and test("^v[0-9]+\\.[0-9]+\\.[0-9]+$"))' "$release")
jq -e '
  .draft == false and .prerelease == false and
  ((["astlens-linux", "astlens-windows.exe", "SHA256SUMS"] -
    [.assets[] | select(.state == "uploaded") | .name]) | length == 0)
' "$release" >/dev/null
if jq -e '[.assets[] | select(.state == "uploaded") | .name] | index("astlens-macos") != null' "$release" >/dev/null; then
  macos="Linux, Windows and macOS binaries are available."
else
  macos="Linux and Windows binaries are available; macOS is pending. Retry later or use Cargo."
fi
# Reject a nonempty destination so existing files cannot be overwritten.
mkdir -p "$out"
test -z "$(ls -A -- "$out")"
cp -R "$root/docs/." "$out/"
sed -e "s|__ASTLENS_RELEASE_TAG__|$tag|g" \
    -e "s|__ASTLENS_RELEASE_VERSION__|${tag#v}|g" \
    -e "s|__ASTLENS_MACOS_STATUS__|$macos|g" \
    "$root/docs/index.html" > "$out/index.html"
if grep -q '__ASTLENS_' "$out/index.html"; then
  echo "unresolved release placeholder" >&2
  exit 1
fi
echo "Rendered $tag: $macos"
