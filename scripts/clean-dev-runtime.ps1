[CmdletBinding(SupportsShouldProcess = $true)]
param()

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$RuntimeRoot = Join-Path $Root "src-tauri\runtime-dev\windows"

function Assert-OrdinaryEntry($Entry) {
    if ($Entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Cleanup runtime menolak symbolic link atau reparse point: $($Entry.FullName)"
    }
}

function Get-RuntimeEntries($Directory) {
    foreach ($entry in Get-ChildItem -LiteralPath $Directory -Force) {
        Assert-OrdinaryEntry $entry
        if ($entry.PSIsContainer) { Get-RuntimeEntries $entry.FullName }
        $entry
    }
}

# Check the full route from the checkout before traversing any directory.
$directory = $Root
foreach ($part in @('src-tauri', 'runtime-dev', 'windows')) {
    Assert-OrdinaryEntry (Get-Item -LiteralPath $directory -Force)
    $directory = Join-Path $directory $part
    try { $entry = Get-Item -LiteralPath $directory -Force }
    catch [System.Management.Automation.ItemNotFoundException] {
        Write-Host "Runtime developer Windows tidak ditemukan; tidak ada yang perlu dibersihkan." -ForegroundColor DarkGray
        exit 0
    }
    Assert-OrdinaryEntry $entry
    if (-not $entry.PSIsContainer) { throw "Lokasi runtime bukan direktori: $directory" }
}

# Complete the no-link walk before removing anything. Process descendants first.
$entries = @(Get-RuntimeEntries $RuntimeRoot)
$removed = 0
foreach ($entry in $entries) {
    if ($entry.Name -eq ".gitkeep") {
        continue
    }
    Assert-OrdinaryEntry (Get-Item -LiteralPath $entry.FullName -Force)
    if ($entry.PSIsContainer -and @(Get-ChildItem -LiteralPath $entry.FullName -Force).Count -gt 0) {
        continue
    }
    if ($PSCmdlet.ShouldProcess($entry.FullName, "Hapus runtime developer Windows")) {
        Remove-Item -LiteralPath $entry.FullName -Force
        $removed++
    }
}

if ($removed -eq 0) {
    Write-Host "Runtime developer Windows sudah bersih." -ForegroundColor DarkGray
} else {
    Write-Host "Runtime developer Windows dibersihkan. Data user aplikasi tidak disentuh." -ForegroundColor Green
}
