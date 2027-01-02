param(
    [string]$Output = "build/screenshot-uploader.exe",
    [string]$InstallerOutput = "build/Screenshot-Uploader-Setup.exe",
    [switch]$PortableOnly
)

$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot

function Read-DotEnvFile([string]$path) {
    $values = @{}
    $lineNumber = 0
    foreach ($rawLine in Get-Content -LiteralPath $path -ErrorAction Stop) {
        $lineNumber++
        $line = $rawLine.Trim()
        if (-not $line -or $line.StartsWith("#")) { continue }
        if ($line.StartsWith("export ")) { $line = $line.Substring(7).TrimStart() }
        $separator = $line.IndexOf("=")
        if ($separator -lt 1) {
            throw "Invalid line $lineNumber in .env: expected KEY=VALUE."
        }
        $key = $line.Substring(0, $separator).Trim()
        if ($key -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') {
            throw "Invalid key on line $lineNumber in .env: expected KEY=VALUE."
        }
        $value = $line.Substring($separator + 1).Trim()
        if ($value.StartsWith('"') -or $value.StartsWith("'")) {
            $quote = [string]$value[0]
            $end = $value.IndexOf($quote, 1)
            if ($end -lt 0) {
                throw "Unterminated quoted value on line $lineNumber in .env."
            }
            $remainder = $value.Substring($end + 1).Trim()
            if ($remainder -and -not $remainder.StartsWith("#")) {
                throw "Unexpected text after quoted value on line $lineNumber in .env."
            }
            $value = $value.Substring(1, $end - 1)
        } else {
            $value = [regex]::Replace($value, '\s+#.*$', "").TrimEnd()
        }
        $values[$key] = $value
    }
    return $values
}

function Get-BuildSetting([string]$name, [hashtable]$dotEnv) {
    $value = [Environment]::GetEnvironmentVariable($name, "Process")
    if ([string]::IsNullOrWhiteSpace($value) -and $dotEnv.ContainsKey($name)) {
        $value = $dotEnv[$name]
    }
    if ([string]::IsNullOrWhiteSpace($value)) { return $null }
    return $value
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

$envNames = @("CFLAGS", "CXXFLAGS", "SU_GOOGLE_CLIENT_ID", "SU_GOOGLE_CLIENT_SECRET")
$previousEnv = @{}
foreach ($name in $envNames) {
    $previousEnv[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
}

$dotEnvPath = Join-Path $root ".env"
$dotEnv = @{}
if (Test-Path -LiteralPath $dotEnvPath -PathType Leaf) {
    $dotEnv = Read-DotEnvFile $dotEnvPath
}

$clientId = Get-BuildSetting "SU_GOOGLE_CLIENT_ID" $dotEnv
$clientSecret = Get-BuildSetting "SU_GOOGLE_CLIENT_SECRET" $dotEnv
if ([string]::IsNullOrWhiteSpace($clientId) -or [string]::IsNullOrWhiteSpace($clientSecret)) {
    throw "Missing SU_GOOGLE_CLIENT_ID or SU_GOOGLE_CLIENT_SECRET. Set them in the environment or create a gitignored .env file at the repository root (see .env.example). Never pass secrets as command-line arguments."
}

$previousCFlags = $previousEnv["CFLAGS"]
$previousCxxFlags = $previousEnv["CXXFLAGS"]
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
$cargoHomeShort = Get-ShortPath $cargoHome
$rustupHomeShort = Get-ShortPath $rustupHome
$rootShort = Get-ShortPath $root
$profileShort = Get-ShortPath $env:USERPROFILE
$trimPaths = @(
    $cargoHome, $cargoHomeShort,
    $rustupHome, $rustupHomeShort,
    $root, $rootShort,
    $env:USERPROFILE, $profileShort
) | Select-Object -Unique
$trimFlags = ($trimPaths | ForEach-Object { "/d1trimfile:$_" }) -join " "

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
    $env:SU_GOOGLE_CLIENT_ID = $clientId
    $env:SU_GOOGLE_CLIENT_SECRET = $clientSecret
    $env:CFLAGS = (@($previousCFlags) + @($trimFlags) | Where-Object { $_ }) -join " "
    $env:CXXFLAGS = (@($previousCxxFlags) + @($trimFlags) | Where-Object { $_ }) -join " "

    if (-not (Test-Path "node_modules")) {
        Write-Host "Installing frontend dependencies..."
        npm.cmd ci
        if ($LASTEXITCODE -ne 0) { throw "npm ci failed" }
    }

    Write-Host "Building Svelte frontend..."
    npm.cmd run build
    if ($LASTEXITCODE -ne 0) { throw "frontend build failed" }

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
    foreach ($name in $envNames) {
        $previous = $previousEnv[$name]
        if ($null -eq $previous) {
            Remove-Item "Env:$name" -ErrorAction SilentlyContinue
        } else {
            Set-Item "Env:$name" $previous
        }
    }
    Pop-Location
}
