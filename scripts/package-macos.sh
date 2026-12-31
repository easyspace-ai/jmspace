#!/usr/bin/env bash
# Package jmspace as a macOS .app (unsigned — see README for the
# Gatekeeper note; signing/notarization is not done yet):
#   dist-package/jmspace.app/
#     Contents/MacOS/base-shell (+ CEF helpers/framework via bundle-cef-app)
#     Contents/Resources/jm-daemon        (shell finds it via ../Resources)
#     Contents/Resources/apps/{notes,bitable,todo}/
#   optional --dmg -> dist-package/jmspace-<version>-macos-<arch>.dmg
# User data goes to ~/Library/Application Support/jmspace.
#
# Prereqs: Rust, bun, CEF at $CEF_PATH (default ~/.local/share/cef),
# cef-rs checkout at $CEF_RS_DIR (default /tmp/cef-rs, cloned if absent).
# Env knobs: SKIP_BUILD=1, SKIP_BITABLE_BUILD=1.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
export PATH="$HOME/.cargo/bin:$PATH"
CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
export CEF_PATH
CEF_RS_DIR="${CEF_RS_DIR:-/tmp/cef-rs}"
VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
ARCH="$(uname -m)"

if [ ! -d "$CEF_PATH/Chromium Embedded Framework.framework" ]; then
  echo "error: CEF framework not found under $CEF_PATH — fetch it with" >&2
  echo "cef-rs export-cef-dir first (see README), or set CEF_PATH." >&2
  exit 1
fi
if [ ! -d "$CEF_RS_DIR" ]; then
  git clone --depth 1 https://github.com/tauri-apps/cef-rs.git "$CEF_RS_DIR"
fi

if [ "${SKIP_BUILD:-}" != "1" ]; then
  cargo build --workspace --release
fi
if [ "${SKIP_BITABLE_BUILD:-}" != "1" ]; then
  command -v bun >/dev/null 2>&1 || { echo "error: bun not found" >&2; exit 1; }
  (cd apps/bitable && { [ -d node_modules ] || bun install; } && bun run build)
fi
[ -f apps/bitable/dist/index.html ] || {
  echo "error: apps/bitable/dist/index.html missing — bitable frontend not built" >&2
  exit 1
}

# bundle-cef-app assembles the .app with CEF framework + helpers.
rm -rf target/bundle
cargo run --release --manifest-path "$CEF_RS_DIR/Cargo.toml" \
  --bin bundle-cef-app -- base-shell -o target/bundle --release || \
cargo run --release --manifest-path "$CEF_RS_DIR/Cargo.toml" \
  --bin bundle-cef-app -- base-shell -o target/bundle
APP_SRC="target/bundle/base-shell.app"
[ -d "$APP_SRC" ] || { echo "error: $APP_SRC not produced by bundle-cef-app" >&2; exit 1; }

mkdir -p dist-package
rm -rf dist-package/jmspace.app
cp -R "$APP_SRC" dist-package/jmspace.app
RES="dist-package/jmspace.app/Contents/Resources"
mkdir -p "$RES/apps"
cp target/release/jm-daemon "$RES/jm-daemon"
cp target/release/jm-mcp "$RES/jm-mcp"
chmod +x "$RES/jm-daemon" "$RES/jm-mcp"
for app in notes todo; do
  mkdir -p "$RES/apps/$app"
  cp "apps/$app/manifest.json" "apps/$app/index.html" "$RES/apps/$app/"
done
mkdir -p "$RES/apps/bitable"
cp apps/bitable/manifest.json "$RES/apps/bitable/"
cp -R apps/bitable/dist "$RES/apps/bitable/dist"
cp -R apps/bitable/functions "$RES/apps/bitable/functions"

# Name/version in Info.plist (bundle-cef-app generates the file).
PLIST="dist-package/jmspace.app/Contents/Info.plist"
if [ -f "$PLIST" ] && [ -x /usr/libexec/PlistBuddy ]; then
  for kv in "CFBundleName jmspace" "CFBundleDisplayName jmspace" \
            "CFBundleShortVersionString $VERSION" "CFBundleVersion $VERSION"; do
    set -- $kv
    /usr/libexec/PlistBuddy -c "Set :$1 $2" "$PLIST" 2>/dev/null || \
      /usr/libexec/PlistBuddy -c "Add :$1 string $2" "$PLIST"
  done
fi

echo "packaged: dist-package/jmspace.app"
du -sh dist-package/jmspace.app
if [ "${1:-}" = "--dmg" ]; then
  DMG="dist-package/jmspace-${VERSION}-macos-${ARCH}.dmg"
  rm -f "$DMG"
  hdiutil create -volname jmspace -srcfolder dist-package/jmspace.app \
    -ov -format UDZO "$DMG"
  echo "packaged: $DMG"
fi
echo "note: unsigned build — first launch may need right-click > Open"
echo "      (or: xattr -dr com.apple.quarantine dist-package/jmspace.app)"
