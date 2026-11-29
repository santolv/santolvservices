# Builds the ArtCraft editors' web bundles from the releases pinned in backend/office-editors.toml
# and installs them into backend/servidor/apps/<editor>/ (served at /apps/<editor>/).
# Requires: Rust with the wasm32-unknown-unknown target and wasm-bindgen-cli matching each
# editor's locked wasm-bindgen version. Every build uses the project's own Cargo.lock (--locked).
# Santolv Services' real-time collaboration is applied on top of each pinned release: the shared
# crate office/collab is copied into <editor>/santolv/collab and office/editors/<editor>.patch
# (the editor's adapter and hooks, with its updated Cargo.lock) is applied to the working tree.
param(
  [string]$Source = (Join-Path $PSScriptRoot '..\..\artcraft-src'),
  [string]$Install = (Join-Path $PSScriptRoot '..\backend\servidor\apps'),
  [string[]]$Only
)
$ErrorActionPreference = 'Stop'
$manifest = Get-Content (Join-Path $PSScriptRoot '..\backend\office-editors.toml') -Raw
$editors = [regex]::Matches($manifest, '(?ms)^\[(\w+)\]\s*\r?\nrepository = "([^"]+)"\s*\r?\ntag = "([^"]+)"\s*\r?\ncommit = "([0-9a-f]{40})"\s*\r?\npackage = "([^"]+)"')
New-Item -ItemType Directory -Force $Source, $Install | Out-Null
foreach ($e in $editors) {
  $name, $repo, $tag, $commit, $package = $e.Groups[1..5].Value
  if ($Only -and $name -notin $Only) { continue }
  $dir = Join-Path $Source $name
  if (-not (Test-Path $dir)) { git clone --quiet --depth 1 --branch $tag $repo $dir }
  $head = (git -C $dir rev-parse HEAD).Trim()
  if ($head -ne $commit) { throw "${name}: $tag is $head, expected $commit. Refusing to build." }
  $patch = Join-Path $PSScriptRoot "../office/editors/$name.patch"
  $patchNote = ''
  if (Test-Path $patch) {
    $shared = Join-Path $dir 'santolv/collab'
    if (Test-Path $shared) { Remove-Item -Recurse -Force $shared }
    New-Item -ItemType Directory -Force $shared | Out-Null
    Copy-Item (Join-Path $PSScriptRoot '../office/collab/Cargo.toml') $shared
    Copy-Item -Recurse (Join-Path $PSScriptRoot '../office/collab/src') $shared
    # Already applied (a rebuild): nothing to do; otherwise it must apply cleanly.
    git -C $dir apply --reverse --check $patch 2>$null
    if ($LASTEXITCODE) {
      git -C $dir apply --check $patch
      if ($LASTEXITCODE) { throw "${name}: the collaboration patch does not apply to $tag." }
      git -C $dir apply $patch
      if ($LASTEXITCODE) { throw "${name}: applying the collaboration patch failed." }
    }
    $patchNote = ' + santolv collaboration ' + (Get-FileHash $patch -Algorithm SHA256).Hash.ToLower()
  }
  Push-Location $dir
  # Cargo reports progress and warnings on stderr, which Windows PowerShell 5.1 would take for a
  # failure under 'Stop': only its exit code counts.
  try {
    & { $ErrorActionPreference = 'Continue'; cargo build --locked --release --target wasm32-unknown-unknown -p $package 2>&1 | Out-Host }
  } finally { Pop-Location }
  if ($LASTEXITCODE) { throw "${name}: build failed" }
  $wasm = Join-Path $dir "target\wasm32-unknown-unknown\release\$package.wasm"
  $out = Join-Path $Install $name
  $staging = "$out.new"
  if (Test-Path $staging) { Remove-Item -Recurse -Force $staging }
  wasm-bindgen --target web --no-typescript --out-dir $staging $wasm
  if ($LASTEXITCODE) { throw "${name}: wasm-bindgen failed" }
  Set-Content (Join-Path $staging 'RELEASE.txt') "$repo $tag $commit$patchNote" -Encoding utf8
  if (Test-Path $out) { Remove-Item -Recurse -Force $out }
  Move-Item $staging $out
  Write-Output "$name $tag ($commit) -> $out"
}
