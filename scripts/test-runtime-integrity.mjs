import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { test } from "node:test";
import { assertRuntimeDigest, quickJsPin, runtimePins, verifyPinnedFfmpeg, verifyPinnedQuickJs, verifyPinnedYtDlp, verifyWhisperRuntime, writeWhisperReceipt } from "./runtime-integrity.mjs";

test("runtime digest accepts exact bytes and rejects old, changed, empty and absent files without execution", () => {
  const temporaryRoot = realpathSync(tmpdir());
  const root = mkdtempSync(join(temporaryRoot, "runtime-digest-"));
  try {
    const file = join(root, "downloader");
    const bytes = Buffer.from("approved executable fixture; never execute");
    const digest = createHash("sha256").update(bytes).digest("hex");
    writeFileSync(file, bytes);
    assertRuntimeDigest(file, digest);
    for (const wrong of [Buffer.from("old executable"), Buffer.concat([bytes, Buffer.from([0])]), Buffer.alloc(0)]) {
      writeFileSync(file, wrong);
      assert.throws(() => assertRuntimeDigest(file, digest));
    }
    assert.throws(() => assertRuntimeDigest(join(root, "missing"), digest));
    for (const [platform, pin] of Object.entries(runtimePins.ytDlp.platforms)) {
      writeFileSync(join(root, pin.file), "outdated local cache");
      assert.throws(() => verifyPinnedYtDlp(root, platform), /Checksum runtime tidak cocok/);
    }
    assert.throws(() => verifyPinnedYtDlp(root, "unsupported"), /tidak didukung/);
  } finally {
    assert.equal(dirname(realpathSync(root)), temporaryRoot);
    rmSync(root, { recursive: true, force: true });
  }
});

test("all setup versions, hashes and asset names match the shared packaging pins", () => {
  for (const [platform, pin] of Object.entries(runtimePins.ytDlp.platforms)) {
    const extension = platform === "windows" ? "ps1" : "sh";
    const setup = readFileSync(new URL(`./setup-${platform}.${extension}`, import.meta.url), "utf8");
    assert.ok(setup.includes(`"${runtimePins.ytDlp.version}"`));
    assert.ok(setup.includes(`"${pin.sha256}"`));
    assert.ok(setup.includes(`/${pin.asset}"`));
    assert.ok(setup.includes(`"${runtimePins.ffmpeg.version}"`));
    assert.match(setup, /stage-quickjs/);
    assert.match(pin.sha256, /^[a-f0-9]{64}$/);
    if (platform === "windows") {
      assert.ok(setup.includes(`"${runtimePins.whisper.windowsAssetTag}"`));
      assert.ok(setup.includes(`"${runtimePins.whisper.windowsArchiveSha256}"`));
      assert.ok(setup.includes(`"${runtimePins.ffmpeg.windowsArchiveSha256}"`));
      assert.ok(setup.includes(`"${runtimePins.ffmpeg.windowsBinarySha256}"`));
    } else {
      assert.ok(setup.includes(`"${runtimePins.whisper.unixSourceRevision}"`));
      assert.ok(setup.includes(`"${runtimePins.ffmpeg.sourceSha256}"`));
      assert.match(setup, /record-whisper/);
    }
  }
  const accelerators = readFileSync(new URL("../.github/workflows/build-accelerator-packs.yml", import.meta.url), "utf8");
  assert.ok(accelerators.includes(runtimePins.whisper.unixSourceRevision));
  const cudaSetup = readFileSync(new URL("./install-cuda-engine.ps1", import.meta.url), "utf8");
  const cudaRust = readFileSync(new URL("../src-tauri/src/models.rs", import.meta.url), "utf8");
  const cudaPin = /\$CudaSha256\s*=\s*"([a-f0-9]{64})"/.exec(cudaSetup)?.[1];
  assert.ok(cudaPin && cudaRust.includes(`"${cudaPin}"`), "CUDA archive checksum drifted");
  const config = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
  assert.match(config.build.beforeBuildCommand, /^node scripts\/validate-runtime\.mjs &&/);
  assert.equal(config.build.beforeBundleCommand, "node scripts/validate-runtime.mjs");
  assert.ok(!config.bundle.resources.some((path) => path.startsWith("runtime/")));
  for (const platform of ["windows", "linux", "macos"]) {
    const overlay = JSON.parse(readFileSync(`src-tauri/tauri.${platform}.conf.json`, "utf8"));
    assert.deepEqual(overlay.bundle.resources, [`runtime/${platform}/**/*`, "../LICENSE", "../THIRD_PARTY_NOTICES.md"]);
  }
});

test("QuickJS-NG rejects unapproved binaries and macOS receipts for the wrong target", () => {
  const root = mkdtempSync(join(realpathSync(tmpdir()), "runtime-quickjs-"));
  try {
    assert.equal(quickJsPin("windows", "x64").asset, "qjs-windows-x86_64.exe");
    assert.equal(quickJsPin("linux", "x64").asset, "qjs-linux-x86_64");
    assert.equal(quickJsPin("macos", "x64").deploymentTarget, "10.13");
    assert.equal(quickJsPin("macos", "arm64").deploymentTarget, "11.0");
    assert.throws(() => quickJsPin("windows", "arm64"), /tidak didukung/);

    const bytes = Buffer.from("QuickJS-NG fixture; never execute");
    writeFileSync(join(root, "qjs.exe"), bytes);
    writeFileSync(join(root, "qjs"), bytes);
    if (process.arch === "x64") {
      for (const platform of ["windows", "linux"]) {
        assert.throws(() => verifyPinnedQuickJs(root, platform), /Checksum runtime tidak cocok/);
      }
    }
    const pin = quickJsPin("macos");
    const receipt = join(root, ".quickjs-pin");
    const digest = createHash("sha256").update(bytes).digest("hex");
    const revision = runtimePins.quickJs.macosSource.revision;
    writeFileSync(receipt, `${revision} ${digest} macos-${pin.arch}-26.0\n`);
    assert.throws(() => verifyPinnedQuickJs(root, "macos"), /Pin build QuickJS-NG tidak cocok/);
    writeFileSync(receipt, `${revision} ${digest} macos-${pin.arch}-${pin.deploymentTarget}\n`);
    verifyPinnedQuickJs(root, "macos");
    writeFileSync(join(root, "qjs"), "modified");
    assert.throws(() => verifyPinnedQuickJs(root, "macos"), /Checksum runtime tidak cocok/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("Unix FFmpeg receipts require MP3 and HTTPS, plus TLS 1.3 on macOS", () => {
  const temporaryRoot = realpathSync(tmpdir());
  const root = mkdtempSync(join(temporaryRoot, "runtime-ffmpeg-receipt-"));
  try {
    const bytes = Buffer.from("approved FFmpeg fixture; never execute");
    const file = join(root, "ffmpeg");
    const receipt = join(root, ".ffmpeg-pin");
    const pin = `${runtimePins.ffmpeg.version} ${createHash("sha256").update(bytes).digest("hex")}`;
    writeFileSync(file, bytes);
    writeFileSync(receipt, pin);
    for (const platform of ["linux", "macos"]) {
      assert.throws(() => verifyPinnedFfmpeg(root, platform), /Jalankan setup runtime platform ulang/);
    }
    writeFileSync(receipt, `${pin} https\n`);
    assert.throws(() => verifyPinnedFfmpeg(root, "linux"), /Jalankan setup runtime platform ulang/);
    writeFileSync(receipt, `${pin} https-mp3\n`);
    verifyPinnedFfmpeg(root, "linux");
    assert.throws(() => verifyPinnedFfmpeg(root, "macos"), /Jalankan setup runtime platform ulang/);
    writeFileSync(receipt, `${pin} https-tls13\n`);
    assert.throws(() => verifyPinnedFfmpeg(root, "macos"), /Jalankan setup runtime platform ulang/);
    writeFileSync(receipt, `${pin} https-tls13-mp3\n`);
    verifyPinnedFfmpeg(root, "macos");
    writeFileSync(file, "modified FFmpeg fixture");
    assert.throws(() => verifyPinnedFfmpeg(root, "macos"), /Checksum runtime tidak cocok/);
  } finally {
    assert.equal(dirname(realpathSync(root)), temporaryRoot);
    rmSync(root, { recursive: true, force: true });
  }
});

test("Whisper build receipts bind the revision and every runtime file", () => {
  const root = mkdtempSync(join(realpathSync(tmpdir()), "runtime-whisper-receipt-"));
  try {
    const backend = join(root, "cpu");
    mkdirSync(backend);
    const executable = join(backend, "whisper-cli");
    writeFileSync(executable, "engine fixture");
    assert.throws(() => writeWhisperReceipt(backend, "old revision"));
    writeWhisperReceipt(backend, runtimePins.whisper.unixSourceRevision);
    verifyWhisperRuntime(root, "linux");
    writeFileSync(executable, "modified engine fixture");
    assert.throws(() => verifyWhisperRuntime(root, "linux"), /Checksum runtime tidak cocok/);
    writeFileSync(join(backend, "libextra.so"), "unrecorded dependency");
    assert.throws(() => verifyWhisperRuntime(root, "linux"), /Inventaris runtime Whisper/);
  } finally {
    assert.equal(dirname(realpathSync(root)), realpathSync(tmpdir()));
    rmSync(root, { recursive: true, force: true });
  }
});

test("record-whisper writes a verifiable receipt through a checkout symlink", () => {
  const temporaryRoot = realpathSync(tmpdir());
  const root = mkdtempSync(join(temporaryRoot, "runtime-whisper-symlink-"));
  try {
    const checkout = join(root, "checkout");
    mkdirSync(join(checkout, "scripts"), { recursive: true });
    mkdirSync(join(checkout, "src-tauri"));
    copyFileSync(new URL("./runtime-integrity.mjs", import.meta.url), join(checkout, "scripts/runtime-integrity.mjs"));
    copyFileSync(new URL("../src-tauri/runtime-pins.json", import.meta.url), join(checkout, "src-tauri/runtime-pins.json"));
    const alias = join(root, "alias");
    symlinkSync(checkout, alias, process.platform === "win32" ? "junction" : "dir");

    const backend = join(root, "cpu");
    mkdirSync(backend);
    writeFileSync(join(backend, "whisper-cli"), "engine fixture");
    const run = spawnSync(process.execPath, [join(alias, "scripts/runtime-integrity.mjs"),
      "record-whisper", backend, runtimePins.whisper.unixSourceRevision], { encoding: "utf8", timeout: 15_000 });
    assert.ifError(run.error);
    assert.equal(run.status, 0, run.stderr);
    verifyWhisperRuntime(root, "linux");
  } finally {
    assert.equal(dirname(realpathSync(root)), temporaryRoot);
    rmSync(root, { recursive: true, force: true });
  }
});

test("standalone Tauri bundling rejects an outdated runtime before packaging", () => {
  const temporaryRoot = realpathSync(tmpdir());
  const root = mkdtempSync(join(temporaryRoot, "tauri-bundle-integrity-"));
  try {
    const platform = process.platform === "win32" ? "windows" : process.platform === "darwin" ? "macos" : "linux";
    const native = join(root, "src-tauri");
    mkdirSync(join(root, "scripts"));
    mkdirSync(join(root, "dist"));
    mkdirSync(join(native, "src"), { recursive: true });
    const runtime = join(native, "runtime", platform);
    mkdirSync(join(runtime, "cpu"), { recursive: true });
    for (const name of ["validate-runtime.mjs", "runtime-integrity.mjs"]) {
      copyFileSync(resolve("scripts", name), join(root, "scripts", name));
    }
    copyFileSync(resolve("src-tauri/runtime-pins.json"), join(native, "runtime-pins.json"));
    const production = JSON.parse(readFileSync(resolve("src-tauri/tauri.conf.json"), "utf8"));
    writeFileSync(join(native, "tauri.conf.json"), JSON.stringify({
      productName: "IntegrityFixture", version: "0.0.0", identifier: "test.whispertube.integrity",
      build: { frontendDist: "../dist", beforeBundleCommand: production.build.beforeBundleCommand },
      bundle: { active: true, resources: ["runtime/**/*"] },
    }));
    writeFileSync(join(native, "Cargo.toml"), '[package]\nname="integrity-fixture"\nversion="0.0.0"\nedition="2021"\n');
    writeFileSync(join(native, "src/main.rs"), "fn main() {}\n");
    writeFileSync(join(root, "dist/index.html"), "fixture");
    const files = platform === "windows" ? ["yt-dlp.exe", "ffmpeg.exe", "cpu/whisper-cli.exe", "cpu/whisper.dll", "cpu/ggml.dll"]
      : platform === "macos" ? ["yt-dlp", "ffmpeg", "cpu/whisper-cli", "cpu/libggml.dylib", "metal/whisper-cli", "metal/libggml.dylib"]
      : ["yt-dlp", "ffmpeg", "cpu/whisper-cli", "cpu/libggml.so"];
    files.push(platform === "windows" ? "qjs.exe" : "qjs");
    for (const file of files) {
      mkdirSync(dirname(join(runtime, file)), { recursive: true });
      writeFileSync(join(runtime, file), "outdated fixture; never execute");
    }
    const target = join(native, "target/release");
    mkdirSync(target, { recursive: true });
    writeFileSync(join(target, platform === "windows" ? "integrity-fixture.exe" : "integrity-fixture"), "fixture; never execute");
    const run = spawnSync(process.execPath, [resolve("node_modules/@tauri-apps/cli/tauri.js"), "bundle", "--bundles",
      platform === "windows" ? "nsis" : platform === "macos" ? "app" : "deb"], {
      cwd: root, encoding: "utf8", timeout: 30_000, maxBuffer: 1024 * 1024,
      env: { ...process.env, CARGO_NET_OFFLINE: "true", CARGO_TARGET_DIR: join(native, "target"), TAURI_CONFIG: "{}" }, windowsHide: true,
    });
    assert.ifError(run.error);
    assert.notEqual(run.status, 0);
    assert.match(run.stdout + run.stderr, /Checksum runtime tidak cocok/);
  } finally {
    assert.equal(dirname(realpathSync(root)), temporaryRoot);
    rmSync(root, { recursive: true, force: true });
  }
});
