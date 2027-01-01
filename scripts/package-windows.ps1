# Package jmspace for Windows x64 (unsigned — SmartScreen will warn
# on first run; code signing is not done yet):
#   dist-package/jmspace-<version>-windows-x64.zip containing
#     base-shell.exe (+ CEF bootstrap/helpers/dlls via bundle-cef-app)
#     jm-daemon.exe
#     apps/{notes,bitable,todo}/
# Extract anywhere and run base-shell.exe. User data goes to
# %APPDATA%\jmspace, never into the package directory.
#
# Prereqs: Rust, bun, CEF at $env:CEF_PATH (default
# %USERPROFILE%\.local\share\cef), cef-rs checkout at
# $env:CEF_RS_DIR (default C:\tmp\cef-rs, cloned if absent).
# Env knobs: SKIP_BUILD=1, SKIP_BITABLE_BUILD=1.
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")
$Root = $PWD.Path
if (-not $env:CEF_PATH) { $env:CEF_PATH = "$env:USERPROFILE\.local\share\cef" }
if (-not $env:CEF_RS_DIR) { $env:CEF_RS_DIR = "C:\tmp\cef-rs" }
$Version = (Select-String -Path Cargo.toml -Pattern '^version' |
  Select-Object -First 1).Line -replace '.*"([^"]+)".*', '$1'
$Pkg = "jmspace-$Version-windows-x64"
$Out = Join-Path $Root "dist-package\$Pkg"

if (-not (Test-Path (Join-Path $env:CEF_PATH "libcef.dll"))) {
  throw "CEF runtime not found at $env:CEF_PATH (libcef.dll missing). Fetch it with cef-rs export-cef-dir (see README) or set CEF_PATH."
}
if (-not (Test-Path $env:CEF_RS_DIR)) {
  git clone --depth 1 https://github.com/tauri-apps/cef-rs.git $env:CEF_RS_DIR
}

if ($env:SKIP_BUILD -ne "1") {
  cargo build --workspace --release
  if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}
if ($env:SKIP_BITABLE_BUILD -ne "1") {
  Push-Location apps\bitable
  if (-not (Test-Path node_modules)) { bun install }
  bun run build
  Pop-Location
}
if (-not (Test-Path apps\bitable\dist\index.html)) {
  throw "apps/bitable/dist/index.html missing - bitable frontend not built"
}

foreach ($bin in @("base-shell.exe", "jm-daemon.exe", "jm-mcp.exe")) {
  if (-not (Test-Path "target\release\$bin")) {
    throw "target\release\$bin missing (build first or unset SKIP_BUILD)"
  }
}

# bundle-cef-app produces the CEF bootstrap exe + helpers + dlls
# (Windows sandbox mode must start through that bootstrap).
# --release is a real flag on the Windows variant; if it fails,
# fail loudly instead of silently bundling debug binaries.
if (Test-Path target\bundle) { Remove-Item -Recurse -Force target\bundle }
cargo run --release --manifest-path "$env:CEF_RS_DIR\Cargo.toml" `
  --bin bundle-cef-app -- base-shell -o target\bundle --release
if ($LASTEXITCODE -ne 0) { throw "bundle-cef-app --release failed" }

if (Test-Path $Out) { Remove-Item -Recurse -Force $Out }
New-Item -ItemType Directory -Force (Join-Path $Out "apps") | Out-Null
Copy-Item target\bundle\* $Out -Recurse
Copy-Item target\release\jm-daemon.exe $Out
Copy-Item target\release\jm-mcp.exe $Out
foreach ($app in @("notes", "todo")) {
  New-Item -ItemType Directory -Force (Join-Path $Out "apps\$app") | Out-Null
  Copy-Item "apps\$app\manifest.json", "apps\$app\index.html" (Join-Path $Out "apps\$app")
  if (Test-Path "apps\$app\README.md") {
    Copy-Item "apps\$app\README.md" (Join-Path $Out "apps\$app")
  }
  # todo ships backend functions (reminder scan); a static app
  # without its functions/ dir silently loses scheduled jobs.
  if (Test-Path "apps\$app\functions") {
    Copy-Item "apps\$app\functions" (Join-Path $Out "apps\$app\functions") -Recurse
  }
}
New-Item -ItemType Directory -Force (Join-Path $Out "apps\bitable") | Out-Null
Copy-Item apps\bitable\manifest.json (Join-Path $Out "apps\bitable")
Copy-Item apps\bitable\dist (Join-Path $Out "apps\bitable\dist") -Recurse
Copy-Item apps\bitable\functions (Join-Path $Out "apps\bitable\functions") -Recurse
if (Test-Path apps\bitable\README.md) {
  Copy-Item apps\bitable\README.md (Join-Path $Out "apps\bitable")
}
Copy-Item README.md $Out

$Zip = Join-Path $Root "dist-package\$Pkg.zip"
if (Test-Path $Zip) { Remove-Item $Zip }
Compress-Archive -Path $Out -DestinationPath $Zip
Write-Host "packaged: dist-package\$Pkg\ (+ .zip)"
Get-ChildItem $Out | Select-Object Name
