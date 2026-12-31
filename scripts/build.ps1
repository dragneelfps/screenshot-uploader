param(
    [string]$ClientID = $env:SU_GOOGLE_CLIENT_ID,
    [string]$ClientSecret = $env:SU_GOOGLE_CLIENT_SECRET,
    [string]$Output = "build/screenshot-uploader.exe"
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ClientID) -or [string]::IsNullOrWhiteSpace($ClientSecret)) {
    throw "Set SU_GOOGLE_CLIENT_ID and SU_GOOGLE_CLIENT_SECRET in the environment before building a distributable app."
}

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if (-not (Test-Path "node_modules")) {
        Write-Host "Installing frontend dependencies..."
        npm.cmd ci
        if ($LASTEXITCODE -ne 0) { throw "npm ci failed" }
    }

    Write-Host "Building Svelte frontend..."
    npm.cmd run build
    if ($LASTEXITCODE -ne 0) { throw "frontend build failed" }

    $env:SU_GOOGLE_CLIENT_ID = $ClientID
    $env:SU_GOOGLE_CLIENT_SECRET = $ClientSecret

    Write-Host "Building Rust/Tauri application with the bundled Google OAuth client..."
    Push-Location "src-tauri"
    try {
        cargo build --release --features custom-protocol
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    } finally {
        Pop-Location
    }

    $outputPath = if ([System.IO.Path]::IsPathRooted($Output)) { $Output } else { Join-Path $root $Output }
    $outputDir = Split-Path -Parent $outputPath
    if ($outputDir) {
        New-Item -ItemType Directory -Force $outputDir | Out-Null
    }
    Copy-Item "src-tauri/target/release/screenshot-uploader.exe" $outputPath -Force
    Write-Host "Build complete: $outputPath"
} finally {
    Pop-Location
}
