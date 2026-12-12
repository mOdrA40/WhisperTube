$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

if (-not (Test-Path -LiteralPath 'node_modules\@tauri-apps\cli\tauri.js' -PathType Leaf)) {
    throw 'Tauri CLI belum terpasang. Jalankan npm ci atau .\scripts\setup-windows.ps1.'
}

$buildArgs = @('--bundles', 'nsis')
$originalSigningKey = $env:TAURI_SIGNING_PRIVATE_KEY
if ($env:TAURI_CREATE_UPDATER_ARTIFACTS -eq 'true') {
    if ([string]::IsNullOrWhiteSpace($originalSigningKey)) {
        if ([string]::IsNullOrWhiteSpace($env:TAURI_SIGNING_PRIVATE_KEY_PATH)) {
            throw 'TAURI_SIGNING_PRIVATE_KEY atau TAURI_SIGNING_PRIVATE_KEY_PATH wajib diisi saat membuat artifact updater.'
        }
        if (-not (Test-Path -LiteralPath $env:TAURI_SIGNING_PRIVATE_KEY_PATH -PathType Leaf)) {
            throw 'TAURI_SIGNING_PRIVATE_KEY_PATH harus menunjuk file kunci privat updater.'
        }
        $env:TAURI_SIGNING_PRIVATE_KEY = $env:TAURI_SIGNING_PRIVATE_KEY_PATH
    }
    $buildArgs += @('--config', '{"bundle":{"createUpdaterArtifacts":true}}')
}

try {
    npm run tauri:build -- @buildArgs
    if ($LASTEXITCODE -ne 0) { throw "Build aplikasi gagal (npm exit code $LASTEXITCODE)." }
} finally {
    $env:TAURI_SIGNING_PRIVATE_KEY = $originalSigningKey
}
$metadata = cargo metadata --no-deps --format-version 1 --manifest-path src-tauri/Cargo.toml
if ($LASTEXITCODE -ne 0) { throw 'Lokasi hasil build Cargo tidak dapat ditentukan.' }
$targetRoot = ($metadata | ConvertFrom-Json).target_directory
$releaseRoot = Join-Path $targetRoot 'release'
$bundleConfig = Get-Content -LiteralPath 'src-tauri/tauri.conf.json' -Raw | ConvertFrom-Json
$installer = Join-Path $releaseRoot "bundle\nsis\$($bundleConfig.productName)_$($bundleConfig.version)_x64-setup.exe"
node scripts/verify-windows-icons.mjs (Join-Path $releaseRoot 'whispertube.exe') $installer
if ($LASTEXITCODE -ne 0) { throw 'Ikon aplikasi/installer Windows gagal verifikasi.' }
Write-Host "`nBuild selesai. Cek: $(Join-Path $releaseRoot 'bundle')" -ForegroundColor Green
