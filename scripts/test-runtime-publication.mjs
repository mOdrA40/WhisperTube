import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";
import { spawnSync } from "node:child_process";

const bash = process.platform === "win32" ? "C:/Program Files/Git/bin/bash.exe" : "bash";
function run(script) {
  const root = mkdtempSync(join(tmpdir(), "whispertube-publication-"));
  try {
    const result = spawnSync(bash, ["--noprofile", "--norc", "-s"], {
      input: `set -euo pipefail\ncd "$FIXTURE_ROOT"\n${script}`,
      env: { ...process.env, FIXTURE_ROOT: root.replaceAll("\\", "/"),
        ACTIVATION_HELPER: resolve("scripts/activate-runtime.sh").replaceAll("\\", "/") },
      encoding: "utf8", timeout: 20_000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stdout + result.stderr);
    return result.stdout;
  } finally {
    assert.ok(resolve(root).startsWith(resolve(tmpdir()) + sep));
    rmSync(root, {recursive:true, force:true});
  }
}

test("whole-runtime staging preserves files outside the platform inventory", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p runtime/metal
printf owned > runtime/.gitkeep
printf custom > runtime/metal/custom-runtime
if stage_runtime_set runtime; then
  echo "Setup accepted an unsupported backend directory" >&2
  exit 1
fi
[[ "$(cat runtime/metal/custom-runtime)" == custom ]]
staged="$(stage_runtime_set runtime metal)"
[[ "$(cat "$staged/.gitkeep")" == owned ]]
[[ "$(cat runtime/metal/custom-runtime)" == custom ]]
`);
});

for (const platform of ["linux", "macos"]) {
  test(`setup preserves interrupted legacy staging outside the ${platform} runtime`, () => {
    const extraBackend = platform === "macos" ? "metal" : "";
    run(`
source "$ACTIVATION_HELPER"
mkdir -p runtime/cpu runtime/.cpu-staging.aB1234
printf active > runtime/ffmpeg
printf tracked > runtime/.gitkeep
printf download > runtime/.yt-dlp.tmp
printf ffmpeg > runtime/.ffmpeg-staging.12abCD
printf cpu > runtime/.cpu-staging.aB1234/whisper-cli
${extraBackend ? "mkdir runtime/.metal-staging.123abc; printf metal > runtime/.metal-staging.123abc/whisper-cli" : ""}
node() {
  if [[ "$4" == runtime/.yt-dlp.tmp ]]; then
    if (unset -f node; stage_runtime_set runtime "${extraBackend}") 2> contending.err; then
      echo "Legacy staging was moved without holding the runtime lock" >&2
      return 1
    fi
  fi
  command node "$@"
}
staged="$(stage_runtime_set runtime "${extraBackend}" 2> recovery.err)"
grep -Fq 'runtime.activation-guard' contending.err
recovery=(runtime.legacy-staging.??????)
[[ "\${#recovery[@]}" == 1 && -d "\${recovery[0]}" ]]
grep -Fq "\${recovery[0]}" recovery.err
[[ "$(cat runtime/ffmpeg)" == active && "$(cat "$staged/.gitkeep")" == tracked ]]
[[ "$(cat "\${recovery[0]}/.yt-dlp.tmp")" == download ]]
[[ "$(cat "\${recovery[0]}/.ffmpeg-staging.12abCD")" == ffmpeg ]]
[[ "$(cat "\${recovery[0]}/.cpu-staging.aB1234/whisper-cli")" == cpu ]]
${extraBackend ? '[[ "$(cat "${recovery[0]}/.metal-staging.123abc/whisper-cli")" == metal ]]' : ""}
printf replacement > "$staged/ffmpeg"
activate_runtime "$staged" runtime "${extraBackend}"
[[ "$(cat runtime/ffmpeg)" == replacement && "$(cat "\${recovery[0]}/.yt-dlp.tmp")" == download ]]
stage_runtime_set runtime "${extraBackend}"
recovery=(runtime.legacy-staging.??????)
[[ "\${#recovery[@]}" == 1 ]]
`);
  });
}

test("Unix setup restores a missing legacy CPU backend and preserves a backup of active Metal", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p runtime/cpu.backup.aB1234/previous runtime/.cpu-staging.cD5678 \
  runtime/metal runtime/metal.backup.eF9012/previous
printf old-cpu > runtime/cpu.backup.aB1234/previous/whisper-cli
printf partial > runtime/.cpu-staging.cD5678/whisper-cli
printf active-metal > runtime/metal/whisper-cli
printf old-metal > runtime/metal.backup.eF9012/previous/whisper-cli
staged="$(stage_runtime_set runtime metal)"
recovery=(runtime.legacy-staging.??????)
[[ "\${#recovery[@]}" == 1 && -d "$staged" ]]
[[ "$(cat runtime/cpu/whisper-cli)" == old-cpu ]]
[[ "$(cat runtime/metal/whisper-cli)" == active-metal ]]
[[ ! -e runtime/metal.backup.eF9012 && ! -e runtime/.cpu-staging.cD5678 ]]
[[ "$(cat "\${recovery[0]}/metal.backup.eF9012/previous/whisper-cli")" == old-metal ]]
[[ "$(cat "\${recovery[0]}/.cpu-staging.cD5678/whisper-cli")" == partial ]]
stage_runtime_set runtime metal
recovery=(runtime.legacy-staging.??????)
[[ "\${#recovery[@]}" == 1 ]]
`);
});

test("Unix setup preserves ambiguous legacy backend backups without choosing one", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p runtime/cpu.backup.abc123/previous runtime/cpu.backup.def456/previous
printf first > runtime/cpu.backup.abc123/previous/whisper-cli
printf second > runtime/cpu.backup.def456/previous/whisper-cli
if stage_runtime_set runtime 2> recovery.err; then
  echo "Setup guessed which CPU backup to restore" >&2
  exit 1
fi
grep -q 'Beberapa backup runtime lama' recovery.err
[[ ! -e runtime/cpu ]]
[[ "$(cat runtime/cpu.backup.abc123/previous/whisper-cli)" == first ]]
[[ "$(cat runtime/cpu.backup.def456/previous/whisper-cli)" == second ]]
`);
});

test("legacy staging recovery leaves unrelated entries and incorrect types in place", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p runtime/.yt-dlp.tmp runtime/.cpu-staging.notes!
mkdir -p runtime/cpu.backup.aB1234
printf keep > runtime/.yt-dlp.tmp/user.txt
printf keep > runtime/.cpu-staging.notes!/user.txt
printf keep > runtime/.cpu-staging.aB1234
printf keep > runtime/cpu.backup.aB1234/previous
if stage_runtime_set runtime 2> recovery.err; then
  echo "Setup accepted an unrecognized runtime entry" >&2
  exit 1
fi
[[ "$(cat runtime/.yt-dlp.tmp/user.txt)" == keep ]]
[[ "$(cat runtime/.cpu-staging.notes!/user.txt)" == keep ]]
[[ "$(cat runtime/.cpu-staging.aB1234)" == keep ]]
[[ "$(cat runtime/cpu.backup.aB1234/previous)" == keep ]]
[[ -z "$(find . -maxdepth 1 -name 'runtime.legacy-staging.*' -print)" ]]
`);
});

test("legacy staging recovery leaves links and their targets in place", { skip: process.platform === "win32" }, () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir runtime
printf external > keep.txt
ln -s ../keep.txt runtime/.yt-dlp.tmp
if stage_runtime_set runtime 2> recovery.err; then
  echo "Setup accepted a linked legacy staging file" >&2
  exit 1
fi
grep -Fq 'runtime/.yt-dlp.tmp' recovery.err
[[ -L runtime/.yt-dlp.tmp && "$(cat keep.txt)" == external ]]
[[ -z "$(find . -maxdepth 1 -name 'runtime.legacy-staging.*' -print)" ]]
`);
});

for (const failure of ["none", "backup", "publish", "restore"]) {
  test(`runtime publication preserves recoverable files: ${failure}`, () => {
    run(`
source "$ACTIVATION_HELPER"
mkdir current staged
printf old > current/ffmpeg
printf new > staged/ffmpeg
node() {
  if [[ "${failure}" == backup && "$4" == current ]]; then return 1; fi
  if [[ "${failure}" == publish || "${failure}" == restore ]]; then
    if [[ "$4" == staged ]]; then return 1; fi
  fi
  if [[ "${failure}" == restore && "$4" == current.backup.* ]]; then return 1; fi
  command node "$@"
}
if activate_runtime staged current; then
  [[ "${failure}" == none ]]
  [[ "$(cat current/ffmpeg)" == new ]]
  [[ ! -e staged ]]
else
  [[ "${failure}" != none ]]
  [[ "$(cat staged/ffmpeg)" == new ]]
  if [[ "${failure}" == restore ]]; then
    [[ "$(cat current.backup.*/previous/ffmpeg)" == old ]]
  else
    [[ "$(cat current/ffmpeg)" == old ]]
  fi
fi
if [[ "${failure}" != restore ]]; then
  [[ -z "$(find . -maxdepth 1 -name 'current.backup.*' -print)" ]]
fi
[[ ! -e current.activation-lock ]]
`);
  });
}

test("concurrent staging and activation cannot enter a platform publication", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir current first second
printf old > current/ffmpeg
printf first > first/ffmpeg
printf second > second/ffmpeg
node() {
  if [[ "$4" == first && "$5" == current ]]; then
    if (unset -f node; activate_runtime second current) 2> contending.err; then
      echo "Concurrent publication incorrectly succeeded" >&2
      return 1
    fi
    if stage_runtime_set current 2>> contending.err; then
      echo "Concurrent staging read a partially published runtime" >&2
      return 1
    fi
    grep -q 'current.activation-guard' contending.err || return 1
  fi
  command node "$@"
}
activate_runtime first current
[[ "$(cat current/ffmpeg)" == first ]]
[[ "$(cat second/ffmpeg)" == second ]]
[[ ! -e current/first && ! -e current/second && ! -e current.activation-lock ]]
activate_runtime second current
[[ "$(cat current/ffmpeg)" == second ]]
[[ ! -e current/second && -f current.activation-guard ]]
`);
});

test("staging recovers a unique runtime backup from the old directory lock", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p current.activation-lock current.backup.abc123/previous
printf old > current.backup.abc123/previous/ffmpeg
printf tracked > current.backup.abc123/previous/.gitkeep
staged="$(stage_runtime_set current)"
[[ "$(cat current/ffmpeg)" == old ]]
[[ "$(cat "$staged/.gitkeep")" == tracked ]]
[[ ! -e current.activation-lock && ! -e current.backup.abc123 ]]
`);
});

test("recovery preserves the active runtime and retains an older interrupted backup", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p current current.backup.pending/previous
printf active > current/ffmpeg
printf keep > current.backup.pending/previous/.user-data
staged="$(stage_runtime_set current)"
[[ "$(cat current/ffmpeg)" == active ]]
printf replacement > "$staged/ffmpeg"
activate_runtime "$staged" current
[[ "$(cat current/ffmpeg)" == replacement ]]
[[ "$(cat current.backup.??????/previous/.user-data)" == keep ]]
[[ ! -e current.backup.pending ]]
`);
});

test("staging preserves all backups when the old lock has ambiguous recovery data", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p current.activation-lock current.backup.abc123/previous current.backup.def456/previous
printf first > current.backup.abc123/previous/ffmpeg
printf second > current.backup.def456/previous/ffmpeg
if stage_runtime_set current 2> recovery.err; then
  echo "Setup guessed which backup to restore" >&2
  exit 1
fi
grep -q 'Beberapa backup runtime lama' recovery.err
[[ ! -e current ]]
[[ "$(cat current.backup.abc123/previous/ffmpeg)" == first ]]
[[ "$(cat current.backup.def456/previous/ffmpeg)" == second ]]
`);
});

test("the next setup restores the interrupted runtime after SIGKILL", { skip: process.platform === "win32" }, () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p current current.backup.abc123/previous staged
printf active > current/ffmpeg
printf tracked > current/.gitkeep
printf older > current.backup.abc123/previous/ffmpeg
printf replacement > staged/ffmpeg
node() {
  if [[ "$4" == staged && "$5" == current ]]; then
    [[ ! -e current ]] || return 1
    [[ "$(cat current.backup.pending/previous/ffmpeg)" == active ]] || return 1
    command node -e 'process.kill(process.ppid, "SIGKILL")' 9>&-
    return 1
  fi
  command node "$@"
}
status=0
activate_runtime staged current 2> interrupted.err || status=$?
unset -f node
[[ "$status" == 137 && ! -e current && -f current.activation-guard ]]
recovery_stage="$(stage_runtime_set current)"
[[ "$(cat current/ffmpeg)" == active ]]
[[ "$(cat "$recovery_stage/.gitkeep")" == tracked ]]
[[ "$(cat current.backup.abc123/previous/ffmpeg)" == older ]]
[[ ! -e current.backup.pending ]]
activate_runtime staged current
[[ "$(cat current/ffmpeg)" == replacement ]]
`);
});

test("publication keeps a backup when unknown data arrives after initial staging", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir current
printf old > current/ffmpeg
staged="$(stage_runtime_set current)"
printf new > "$staged/ffmpeg"
printf keep > current/.user-data
activate_runtime "$staged" current 2> warning.err
[[ "$(cat current/ffmpeg)" == new ]]
[[ "$(cat current.backup.*/previous/.user-data)" == keep ]]
grep -F "$(printf '%s' current.backup.*/previous)" warning.err
[[ ! -e current.activation-lock ]]
`);
});

for (const [label, inject, payload] of [
  ["directory at a binary path", 'mkdir current/yt-dlp; printf keep > current/yt-dlp/user.txt', "yt-dlp/user.txt"],
  ["file at a backend path", 'printf keep > current/cpu', "cpu"],
]) {
  test(`publication keeps a backup containing a ${label}`, () => {
    run(`
source "$ACTIVATION_HELPER"
mkdir current
printf old > current/ffmpeg
staged="$(stage_runtime_set current)"
printf new > "$staged/ffmpeg"
${inject}
activate_runtime "$staged" current 2> warning.err
[[ "$(cat current/ffmpeg)" == new ]]
[[ "$(cat current.backup.*/previous/${payload})" == keep ]]
grep -F "$(printf '%s' current.backup.*/previous)" warning.err
[[ ! -e current.activation-lock ]]
`);
  });
}

test("macOS publication cleans a backup containing the owned Metal directory", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir -p current/metal
printf old > current/metal/whisper-cli
staged="$(stage_runtime_set current metal)"
mkdir "$staged/metal"
printf new > "$staged/metal/whisper-cli"
activate_runtime "$staged" current metal
[[ "$(cat current/metal/whisper-cli)" == new ]]
[[ -z "$(find . -maxdepth 1 -name 'current.backup.*' -print)" ]]
[[ ! -e current.activation-lock ]]
`);
});

for (const [signal, status] of [["HUP", 129], ["INT", 130], ["TERM", 143]]) {
  test(`publication restores the previous runtime on SIG${signal}`, { skip: process.platform === "win32" }, () => {
    run(`
source "$ACTIVATION_HELPER"
mkdir current staged
printf old > current/ffmpeg
printf new > staged/ffmpeg
node() {
  if [[ "$4" == staged && "$5" == current ]]; then
    [[ ! -e current ]] || return 1
    [[ "$(cat current.backup.*/previous/ffmpeg)" == old ]] || return 1
    command node -e 'process.kill(process.ppid, "SIG${signal}")'
    return 1
  fi
  command node "$@"
}
status=0
activate_runtime staged current 2> interrupted.err || status=$?
[[ "$status" == ${status} ]]
[[ "$(cat current/ffmpeg)" == old ]]
[[ "$(cat staged/ffmpeg)" == new ]]
[[ -z "$(find . -maxdepth 1 -name 'current.backup.*' -print)" ]]
[[ ! -e current.activation-lock ]]
`);
  });
}

test("publication keeps the newly active runtime if interrupted after rename", { skip: process.platform === "win32" }, () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir current staged
printf old > current/ffmpeg
printf new > staged/ffmpeg
node() {
  command node "$@" || return
  if [[ "$4" == staged && "$5" == current ]]; then
    command node -e 'process.kill(process.ppid, "SIGTERM")'
  fi
}
status=0
activate_runtime staged current 2> interrupted.err || status=$?
[[ "$status" == 143 ]]
[[ "$(cat current/ffmpeg)" == new ]]
[[ "$(cat current.backup.*/previous/ffmpeg)" == old ]]
[[ ! -e current.activation-lock ]]
`);
});

test("publication keeps the backup if an independent writer fills the target", () => {
  run(`
source "$ACTIVATION_HELPER"
mkdir current staged
printf old > current/engine
printf new > staged/engine
node() {
  if [[ "$4" == staged && "$5" == current ]]; then
    # Fill the target after the production code checks for it, just before rename.
    command node -e '
      const fixtureFs = require("node:fs");
      const rename = fixtureFs.renameSync;
      fixtureFs.renameSync = (source, target) => {
        fixtureFs.mkdirSync(target);
        fixtureFs.writeFileSync(require("node:path").join(target, "foreign"), "keep");
        rename(source, target);
      };
    '"$2" -- "$4" "$5"
    return
  fi
  command node "$@"
}
if activate_runtime staged current 2> failure.err; then
  echo "Publication incorrectly reused the conflicting directory" >&2
  exit 1
fi
grep -q 'previous runtime remains' failure.err
[[ "$(cat current/foreign)" == keep ]]
[[ "$(cat current.backup.*/previous/engine)" == old ]]
[[ "$(cat staged/engine)" == new ]]
[[ ! -e current/staged && ! -e current.activation-lock ]]
`);
});

test("release manifest serves signed Debian and AppImage packages separately", () => {
  const workflow = readFileSync(".github/workflows/build-application-bundles.yml", "utf8");
  const start = workflow.indexOf("          jq -n ");
  const end = workflow.indexOf("          jq . packages/latest.json", start);
  assert.ok(start >= 0 && end > start);
  const generator = workflow.slice(start, end).replace(/^          /gm, "");
  const output = run(`
mkdir packages
windows_asset=app.exe
mac_x64_asset=app-x64.app.tar.gz
mac_arm64_asset=app-arm64.app.tar.gz
linux_asset=app.AppImage
linux_deb_asset=app.deb
for f in "$windows_asset" "$mac_x64_asset" "$mac_arm64_asset" "$linux_asset" "$linux_deb_asset"; do printf fixture-signature > "$f.sig"; done
version=0.2.1
pub_date=2026-10-29T00:00:00Z
release_base=https://example.invalid/releases/v0.2.1
${generator}
cat packages/latest.json
`);
  const { platforms } = JSON.parse(output);
  // Keep older AppImage clients compatible; current Debian clients prefer -deb.
  assert.deepEqual(platforms["linux-x86_64"], platforms["linux-x86_64-appimage"]);
  assert.ok(platforms["linux-x86_64-deb"].url.endsWith(".deb"));
  assert.ok(platforms["linux-x86_64-appimage"].url.endsWith(".AppImage"));
  assert.equal(Object.keys(platforms).length, 6);
  for (const target of Object.values(platforms)) assert.equal(target.signature, "fixture-signature");
});

for (const platform of ["linux", "macos"]) {
  test(`FFmpeg staging preserves the active binary after partial copy failure: ${platform}`, () => {
    const source = readFileSync(`scripts/setup-${platform}.sh`, "utf8");
    const start = source.indexOf('STAGED_FFMPEG="$STAGED_SET/ffmpeg"');
    const end = source.indexOf('curl --fail --location', start);
    assert.ok(start >= 0 && end > start);
    const block = source.slice(start, end);
    run(`
mkdir runtime staging build build/bin
printf old > runtime/ffmpeg
printf new > build/bin/ffmpeg
export STAGED_SET="$PWD/staging" ffmpeg_prefix="$PWD/build"
cp() { printf partial > "$3"; return 1; }
export -f cp
stage_ffmpeg() {
${block}
}
export -f stage_ffmpeg
if bash -e -c stage_ffmpeg; then
  echo "Partial copy incorrectly published" >&2
  exit 1
fi
[[ "$(cat runtime/ffmpeg)" == old ]]
`);
  });
}
