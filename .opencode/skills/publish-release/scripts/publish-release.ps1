[CmdletBinding()]
param(
    [string]$Version,
    [string]$Repo,
    [switch]$Execute
)

$ErrorActionPreference = "Stop"

foreach ($command in @("git", "gh", "node")) {
    if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
        Write-Host "Required command not found: $command" -ForegroundColor Red
        exit 1
    }
}

$root = (& git rev-parse --show-toplevel 2>$null)
if ($LASTEXITCODE -ne 0 -or -not ($root -join "").Trim()) {
    Write-Host "This script must run inside the Screenshot Uploader Git repository." -ForegroundColor Red
    exit 1
}
$root = ($root -join "").Trim()
Push-Location $root

try {
    $packageVersion = (& node -p "require('./package.json').version" 2>$null)
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Could not read package.json version." -ForegroundColor Red
        exit 1
    }

    $targetVersion = if ($Version) { $Version.Trim() } else { ($packageVersion -join "").Trim() }
    if ($targetVersion.StartsWith("v") -or $targetVersion.StartsWith("V")) {
        $targetVersion = $targetVersion.Substring(1)
    }
    if ($targetVersion -notmatch '^\d+\.\d+\.\d+$') {
        Write-Host "Version must be semantic, for example 0.3.0 or v0.3.0." -ForegroundColor Red
        exit 1
    }
    $tag = "v$targetVersion"

    # Always re-run the full preflight immediately before any tag is created.
    $validator = Join-Path $PSScriptRoot "validate-release.ps1"
    $pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
    $shell = if ($pwsh) { $pwsh.Source } else { (Get-Command powershell -ErrorAction Stop).Source }
    $validatorArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $validator, "-Version", $targetVersion)
    if ($Repo) {
        $validatorArgs += @("-Repo", $Repo)
    }
    & $shell @validatorArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Host ""
        Write-Host "Release was not started because preflight validation failed." -ForegroundColor Red
        exit 1
    }

    Write-Host ""
    Write-Host "Release summary" -ForegroundColor Cyan
    $generator = Join-Path $PSScriptRoot "generate-release-notes.ps1"
    $summaryPath = Join-Path ([System.IO.Path]::GetTempPath()) "su-release-summary-$([guid]::NewGuid().ToString('N')).md"
    $generatorArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $generator, "-Version", $targetVersion, "-ToRef", "HEAD", "-OutputPath", $summaryPath)
    if ($Repo) {
        $generatorArgs += @("-Repo", $Repo)
    }
    try {
        & $shell @generatorArgs
        if ($LASTEXITCODE -ne 0 -or -not (Test-Path $summaryPath)) {
            Write-Host "Could not generate the release summary." -ForegroundColor Red
            exit 1
        }
        Write-Host (Get-Content $summaryPath -Raw)
    } finally {
        Remove-Item -Force $summaryPath -ErrorAction SilentlyContinue
    }

    if (-not $Repo) {
        $repoResult = (& gh repo view --json nameWithOwner --jq ".nameWithOwner" 2>$null)
        if ($LASTEXITCODE -ne 0 -or -not ($repoResult -join "").Trim()) {
            Write-Host "Could not resolve the GitHub repository name." -ForegroundColor Red
            exit 1
        }
        $Repo = ($repoResult -join "").Trim()
    }

    Write-Host ""
    Write-Host "Preflight passed for $tag in $Repo." -ForegroundColor Green

    if (-not $Execute) {
        Write-Host "DRY RUN: no tag was created and nothing was pushed." -ForegroundColor Yellow
        Write-Host "To publish, rerun with -Execute:"
        Write-Host "  powershell -NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`" -Version $targetVersion -Execute"
        exit 0
    }

    $head = (& git rev-parse HEAD).Trim()
    $beforePush = [DateTime]::UtcNow.AddSeconds(-10)
    $commitSubject = (& git log -1 --pretty=%s).Trim()

    Write-Host ""
    Write-Host "Creating annotated tag $tag at $($head.Substring(0, [Math]::Min(7, $head.Length))) ($commitSubject)..."
    & git tag -a $tag -m "Release $tag"
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Failed to create tag $tag." -ForegroundColor Red
        exit 1
    }

    & git push origin "refs/tags/$tag"
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Failed to push tag $tag. Removing the newly created local tag." -ForegroundColor Red
        & git tag -d $tag | Out-Null
        exit 1
    }

    Write-Host "Tag $tag pushed to origin." -ForegroundColor Green
    Write-Host "Release workflow should now build with the production OAuth secrets and publish the GitHub Release."

    $run = $null
    for ($attempt = 0; $attempt -lt 20; $attempt++) {
        Start-Sleep -Seconds 3
        $runsRaw = (& gh run list --repo $Repo --workflow "release.yml" --event push --commit $head --limit 10 --json "databaseId,status,conclusion,url,headSha,createdAt,event" 2>$null)
        if ($LASTEXITCODE -ne 0 -or -not ($runsRaw -join "").Trim()) {
            continue
        }
        $runs = @(($runsRaw -join "`n") | ConvertFrom-Json)
        $candidate = $runs |
            Where-Object {
                $_.headSha -eq $head -and
                $_.event -eq "push" -and
                ([DateTime]$_.createdAt).ToUniversalTime() -ge $beforePush
            } |
            Sort-Object { [DateTime]$_.createdAt } -Descending |
            Select-Object -First 1
        if ($candidate) {
            $run = $candidate
            break
        }
    }

    if ($run) {
        Write-Host ""
        Write-Host "Release workflow run: $($run.url)"
        Write-Host "Run ID: $($run.databaseId)"
        Write-Host "Watch with: gh run watch $($run.databaseId) --repo $Repo --exit-status"
    } else {
        Write-Host ""
        Write-Host "Tag was pushed, but the workflow run was not listed within 60 seconds." -ForegroundColor Yellow
        Write-Host "Check: gh run list --repo $Repo --workflow release.yml --limit 5"
    }

    Write-Host ""
    Write-Host "After the workflow succeeds, verify the release:"
    Write-Host "  gh release view $tag --repo $Repo --json url,isDraft,isPrerelease,assets"
    Write-Host "Expected assets: Screenshot-Uploader-Setup-$targetVersion.exe, screenshot-uploader-$targetVersion.exe, SHA256SUMS.txt"
} finally {
    Pop-Location
}
