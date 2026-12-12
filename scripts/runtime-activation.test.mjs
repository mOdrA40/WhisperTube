// @vitest-environment node
import assert from "node:assert/strict";
import { copyFileSync, existsSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";
import { spawnSync } from "node:child_process";
import { beforeAll, test } from "vitest";
import { checkTestPrerequisites } from "./test-prerequisites.mjs";

beforeAll(() => checkTestPrerequisites());

const POWERSHELL_TIMEOUT_MS = 15_000;
const ACTIVATION_TEST_TIMEOUT_MS = POWERSHELL_TIMEOUT_MS + 5_000;

const variants = [
  { name: "CPU", file: "setup-windows.ps1", headerEnd: "$YtDlpVersion", start: "$HadExistingRuntime =", end: '\n    Write-Step "Installing JavaScript dependencies"', destination: "$Runtime", stage: "$Staging", backup: "$Backup", parent: "$RuntimeParent" },
  { name: "CUDA", file: "install-cuda-engine.ps1", headerEnd: "$WhisperAssetTag", start: "$HadExistingCuda =", end: '\n    Write-Host "`nCUDA engine installed.', destination: "$CudaDir", stage: "$Staging", backup: "$Backup", parent: "$Runtime" },
];

test.skipIf(process.platform !== "win32").each([
  { backups: ["pending", "a"], restored: "pending" },
  { backups: ["a"], restored: "a" },
  { backups: ["a", "b"], blocked: /Beberapa backup runtime Windows/ },
  { backups: ["pending"], active: true },
  { backups: ["pending"], busy: true, blocked: /Gagal mengunci aktivasi runtime Windows/ },
  { active: true, legacy: ["a"], restoredCpu: "a" },
  { active: true, legacy: ["a", "b"], activeCpu: true },
  { active: true, legacy: ["a", "b"], blocked: /Beberapa backup runtime CPU lama/ },
])("Windows setup recovery before download: %o", ({ backups = [], restored, active, busy, blocked, legacy, restoredCpu, activeCpu }) => {
  const root = mkdtempSync(join(tmpdir(), "whispertube-windows-recovery-"));
  const runtimeParent = join(root, "src-tauri", "runtime");
  const runtime = join(runtimeParent, "windows");
  const backupPath = (name) => join(runtimeParent, `.windows-backup-${name === "pending" ? name : name.repeat(32)}`);
  const legacyName = (name) => `.cpu-backup-${name.repeat(32)}`;
  const legacyStage = `.cpu-staging-${"c".repeat(32)}`;
  try {
    mkdirSync(join(root, "scripts"));
    copyFileSync(resolve("scripts/setup-windows.ps1"), join(root, "scripts", "setup-windows.ps1"));
    for (const name of backups) {
      mkdirSync(backupPath(name), { recursive: true });
      writeFileSync(join(backupPath(name), "ffmpeg.exe"), name);
    }
    if (active) {
      mkdirSync(runtime, { recursive: true });
      writeFileSync(join(runtime, "ffmpeg.exe"), "active");
    }
    if (legacy) {
      for (const [name, marker] of [
        ...legacy.map((name) => [legacyName(name), name]), [legacyStage, "partial"],
        ...(activeCpu ? [["cpu", "active-cpu"]] : []),
      ]) {
        const directory = join(runtime, name);
        mkdirSync(directory);
        writeFileSync(join(directory, "whisper-cli.exe"), marker);
      }
    }

    const heldLock = busy
      ? "[IO.File]::Open('src-tauri/runtime/.windows-activation-guard', [IO.FileMode]::Create, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)"
      : "$null";
    const script = `
$ErrorActionPreference = 'Stop'
function node { 'fixture-node' }
function npm { 'fixture-npm' }
function rustc { 'fixture-rustc' }
function cargo { 'fixture-cargo' }
function curl.exe {
    if (('${active ? "active" : restored ?? "blocked"}') -ne [IO.File]::ReadAllText((Join-Path (Get-Location).Path 'src-tauri/runtime/windows/ffmpeg.exe'))) {
        throw 'Download started without the expected active runtime.'
    }
    throw 'injected download failure'
}
$guard = ${heldLock}
try { & ./scripts/setup-windows.ps1 } finally { if ($guard) { $guard.Dispose() } }
`;
    const run = spawnSync("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-NonInteractive", "-EncodedCommand",
      Buffer.from(script, "utf16le").toString("base64")], {
      cwd: root, encoding: "utf8", timeout: POWERSHELL_TIMEOUT_MS, windowsHide: true,
      env: { ...process.env, TEMP: join(root, "download-temp") },
    });
    assert.ifError(run.error);
    assert.notEqual(run.status, 0);
    const output = run.stdout + run.stderr;
    assert.match(output, blocked ?? /injected download failure/);
    if (blocked) {
      assert.doesNotMatch(output, /Downloading and verifying/);
      assert.equal(existsSync(runtime), Boolean(active));
    } else {
      assert.equal(readFileSync(join(runtime, "ffmpeg.exe"), "utf8"), active ? "active" : restored);
    }
    for (const name of backups) {
      assert.equal(existsSync(backupPath(name)), name !== restored);
    }
    if (legacy) {
      const recovered = readdirSync(runtimeParent).filter((name) => name.startsWith(".windows-backup-legacy-"));
      assert.equal(recovered.length, blocked ? 0 : 1);
      const preserved = blocked ? runtime : join(runtimeParent, recovered[0]);
      assert.equal(readFileSync(join(preserved, legacyStage, "whisper-cli.exe"), "utf8"), "partial");
      for (const name of legacy) {
        const directory = name === restoredCpu ? join(runtime, "cpu") : join(preserved, legacyName(name));
        assert.equal(readFileSync(join(directory, "whisper-cli.exe"), "utf8"), name);
        assert.equal(existsSync(join(runtime, legacyName(name))), Boolean(blocked));
      }
      assert.equal(existsSync(join(runtime, legacyStage)), Boolean(blocked));
      if (activeCpu) assert.equal(readFileSync(join(runtime, "cpu", "whisper-cli.exe"), "utf8"), "active-cpu");
      if (blocked) assert.equal(existsSync(join(runtime, "cpu")), false);
    }
  } finally {
    assert.ok(resolve(root).startsWith(resolve(tmpdir()) + sep));
    rmSync(root, { recursive: true, force: true });
  }
}, ACTIVATION_TEST_TIMEOUT_MS);

for (const variant of variants) {
  const verifiesPlatformInventory = variant.name === "CPU";
  const inventoryConflicts = verifiesPlatformInventory ? [
    "unexpected-root-entry", "unexpected-cuda-entry", "directory-at-binary-path", "directory-at-cuda-placeholder",
  ] : [];
  test.skipIf(process.platform !== "win32").each([
    "fresh", "replace", "backup-failure", "activation-failure", "rollback-failure", "destination-conflict", "backup-cleanup-failure",
    ...inventoryConflicts, ...(verifiesPlatformInventory ? ["retained-pending"] : []),
  ])(`${variant.name} runtime activation: %s`, (mode) => {
    const root = mkdtempSync(join(tmpdir(), "whispertube-activation-"));
    try {
      const source = readFileSync(resolve("scripts", variant.file), "utf8").replaceAll("\r", "");
      const headerEnd = source.indexOf(variant.headerEnd);
      const start = source.indexOf(variant.start);
      const end = source.indexOf(variant.end, start);
      const finalizerStart = source.lastIndexOf("} finally {");
      assert.ok(headerEnd > 0 && start > headerEnd && end > start && finalizerStart > end);
      // Execute the production path declarations, inventory checks, activation and outer cleanup.
      const header = source.slice(0, headerEnd);
      let inventory = "";
      if (verifiesPlatformInventory) {
        const inventoryStart = source.indexOf("function Assert-RuntimeInventory(");
        const inventoryEnd = source.indexOf('\nWrite-Host "WhisperTube Windows bootstrap"', inventoryStart);
        assert.ok(inventoryStart > headerEnd && inventoryEnd > inventoryStart);
        inventory = source.slice(inventoryStart, inventoryEnd);
      }
      const activation = source.slice(start, end);
      const finalizer = source.slice(finalizerStart + "} finally {".length).trim().slice(0, -1);
      mkdirSync(join(root, "scripts"));
      const fixture = join(root, "scripts", "activation.ps1");
      writeFileSync(fixture, header + inventory + `
$FixtureDestination = ${variant.destination}
$FixtureStage = ${variant.stage}
$FixtureBackup = ${variant.backup}
$FixtureParent = ${variant.parent}
$FixtureMode = '${mode}'
$FixturePayload = '${verifiesPlatformInventory ? "cpu" : "."}'
if ((Split-Path -Parent $FixtureStage) -ne $FixtureParent -or (Split-Path -Parent $FixtureBackup) -ne $FixtureParent) {
    throw 'Staging and backup must be siblings on the runtime volume, outside TEMP.'
}
New-Item -ItemType Directory -Force -Path $FixtureParent, $Temp, $FixtureStage | Out-Null
if ($FixtureMode -eq 'retained-pending') {
    $previousPayload = Join-Path $FixtureBackup $FixturePayload
    New-Item -ItemType Directory -Force -Path $previousPayload | Out-Null
    Set-Content -LiteralPath (Join-Path $previousPayload 'engine.dll') -Value 'earlier backup'
}
if ($FixtureMode -ne 'fresh') {
    $oldPayload = Join-Path $FixtureDestination $FixturePayload
    New-Item -ItemType Directory -Force -Path $oldPayload | Out-Null
    Set-Content -LiteralPath (Join-Path $oldPayload 'engine.dll') -Value 'old engine'
    Set-Content -LiteralPath (Join-Path $oldPayload 'old-only.dll') -Value 'old dependency'
    ${verifiesPlatformInventory ? "Assert-RuntimeInventory $FixtureDestination" : ""}
}
$newPayload = Join-Path $FixtureStage $FixturePayload
New-Item -ItemType Directory -Force -Path $newPayload | Out-Null
Set-Content -LiteralPath (Join-Path $newPayload 'engine.dll') -Value 'new engine'
Set-Content -LiteralPath (Join-Path $newPayload 'new-only.dll') -Value 'new dependency'
function Rename-Item {
    param([string]$LiteralPath, [string]$NewName)
    if ((Split-Path -Parent $LiteralPath) -ne $FixtureParent -or $NewName -match '[/\\\\]') {
        throw 'Activation must use sibling renames, never a cross-volume move.'
    }
    if ($FixtureMode -eq 'backup-failure' -and $LiteralPath -eq $FixtureDestination) { throw 'injected backup failure' }
    if ($LiteralPath -eq $FixtureStage -and $FixtureMode -in @('activation-failure', 'rollback-failure', 'destination-conflict')) {
        if ($FixtureMode -eq 'destination-conflict') {
            New-Item -ItemType Directory -Path $FixtureDestination | Out-Null
            Set-Content -LiteralPath (Join-Path $FixtureDestination 'foreign.txt') -Value 'do not delete'
        }
        throw 'injected activation failure'
    }
    if ($FixtureMode -eq 'rollback-failure' -and $LiteralPath -eq $FixtureBackup) { throw 'injected rollback failure' }
    if ($LiteralPath -eq $FixtureStage -and $FixtureMode -eq 'unexpected-root-entry') {
        Set-Content -LiteralPath (Join-Path $FixtureBackup 'late-data.txt') -Value 'keep old data'
    }
    if ($LiteralPath -eq $FixtureStage -and $FixtureMode -eq 'unexpected-cuda-entry') {
        $cuda = Join-Path $FixtureBackup 'cuda'
        New-Item -ItemType Directory -Path $cuda | Out-Null
        Set-Content -LiteralPath (Join-Path $cuda 'late-data.txt') -Value 'keep CUDA data'
    }
    if ($LiteralPath -eq $FixtureStage -and $FixtureMode -in @('directory-at-binary-path', 'directory-at-cuda-placeholder')) {
        $relative = if ($FixtureMode -eq 'directory-at-binary-path') { 'ffmpeg.exe' } else { 'cuda/.gitkeep' }
        $entry = Join-Path $FixtureBackup $relative
        New-Item -ItemType Directory -Path $entry -Force | Out-Null
        Set-Content -LiteralPath (Join-Path $entry 'user.txt') -Value 'keep unmanaged data'
    }
    & (Get-Command Rename-Item -CommandType Cmdlet) -LiteralPath $LiteralPath -NewName $NewName
}
function Remove-Item {
    param([string]$LiteralPath, [switch]$Recurse, [switch]$Force)
    if ($FixtureMode -eq 'backup-cleanup-failure' -and $LiteralPath -eq $FixtureBackup) { throw 'injected cleanup failure' }
    & (Get-Command Remove-Item -CommandType Cmdlet) @PSBoundParameters
}
$failure = $null
try {
${activation}
} catch {
    $failure = $_.Exception.Message
} finally {
${finalizer}
}
function Read-FixtureFile($Directory, $Name) {
    $file = Join-Path $Directory $Name
    if (Test-Path -LiteralPath $file) { return (Get-Content -LiteralPath $file -Raw).Trim() }
    return $null
}
$result = @{
    failure = $failure
    activeEngine = Read-FixtureFile (Join-Path $FixtureDestination $FixturePayload) 'engine.dll'
    oldDependency = Read-FixtureFile (Join-Path $FixtureDestination $FixturePayload) 'old-only.dll'
    newDependency = Read-FixtureFile (Join-Path $FixtureDestination $FixturePayload) 'new-only.dll'
    foreignFile = Read-FixtureFile $FixtureDestination 'foreign.txt'
    backupEngine = Read-FixtureFile (Join-Path $FixtureBackup $FixturePayload) 'engine.dll'
    retainedEngine = ${verifiesPlatformInventory ? "Read-FixtureFile (Join-Path $RetainedBackup $FixturePayload) 'engine.dll'" : "$null"}
    backupDependency = Read-FixtureFile (Join-Path $FixtureBackup $FixturePayload) 'old-only.dll'
    backupRootData = Read-FixtureFile $FixtureBackup 'late-data.txt'
    backupCudaData = Read-FixtureFile (Join-Path $FixtureBackup 'cuda') 'late-data.txt'
    backupBinaryDirectoryData = Read-FixtureFile (Join-Path $FixtureBackup 'ffmpeg.exe') 'user.txt'
    backupPlaceholderDirectoryData = Read-FixtureFile (Join-Path $FixtureBackup 'cuda/.gitkeep') 'user.txt'
    backupPath = $FixtureBackup
    stageRemains = Test-Path -LiteralPath $FixtureStage
    tempRemains = Test-Path -LiteralPath $Temp
}
Write-Output ('RESULT=' + ($result | ConvertTo-Json -Compress))
`);
      const run = spawnSync("pwsh", ["-NoProfile", "-NonInteractive", "-File", fixture], {
        encoding: "utf8", timeout: POWERSHELL_TIMEOUT_MS, windowsHide: true,
        env: { ...process.env, TEMP: join(root, "download-temp"), TMP: join(root, "download-temp") },
      });
      assert.ifError(run.error);
      assert.equal(run.status, 0, run.stdout + run.stderr);
      const line = run.stdout.split(/\r?\n/).find((line) => line.startsWith("RESULT="));
      assert.ok(line, run.stdout + run.stderr);
      const result = JSON.parse(line.slice(7));
      assert.equal(result.stageRemains, false, run.stdout + run.stderr);
      assert.equal(result.tempRemains, false);
      if (["fresh", "replace", "backup-cleanup-failure", "retained-pending", ...inventoryConflicts].includes(mode)) {
        assert.equal(result.failure, null);
        assert.equal(result.activeEngine, "new engine");
        assert.equal(result.newDependency, "new dependency");
        assert.equal(result.oldDependency, null);
      } else {
        assert.ok(result.failure);
      }
      if (["backup-failure", "activation-failure"].includes(mode)) {
        assert.equal(result.activeEngine, "old engine");
        assert.equal(result.oldDependency, "old dependency");
        assert.equal(result.newDependency, null);
      }
      if (["rollback-failure", "destination-conflict", "backup-cleanup-failure", ...inventoryConflicts].includes(mode)) {
        assert.equal(result.backupEngine, "old engine");
        assert.equal(result.backupDependency, "old dependency");
        assert.ok((result.failure ?? run.stdout).includes(result.backupPath), "retained backup path must be reported");
      } else {
        assert.equal(result.backupEngine, null);
      }
      if (mode === "destination-conflict") {
        assert.equal(result.foreignFile, "do not delete");
        assert.equal(result.activeEngine, null);
      }
      assert.equal(result.backupRootData, mode === "unexpected-root-entry" ? "keep old data" : null);
      assert.equal(result.retainedEngine, mode === "retained-pending" ? "earlier backup" : null);
      assert.equal(result.backupCudaData, mode === "unexpected-cuda-entry" ? "keep CUDA data" : null);
      assert.equal(result.backupBinaryDirectoryData, mode === "directory-at-binary-path" ? "keep unmanaged data" : null);
      assert.equal(result.backupPlaceholderDirectoryData, mode === "directory-at-cuda-placeholder" ? "keep unmanaged data" : null);
    } finally {
      assert.ok(resolve(root).startsWith(resolve(tmpdir()) + sep));
      rmSync(root, { recursive: true, force: true });
    }
  }, ACTIVATION_TEST_TIMEOUT_MS);
}
