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

# Escape arbitrary commit text for GitHub-flavored Markdown.
# All ASCII punctuation is backslash-escaped (CommonMark renders these
# literally), except "@", where a backslash would still produce an active
# GitHub mention/email autolink. Inserting an inert HTML comment after "@"
# prevents mentions and email autolinks without changing the rendered text.
function ConvertTo-MarkdownLiteral([string]$Value) {
    if ([string]::IsNullOrEmpty($Value)) { return "" }
    $builder = New-Object System.Text.StringBuilder
    foreach ($ch in $Value.ToCharArray()) {
        if ($ch -eq '@') {
            [void]$builder.Append('@<!-- -->')
        } elseif (
            ($ch -ge [char]33 -and $ch -le [char]47) -or
            ($ch -ge [char]58 -and $ch -le [char]64) -or
            ($ch -ge [char]91 -and $ch -le [char]96) -or
            ($ch -ge [char]123 -and $ch -le [char]126)
        ) {
            [void]$builder.Append('\').Append($ch)
        } else {
            [void]$builder.Append($ch)
        }
    }
    return $builder.ToString()
}

# Resolve contributor GitHub handles for the given commit SHAs. Only handles
# returned by GitHub are ever emitted; git author names/emails are never used.
# If the lookup is unavailable or fails, callers omit the Contributors section
# instead of failing release note generation.
function Get-GitHubContributors([string]$RepoName, [string[]]$CommitHashes) {
    $unavailable = [pscustomobject]@{ Succeeded = $false; Logins = @() }
    try {
        return Get-GitHubContributorsCore -RepoName $RepoName -CommitHashes $CommitHashes -Unavailable $unavailable
    } catch {
        return $unavailable
    }
}

function Get-GitHubContributorsCore([string]$RepoName, [string[]]$CommitHashes, $Unavailable) {
    $unavailable = $Unavailable
    if (-not $RepoName) { return $unavailable }
    $gh = Get-Command gh -ErrorAction SilentlyContinue
    if (-not $gh) { return $unavailable }

    $repoParts = @($RepoName -split '/', 2)
    if ($repoParts.Count -ne 2 -or -not $repoParts[0] -or -not $repoParts[1]) {
        return $unavailable
    }
    $owner = $repoParts[0]
    $name = $repoParts[1]

    $hashes = @(
        $CommitHashes |
            Where-Object { $_ -match '^[0-9a-fA-F]{40,64}$' } |
            Select-Object -Unique
    )
    if ($hashes.Count -eq 0) {
        return [pscustomobject]@{ Succeeded = $true; Logins = @() }
    }

    $logins = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    $batchSize = 50
    for ($offset = 0; $offset -lt $hashes.Count; $offset += $batchSize) {
        $last = [Math]::Min($offset + $batchSize - 1, $hashes.Count - 1)
        $batch = @($hashes[$offset..$last])
        $queryLines = [System.Collections.Generic.List[string]]::new()
        $queryLines.Add("query {")
        $queryLines.Add("  repository(owner: `"$owner`", name: `"$name`") {")
        for ($i = 0; $i -lt $batch.Count; $i++) {
            $queryLines.Add("    c${i}: object(oid: `"$($batch[$i])`") { ... on Commit { author { user { login } } } }")
        }
        $queryLines.Add("  }")
        $queryLines.Add("}")
        $payload = @{ query = ($queryLines -join "`n") } | ConvertTo-Json -Compress
        $tempFile = Join-Path ([System.IO.Path]::GetTempPath()) ("su-contributors-" + [guid]::NewGuid().ToString('N') + ".json")
        try {
            [System.IO.File]::WriteAllText($tempFile, $payload, [System.Text.UTF8Encoding]::new($false))
            $result = Invoke-Capture gh @("api", "graphql", "--input", $tempFile)
        } finally {
            Remove-Item -Force $tempFile -ErrorAction SilentlyContinue
        }
        if ($result.ExitCode -ne 0) { return $unavailable }
        $responseText = ($result.Output -join "`n").Trim()
        if (-not $responseText) { return $unavailable }
        try {
            $response = $responseText | ConvertFrom-Json
        } catch {
            return $unavailable
        }
        if ($response.PSObject.Properties.Name -contains "errors" -and $null -ne $response.errors -and @($response.errors).Count -gt 0) {
            return $unavailable
        }
        if (-not $response.data -or -not $response.data.repository) { return $unavailable }
        $repoNode = $response.data.repository
        for ($i = 0; $i -lt $batch.Count; $i++) {
            $prop = $repoNode.PSObject.Properties["c$i"]
            if (-not $prop -or -not $prop.Value) { continue }
            $entry = $prop.Value
            if (-not $entry.author -or -not $entry.author.user) { continue }
            $login = [string]$entry.author.user.login
            if ($login -and $login -match '^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$') {
                [void]$logins.Add($login)
            }
        }
    }

    return [pscustomobject]@{
        Succeeded = $true
        Logins    = @($logins | Sort-Object)
    }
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
    # Never read author names or emails from git; contributors are resolved
    # separately to GitHub logins, and omitted if that lookup is unavailable.
    $format = "%H%x1f%h%x1f%s"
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
        if ($parts.Length -lt 3) { continue }
        $commits += [pscustomobject]@{
            Hash    = $parts[0]
            Short   = $parts[1]
            Subject = $parts[2]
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

    $contributors = Get-GitHubContributors -RepoName $Repo -CommitHashes @($commits | ForEach-Object { $_.Hash })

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
            $scopeText = if ($item.Scope) { "**$(ConvertTo-MarkdownLiteral $item.Scope):** " } else { "" }
            $descriptionText = ConvertTo-MarkdownLiteral $item.Description
            $commitLink = if ($repoUrl) { " ([$($item.Short)]($repoUrl/commit/$($item.Hash)))" } else { " ($($item.Short))" }
            $lines.Add("- $scopeText$descriptionText$commitLink")
        }
        $lines.Add("")
    }

    if ($contributors.Succeeded -and $contributors.Logins.Count -gt 0) {
        $lines.Add("### Contributors")
        $lines.Add("")
        foreach ($login in $contributors.Logins) {
            $lines.Add("- $login")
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
