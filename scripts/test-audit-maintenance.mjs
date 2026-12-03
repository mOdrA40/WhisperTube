import assert from "node:assert/strict";
import { existsSync, mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync, copyFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";
import { spawnSync } from "node:child_process";
import { test } from "node:test";

const workflow = (name) => readFileSync(resolve(`.github/workflows/${name}.yml`), "utf8");
test("accelerator publication cannot become the application updater's Latest release", () => {
  const source = workflow("build-accelerator-packs");
  assert.match(source, /gh release create[^]*?--latest=false/);
  assert.match(source, /verify-runtime-loadpaths\.mjs/);
});

test("stable application publication is Latest and prereleases are excluded", () => {
  const source = workflow("build-application-bundles");
  assert.match(source, /prerelease_args=\(--latest=true\)/);
  assert.match(source, /if \[\[ "\$GITHUB_REF_NAME" == \*-\* \]\]; then\s+prerelease_args=\(--prerelease --latest=false\)/);
  assert.match(source, /gh release create[^]*?"\$\{prerelease_args\[@\]\}"/);
});

test("application tag validation gates both build jobs and checks every manifest", () => {
  const application = workflow("build-application-bundles");
  assert.match(application, /build-unix:\r?\n    name:[^\r\n]+\r?\n    needs: validate-release/);
  assert.match(application, /build-windows:\r?\n    name:[^\r\n]+\r?\n    needs: validate-release/);
  assert.match(application, /if \[\[ "\$GITHUB_EVENT_NAME" == "push" && "\$GITHUB_REF" == refs\/tags\/v\* \]\]/);
  const directory = mkdtempSync(join(tmpdir(), "whispertube-release-version-"));
  const bash = process.platform === "win32" ? "C:/Program Files/Git/bin/bash.exe" : "bash";
  try {
    mkdirSync(join(directory, "scripts"));
    mkdirSync(join(directory, "src-tauri"));
    const script = "scripts/validate-application-version.sh";
    copyFileSync(resolve(script), join(directory, script));
    const version = "1.2.3";
    const manifests = {
      "package.json": (value) => JSON.stringify({ version: value }),
      "src-tauri/tauri.conf.json": (value) => JSON.stringify({ version: value }),
      "src-tauri/Cargo.toml": (value) => `[package]\nversion = "${value}"\n[dependencies]\nversion = "ignored"\n`,
    };
    function verifyVersion() {
      return spawnSync(bash, [script, `v${version}`], { cwd: directory, encoding: "utf8", timeout: 15_000 });
    }
    for (const [path, contents] of Object.entries(manifests)) writeFileSync(join(directory, path), contents(version));
    const matching = verifyVersion();
    assert.ifError(matching.error);
    assert.equal(matching.status, 0, matching.stderr);
    for (const [path, contents] of Object.entries(manifests)) {
      writeFileSync(join(directory, path), contents("9.9.9"));
      const mismatch = verifyVersion();
      assert.ifError(mismatch.error);
      assert.equal(mismatch.status, 1, mismatch.stderr);
      assert.match(mismatch.stderr, /Versi release tidak konsisten/);
      writeFileSync(join(directory, path), contents(version));
    }
  } finally {
    assert.ok(resolve(directory).startsWith(resolve(tmpdir()) + sep));
    rmSync(directory, { recursive: true, force: true });
  }
});

test("application build has no separate CI audit gates and publication still waits for native builds", () => {
  const application = workflow("build-application-bundles");
  for (const name of ["quality-gates", "dependency-audit"]) {
    assert.equal(existsSync(resolve(`.github/workflows/${name}.yml`)), false);
    assert.ok(!application.includes(`${name}.yml`));
  }
  assert.doesNotMatch(application, /needs:\s*quality/);
  assert.match(application, /release:[^]*?needs:\s+- build-unix\s+- build-windows/);
  assert.match(application, /node scripts\/verify-native-inference\.mjs/);
});

test("secret scanner ignores shell variable expansion and still reports literal assignments", () => {
  const root = mkdtempSync(join(tmpdir(), "whispertube-secret-scan-"));
  try {
    const options = {
      cwd: root,
      env: { ...process.env, WHISPERTUBE_SCANNER_FIXTURE: resolve("scripts/check-secrets.ps1") },
      encoding: "utf8", timeout: 15_000,
    };
    const run = () => spawnSync("pwsh", ["-NoProfile", "-Command",
      "function git { 'sample.sh' }; & $env:WHISPERTUBE_SCANNER_FIXTURE"], options);
    const assignment = ["export TAURI_SIGNING_", "PRIVATE_KEY", "="].join("");
    const value = "$TAURI_SIGNING_PRIVATE_KEY_PATH";
    for (const reference of [value, "${TAURI_SIGNING_PRIVATE_KEY_PATH}"]) {
      writeFileSync(join(root, "sample.sh"), `${assignment}"${reference}"\n`);
      const safe = run();
      assert.ifError(safe.error);
      assert.equal(safe.status, 0, safe.stderr);
    }
    for (const [quote, fixture] of [
      ["'", value],
      ['"', "fixtureValue'withApostrophe"],
      ["'", 'fixtureValue"withDoubleQuote'],
    ]) {
      writeFileSync(join(root, "sample.sh"), `${assignment}"${value}"\n${assignment}${quote}${fixture}${quote}\n`);
      const literal = run();
      assert.ifError(literal.error);
      const output = literal.stdout + literal.stderr;
      assert.equal(literal.status, 1, output);
      assert.match(literal.stdout, /Potential secret in sample\.sh/);
      assert.ok(!output.includes(value));
      assert.ok(!output.includes(fixture));
    }
  } finally {
    assert.ok(resolve(root).startsWith(resolve(tmpdir()) + sep));
    rmSync(root, { recursive: true, force: true });
  }
});

test("Windows diagnostic finds development-only CUDA without executing the binary", () => {
  const root = mkdtempSync(join(tmpdir(), "whispertube-diagnostic-"));
  try {
    mkdirSync(join(root, "scripts"));
    copyFileSync(resolve("scripts/diagnose-windows.ps1"), join(root, "scripts/diagnose-windows.ps1"));
    const dev = join(root, "src-tauri/runtime-dev/windows/cuda");
    mkdirSync(dev, { recursive: true });
    writeFileSync(join(dev, "whisper-cli.exe"), "fixture; must never execute");
    const result = spawnSync("pwsh", ["-NoProfile", "-Command", 'function Get-Command { param($Name) return $null }; & $env:WHISPERTUBE_DIAGNOSTIC_FIXTURE'], {
      env: { ...process.env, WHISPERTUBE_DIAGNOSTIC_FIXTURE: join(root, "scripts/diagnose-windows.ps1") },
      encoding: "utf8", timeout: 15_000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /\[OK\]\s+whisper CUDA \(development; file presence only\)/);
    assert.ok(result.stdout.includes(join(dev, "whisper-cli.exe")), result.stdout);
    assert.doesNotMatch(result.stdout, /\[MISS\]\s+whisper CUDA/);
  } finally {
    assert.ok(resolve(root).startsWith(resolve(tmpdir()) + sep));
    rmSync(root, { recursive: true, force: true });
  }
});
