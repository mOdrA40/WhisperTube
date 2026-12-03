[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

$assignmentPattern = '(?i)(api[_-]?key|access[_-]?token|client[_-]?secret|password|private[_-]?key)\s*[:=]\s*' +
    '(?:(?<quote>")(?<value>[^"]{12,})"|(?<quote>'')(?<value>[^'']{12,})'')'
$shellReference = '^\$(?:[a-zA-Z_][a-zA-Z0-9_]*|\{[a-zA-Z_][a-zA-Z0-9_]*\})$'
$credentialPatterns = @(
    '(?i)-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----',
    '(?i)\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9]{20,})\b'
)

$trackedFiles = @(git ls-files)
$matches = @()
foreach ($file in $trackedFiles) {
    if (-not $file -or -not (Test-Path -LiteralPath $file -PathType Leaf)) {
        continue
    }
    if ((Get-Item -LiteralPath $file).Length -gt 5MB) {
        continue
    }
    $content = Get-Content -LiteralPath $file -Raw -ErrorAction Stop
    if ($null -eq $content) {
        $content = ''
    }
    $literalAssignments = [regex]::Matches($content, $assignmentPattern) | Where-Object {
        -not ($file.EndsWith('.sh', [StringComparison]::OrdinalIgnoreCase) -and
            $_.Groups['quote'].Value -eq '"' -and
            [regex]::IsMatch($_.Groups['value'].Value, $shellReference))
    }
    if ($literalAssignments -or ($credentialPatterns | Where-Object { [regex]::IsMatch($content, $_) })) {
        $matches += $file
    }
}

if ($matches.Count -gt 0) {
    $matches | ForEach-Object { "Potential secret in $_" }
    throw 'Potential committed secret detected. Review the file and rotate any exposed credential before merging.'
}

Write-Output 'Tracked-file secret pattern scan passed.'
