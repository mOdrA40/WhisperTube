import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { copyFileSync, existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const hook = readFileSync(resolve("src-tauri/windows/hooks.nsh"), "utf8");
const applicationRoot = "$LOCALAPPDATA\\app.whispertube.local";
const notificationKey = "SOFTWARE\\Classes\\AppUserModelId\\app.whispertube.local";
const ownedDirectories = ["models", "jobs", "runtime", "cookie-jars", "download-parts", "branding"];
const databaseFiles = ["whispertube.db", "whispertube.db-journal", "whispertube.db-wal", "whispertube.db-shm"];

test("development runtime cleanup preserves nested tracked placeholders", { skip: process.platform !== "win32" }, () => {
  const root = mkdtempSync(join(tmpdir(), "whispertube-dev-runtime-cleanup-"));
  try {
    const scripts = join(root, "scripts");
    const cuda = join(root, "src-tauri", "runtime-dev", "windows", "cuda");
    mkdirSync(scripts, { recursive: true });
    mkdirSync(cuda, { recursive: true });
    const cleaner = join(scripts, "clean-dev-runtime.ps1");
    copyFileSync(resolve("scripts/clean-dev-runtime.ps1"), cleaner);
    const nestedPlaceholder = join(cuda, ".gitkeep");
    const nestedPayload = join(cuda, "whisper-cli.exe");
    const rootPlaceholder = join(root, "src-tauri", "runtime-dev", "windows", ".gitkeep");
    const rootPayload = join(root, "src-tauri", "runtime-dev", "windows", "ffmpeg.exe");
    writeFileSync(nestedPlaceholder, "tracked scaffold");
    writeFileSync(nestedPayload, "synthetic runtime payload");
    writeFileSync(rootPlaceholder, "tracked scaffold");
    writeFileSync(rootPayload, "synthetic runtime payload");

    const run = spawnSync("pwsh", ["-NoProfile", "-NonInteractive", "-File", cleaner], {
      encoding: "utf8",
      timeout: 15_000,
    });
    assert.ifError(run.error);
    assert.equal(run.status, 0, run.stderr);
    assert.equal(existsSync(nestedPlaceholder), true);
    assert.equal(existsSync(cuda), true);
    assert.equal(existsSync(nestedPayload), false);
    assert.equal(existsSync(rootPlaceholder), true);
    assert.equal(existsSync(rootPayload), false);
  } finally {
    const resolved = resolve(root);
    assert.ok(resolved.startsWith(resolve(tmpdir()) + sep));
    rmSync(resolved, { recursive: true, force: true });
  }
});

test("development cleanup refuses a redirected runtime ancestor", { skip: process.platform !== "win32" }, () => {
  const root = mkdtempSync(join(tmpdir(), "whispertube-runtime-containment-"));
  try {
    const checkout = join(root, "checkout");
    const scripts = join(checkout, "scripts");
    const external = join(root, "external", "windows");
    mkdirSync(scripts, { recursive: true });
    mkdirSync(join(checkout, "src-tauri"));
    mkdirSync(external, { recursive: true });
    const sentinel = join(external, "preserve.txt");
    writeFileSync(sentinel, "outside the checkout");
    symlinkSync(join(root, "external"), join(checkout, "src-tauri", "runtime-dev"), "junction");
    const cleaner = join(scripts, "clean-dev-runtime.ps1");
    copyFileSync(resolve("scripts/clean-dev-runtime.ps1"), cleaner);
    const run = spawnSync("pwsh", ["-NoProfile", "-NonInteractive", "-File", cleaner], {
      encoding: "utf8", timeout: 15_000,
    });
    assert.ifError(run.error);
    assert.notEqual(run.status, 0);
    assert.match(run.stderr, /reparse point/i);
    assert.equal(readFileSync(sentinel, "utf8"), "outside the checkout");
  } finally {
    const resolved = resolve(root);
    assert.ok(resolved.startsWith(resolve(tmpdir()) + sep));
    rmSync(resolved, { recursive: true, force: true });
  }
});

test("uninstall cleanup is opt-in and never removes the complete application data root", () => {
  assert.ok(hook.includes('StrCmp $WhisperTubeRemoveUserData "1" 0 whispertube_uninstall_done'));
  assert.doesNotMatch(hook, /RMDir\s+\/r/i);
  for (const name of ownedDirectories) {
    assert.ok(hook.includes(`!insertmacro WHISPERTUBE_PURGE_OWNED_DIR "${applicationRoot}\\${name}"`), name);
  }
  for (const name of databaseFiles) {
    assert.ok(hook.includes(`Delete "${applicationRoot}\\${name}"`), name);
    assert.ok(hook.includes(`IfFileExists "${applicationRoot}\\${name}" whispertube_cleanup_failed`), name);
  }
});

const quoteNsis = (value) => value.replaceAll("$", () => "$$").replaceAll('"', () => '$\\"');
// Compiler paths are literal; unlike runtime strings, $0 must not be doubled.
const quoteNsisCompiler = (value) => value.replaceAll('"', () => '$\\"');
const quotePowerShell = (value) => "'" + value.replaceAll("'", "''") + "'";

function isolatedBuiltinCleanup(appData, roamingData) {
  // Inspect the template embedded in the exact installed CLI, rather than a
  // handwritten imitation that could miss a second deletion path.
  const binary = readFileSync(resolve("node_modules/@tauri-apps/cli-win32-x64-msvc/cli.win32-x64-msvc.node"));
  const template = binary.toString("utf8").replaceAll("\r", "");
  const start = template.indexOf("; Delete app data if the checkbox is selected");
  const end = template.indexOf("!ifmacrodef NSIS_HOOK_POSTUNINSTALL", start);
  assert.ok(start >= 0 && end > start, "Review the installed CLI's changed uninstall template");
  let cleanup = template.slice(start, end);
  assert.match(cleanup, /\$DeleteAppDataCheckboxState = 1/);
  assert.match(cleanup, /\$UpdateMode <> 1/);
  assert.ok(cleanup.includes('RmDir /r "$LOCALAPPDATA\\${BUNDLEID}"'));
  // Fixture execution must never touch the registry or either real app-data
  // directory. Keep the template's decision/ordering and redirect deletion.
  cleanup = cleanup.replace(/^\s*DeleteReg(?:Key|Value)[^\n]*$/gm, "; registry operation excluded from isolated fixture");
  cleanup = cleanup.replaceAll('$LOCALAPPDATA\\${BUNDLEID}', () => quoteNsis(appData))
    .replaceAll('$APPDATA\\${BUNDLEID}', () => quoteNsis(roamingData));
  assert.doesNotMatch(cleanup, /DeleteReg|\$LOCALAPPDATA|\$APPDATA|\$\{BUNDLEID\}/);
  return cleanup;
}

for (const mode of ["keep", "remove", "update", "unset", "missing-registry", "denied-registry", "locked-cookie", "locked-database", "linked-root", "linked-child"]) {
  test(`NSIS hook in isolated storage: ${mode}`, { skip: process.platform !== "win32" }, () => {
    const root = mkdtempSync(join(tmpdir(), "whispertube-$0-uninstall-test-"));
    const fixtureKey = `${notificationKey}.${randomUUID()}`;
    try {
      const storage = join(root, "app-data");
      const appData = mode === "linked-root" ? join(root, "redirected-root") : storage;
      const roamingData = join(root, "roaming-data");
      mkdirSync(roamingData);
      writeFileSync(join(roamingData, "keep.txt"), "roaming canary");
      for (const name of [...ownedDirectories, "WebView"]) mkdirSync(join(storage, name), { recursive: true });
      if (mode === "linked-root") symlinkSync(storage, appData, "junction");
      const outside = join(root, "outside");
      mkdirSync(outside);
      writeFileSync(join(outside, "keep.txt"), "outside the storage scope");
      if (mode === "linked-child") {
        const parent = join(appData, "jobs", "nested");
        mkdirSync(parent);
        symlinkSync(outside, join(parent, "external"), "junction");
        writeFileSync(join(parent, "owned.txt"), "inside the storage scope");
      }
      const cookie = join(appData, "cookie-jars", "crashed-operation", "cookies.txt");
      mkdirSync(resolve(cookie, ".."), { recursive: true });
      writeFileSync(cookie, "internal synthetic session");
      for (const name of databaseFiles) writeFileSync(join(appData, name), "database fixture");
      writeFileSync(join(root, "external-cookies.txt"), "original export");
      writeFileSync(join(appData, "WebView", "keep.txt"), "webview");
      writeFileSync(join(appData, "config.json"), "config");
      const warning = /MessageBox MB_OK\|MB_ICONEXCLAMATION \\\r?\n\s*"[^"\r\n]+"/;
      assert.match(hook, warning);
      // Redirect the owned storage and notification identity to the fixture.
      // Replace the warning dialog with a canary to avoid a modal in a silent test.
      const registryCall = /^\s*System::Call '[^\r\n]*RegDeleteTreeW[^\r\n]*$/m;
      assert.match(hook, registryCall);
      let isolatedHook = hook.replaceAll(applicationRoot, () => quoteNsis(appData))
        .replaceAll(notificationKey, () => fixtureKey)
        .replace(warning, 'FileOpen $0 "$EXEDIR\\cleanup-warning.txt" w\n    FileWrite $0 "$R2"\n    FileClose $0');
      if (mode === "denied-registry") isolatedHook = isolatedHook.replace(registryCall, '  StrCpy $R1 "5"');
      assert.ok(!isolatedHook.includes(applicationRoot));
      assert.ok(!isolatedHook.includes(`"${notificationKey}"`));
      writeFileSync(join(root, "hooks.nsh"), isolatedHook);
      const executable = join(root, "cleanup.exe");
      const script = join(root, "cleanup.nsi");
      writeFileSync(script, `Unicode true
Name "WhisperTube cleanup fixture"
OutFile "${quoteNsisCompiler(executable)}"
RequestExecutionLevel user
SilentInstall silent
!include LogicLib.nsh
Var DeleteAppDataCheckboxState
Var UpdateMode
!define WHISPERTUBE_TEST_NORMAL_SECTION
!include "${quoteNsisCompiler(join(root, "hooks.nsh"))}"
Section
  ${mode === "missing-registry" ? "" : `WriteRegStr HKCU "${fixtureKey}" "DisplayName" "notification fixture"`}
  StrCpy $DeleteAppDataCheckboxState "${mode === "unset" ? "" : mode === "keep" ? "0" : "1"}"
  StrCpy $UpdateMode "${mode === "update" ? "1" : "0"}"
  !insertmacro NSIS_HOOK_PREUNINSTALL
  ${isolatedBuiltinCleanup(appData, roamingData)}
  !insertmacro NSIS_HOOK_POSTUNINSTALL
SectionEnd
`);
      const compiler = [process.env.NSIS_MAKENSIS, join(process.env.LOCALAPPDATA ?? "", "tauri", "NSIS", "makensis.exe")]
        .find((candidate) => candidate && existsSync(candidate)) ?? "makensis.exe";
      const build = spawnSync(compiler, ["/V2", script], { encoding: "utf8", timeout: 30_000 });
      assert.ifError(build.error);
      assert.equal(build.status, 0, build.stdout + build.stderr);
      const locked = mode === "locked-cookie" ? cookie : mode === "locked-database" ? join(appData, "whispertube.db") : null;
      const run = locked
        ? spawnSync("pwsh", ["-NoProfile", "-NonInteractive", "-Command", `
$ErrorActionPreference = 'Stop'
$fixtureLock = [System.IO.File]::Open(${quotePowerShell(locked)}, 'Open', 'Read', 'None')
try { $fixtureProcess = Start-Process -FilePath ${quotePowerShell(executable)} -WindowStyle Hidden -Wait -PassThru; exit $fixtureProcess.ExitCode }
finally { $fixtureLock.Dispose() }
`], { encoding: "utf8", timeout: 20_000 })
        : spawnSync(executable, [], { encoding: "utf8", timeout: 20_000, windowsHide: true });
      assert.ifError(run.error);
      assert.equal(run.status, 0, run.stdout + run.stderr);
      assert.equal(readFileSync(join(root, "external-cookies.txt"), "utf8"), "original export");
      assert.equal(readFileSync(join(appData, "WebView", "keep.txt"), "utf8"), "webview");
      assert.equal(readFileSync(join(appData, "config.json"), "utf8"), "config");
      assert.equal(readFileSync(join(roamingData, "keep.txt"), "utf8"), "roaming canary");
      const keep = ["keep", "update", "unset", "linked-root"].includes(mode);
      assert.equal(existsSync(cookie), keep || mode === "locked-cookie");
      assert.equal(readFileSync(join(outside, "keep.txt"), "utf8"), "outside the storage scope");
      const warningPath = join(root, "cleanup-warning.txt");
      assert.equal(existsSync(warningPath), locked !== null || mode.startsWith("linked-") || mode === "denied-registry");
      if (mode === "denied-registry") assert.match(readFileSync(warningPath, "utf8"), /notification identity.*Win32 error 5/);
      const registry = spawnSync("reg.exe", ["query", `HKCU\\${fixtureKey}`, "/v", "DisplayName"], { encoding: "utf8", windowsHide: true });
      assert.ifError(registry.error);
      assert.equal(registry.status === 0, ["keep", "update", "unset", "denied-registry"].includes(mode), registry.stdout + registry.stderr);
      if (mode === "linked-child") {
        const parent = join(appData, "jobs", "nested");
        assert.ok(existsSync(join(parent, "external")));
        assert.ok(!existsSync(join(parent, "owned.txt")));
      }
      for (const name of databaseFiles) assert.equal(existsSync(join(appData, name)), keep || mode === "locked-database", name);
    } finally {
      spawnSync("reg.exe", ["delete", `HKCU\\${fixtureKey}`, "/f"], { windowsHide: true, timeout: 10_000 });
      const resolved = resolve(root);
      assert.ok(resolved.startsWith(resolve(tmpdir()) + "\\"));
      rmSync(resolved, { recursive: true, force: true });
    }
  });
}
