# Refresh build/shaders from a local Windows release build. Run it after changing
# the gpui version: the Docker (Linux) build can't run fxc.exe, so it uses these.
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    cargo build --release -p copilot-app
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    # The build script's OUT_DIR: build\gpui_renderer_d3d11-<hash>\out on older cargo,
    # build\gpui_renderer_d3d11\<hash>\out on newer.
    $out = Get-ChildItem target\release\build -Recurse -Filter "quad_vs.cso" |
        Where-Object { $_.FullName -match "gpui_renderer_d3d11" } |
        Sort-Object LastWriteTime | Select-Object -Last 1
    if (-not $out) { throw "no compiled shaders found under target\release\build" }
    $dest = Join-Path $PSScriptRoot "shaders"
    New-Item -ItemType Directory -Force $dest | Out-Null
    Remove-Item (Join-Path $dest "*.cso") -ErrorAction SilentlyContinue
    Copy-Item (Join-Path $out.DirectoryName "*.cso") $dest
    Get-ChildItem $dest -Filter *.cso | Select-Object Name, Length
} finally {
    Pop-Location
}
