[CmdletBinding()]
param(
    [string]$Version,
    [string]$Repo
)

$ErrorActionPreference = "Stop"
$script:Failures = [System.Collections.Generic.List[string]]::new()

function Write-Pass([string]$Message) {
    Write-Host "  [PASS] $Message" -ForegroundColor Green
}

function Write-Fail([string]$Message) {
    Write-Host "  [FAIL] $Message" -ForegroundColor Red
    $script:Failures.Add($Message)
}

function Invoke-Capture([string]$FilePath, [string[]]$Arguments) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $FilePath @Arguments 2>$null
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    return [pscustomobject]@{
        ExitCode = $code
        Output   = @($output)
    }
}

function Normalize-Version([string]$Value) {
    $clean = $Value.Trim()
    if ($clean.StartsWith("v") -or $clean.StartsWith("V")) {
        $clean = $clean.Substring(1)
    }
    return $clean
}

foreach ($command in @("git", "gh", "node")) {
    if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
        Write-Host "Required command not found: $command" -ForegroundColor Red
        exit 1
    }
}

$rootResult = Invoke-Capture git @("rev-parse", "--show-toplevel")
if ($rootResult.ExitCode -ne 0 -or -not ($rootResult.Output -join "").Trim()) {
    Write-Host "This script must run inside the Screenshot Uploader Git repository." -ForegroundColor Red
    exit 1
}
$root = ($rootResult.Output -join "").Trim()
Push-Location $root

try {
    Write-Host ""
    Write-Host "Screenshot Uploader release preflight" -ForegroundColor Cyan
    Write-Host "Repository: $root"
    Write-Host ""

    $packageVersionResult = Invoke-Capture node @("-p", "require('./package.json').version")
    if ($packageVersionResult.ExitCode -ne 0) {
        Write-Fail "Could not read package.json version."
        $targetVersion = ""
    } else {
        $targetVersion = if ($Version) { Normalize-Version $Version } else { Normalize-Version ($packageVersionResult.Output -join "").Trim() }
    }

    if (-not $targetVersion -or $targetVersion -notmatch '^\d+\.\d+\.\d+$') {
        Write-Fail "Target version must be a semantic version like 0.3.0 (received '$targetVersion')."
    } else {
        Write-Host "Target version: $targetVersion (tag v$targetVersion)" -ForegroundColor Cyan
    }
    $tag = "v$targetVersion"

    Write-Host ""
    Write-Host "1. Git state"

    $branchResult = Invoke-Capture git @("symbolic-ref", "--short", "-q", "HEAD")
    $branch = ($branchResult.Output -join "").Trim()
    if ($branchResult.ExitCode -eq 0 -and $branch -eq "main") {
        Write-Pass "Current branch is main."
    } else {
        Write-Fail "Current branch is '$(if ($branch) { $branch } else { 'detached HEAD' })'; releases must be created from main."
    }

    $statusResult = Invoke-Capture git @("status", "--porcelain")
    $dirty = @($statusResult.Output | Where-Object { $_.Trim() })
    if ($dirty.Count -eq 0) {
        Write-Pass "Working tree is clean."
    } else {
        Write-Fail "Working tree has uncommitted changes ($($dirty.Count) path(s)). Commit and push them first."
    }

    $fetchResult = Invoke-Capture git @("fetch", "origin", "--tags", "--prune")
    if ($fetchResult.ExitCode -eq 0) {
        Write-Pass "Fetched origin and tags."
    } else {
        Write-Fail "git fetch origin --tags --prune failed."
    }

    $headResult = Invoke-Capture git @("rev-parse", "HEAD")
    $head = ($headResult.Output -join "").Trim()
    $originMainResult = Invoke-Capture git @("rev-parse", "origin/main")
    $originMain = ($originMainResult.Output -join "").Trim()
    if ($headResult.ExitCode -eq 0 -and $originMainResult.ExitCode -eq 0 -and $head -eq $originMain) {
        Write-Pass "HEAD is pushed to origin/main ($($head.Substring(0, [Math]::Min(7, $head.Length))))."
    } else {
        Write-Fail "HEAD does not match origin/main. Push main and wait for CI before releasing."
    }

    Write-Host ""
    Write-Host "2. Version consistency"

    $packageLockResult = Invoke-Capture node @(
        "-p",
        "require('./package-lock.json').version + '|' + require('./package-lock.json').packages[''].version"
    )
    $packageLockParts = (($packageLockResult.Output -join "") -split "\|")
    $packageLockTop = if ($packageLockParts.Length -ge 1) { $packageLockParts[0].Trim() } else { "" }
    $packageLockRoot = if ($packageLockParts.Length -ge 2) { $packageLockParts[1].Trim() } else { "" }

    $tauriResult = Invoke-Capture node @("-p", "require('./src-tauri/tauri.conf.json').version")
    $tauriVersion = ($tauriResult.Output -join "").Trim()

    $cargoToml = Get-Content "src-tauri/Cargo.toml" -Raw
    $cargoMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    $cargoVersion = if ($cargoMatch.Success) { $cargoMatch.Groups[1].Value } else { "" }

    $cargoLock = Get-Content "src-tauri/Cargo.lock" -Raw
    $lockMatch = [regex]::Match(
        $cargoLock,
        '(?ms)^\[\[package\]\]\s*\r?\nname = "screenshot-uploader"\s*\r?\nversion = "([^"]+)"'
    )
    $cargoLockVersion = if ($lockMatch.Success) { $lockMatch.Groups[1].Value } else { "" }

    $versionChecks = @(
        @{ Name = "package.json"; Value = ($packageVersionResult.Output -join "").Trim() },
        @{ Name = "package-lock.json"; Value = $packageLockTop },
        @{ Name = "package-lock.json packages['']"; Value = $packageLockRoot },
        @{ Name = "src-tauri/Cargo.toml"; Value = $cargoVersion },
        @{ Name = "src-tauri/Cargo.lock"; Value = $cargoLockVersion },
        @{ Name = "src-tauri/tauri.conf.json"; Value = $tauriVersion }
    )
    foreach ($check in $versionChecks) {
        if ($targetVersion -and $check.Value -eq $targetVersion) {
            Write-Pass "$($check.Name) = $($check.Value)."
        } else {
            Write-Fail "$($check.Name) = '$($check.Value)', expected '$targetVersion'."
        }
    }

    Write-Host ""
    Write-Host "3. Release summary"

    if ($targetVersion) {
        $generator = Join-Path $PSScriptRoot "generate-release-notes.ps1"
        $notesPath = Join-Path ([System.IO.Path]::GetTempPath()) "su-release-notes-$([guid]::NewGuid().ToString('N')).md"
        $pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
        $shell = if ($pwsh) { $pwsh.Source } else { (Get-Command powershell -ErrorAction Stop).Source }
        $generatorArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $generator, "-Version", $targetVersion, "-ToRef", "HEAD", "-OutputPath", $notesPath)
        if ($Repo) {
            $generatorArgs += @("-Repo", $Repo)
        }
        try {
            & $shell @generatorArgs
            if ($LASTEXITCODE -ne 0 -or -not (Test-Path $notesPath)) {
                Write-Fail "Release summary could not be generated. Ensure there is at least one commit since the previous release tag."
            } else {
                $notesText = Get-Content $notesPath -Raw
                if ($notesText -match '## Release Summary' -and $notesText.Trim().Length -gt 40) {
                    $firstLine = ($notesText -split "`r?`n" | Where-Object { $_ -match '^\*\*' } | Select-Object -First 1)
                    Write-Pass "Release summary generated from commits since the previous release. $firstLine"
                } else {
                    Write-Fail "Generated release summary is empty or malformed."
                }
            }
        } finally {
            Remove-Item -Force $notesPath -ErrorAction SilentlyContinue
        }
    }

    Write-Host ""
    Write-Host "4. Release workflow inputs"

    foreach ($requiredFile in @(
        "package.json",
        "src-tauri/Cargo.toml",
        "src-tauri/tauri.conf.json",
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
        ".opencode/skills/publish-release/scripts/generate-release-notes.ps1",
        "scripts/build.ps1"
    )) {
        if (Test-Path $requiredFile) {
            Write-Pass "Required file exists: $requiredFile."
        } else {
            Write-Fail "Required file is missing: $requiredFile."
        }
    }

    $workflowText = if (Test-Path ".github/workflows/release.yml") { Get-Content ".github/workflows/release.yml" -Raw } else { "" }
    foreach ($secretName in @("SU_GOOGLE_CLIENT_ID", "SU_GOOGLE_CLIENT_SECRET")) {
        if ($workflowText -match [regex]::Escape("secrets.$secretName")) {
            Write-Pass "Release workflow references secrets.$secretName."
        } else {
            Write-Fail "Release workflow does not reference secrets.$secretName."
        }
    }
    foreach ($workflowNeedle in @("fetch-depth: 0", "generate-release-notes.ps1", "gh release create", "--notes-file", "release-notes.md")) {
        if ($workflowText.Contains($workflowNeedle)) {
            Write-Pass "Release workflow uses: $workflowNeedle."
        } else {
            Write-Fail "Release workflow is missing: $workflowNeedle."
        }
    }
    if ($workflowText -match 'softprops/action-gh-release') {
        Write-Fail "Release workflow still references softprops/action-gh-release; publish with gh release create instead."
    } else {
        Write-Pass "Release workflow publishes with the GitHub CLI instead of a third-party release action."
    }
    if ($workflowText -match 'generate_release_notes\s*:\s*true' -or $workflowText -match '(?m)^\s*--generate-notes\b') {
        Write-Fail "Release workflow still enables automatic release notes; use the generated release-notes.md summary instead."
    } else {
        Write-Pass "Release workflow uses the generated release summary instead of automatic notes."
    }
    $badInterpolations = [regex]::Matches($workflowText, '\$[A-Za-z_][A-Za-z0-9_]*:(?![A-Za-z_])')
    if ($badInterpolations.Count -gt 0) {
        Write-Fail "Release workflow has invalid PowerShell interpolation (use `${name}: instead of `$name:: $($badInterpolations[0].Value))."
    } else {
        Write-Pass "Release workflow inline PowerShell has no unscoped variable-before-colon interpolation."
    }

    Write-Host ""
    Write-Host "5. GitHub repository, secrets and tags"

    if (-not $Repo) {
        $repoResult = Invoke-Capture gh @("repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner")
        if ($repoResult.ExitCode -eq 0 -and ($repoResult.Output -join "").Trim()) {
            $Repo = ($repoResult.Output -join "").Trim()
            Write-Pass "GitHub repository: $Repo."
        } else {
            Write-Fail "Could not resolve the GitHub repository. Check gh authentication and the origin remote."
            $Repo = ""
        }
    } else {
        Write-Pass "Using GitHub repository override: $Repo."
    }

    if ($Repo) {
        $repoCheck = Invoke-Capture gh @("repo", "view", $Repo, "--json", "nameWithOwner,url")
        if ($repoCheck.ExitCode -eq 0) {
            Write-Pass "GitHub CLI can access $Repo."
        } else {
            Write-Fail "GitHub CLI cannot access repository $Repo."
        }

        $envCheck = Invoke-Capture gh @("api", "repos/$Repo/environments/production")
        if ($envCheck.ExitCode -eq 0) {
            Write-Pass "GitHub environment 'production' exists."
        } else {
            Write-Fail "GitHub environment 'production' does not exist."
        }

        $repoSecretsResult = Invoke-Capture gh @("secret", "list", "--repo", $Repo)
        if ($repoSecretsResult.ExitCode -ne 0) {
            Write-Fail "Could not list repository secrets for $Repo."
        }
        $envSecretsResult = Invoke-Capture gh @("secret", "list", "--env", "production", "--repo", $Repo)
        if ($envSecretsResult.ExitCode -ne 0) {
            Write-Fail "Could not list environment secrets for 'production'."
        }
        $secretNames = @()
        foreach ($line in @($repoSecretsResult.Output) + @($envSecretsResult.Output)) {
            if ($line -match '^(\S+)') {
                $secretNames += $Matches[1]
            }
        }
        $secretNames = @($secretNames | Select-Object -Unique)
        foreach ($requiredSecret in @("SU_GOOGLE_CLIENT_ID", "SU_GOOGLE_CLIENT_SECRET")) {
            if ($secretNames -contains $requiredSecret) {
                Write-Pass "Secret is configured (name only, value not read): $requiredSecret."
            } else {
                Write-Fail "Missing GitHub secret '$requiredSecret' in repository or production environment."
            }
        }

        if ($targetVersion) {
            $localTag = Invoke-Capture git @("rev-parse", "--verify", "--quiet", "refs/tags/$tag")
            if ($localTag.ExitCode -eq 0) {
                Write-Fail "Local tag $tag already exists."
            } else {
                Write-Pass "Local tag $tag does not exist."
            }

            $remoteTag = Invoke-Capture git @("ls-remote", "--tags", "origin", "refs/tags/$tag")
            if ($remoteTag.ExitCode -ne 0) {
                Write-Fail "Could not query remote tags."
            } elseif (($remoteTag.Output -join "").Trim()) {
                Write-Fail "Remote tag $tag already exists on origin."
            } else {
                Write-Pass "Remote tag $tag does not exist."
            }

            $releaseCheck = Invoke-Capture gh @("release", "view", $tag, "--repo", $Repo, "--json", "tagName")
            if ($releaseCheck.ExitCode -eq 0) {
                Write-Fail "GitHub Release $tag already exists."
            } else {
                Write-Pass "GitHub Release $tag does not exist."
            }
        }

        Write-Host ""
        Write-Host "6. CI status for HEAD"

        if (-not $head) {
            Write-Fail "Cannot check CI without a HEAD commit."
        } else {
            $runsResult = Invoke-Capture gh @(
                "run", "list",
                "--repo", $Repo,
                "--workflow", "ci.yml",
                "--commit", $head,
                "--limit", "10",
                "--json", "databaseId,status,conclusion,url,headSha"
            )
            if ($runsResult.ExitCode -ne 0) {
                Write-Fail "Could not query GitHub Actions CI runs for HEAD."
            } else {
                $runsJson = ($runsResult.Output -join "`n")
                $runs = @()
                if ($runsJson.Trim()) {
                    $runs = @($runsJson | ConvertFrom-Json)
                }
                $successful = @($runs | Where-Object { $_.status -eq "completed" -and $_.conclusion -eq "success" })
                if ($successful.Count -gt 0) {
                    Write-Pass "CI passed for HEAD: $($successful[0].url)."
                } elseif ($runs.Count -gt 0) {
                    $latest = $runs[0]
                    Write-Fail "CI for HEAD is not green yet (status=$($latest.status), conclusion=$($latest.conclusion)): $($latest.url)."
                } else {
                    Write-Fail "No CI run was found for HEAD ($($head.Substring(0, [Math]::Min(7, $head.Length)))). Push main and wait for CI."
                }
            }
        }
    }

    Write-Host ""
    if ($script:Failures.Count -gt 0) {
        Write-Host "RELEASE PREFLIGHT FAILED ($($script:Failures.Count) issue(s))" -ForegroundColor Red
        foreach ($failure in $script:Failures) {
            Write-Host "  - $failure" -ForegroundColor Red
        }
        exit 1
    }

    Write-Host "RELEASE PREFLIGHT PASSED: v$targetVersion is ready to tag and publish." -ForegroundColor Green
    exit 0
} finally {
    Pop-Location
}
