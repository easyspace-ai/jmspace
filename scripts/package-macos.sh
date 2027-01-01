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
# Parse args first and keep them in variables: later code must not
# rely on $1 (a `set --` in the PlistBuddy loop once ate --dmg).
MAKE_DMG=0
for arg in "$@"; do
  case "$arg" in
    --dmg) MAKE_DMG=1 ;;
    *) echo "error: unknown argument: $arg (only --dmg is supported)" >&2; exit 1 ;;
  esac
done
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

for bin in base-shell base_shell_helper jm-daemon jm-mcp; do
  [ -x "target/release/$bin" ] || {
    echo "error: target/release/$bin missing (build first or unset SKIP_BUILD)" >&2
    exit 1
  }
done

# bundle-cef-app assembles the .app with CEF framework + helpers.
# NOTE: the macOS variant has no --release flag (passing one is a
# clap error) and its build_bundle hardcodes target/debug for the
# shell + helper executables. So let it assemble the bundle layout,
# then overwrite every executable with the release build below.
# Never fall back silently: a debug binary in the package is a bug.
rm -rf target/bundle
cargo run --release --manifest-path "$CEF_RS_DIR/Cargo.toml" \
  --bin bundle-cef-app -- base-shell -o target/bundle
APP_SRC="target/bundle/base-shell.app"
[ -d "$APP_SRC" ] || { echo "error: $APP_SRC not produced by bundle-cef-app" >&2; exit 1; }

mkdir -p dist-package
rm -rf dist-package/jmspace.app
cp -R "$APP_SRC" dist-package/jmspace.app
# Replace debug executables bundled by bundle-cef-app with release.
MACOS_DIR="dist-package/jmspace.app/Contents/MacOS"
[ -f "$MACOS_DIR/base-shell" ] || {
  echo "error: $MACOS_DIR/base-shell missing in bundle" >&2; exit 1; }
cp target/release/base-shell "$MACOS_DIR/base-shell"
chmod +x "$MACOS_DIR/base-shell"
helper_count=0
for helper_exe in dist-package/jmspace.app/Contents/Frameworks/*.app/Contents/MacOS/*; do
  [ -f "$helper_exe" ] || continue
  cp target/release/base_shell_helper "$helper_exe"
  chmod +x "$helper_exe"
  helper_count=$((helper_count + 1))
done
[ "$helper_count" -gt 0 ] || {
  echo "error: no CEF helper executables found in bundle Frameworks" >&2; exit 1; }
echo "release executables installed (shell + $helper_count helpers)"
RES="dist-package/jmspace.app/Contents/Resources"
mkdir -p "$RES/apps"
cp target/release/jm-daemon "$RES/jm-daemon"
cp target/release/jm-mcp "$RES/jm-mcp"
chmod +x "$RES/jm-daemon" "$RES/jm-mcp"
for app in notes todo; do
  mkdir -p "$RES/apps/$app"
  cp "apps/$app/manifest.json" "apps/$app/index.html" "$RES/apps/$app/"
  [ -f "apps/$app/README.md" ] && cp "apps/$app/README.md" "$RES/apps/$app/"
  # todo ships backend functions (reminder scan); a static app
  # without its functions/ dir silently loses scheduled jobs.
  [ -d "apps/$app/functions" ] && cp -R "apps/$app/functions" "$RES/apps/$app/functions"
done
mkdir -p "$RES/apps/bitable"
cp apps/bitable/manifest.json "$RES/apps/bitable/"
cp -R apps/bitable/dist "$RES/apps/bitable/dist"
cp -R apps/bitable/functions "$RES/apps/bitable/functions"
[ -f apps/bitable/README.md ] && cp apps/bitable/README.md "$RES/apps/bitable/"

# Name/version in Info.plist (bundle-cef-app generates the file).
PLIST="dist-package/jmspace.app/Contents/Info.plist"
if [ -f "$PLIST" ] && [ -x /usr/libexec/PlistBuddy ]; then
  for kv in "CFBundleName jmspace" "CFBundleDisplayName jmspace" \
            "CFBundleShortVersionString $VERSION" "CFBundleVersion $VERSION"; do
    read -r plist_key plist_value <<<"$kv"
    /usr/libexec/PlistBuddy -c "Set :$plist_key $plist_value" "$PLIST" 2>/dev/null || \
      /usr/libexec/PlistBuddy -c "Add :$plist_key string $plist_value" "$PLIST"
  done
fi

echo "packaged: dist-package/jmspace.app"
du -sh dist-package/jmspace.app
if [ "$MAKE_DMG" = "1" ]; then
  DMG="dist-package/jmspace-${VERSION}-macos-${ARCH}.dmg"
  rm -f "$DMG"
  hdiutil create -volname jmspace -srcfolder dist-package/jmspace.app \
    -ov -format UDZO "$DMG"
  echo "packaged: $DMG"
fi
echo "note: unsigned build — first launch may need right-click > Open"
echo "      (or: xattr -dr com.apple.quarantine dist-package/jmspace.app)"
