import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const args = process.argv.slice(2);
const [command] = args;

function run(binary, argv) {
  const result = spawnSync(binary, argv, { cwd: root, stdio: "inherit", windowsHide: true });
  if (result.error) throw result.error;
  return result.status ?? 1;
}

// Use Rust's native file locks so another Cargo process can't lose its build directory.
function clean(mode) {
  const temp = mkdtempSync(join(tmpdir(), "whispertube-clean-"));
  try {
    const helper = join(temp, process.platform === "win32" ? "clean.exe" : "clean");
    return run("rustc", ["--edition=2021", "scripts/build_cache.rs", "-o", helper])
      || run(helper, [mode]);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

function automatic(mode) {
  try {
    if (clean(mode)) console.warn("Cache belum dibersihkan. Coba npm run clean:build setelah Cargo berhenti.");
  } catch (error) {
    console.warn("Pembersihan cache gagal:", error.message);
  }
}

if (command === "clean-cache" || command === "trim-cache") {
  process.exitCode = clean(command === "clean-cache" ? "all" : "dev");
} else {
  const dev = command === "dev";
  if (dev) automatic("dev");
  process.exitCode = run(process.execPath, [join(root, "node_modules/@tauri-apps/cli/tauri.js"), ...args]);
  if (dev) automatic("dev");
  if (command === "build" && process.exitCode === 0 && !args.some(arg => ["--help", "-h", "--version", "-V"].includes(arg))) {
    automatic(args.includes("--debug") || args.includes("-d") ? "dev" : "release");
  }
}
