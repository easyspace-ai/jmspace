#!/usr/bin/env bash
# Package jmspace for Linux (and generic Unix dir layout):
#   dist-package/jmspace-<version>-linux-<arch>/
#     base-shell  base_shell_helper  jm-daemon  jm-mcp (binaries)
#     libcef.so + *.pak/*.dat/locales/...        (CEF runtime)
#     apps/{notes,bitable,todo}/                 (built-in apps)
#     jmspace.sh                                 (launcher wrapper)
#     README.md
#   + dist-package/jmspace-<version>-linux-<arch>.tar.gz
# Extract and run ./jmspace.sh — no build tools needed. User data
# goes to the per-user data dir (~/.local/share/jmspace on Linux),
# never into the package directory.
#
# Env knobs: CEF_PATH (default ~/.local/share/cef),
# SKIP_BUILD=1 (reuse target/release), SKIP_BITABLE_BUILD=1
# (reuse apps/bitable/dist, verified to exist).
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
export PATH="$HOME/.cargo/bin:$PATH"
CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
export CEF_PATH

VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
PKG="jmspace-${VERSION}-${OS}-${ARCH}"
OUT="$ROOT/dist-package/$PKG"

if [ ! -f "$CEF_PATH/libcef.so" ]; then
  echo "error: CEF runtime not found at $CEF_PATH (libcef.so missing)." >&2
  echo "Fetch it once with cef-rs export-cef-dir (see README), or set CEF_PATH." >&2
  exit 1
fi

# --- build -------------------------------------------------------------
if [ "${SKIP_BUILD:-}" != "1" ]; then
  # $ORIGIN rpath so the packaged binary finds libcef.so beside it
  # without LD_LIBRARY_PATH (the wrapper sets it anyway as backup).
  RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-rpath,\$ORIGIN" \
    cargo build --workspace --release
fi
for bin in base-shell base_shell_helper jm-daemon jm-mcp; do
  if [ ! -x "target/release/$bin" ]; then
    echo "error: target/release/$bin missing (build first or unset SKIP_BUILD)" >&2
    exit 1
  fi
done

# --- bitable frontend --------------------------------------------------
if [ "${SKIP_BITABLE_BUILD:-}" != "1" ]; then
  if ! command -v bun >/dev/null 2>&1; then
    echo "error: bun not found; install bun or set SKIP_BITABLE_BUILD=1 with an existing apps/bitable/dist" >&2
    exit 1
  fi
  (cd apps/bitable && { [ -d node_modules ] || bun install; } && bun run build)
fi
if [ ! -f apps/bitable/dist/index.html ]; then
  echo "error: apps/bitable/dist/index.html missing — bitable frontend not built" >&2
  exit 1
fi

# --- assemble ----------------------------------------------------------
rm -rf "$OUT"
mkdir -p "$OUT/apps"
cp target/release/base-shell target/release/base_shell_helper target/release/jm-daemon target/release/jm-mcp "$OUT/"
# CEF runtime (skip headers/cmake/import libs — runtime files only)
for f in "$CEF_PATH"/*.so "$CEF_PATH"/*.so.1 "$CEF_PATH"/*.pak \
         "$CEF_PATH"/*.dat "$CEF_PATH"/*.bin "$CEF_PATH"/*.json \
         "$CEF_PATH"/chrome-sandbox; do
  [ -e "$f" ] && cp "$f" "$OUT/"
done
cp -R "$CEF_PATH/locales" "$OUT/locales"
# Built-in apps: notes/todo are zero-build; bitable ships manifest +
# dist + backend functions (source/node_modules stay out).
for app in notes todo; do
  mkdir -p "$OUT/apps/$app"
  cp "apps/$app/manifest.json" "apps/$app/index.html" "$OUT/apps/$app/"
  [ -f "apps/$app/README.md" ] && cp "apps/$app/README.md" "$OUT/apps/$app/"
  # todo ships backend functions (reminder scan); a static app
  # without its functions/ dir silently loses scheduled jobs.
  [ -d "apps/$app/functions" ] && cp -R "apps/$app/functions" "$OUT/apps/$app/functions"
done
mkdir -p "$OUT/apps/bitable"
cp apps/bitable/manifest.json "$OUT/apps/bitable/"
cp -R apps/bitable/dist "$OUT/apps/bitable/dist"
cp -R apps/bitable/functions "$OUT/apps/bitable/functions"
[ -f apps/bitable/README.md ] && cp apps/bitable/README.md "$OUT/apps/bitable/"
cp README.md "$OUT/README.md"
cat > "$OUT/jmspace.sh" <<'EOF'
#!/usr/bin/env bash
# jmspace launcher: run the shell from the package directory.
# Data lives in ~/.local/share/jmspace (or $JM_DATA_DIR).
set -e
DIR="$(cd "$(dirname "$0")" && pwd)"
export LD_LIBRARY_PATH="$DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$DIR/base-shell" "$@"
EOF
chmod +x "$OUT/jmspace.sh" "$OUT/base-shell" "$OUT/base_shell_helper" "$OUT/jm-daemon" "$OUT/jm-mcp"
# The CEF dist ships an unstripped libcef.so (~1.4GB); strip the
# packaged copies (never the CEF_PATH originals) down to ~250MB.
if command -v strip >/dev/null 2>&1; then
  strip --strip-unneeded "$OUT/base-shell" "$OUT/base_shell_helper" \
    "$OUT/jm-daemon" "$OUT/jm-mcp" "$OUT/libcef.so" 2>/dev/null || true
  [ -f "$OUT/libvk_swiftshader.so" ] && \
    strip --strip-unneeded "$OUT/libvk_swiftshader.so" 2>/dev/null || true
fi
[ -f "$OUT/chrome-sandbox" ] && chmod 4755 "$OUT/chrome-sandbox" || true

tar -czf "$ROOT/dist-package/$PKG.tar.gz" -C "$ROOT/dist-package" "$PKG"
echo "packaged: dist-package/$PKG/ (+ .tar.gz)"
du -sh "$OUT" "$ROOT/dist-package/$PKG.tar.gz"
find "$OUT" -maxdepth 2 | sort | head -40
