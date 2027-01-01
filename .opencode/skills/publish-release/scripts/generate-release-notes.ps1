[CmdletBinding()]
param(
    [string]$Version,
    [string]$ToRef = "HEAD",
    [string]$OutputPath,
    [string]$Repo
)

$ErrorActionPreference = "Stop"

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

function Format-Count([int]$Count, [string]$Singular, [string]$Plural) {
    if ($Count -eq 1) { return "1 $Singular" }
    return "$Count $Plural"
}

foreach ($command in @("git", "node")) {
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
    if (-not $Version) {
        $packageVersion = Invoke-Capture node @("-p", "require('./package.json').version")
        if ($packageVersion.ExitCode -ne 0) {
            Write-Host "Could not read package.json version." -ForegroundColor Red
            exit 1
        }
        $Version = ($packageVersion.Output -join "").Trim()
    }
    $Version = Normalize-Version $Version
    if ($Version -notmatch '^\d+\.\d+\.\d+$') {
        Write-Host "Version must be semantic, for example 0.3.0 or v0.3.0." -ForegroundColor Red
        exit 1
    }
    $versionObject = [version]$Version
    $tag = "v$Version"

    $toRef = if ($ToRef) { $ToRef } else { "HEAD" }
    $toCommitResult = Invoke-Capture git @("rev-parse", "$toRef^{commit}")
    if ($toCommitResult.ExitCode -ne 0) {
        Write-Host "Could not resolve target ref '$toRef'." -ForegroundColor Red
        exit 1
    }
    $toCommit = ($toCommitResult.Output -join "").Trim()

    $tagsResult = Invoke-Capture git @("tag", "--merged", $toCommit, "--list", "v*")
    if ($tagsResult.ExitCode -ne 0) {
        Write-Host "Could not list Git tags." -ForegroundColor Red
        exit 1
    }

    $mergedCandidates = @(
        $tagsResult.Output |
            ForEach-Object { ($_ -join "").Trim() } |
            Where-Object { $_ -and $_ -ne $tag -and $_ -match '^v(\d+)\.(\d+)\.(\d+)$' } |
            Sort-Object { [version]($_.Substring(1)) } -Descending
    )
    if ($mergedCandidates.Count -gt 0) {
        $highestMergedTag = $mergedCandidates[0]
        $highestMergedVersion = [version]($highestMergedTag.Substring(1))
        if ($highestMergedVersion -ge $versionObject) {
            Write-Host "Target version $tag must be newer than the newest merged release tag $highestMergedTag." -ForegroundColor Red
            exit 1
        }
    }

    if (-not $Repo) {
        if ($env:GITHUB_REPOSITORY) {
            $Repo = $env:GITHUB_REPOSITORY
        } else {
            $gh = Get-Command gh -ErrorAction SilentlyContinue
            if ($gh) {
                $repoResult = Invoke-Capture gh @("repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner")
                if ($repoResult.ExitCode -eq 0) {
                    $Repo = ($repoResult.Output -join "").Trim()
                }
            }
        }
    }

    # Compare against the newest merged tag that has a published GitHub Release.
    # A tag left behind by a failed workflow is not a released version. If the
    # release list cannot be queried, fall back to the newest merged tag.
    $previousTag = $null
    $publishedReleaseTags = $null
    $ghCommand = Get-Command gh -ErrorAction SilentlyContinue
    if ($Repo -and $ghCommand) {
        $releaseListResult = Invoke-Capture gh @(
            "release", "list",
            "--repo", $Repo,
            "--exclude-drafts",
            "--exclude-pre-releases",
            "--limit", "200",
            "--json", "tagName"
        )
        if ($releaseListResult.ExitCode -eq 0) {
            try {
                $releaseListText = ($releaseListResult.Output -join "`n").Trim()
                $publishedReleaseTags = @()
                if ($releaseListText) {
                    $publishedReleaseTags = @((($releaseListText | ConvertFrom-Json)) | ForEach-Object { $_.tagName } | Where-Object { $_ })
                }
            } catch {
                $publishedReleaseTags = $null
            }
        }
    }
    $releaseCandidates = $mergedCandidates
    if ($null -ne $publishedReleaseTags) {
        $releaseCandidates = @($mergedCandidates | Where-Object { $publishedReleaseTags -contains $_ })
    }
    if ($releaseCandidates.Count -gt 0) {
        $previousTag = $releaseCandidates[0]
    }

    $serverUrl = if ($env:GITHUB_SERVER_URL) { $env:GITHUB_SERVER_URL.TrimEnd("/") } else { "https://github.com" }
    $repoUrl = if ($Repo) { "$serverUrl/$Repo" } else { $null }

    $range = if ($previousTag) { "$previousTag..$toCommit" } else { $toCommit }
    $format = "%H%x1f%h%x1f%s%x1f%an"
    $logResult = Invoke-Capture git @("log", "--no-merges", "--format=$format", $range)
    if ($logResult.ExitCode -ne 0) {
        Write-Host "Could not read commits for $range." -ForegroundColor Red
        exit 1
    }

    $commits = @()
    foreach ($line in $logResult.Output) {
        $text = ($line -join "").Trim()
        if (-not $text) { continue }
        $parts = $text -split [char]0x1f
        if ($parts.Length -lt 4) { continue }
        $commits += [pscustomobject]@{
            Hash    = $parts[0]
            Short   = $parts[1]
            Subject = $parts[2]
            Author  = $parts[3]
        }
    }

    if ($commits.Count -eq 0) {
        if ($previousTag) {
            Write-Host "No commits found since the previous release $previousTag; nothing new to release." -ForegroundColor Red
        } else {
            Write-Host "No commits found for $tag." -ForegroundColor Red
        }
        exit 1
    }

    $categoryOrder = @(
        "Features",
        "Fixes",
        "Performance",
        "Refactoring",
        "Documentation",
        "Tests",
        "Build and CI",
        "Other Changes"
    )
    $categories = [ordered]@{}
    foreach ($name in $categoryOrder) {
        $categories[$name] = [System.Collections.Generic.List[object]]::new()
    }

    foreach ($commit in $commits) {
        $type = "other"
        $scope = ""
        $description = $commit.Subject
        if ($commit.Subject -match '^(?<type>[A-Za-z]+)(?:\((?<scope>[^)]+)\))?!?:\s*(?<desc>.+)$') {
            $type = $Matches.type.ToLowerInvariant()
            $scope = if ($Matches.scope) { $Matches.scope } else { "" }
            $description = $Matches.desc
        }
        $category = switch ($type) {
            "feat" { "Features" }
            "fix" { "Fixes" }
            "perf" { "Performance" }
            "refactor" { "Refactoring" }
            "docs" { "Documentation" }
            "test" { "Tests" }
            "ci" { "Build and CI" }
            "build" { "Build and CI" }
            default { "Other Changes" }
        }
        $categories[$category].Add([pscustomobject]@{
            Short       = $commit.Short
            Scope       = $scope
            Description = $description
            Hash        = $commit.Hash
            Author      = $commit.Author
        })
    }

    $summaryParts = @()
    foreach ($name in $categoryOrder) {
        $count = $categories[$name].Count
        if ($count -gt 0) {
            $label = switch ($name) {
                "Build and CI" { "build/CI" }
                "Other Changes" { "other" }
                default { $name.ToLowerInvariant() }
            }
            $summaryParts += "$count $label"
        }
    }

    $lines = [System.Collections.Generic.List[string]]::new()
    $lines.Add("## Release Summary")
    $lines.Add("")
    if ($previousTag) {
        $lines.Add("**$($commits.Count) change(s)** since [$previousTag]($repoUrl/releases/tag/$previousTag): $($summaryParts -join ', ').")
        $lines.Add("")
    } else {
        $lines.Add("**Initial release** with $($commits.Count) change(s): $($summaryParts -join ', ').")
        $lines.Add("")
    }

    foreach ($name in $categoryOrder) {
        $items = $categories[$name]
        if ($items.Count -eq 0) { continue }
        $lines.Add("### $name")
        $lines.Add("")
        foreach ($item in $items) {
            $scopeText = if ($item.Scope) { "**$($item.Scope):** " } else { "" }
            $commitLink = if ($repoUrl) { " ([$($item.Short)]($repoUrl/commit/$($item.Hash)))" } else { " ($($item.Short))" }
            $lines.Add("- $scopeText$($item.Description)$commitLink")
        }
        $lines.Add("")
    }

    $contributors = @($commits | ForEach-Object { $_.Author } | Sort-Object -Unique)
    if ($contributors.Count -gt 0) {
        $lines.Add("### Contributors")
        $lines.Add("")
        foreach ($contributor in $contributors) {
            $lines.Add("- $contributor")
        }
        $lines.Add("")
    }

    if ($previousTag -and $repoUrl) {
        $lines.Add("**Full Changelog:** [$previousTag...$tag]($repoUrl/compare/$previousTag...$tag)")
    } elseif ($repoUrl) {
        $lines.Add("**Full Changelog:** [$tag]($repoUrl/commits/$tag)")
    }

    $markdown = ($lines -join "`n").TrimEnd() + "`n"
    if ($OutputPath) {
        $outputDir = Split-Path -Parent $OutputPath
        if ($outputDir) {
            New-Item -ItemType Directory -Force $outputDir | Out-Null
        }
        [System.IO.File]::WriteAllText($OutputPath, $markdown, [System.Text.UTF8Encoding]::new($false))
        Write-Host "Release summary written to $OutputPath ($($commits.Count) commit(s), previous release: $(if ($previousTag) { $previousTag } else { 'none' }))."
    } else {
        Write-Output $markdown
    }
    exit 0
} finally {
    Pop-Location
}
