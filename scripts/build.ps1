param(
    [string]$ClientID = $env:SU_GOOGLE_CLIENT_ID,
    [string]$ClientSecret = $env:SU_GOOGLE_CLIENT_SECRET,
    [string]$Output = "build/screenshot-uploader.exe"
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ClientID) -or [string]::IsNullOrWhiteSpace($ClientSecret)) {
    throw "Set SU_GOOGLE_CLIENT_ID and SU_GOOGLE_CLIENT_SECRET in the environment before building a distributable app."
}

if (-not (Get-Command gcc -ErrorAction SilentlyContinue)) {
    $winLibs = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages" -Directory -Filter "BrechtSanders.WinLibs.POSIX.UCRT*" -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($winLibs) {
        $env:PATH = (Join-Path $winLibs.FullName "mingw64\bin") + ";" + $env:PATH
    }
}
if (-not (Get-Command gcc -ErrorAction SilentlyContinue)) {
    throw "A C compiler is required for Fyne. Install MinGW-w64 (for example: winget install BrechtSanders.WinLibs.POSIX.UCRT) and reopen the shell."
}

$outputDir = Split-Path -Parent $Output
if ($outputDir) {
    New-Item -ItemType Directory -Force $outputDir | Out-Null
}

$env:CGO_ENABLED = "1"
$ldflags = "-X screenshot-uploader/internal/oauthconfig.DefaultClientID=$ClientID -X screenshot-uploader/internal/oauthconfig.DefaultClientSecret=$ClientSecret"

Write-Host "Building $Output with the bundled Google OAuth client..."
go build -trimpath -ldflags $ldflags -o $Output ./cmd/screenshot-uploader
Write-Host "Build complete: $Output"
