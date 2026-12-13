$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$Root = Split-Path -Parent $PSScriptRoot
$Runtime = Join-Path $Root "src-tauri\runtime\windows"
$CpuDir = Join-Path $Runtime "cpu"
$RuntimeParent = Split-Path -Parent $Runtime
$Temp = Join-Path $env:TEMP ("whispertube-setup-" + [guid]::NewGuid().ToString("N"))
$TransactionId = [guid]::NewGuid().ToString("N")
# Stage the entire platform runtime beside its destination for atomic renames.
$Staging = Join-Path $RuntimeParent (".windows-staging-" + $TransactionId)
$StagingCpu = Join-Path $Staging "cpu"
$Backup = Join-Path $RuntimeParent ".windows-backup-pending"
$RetainedBackup = Join-Path $RuntimeParent (".windows-backup-" + $TransactionId)
$LockPath = Join-Path $RuntimeParent ".windows-activation-guard"
$activationLock = $null

$YtDlpVersion = "2026.11.23"
$YtDlpSha256 = "622ed48023cac1daa52a3bf3a6ac38f03514de214b5f0fa069389fd0f6d17e5c"
$FfmpegVersion = "9.0.2"
$FfmpegSha256 = "60f467265b1e312373dbcd92200c2618a74850f98d3d078e94296bb3fa2047ba"
$FfmpegBinarySha256 = "3256173f3f8bffd7df12227c68adf68025edb1832273a9530688a7bb1ed8edec"
$WhisperVersion = "v1.9.5"
# The b5454 assets were built from the exact v1.9.5 commit d1be6fde11ac6e0407606b4e42fe72d34add8037.
$WhisperAssetTag = "b5454"
$WhisperCpuSha256 = "6ba69e3482d7826214f90a6a9c84ca07782aec1e1d0c6a7c30c994fd5d816ccb"

function Write-Step($Text) {
    Write-Host "`n==> $Text" -ForegroundColor Cyan
}

function Require-Command($Name, $Help) {
    if (-not (Get-Command $Name -ErrorAction SilentlyContinue)) {
        throw "$Name tidak ditemukan. $Help"
    }
}

function Download-File($Url, $OutFile) {
    Write-Host "    Downloading $Url"
    & curl.exe --proto '=https' --proto-redir '=https' --fail --location --retry 3 --connect-timeout 30 --max-time 900 --output $OutFile $Url
    if ($LASTEXITCODE -ne 0) { throw "Download runtime gagal (curl exit code $LASTEXITCODE)." }
}

function Assert-Sha256($Path, $Expected, $Label) {
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
    if ($actual -ne $Expected.ToLowerInvariant()) {
        throw "$Label checksum tidak cocok. Expected $Expected, actual $actual. File tidak dipasang."
    }
    Write-Host "    SHA-256 OK: $Label" -ForegroundColor Green
}

function Assert-Process($Path, $Arguments, $Label) {
    & $Path @Arguments | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "$Label gagal melakukan self-check."
    }
}

function Copy-WhisperRedistributable($Destination) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
        throw 'Visual Studio Build Tools dengan komponen MSVC x64 diperlukan untuk menyertakan runtime CPU.'
    }
    $installation = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $installation) {
        throw 'Visual Studio dengan komponen MSVC x64 tidak ditemukan.'
    }
    $redist = Join-Path $installation 'VC\Redist\MSVC'
    $latest = Get-ChildItem -LiteralPath $redist -Directory |
        Where-Object { $_.Name -match '^\d+\.\d+\.\d+$' } |
        Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
    if (-not $latest) { throw 'Redistributable Microsoft Visual C++ x64 tidak ditemukan.' }
    $platform = Join-Path $latest.FullName 'x64'
    $pins = Get-Content -LiteralPath (Join-Path $Root 'src-tauri\runtime-pins.json') -Raw | ConvertFrom-Json
    foreach ($name in $pins.whisper.windowsCpuRedistributable) {
        $component = if ($name -eq 'vcomp140.dll') { 'Microsoft.VC*.OpenMP' } else { 'Microsoft.VC*.CRT' }
        $source = @(Get-ChildItem -LiteralPath $platform -Directory -Filter $component | ForEach-Object {
            Get-Item -LiteralPath (Join-Path $_.FullName $name)
        })
        if ($source.Count -ne 1) { throw "Redistributable CPU tidak ditemukan secara unik: $name" }
        Copy-Item -LiteralPath $source[0].FullName -Destination (Join-Path $Destination $name)
    }
    & node (Join-Path $PSScriptRoot 'runtime-integrity.mjs') verify-cpu-redistributable $Destination
    if ($LASTEXITCODE -ne 0) { throw 'Redistributable CPU gagal verifikasi.' }
}

function Assert-RuntimeInventory($Path) {
    $current = Get-Item -LiteralPath $Path -Force
    if (-not $current.PSIsContainer -or ($current.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Lokasi runtime harus berupa direktori biasa: $Path"
    }
    foreach ($entry in Get-ChildItem -LiteralPath $Path -Force) {
        $expectedDirectory = $entry.Name -in 'cpu', 'cuda'
        if (-not $expectedDirectory -and $entry.Name -notin '.gitkeep', 'yt-dlp.exe', 'ffmpeg.exe', 'qjs.exe') {
            throw "Runtime memiliki entri di luar daftar setup: $($entry.FullName)"
        }
        if ($entry.PSIsContainer -ne $expectedDirectory -or ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Tipe entri runtime tidak sesuai dengan daftar setup: $($entry.FullName)"
        }
        if ($entry.Name -eq 'cuda') {
            foreach ($placeholder in Get-ChildItem -LiteralPath $entry.FullName -Force) {
                if ($placeholder.Name -ne '.gitkeep' -or $placeholder.PSIsContainer -or
                    ($placeholder.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                    throw "Entri CUDA tidak sesuai dengan daftar setup: $($placeholder.FullName). Pindahkan runtime CUDA developer ke direktori runtime-dev."
                }
            }
        }
    }
}

function Move-LegacyCpuRuntimeEntries {
    $current = Get-Item -LiteralPath $Runtime -Force
    if (-not $current.PSIsContainer -or ($current.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Lokasi runtime harus berupa direktori biasa: $Runtime"
    }
    $legacyEntries = @(Get-ChildItem -LiteralPath $Runtime -Force | Where-Object {
        $_.Name -cmatch '^\.cpu-(backup|staging)-[0-9a-f]{32}$'
    })
    foreach ($entry in $legacyEntries) {
        if (-not $entry.PSIsContainer -or ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Entri runtime CPU lama harus berupa direktori biasa: $($entry.FullName)"
        }
    }
    $restored = $null
    if (-not (Test-Path -LiteralPath $CpuDir)) {
        $backups = @($legacyEntries | Where-Object { $_.Name.StartsWith('.cpu-backup-') })
        if ($backups.Count -gt 1) {
            throw "Beberapa backup runtime CPU lama ditemukan. Pilih backup untuk dipulihkan ke ${CpuDir}: $($backups.FullName -join ', ')"
        }
        if ($backups.Count -eq 1) {
            $restored = $backups[0]
            [IO.Directory]::Move($restored.FullName, $CpuDir)
            Write-Host "Runtime CPU sebelumnya dipulihkan di $CpuDir." -ForegroundColor Green
        }
    }
    $remaining = @($legacyEntries | Where-Object { $_ -ne $restored })
    if ($remaining.Count -gt 0) {
        $recovery = Join-Path $RuntimeParent ('.windows-backup-legacy-' + $TransactionId)
        New-Item -ItemType Directory -Path $recovery | Out-Null
        foreach ($entry in $remaining) {
            [IO.Directory]::Move($entry.FullName, (Join-Path $recovery $entry.Name))
        }
        Write-Host "Entri runtime CPU lama dipindahkan ke $recovery."
    }
}

function Restore-RuntimeBeforeSetup {
    if (Test-Path -LiteralPath $Runtime) {
        Move-LegacyCpuRuntimeEntries
        Assert-RuntimeInventory $Runtime
        return
    }

    $previous = $Backup
    if (-not (Test-Path -LiteralPath $previous)) {
        $legacyBackups = @(Get-ChildItem -LiteralPath $RuntimeParent -Filter '.windows-backup-*' -Force |
            Where-Object { $_.Name -match '^\.windows-backup-[0-9a-f]{32}$' })
        if ($legacyBackups.Count -eq 0) { return }
        if ($legacyBackups.Count -gt 1) {
            throw "Beberapa backup runtime Windows ditemukan. Pilih backup untuk dipulihkan ke ${Runtime}: $($legacyBackups.FullName -join ', ')"
        }
        $previous = $legacyBackups[0].FullName
    }

    Assert-RuntimeInventory $previous
    Rename-Item -LiteralPath $previous -NewName (Split-Path -Leaf $Runtime)
    Write-Host "Runtime sebelumnya dipulihkan di $Runtime." -ForegroundColor Green
}

Write-Host "WhisperTube Windows bootstrap" -ForegroundColor Magenta
Write-Host "Runtime diverifikasi sebelum diaktifkan." -ForegroundColor DarkGray

try {
    New-Item -ItemType Directory -Force -Path $RuntimeParent | Out-Null
    if (Test-Path -LiteralPath $LockPath) {
        $entry = Get-Item -LiteralPath $LockPath -Force
        if ($entry.PSIsContainer -or ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "File pengunci runtime tidak valid: $LockPath"
        }
    }
    try {
        # Keep recovery and publication exclusive. Windows releases the handle after a crash.
        $activationLock = [IO.File]::Open($LockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    } catch [IO.IOException] {
        throw "Gagal mengunci aktivasi runtime Windows di ${LockPath}: $($_.Exception.Message)"
    }
    Restore-RuntimeBeforeSetup

    New-Item -ItemType Directory -Force -Path $Temp, $Staging, $StagingCpu | Out-Null
    foreach ($placeholder in @('.gitkeep', 'cuda\.gitkeep')) {
        $source = Join-Path $Runtime $placeholder
        if (Test-Path -LiteralPath $source -PathType Leaf) {
            $entry = Get-Item -LiteralPath $source -Force
            if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Placeholder runtime tidak valid: $source" }
            $target = Join-Path $Staging $placeholder
            New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
            Copy-Item -LiteralPath $source -Destination $target
        }
    }

    Write-Step "Checking development prerequisites"
    Require-Command "node" "Install Node.js 22 LTS atau lebih baru."
    Require-Command "npm" "Install Node.js/npm terlebih dahulu."
    Require-Command "rustc" "Install Rust dari https://rustup.rs/ lalu buka terminal baru."
    Require-Command "cargo" "Install Rust toolchain terlebih dahulu."
    Require-Command "curl.exe" "Pastikan curl bawaan Windows tersedia."

    Write-Host "    Node:  $(node --version)"
    Write-Host "    npm:   $(npm --version)"
    Write-Host "    Rust:  $(rustc --version)"

    Write-Step "Downloading and verifying yt-dlp $YtDlpVersion"
    $StagedYtDlp = Join-Path $Staging "yt-dlp.exe"
    Download-File "https://github.com/yt-dlp/yt-dlp/releases/download/$YtDlpVersion/yt-dlp.exe" $StagedYtDlp
    Assert-Sha256 $StagedYtDlp $YtDlpSha256 "yt-dlp"
    Assert-Process $StagedYtDlp @("--version") "yt-dlp"

    Write-Step "Downloading and verifying QuickJS-NG"
    & node (Join-Path $PSScriptRoot 'runtime-integrity.mjs') stage-quickjs $Staging
    if ($LASTEXITCODE -ne 0) { throw 'QuickJS-NG gagal disiapkan.' }

    Write-Step "Downloading and verifying FFmpeg $FfmpegVersion"
    $FfmpegZip = Join-Path $Temp "ffmpeg.zip"
    $FfmpegExtract = Join-Path $Temp "ffmpeg"
    Download-File "https://github.com/GyanD/codexffmpeg/releases/download/$FfmpegVersion/ffmpeg-$FfmpegVersion-essentials_build.zip" $FfmpegZip
    Assert-Sha256 $FfmpegZip $FfmpegSha256 "FFmpeg archive"
    Expand-Archive -Path $FfmpegZip -DestinationPath $FfmpegExtract -Force
    $FfmpegExe = Get-ChildItem -Path $FfmpegExtract -Filter "ffmpeg.exe" -Recurse | Select-Object -First 1
    if (-not $FfmpegExe) { throw "ffmpeg.exe tidak ditemukan setelah extract." }
    $StagedFfmpeg = Join-Path $Staging "ffmpeg.exe"
    Copy-Item -LiteralPath $FfmpegExe.FullName -Destination $StagedFfmpeg -Force
    Assert-Sha256 $StagedFfmpeg $FfmpegBinarySha256 "FFmpeg binary"
    Assert-Process $StagedFfmpeg @("-version") "FFmpeg"

    Write-Step "Downloading and verifying whisper.cpp CPU engine $WhisperVersion"
    $WhisperZip = Join-Path $Temp "whisper-cpu.zip"
    $WhisperExtract = Join-Path $Temp "whisper-cpu"
    Download-File "https://github.com/ggml-org/whisper.cpp/releases/download/$WhisperAssetTag/whisper-bin-x64.zip" $WhisperZip
    Assert-Sha256 $WhisperZip $WhisperCpuSha256 "whisper.cpp CPU archive"
    Expand-Archive -Path $WhisperZip -DestinationPath $WhisperExtract -Force
    $ReleaseDir = Get-ChildItem -Path $WhisperExtract -Directory -Recurse | Where-Object { $_.Name -eq "Release" } | Select-Object -First 1
    if ($ReleaseDir) {
        $RuntimeFiles = @(Get-ChildItem -LiteralPath $ReleaseDir.FullName -File | Where-Object {
            $_.Name -eq "whisper-cli.exe" -or
            $_.Name -eq "whisper.dll" -or
            $_.Name -like "ggml*.dll"
        })
        if (-not ($RuntimeFiles | Where-Object { $_.Name -eq "whisper-cli.exe" })) {
            throw "whisper-cli.exe tidak ditemukan dalam folder Release whisper.cpp."
        }
        foreach ($RuntimeFile in $RuntimeFiles) {
            Copy-Item -LiteralPath $RuntimeFile.FullName -Destination $StagingCpu -Force
        }
    } else {
        $WhisperCli = Get-ChildItem -Path $WhisperExtract -Filter "whisper-cli.exe" -Recurse | Select-Object -First 1
        if (-not $WhisperCli) { throw "whisper-cli.exe tidak ditemukan setelah extract." }
        $RuntimeFiles = @(Get-ChildItem -LiteralPath $WhisperCli.Directory.FullName -File | Where-Object {
            $_.Name -eq "whisper-cli.exe" -or
            $_.Name -eq "whisper.dll" -or
            $_.Name -like "ggml*.dll"
        })
        foreach ($RuntimeFile in $RuntimeFiles) {
            Copy-Item -LiteralPath $RuntimeFile.FullName -Destination $StagingCpu -Force
        }
    }

    $StagedWhisperCli = Join-Path $StagingCpu "whisper-cli.exe"
    if (-not (Test-Path $StagedWhisperCli)) { throw "CPU whisper engine gagal dipasang ke staging." }
    Copy-WhisperRedistributable $StagingCpu
    Assert-Process $StagedWhisperCli @("--version") "whisper.cpp CPU"

    $HadExistingRuntime = Test-Path -LiteralPath $Runtime
    $BackupCreated = $false
    try {
        if (Test-Path -LiteralPath $Backup) {
            # Preserve the backup of an earlier completed publication or failed cleanup.
            Rename-Item -LiteralPath $Backup -NewName (Split-Path -Leaf $RetainedBackup)
        }
        if ($HadExistingRuntime) {
            Rename-Item -LiteralPath $Runtime -NewName (Split-Path -Leaf $Backup)
            $BackupCreated = $true
        }
        Rename-Item -LiteralPath $Staging -NewName (Split-Path -Leaf $Runtime)
    } catch {
        $activationError = $_
        if ($BackupCreated) {
            try {
                Rename-Item -LiteralPath $Backup -NewName (Split-Path -Leaf $Runtime)
            } catch {
                throw "Aktivasi runtime gagal: $($activationError.Exception.Message). Pemulihan gagal: $($_.Exception.Message). Runtime lama tetap tersedia di $Backup."
            }
        }
        throw
    }
    if (Test-Path -LiteralPath $Backup) {
        try {
            Assert-RuntimeInventory $Backup
            Remove-Item -LiteralPath $Backup -Recurse -Force
        } catch {
            Write-Warning "Runtime aktif, tetapi backup lama belum dapat dihapus di ${Backup}: $($_.Exception.Message)"
        }
    }

    Write-Step "Installing JavaScript dependencies"
    Push-Location $Root
    try {
        npm ci
        if ($LASTEXITCODE -ne 0) { throw "Instalasi dependency gagal (npm exit code $LASTEXITCODE)." }
    } finally {
        Pop-Location
    }

    Write-Step "Runtime self-check"
    & (Join-Path $Runtime "yt-dlp.exe") --version
    & (Join-Path $Runtime "ffmpeg.exe") -version | Select-Object -First 1
    & (Join-Path $CpuDir "whisper-cli.exe") --version

    Write-Host "`nSetup selesai." -ForegroundColor Green
    Write-Host "Berikutnya jalankan:" -ForegroundColor White
    Write-Host "    .\scripts\run-dev.ps1" -ForegroundColor Yellow
    Write-Host "`nModel Whisper diunduh dari UI aplikasi saat pertama dipilih." -ForegroundColor DarkGray
    Write-Host "Jika ada NVIDIA GPU, gunakan installer CUDA dari Settings atau .\scripts\install-cuda-engine.ps1." -ForegroundColor DarkGray
} finally {
    if ($null -ne $activationLock) { $activationLock.Dispose() }
    # Never remove the backup here: a failed rollback must remain recoverable.
    foreach ($cleanupPath in @($Temp, $Staging)) {
        if (Test-Path -LiteralPath $cleanupPath) {
            try {
                Remove-Item -LiteralPath $cleanupPath -Recurse -Force
            } catch {
                Write-Warning "Cleanup setup belum selesai di ${cleanupPath}: $($_.Exception.Message)"
            }
        }
    }
}
