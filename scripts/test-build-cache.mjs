import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "whispertube-cache-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const target = join(root, "src-tauri", "target");
  function put(relative, data = "keep") {
    const path = join(target, relative);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, data);
    return path;
  }
  mkdirSync(join(root, "scripts"));
  for (const file of ["tauri.mjs", "build_cache.rs"]) {
    copyFileSync(new URL(file, import.meta.url), join(root, "scripts", file));
  }
  const cli = join(root, "node_modules/@tauri-apps/cli/tauri.js");
  mkdirSync(dirname(cli), { recursive: true });
  writeFileSync(cli, `
    const fs = require("node:fs");
    if (process.argv.includes("--fail")) process.exit(7);
    if (process.argv[2] === "dev") {
      if (fs.existsSync("src-tauri/target/debug/deps")) process.exit(8);
      fs.mkdirSync("src-tauri/target/debug/deps");
      fs.writeFileSync("src-tauri/target/debug/deps/regenerated", Buffer.alloc(1048577));
    }
  `);
  function run(args, limit = "1", expected = 0) {
    const result = spawnSync(process.execPath, ["scripts/tauri.mjs", ...args], {
      cwd: root, encoding: "utf8", windowsHide: true, timeout: 60000,
      env: { ...process.env, WHISPERTUBE_DEV_CACHE_MB: limit },
    });
    assert.equal(result.status, expected, result.error?.message ?? result.stdout + result.stderr);
    return result.stdout + result.stderr;
  }
  return { target, put, run };
}

test("release success cleans only compiler caches, failure and debug leave release intact", t => {
  const { put, run } = fixture(t);
  const caches = ["build", "deps", "incremental", ".fingerprint"].map(name => put("release/" + name + "/cache"));
  const keep = ["release/whispertube.exe", "release/runtime/windows/yt-dlp.exe", "release/bundle/nsis/setup.exe",
    "release/bundle/nsis/setup.exe.sig", "release/custom/data", "debug/whispertube.exe", "debug/deps/small",
    "../runtime/windows/ffmpeg.exe"].map(name => put(name));
  run(["build", "--fail"], "1", 7);
  assert.ok(caches.every(existsSync));
  run(["build", "--debug"]);
  assert.ok(caches.every(existsSync));
  run(["build", "--no-bundle"]);
  assert.ok(caches.every(file => !existsSync(file)));
  for (const file of keep) assert.equal(readFileSync(file, "utf8"), "keep");
});

test("dev enforces the combined budget on entry and exit; invalid limits preserve data", t => {
  const { put, run, target } = fixture(t);
  const cache = put("debug/deps/one", Buffer.alloc(1048576));
  run(["trim-cache"]);
  assert.ok(existsSync(cache));
  put("debug/build/two");
  run(["trim-cache"], "-1", 1);
  assert.ok(existsSync(cache));
  const app = put("debug/whispertube.exe");
  run(["dev"]);
  assert.ok(!existsSync(join(target, "debug/deps")));
  assert.ok(existsSync(app));
});

test("a linked cache fails closed before deleting any siblings", t => {
  const { target, put, run } = fixture(t);
  const untouched = put("release/incremental/data");
  const outside = put("../runtime/sentinel");
  symlinkSync(dirname(outside), join(target, "release/deps"), process.platform === "win32" ? "junction" : "dir");
  assert.match(run(["clean-cache"], "1", 1), /Tautan ditolak/);
  assert.ok(existsSync(untouched));
  assert.ok(existsSync(outside));
});
