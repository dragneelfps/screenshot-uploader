param(
    [string]$ClientID = $env:SU_GOOGLE_CLIENT_ID,
    [string]$ClientSecret = $env:SU_GOOGLE_CLIENT_SECRET,
    [string]$Output = "build/screenshot-uploader.exe",
    [string]$InstallerOutput = "build/Screenshot-Uploader-Setup.exe",
    [switch]$PortableOnly
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ClientID) -or [string]::IsNullOrWhiteSpace($ClientSecret)) {
    throw "Set SU_GOOGLE_CLIENT_ID and SU_GOOGLE_CLIENT_SECRET in the environment before building a distributable app."
}

function Get-ShortPath([string]$value) {
    if (-not (Test-Path -LiteralPath $value)) { return $value }
    try {
        $fso = New-Object -ComObject Scripting.FileSystemObject
        if (Test-Path -LiteralPath $value -PathType Container) {
            return $fso.GetFolder($value).ShortPath
        }
        return $fso.GetFile($value).ShortPath
    } catch {
        return $value
    }
}

$root = Split-Path -Parent $PSScriptRoot
$previousRustFlags = $env:RUSTFLAGS
$previousCFlags = $env:CFLAGS
$previousCxxFlags = $env:CXXFLAGS
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
$cargoHomeShort = Get-ShortPath $cargoHome
$rustupHomeShort = Get-ShortPath $rustupHome
$rootShort = Get-ShortPath $root
$profileShort = Get-ShortPath $env:USERPROFILE
$remapFlags = @(
    "--remap-path-prefix=$cargoHome=/cargo",
    "--remap-path-prefix=$cargoHomeShort=/cargo",
    "--remap-path-prefix=$rustupHome=/rustup",
    "--remap-path-prefix=$rustupHomeShort=/rustup",
    "--remap-path-prefix=$root=.",
    "--remap-path-prefix=$rootShort=."
) | Select-Object -Unique
$trimPaths = @(
    $cargoHome, $cargoHomeShort,
    $rustupHome, $rustupHomeShort,
    $root, $rootShort,
    $env:USERPROFILE, $profileShort
) | Select-Object -Unique
$trimFlags = ($trimPaths | ForEach-Object { "/d1trimfile:$_" }) -join " "
$env:RUSTFLAGS = (@($previousRustFlags) + $remapFlags | Where-Object { $_ }) -join " "
$env:CFLAGS = (@($previousCFlags) + @($trimFlags) | Where-Object { $_ }) -join " "
$env:CXXFLAGS = (@($previousCxxFlags) + @($trimFlags) | Where-Object { $_ }) -join " "

function Resolve-OutputPath([string]$value, [string]$base) {
    if ([System.IO.Path]::IsPathRooted($value)) { return $value }
    return Join-Path $base $value
}

function Copy-BuildOutput([string]$source, [string]$destination) {
    $directory = Split-Path -Parent $destination
    if ($directory) {
        New-Item -ItemType Directory -Force $directory | Out-Null
    }
    Copy-Item $source $destination -Force
}

function Reset-NativeBuildCache {
    # C/CMake build outputs cache absolute source paths; rebuild them with the
    # current path-trimming flags so cached artifacts cannot reintroduce them.
    foreach ($crate in @("aws-lc-sys", "libsqlite3-sys", "vswhom-sys")) {
        cargo clean --manifest-path "src-tauri/Cargo.toml" --release -p $crate
        if ($LASTEXITCODE -ne 0) { throw "cargo clean failed for $crate" }
    }
}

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

    if (-not $PortableOnly -and -not (Get-Command makensis -ErrorAction SilentlyContinue)) {
        foreach ($nsisDir in @("${env:ProgramFiles(x86)}\NSIS", "$env:ProgramFiles\NSIS", "$env:LOCALAPPDATA\Programs\NSIS")) {
            if ($nsisDir -and (Test-Path (Join-Path $nsisDir "makensis.exe"))) {
                $env:PATH = "$nsisDir;$env:PATH"
                break
            }
        }
    }

    Reset-NativeBuildCache

    if ($PortableOnly) {
        Write-Host "Building portable Rust/Tauri executable with the bundled Google OAuth client..."
        Push-Location "src-tauri"
        try {
            cargo build --release --features custom-protocol
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        } finally {
            Pop-Location
        }
        $outputPath = Resolve-OutputPath $Output $root
        Copy-BuildOutput "src-tauri/target/release/screenshot-uploader.exe" $outputPath
        & (Join-Path $PSScriptRoot "check-binary-paths.ps1") -Path $outputPath -WorkspacePath $root
        Write-Host "Portable build complete: $outputPath"
    } else {
        Write-Host "Building Windows NSIS installer with the bundled Google OAuth client..."
        npm.cmd run bundle:windows
        if ($LASTEXITCODE -ne 0) { throw "Tauri installer build failed" }

        $outputPath = Resolve-OutputPath $Output $root
        Copy-BuildOutput "src-tauri/target/release/screenshot-uploader.exe" $outputPath

        $bundleDir = Join-Path $root "src-tauri/target/release/bundle/nsis"
        $installer = Get-ChildItem $bundleDir -Filter "*-setup.exe" -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
        if (-not $installer) {
            throw "NSIS installer was not found under $bundleDir"
        }
        $installerPath = Resolve-OutputPath $InstallerOutput $root
        Copy-BuildOutput $installer.FullName $installerPath
        & (Join-Path $PSScriptRoot "check-binary-paths.ps1") -Path $outputPath -WorkspacePath $root
        Write-Host "Portable build complete: $outputPath"
        Write-Host "Windows installer complete: $installerPath"
    }
} finally {
    foreach ($name in @("RUSTFLAGS", "CFLAGS", "CXXFLAGS")) {
        $previous = switch ($name) {
            "RUSTFLAGS" { $previousRustFlags }
            "CFLAGS" { $previousCFlags }
            "CXXFLAGS" { $previousCxxFlags }
        }
        if ($null -eq $previous) {
            Remove-Item "Env:$name" -ErrorAction SilentlyContinue
        } else {
            Set-Item "Env:$name" $previous
        }
    }
    Pop-Location
}
