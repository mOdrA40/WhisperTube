import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { chmodSync, closeSync, copyFileSync, lstatSync, openSync, readdirSync, readFileSync, readSync, realpathSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const runtimePins = JSON.parse(readFileSync(new URL("../src-tauri/runtime-pins.json", import.meta.url), "utf8"));
const MAX_EXECUTABLE_BYTES = 128 * 1024 * 1024;

// Hash the bytes without executing an old or modified executable.
function runtimeDigest(path) {
  const metadata = statSync(path);
  if (!metadata.isFile() || metadata.size === 0 || metadata.size > MAX_EXECUTABLE_BYTES) {
    throw new Error(`Runtime bukan executable reguler dengan ukuran aman: ${path}`);
  }
  const hash = createHash("sha256");
  const file = openSync(path, "r");
  try {
    const buffer = Buffer.alloc(64 * 1024);
    let total = 0;
    let count;
    while ((count = readSync(file, buffer, 0, buffer.length, null)) > 0) {
      total += count;
      if (total > MAX_EXECUTABLE_BYTES) throw new Error("Runtime melebihi batas ukuran aman.");
      hash.update(buffer.subarray(0, count));
    }
    if (total !== metadata.size) throw new Error(`Runtime berubah saat diperiksa: ${path}`);
    return hash.digest("hex");
  } finally {
    closeSync(file);
  }
}

export function assertRuntimeDigest(path, expected) {
  if (runtimeDigest(path) !== expected) {
    throw new Error(`Checksum runtime tidak cocok: ${path}. Jalankan setup runtime platform ulang sebelum build.`);
  }
}

const WHISPER_RECEIPT = ".whisper-pin";

export function verifyWindowsCpuRedistributable(directory) {
  const names = runtimePins.whisper.windowsCpuRedistributable;
  for (const name of names) {
    const file = join(directory, name);
    const metadata = lstatSync(file);
    if (!metadata.isFile() || metadata.size === 0 || metadata.size > 16 * 1024 * 1024) {
      throw new Error(`File redistributable CPU tidak valid: ${file}`);
    }
    const bytes = readFileSync(file);
    const offset = bytes.length >= 64 ? bytes.readUInt32LE(60) : bytes.length;
    if (bytes.toString("ascii", 0, 2) !== "MZ" || offset > bytes.length - 26 ||
        bytes.readUInt32LE(offset) !== 0x4550 || bytes.readUInt16LE(offset + 4) !== 0x8664 ||
        !(bytes.readUInt16LE(offset + 22) & 0x2000) || bytes.readUInt16LE(offset + 24) !== 0x20b) {
      throw new Error(`Redistributable CPU harus berupa DLL Windows x64: ${file}`);
    }
  }
  const script = `
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    try {
      Import-Module (Join-Path $PSHOME 'Modules/Microsoft.PowerShell.Security/Microsoft.PowerShell.Security.psd1')
      foreach ($name in ($env:WHISPERTUBE_REDIST_NAMES -split ',')) {
        $signature = Get-AuthenticodeSignature -LiteralPath (Join-Path $env:WHISPERTUBE_REDIST_DIRECTORY $name)
        if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch '(?:^|, )O=Microsoft Corporation(?:,|$)') {
          throw "Tanda tangan Microsoft untuk $name tidak valid."
        }
      }
    } catch {
      [Console]::Error.WriteLine($_.Exception.Message)
      exit 1
    }
  `;
  const result = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-EncodedCommand",
    Buffer.from(script, "utf16le").toString("base64")], {
    env: { ...process.env, WHISPERTUBE_REDIST_DIRECTORY: directory, WHISPERTUBE_REDIST_NAMES: names.join(",") },
    encoding: "utf8", windowsHide: true, timeout: 45_000,
  });
  if (result.status !== 0) {
    throw new Error(`Verifikasi redistributable CPU gagal: ${result.error?.message ?? result.stderr.trim()}`);
  }
}

function whisperFiles(directory) {
  return readdirSync(directory).filter((name) => name !== WHISPER_RECEIPT && name !== ".gitkeep").sort();
}

export function writeWhisperReceipt(directory, revision) {
  if (revision !== runtimePins.whisper.unixSourceRevision) throw new Error("Revisi build Whisper tidak cocok.");
  const files = Object.fromEntries(whisperFiles(directory).map((name) => [name, runtimeDigest(join(directory, name))]));
  writeFileSync(join(directory, WHISPER_RECEIPT), JSON.stringify({ revision, files }), { flag: "wx" });
}

export function verifyWhisperRuntime(root, platform) {
  for (const backend of platform === "macos" ? ["cpu", "metal"] : ["cpu"]) {
    const directory = join(root, backend);
    let expected = runtimePins.whisper.windowsCpuFiles;
    if (platform !== "windows") {
      const receipt = join(directory, WHISPER_RECEIPT);
      const metadata = lstatSync(receipt, { throwIfNoEntry: false });
      if (!metadata?.isFile() || metadata.size > 16384) {
        throw new Error(`Pin build Whisper ${backend} tidak tersedia. Jalankan setup runtime ulang.`);
      }
      const parsed = JSON.parse(readFileSync(receipt, "utf8"));
      if (parsed.revision !== runtimePins.whisper.unixSourceRevision || !parsed.files || typeof parsed.files !== "object") {
        throw new Error(`Pin build Whisper ${backend} tidak valid. Jalankan setup runtime ulang.`);
      }
      expected = parsed.files;
    }
    const sidecars = platform === "windows" ? runtimePins.whisper.windowsCpuRedistributable : [];
    const names = whisperFiles(directory).filter((name) => !sidecars.includes(name));
    if (names.join("\n") !== Object.keys(expected).sort().join("\n")) {
      throw new Error(`Inventaris runtime Whisper ${backend} tidak cocok. Jalankan setup runtime ulang.`);
    }
    for (const name of names) assertRuntimeDigest(join(directory, name), expected[name]);
    if (platform === "windows") verifyWindowsCpuRedistributable(directory);
  }
}

function isMainModule(entryPath) {
  if (!entryPath) return false;
  try {
    return realpathSync(entryPath) === realpathSync(fileURLToPath(import.meta.url));
  } catch (error) {
    // Imports from stdin (`node -`) have no entry file to resolve.
    if (error.code === "ENOENT" || error.code === "ENOTDIR") return false;
    throw error;
  }
}

function writeUnixFfmpegReceipt(directory) {
  const platform = process.platform === "darwin" ? "macos" : process.platform;
  const profile = runtimePins.ffmpeg.unixReceiptProfiles[platform];
  if (!profile) throw new Error(`Platform receipt FFmpeg tidak didukung: ${platform}`);
  directory = realpathSync(directory);
  const path = join(directory, "ffmpeg");
  const digest = runtimeDigest(path);
  const protocols = spawnSync(path, ["-hide_banner", "-protocols"], { encoding: "utf8", timeout: 15_000 });
  if (protocols.error) throw protocols.error;
  const inputProtocols = protocols.stdout.split(/^Input:\s*$/m)[1]?.split(/^Output:\s*$/m)[0] ?? "";
  if (protocols.status !== 0 || !/^\s*https\s*$/m.test(inputProtocols)) {
    throw new Error(`FFmpeg bawaan harus mendukung input HTTPS: ${path}. ${protocols.stderr.trim()}`);
  }
  const mp3 = spawnSync(path, [
    "-nostdin", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo",
    "-t", "0.2", "-c:a", "libmp3lame", "-b:a", "192k", "-f", "mp3", "pipe:1",
  ], { timeout: 15_000 });
  if (mp3.error) throw mp3.error;
  if (mp3.status !== 0 || !mp3.stdout.length) {
    throw new Error(`FFmpeg gagal membuat MP3: ${mp3.stderr.toString().trim()}`);
  }
  if (platform === "macos") {
    const smoke = fileURLToPath(new URL("./verify-hls-download.mjs", import.meta.url));
    const result = spawnSync(process.execPath, [smoke, directory], { stdio: "inherit", timeout: 90_000 });
    if (result.error) throw result.error;
    if (result.status !== 0) throw new Error("FFmpeg bawaan macOS gagal mengunduh HLS melalui TLS 1.3.");
    assertRuntimeDigest(path, digest);
  }
  writeFileSync(join(directory, ".ffmpeg-pin"), `${runtimePins.ffmpeg.version} ${digest} ${profile}\n`, { flag: "wx" });
}

export function quickJsPin(platform, arch = process.arch) {
  const target = { x64: "x86_64", arm64: "aarch64" }[arch];
  const pin = runtimePins.quickJs.platforms[platform]?.[target];
  if (!pin) throw new Error(`Platform QuickJS-NG tidak didukung: ${platform}/${arch}`);
  return pin;
}

function runQuickJsSetup(command, args) {
  const result = spawnSync(command, args, { stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`Setup QuickJS-NG gagal (${command}): ${result.signal ?? result.status}`);
}

function downloadQuickJs(url, path, digest) {
  runQuickJsSetup(process.platform === "win32" ? "curl.exe" : "curl", [
    "--proto", "=https", "--proto-redir", "=https", "--fail", "--location", "--retry", "3",
    "--connect-timeout", "30", "--max-time", "120", "--output", path, url,
  ]);
  assertRuntimeDigest(path, digest);
}

const QUICKJS_RECEIPT = ".quickjs-pin";

function quickJsBuildProfile(pin) {
  return `macos-${pin.arch}-${pin.deploymentTarget}`;
}

function stageQuickJs(directory, work) {
  const platform = { win32: "windows", darwin: "macos", linux: "linux" }[process.platform];
  const pin = quickJsPin(platform);
  directory = realpathSync(directory);
  const path = join(directory, pin.file);
  const quickJs = runtimePins.quickJs;
  if (platform === "macos") {
    // Upstream v0.18.0 Darwin release executables require macOS 26.
    work = realpathSync(work);
    const { revision, sha256 } = quickJs.macosSource;
    const archive = join(work, "quickjs.tar.gz");
    downloadQuickJs(`https://codeload.github.com/quickjs-ng/quickjs/tar.gz/${revision}`, archive, sha256);
    runQuickJsSetup("tar", ["-xf", archive, "-C", work]);
    const build = join(work, "build-quickjs");
    runQuickJsSetup("cmake", ["-G", "Unix Makefiles", "-S", join(work, `quickjs-${revision}`), "-B", build,
      "-DCMAKE_BUILD_TYPE=Release", "-DBUILD_SHARED_LIBS=OFF",
      `-DCMAKE_OSX_ARCHITECTURES=${pin.arch}`, `-DCMAKE_OSX_DEPLOYMENT_TARGET=${pin.deploymentTarget}`]);
    runQuickJsSetup("cmake", ["--build", build, "--target", "qjs_exe", "--parallel"]);
    copyFileSync(join(build, "qjs"), path);
    writeFileSync(join(directory, QUICKJS_RECEIPT), `${revision} ${runtimeDigest(path)} ${quickJsBuildProfile(pin)}\n`, { flag: "wx" });
  } else {
    downloadQuickJs(`https://github.com/quickjs-ng/quickjs/releases/download/${quickJs.version}/${pin.asset}`, path, pin.sha256);
  }
  if (process.platform !== "win32") chmodSync(path, 0o755);
  const probe = spawnSync(path, ["-e", "console.log(40 + 2)"], { encoding: "utf8", timeout: 15_000 });
  if (probe.error) throw probe.error;
  if (probe.status !== 0 || probe.stdout.trim() !== "42") {
    throw new Error(`QuickJS-NG gagal melakukan self-check: ${probe.stderr.trim()}`);
  }
  // Check the pinned downloader's runtime detection without contacting YouTube.
  verifyPinnedYtDlp(directory, platform);
  const media = JSON.stringify({ id: "quickjs-probe", title: "QuickJS probe", ext: "webm", url: "https://example.invalid/probe.webm" });
  const downloader = spawnSync(join(directory, runtimePins.ytDlp.platforms[platform].file), [
    "--ignore-config", "--no-plugin-dirs", "--no-js-runtimes", "--js-runtimes", `quickjs:${path}`,
    "--verbose", "--simulate", "--print", "%(id)s", "--load-info-json", "-",
  ], { encoding: "utf8", input: media, timeout: 15_000 });
  if (downloader.error) throw downloader.error;
  const expectedRuntime = `[debug] JS runtimes: quickjs-ng-${quickJs.version.slice(1)}`;
  if (downloader.status !== 0 || !downloader.stderr.split(/\r?\n/).includes(expectedRuntime) || downloader.stdout.trim() !== "quickjs-probe") {
    throw new Error(`yt-dlp gagal mengenali QuickJS-NG: ${downloader.stderr.trim()}`);
  }
}

if (isMainModule(process.argv[1])) {
  const [command, directory, detail] = process.argv.slice(2);
  if (command === "record-whisper" && directory && detail) writeWhisperReceipt(directory, detail);
  else if (command === "record-ffmpeg" && directory && !detail) writeUnixFfmpegReceipt(directory);
  else if (command === "stage-quickjs" && directory && Boolean(detail) === (process.platform === "darwin")) stageQuickJs(directory, detail);
  else if (command === "verify-cpu-redistributable" && directory && !detail) verifyWindowsCpuRedistributable(directory);
  else throw new Error("Argumen verifikasi runtime tidak valid.");
}

export function verifyPinnedYtDlp(root, platform) {
  const pin = runtimePins.ytDlp.platforms[platform];
  if (!pin) throw new Error(`Platform runtime tidak didukung: ${platform}`);
  assertRuntimeDigest(join(root, pin.file), pin.sha256);
}

export function verifyPinnedQuickJs(root, platform) {
  const pin = quickJsPin(platform);
  const binary = join(root, pin.file);
  if (!lstatSync(binary).isFile()) throw new Error(`QuickJS-NG harus berupa executable reguler: ${binary}`);
  if (platform === "macos") {
    verifyBuildReceipt(binary, join(root, QUICKJS_RECEIPT), runtimePins.quickJs.macosSource.revision,
      quickJsBuildProfile(pin), "QuickJS-NG");
  } else {
    assertRuntimeDigest(binary, pin.sha256);
  }
}

export function verifyPinnedFfmpeg(root, platform) {
  const pin = runtimePins.ffmpeg;
  if (platform === "windows") {
    assertRuntimeDigest(join(root, "ffmpeg.exe"), pin.windowsBinarySha256);
    return;
  }
  if (platform !== "macos" && platform !== "linux") {
    throw new Error(`Platform runtime tidak didukung: ${platform}`);
  }
  verifyBuildReceipt(join(root, "ffmpeg"), join(root, ".ffmpeg-pin"), pin.version, pin.unixReceiptProfiles[platform], "FFmpeg");
}

function verifyBuildReceipt(binary, receipt, revision, profile, label) {
  const metadata = lstatSync(receipt);
  if (!metadata.isFile() || metadata.size > 128) throw new Error(`Pin build ${label} tidak valid.`);
  const [recordedRevision, digest, recordedProfile, ...extra] = readFileSync(receipt, "utf8").trim().split(/\s+/);
  if (recordedRevision !== revision || !/^[a-f0-9]{64}$/.test(digest ?? "") || recordedProfile !== profile || extra.length) {
    throw new Error(`Pin build ${label} tidak cocok. Jalankan setup runtime platform ulang.`);
  }
  assertRuntimeDigest(binary, digest);
}
