param(
    [Parameter(Mandatory = $true)]
    [string[]]$Path,
    [string]$WorkspacePath = ""
)

$ErrorActionPreference = "Stop"

$patterns = @(
    @{ Label = "Windows user profile path"; Needle = "C:\Users\" },
    @{ Label = "Windows user profile path (forward slash)"; Needle = "C:/Users/" },
    @{ Label = "macOS user home path"; Needle = "/Users/" },
    @{ Label = "Cargo registry path"; Needle = ".cargo\registry" },
    @{ Label = "Cargo registry path (forward slash)"; Needle = ".cargo/registry" }
)
if (-not [string]::IsNullOrWhiteSpace($WorkspacePath)) {
    $patterns += @{ Label = "Workspace path"; Needle = $WorkspacePath.TrimEnd('\', '/') }
}

foreach ($filePath in $Path) {
    if (-not (Test-Path -LiteralPath $filePath -PathType Leaf)) {
        throw "Binary not found for path scan: $filePath"
    }
    $bytes = [System.IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $filePath).Path)
    $text = [System.Text.Encoding]::ASCII.GetString($bytes)
    foreach ($pattern in $patterns) {
        $index = $text.IndexOf($pattern.Needle, [System.StringComparison]::OrdinalIgnoreCase)
        if ($index -ge 0) {
            $start = [Math]::Max(0, $index - 40)
            $length = [Math]::Min(140, $text.Length - $start)
            $snippet = $text.Substring($start, $length)
            $snippet = [regex]::Replace($snippet, '(?i)([A-Za-z]:[\\/]Users[\\/])[^\\/\s]+', '$1<user>')
            $snippet = [regex]::Replace($snippet, '[^\x20-\x7E]', '?')
            throw "Embedded build path detected in $(Split-Path -Leaf $filePath): $($pattern.Label) [$snippet]. Check trim-paths and native compiler prefix maps."
        }
    }
    Write-Host "Path scan passed: $filePath"
}
