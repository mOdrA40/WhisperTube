import { createHash } from "node:crypto";
import { createReadStream, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

// This fits whisper-cli's signed int parser and is out of range for every pack.
const INVALID_GPU_ORDINAL = 2_147_483_647;
const GPU_NAMES = { vulkan: "Vulkan", cuda: "CUDA", metal: "MTL" };

export function validateInferenceResult(result) {
  if (!result || !Array.isArray(result.transcription) || result.transcription.length > 100) {
    throw new Error("Native inference did not produce a bounded transcript array.");
  }
  for (const segment of result.transcription) {
    if (!segment || typeof segment.text !== "string" || !Number.isFinite(segment.offsets?.from) ||
        !Number.isFinite(segment.offsets?.to) || segment.offsets.from < 0 || segment.offsets.to < segment.offsets.from) {
      throw new Error("Native inference produced an invalid transcript segment.");
    }
  }
}

export function validateGpuSelection(stderr, backend, ordinal, expectedOutcome) {
  const lines = stderr.split(/\r?\n/);
  const requested = lines
    .map((line) => /^whisper_init_with_params_no_state: gpu_device\s*=\s*(\d+)$/.exec(line)?.[1])
    .filter((value) => value !== undefined);
  if (requested.length === 0 || requested.some((value) => value !== String(ordinal))) {
    throw new Error(`Native inference did not log the requested ordinal -dev ${ordinal}.\n${stderr}`);
  }
  const prefix = "whisper_backend_init_gpu: ";
  const selected = lines.filter((line) => line.startsWith(`${prefix}using `));
  const missing = lines.includes(`${prefix}no GPU found`);
  const failed = lines.filter((line) => line.startsWith(`${prefix}failed to initialize `));
  const device = `${GPU_NAMES[backend]}${ordinal} backend`;
  const selectedExpected = selected.length > 0 && selected.every((line) => line === `${prefix}using ${device}`);
  const matches = {
    selected: selectedExpected && !missing && failed.length === 0,
    missing: missing && selected.length === 0 && failed.length === 0,
    "cuda-init-failed": missing && selected.length === 0 && failed.length === 0 &&
      lines.some((line) => /^ggml_cuda_init: failed to initialize CUDA: .+$/.test(line)),
    "metal-init-failed": selectedExpected && !missing && failed.length > 0 &&
      failed.every((line) => line === `${prefix}failed to initialize ${device}`) &&
      lines.includes("ggml_metal_init: error: failed to create command queue"),
  }[expectedOutcome];
  if (!matches) {
    throw new Error(`${backend} -dev ${ordinal}: expected GPU outcome ${expectedOutcome} (${device}).\n${stderr}`);
  }
}

async function verifyModel(path) {
  const catalog = readFileSync(new URL("../src-tauri/src/models.rs", import.meta.url), "utf8");
  const expected = /id:\s*"base"[\s\S]*?sha256:\s*"([a-f0-9]{64})"/.exec(catalog)?.[1];
  const metadata = statSync(path);
  if (!expected || !metadata.isFile() || metadata.size === 0 || metadata.size > 256 * 1024 * 1024) {
    throw new Error("Expected a pinned base model of bounded size.");
  }
  const hash = createHash("sha256");
  let size = 0;
  for await (const chunk of createReadStream(path)) {
    size += chunk.length;
    if (size > 256 * 1024 * 1024) throw new Error("Model exceeds smoke-test size limit.");
    hash.update(chunk);
  }
  if (size !== metadata.size || hash.digest("hex") !== expected) throw new Error("Smoke-test model checksum mismatch.");
}

export async function verifyNativeInference(model, gpu) {
  await verifyModel(model);
  const platform = process.platform === "win32" ? "windows" : process.platform === "darwin" ? "macos" : "linux";
  const engine = gpu ? resolve(gpu.engine)
    : resolve("src-tauri/runtime", platform, "cpu", process.platform === "win32" ? "whisper-cli.exe" : "whisper-cli");
  const temporaryRoot = realpathSync(tmpdir());
  const scratch = mkdtempSync(join(temporaryRoot, "whispertube-inference-"));
  try {
    const wav = Buffer.alloc(44 + 32000);
    wav.write("RIFF", 0); wav.writeUInt32LE(wav.length - 8, 4); wav.write("WAVEfmt ", 8);
    wav.writeUInt32LE(16, 16); wav.writeUInt16LE(1, 20); wav.writeUInt16LE(1, 22);
    wav.writeUInt32LE(16000, 24); wav.writeUInt32LE(32000, 28);
    wav.writeUInt16LE(2, 32); wav.writeUInt16LE(16, 34); wav.write("data", 36); wav.writeUInt32LE(32000, 40);
    const input = join(scratch, "silence.wav");
    writeFileSync(input, wav);
    const env = { ...process.env };
    if (gpu) {
      delete env.GGML_BACKEND_PATH;
    }
    if (gpu?.backend === "vulkan") {
      env.GGML_VK_DISABLE_COOPMAT = "1";
    } else if (gpu?.backend === "cuda") {
      env.CUDA_VISIBLE_DEVICES = gpu.uuid;
      delete env.GGML_CUDA_DEVICES;
    } else if (gpu?.backend === "metal") {
      delete env.DYLD_INSERT_LIBRARIES;
      delete env.GGML_METAL_DEVICES;
    }
    // Keep the one-second fixture practical on software Vulkan and CPU fallback.
    const smokeArgs = gpu ? ["-ac", "128", "-bs", "1", "-bo", "1"] : ["-nt"];
    function infer(label, deviceArgs, extraEnv, checkLogs, allowInitFailure = false) {
      const output = join(scratch, label);
      const args = ["-m", resolve(model), "-f", input, ...deviceArgs, ...smokeArgs, "-t", "1", "-oj", "-of", output];
      const run = spawnSync(engine, args, {
        cwd: dirname(engine), env: { ...env, ...extraEnv }, encoding: "utf8", timeout: gpu ? 240_000 : 120_000,
        maxBuffer: 1024 * 1024, windowsHide: true,
      });
      if (run.error || run.signal || (run.status !== 0 && !(allowInitFailure && run.status === 3))) {
        throw new Error(`Native ${label} inference failed (${run.error?.message ?? run.signal ?? run.status}).\n${run.stderr ?? ""}`);
      }
      checkLogs?.(run.stderr);
      if (run.status !== 0) {
        if (!run.stderr.split(/\r?\n/).includes("error: failed to initialize whisper context")) {
          throw new Error(`Native ${label} exited with ${run.status} without a Whisper context initialization error.\n${run.stderr}`);
        }
        return;
      }
      const json = `${output}.json`;
      if (statSync(json).size > 1024 * 1024) throw new Error("Smoke-test JSON exceeds limit.");
      validateInferenceResult(JSON.parse(readFileSync(json, "utf8")));
    }

    if (!gpu) {
      infer("CPU", ["-ng"]);
      console.log("Shipping CPU runtime completed a real one-second inference with the pinned base model.");
    } else {
      const { backend, ordinal } = gpu;
      const gpuRun = (label, index, outcome, extraEnv, allowInitFailure) => {
        infer(label, ["-dev", String(index)], extraEnv,
          (stderr) => validateGpuSelection(stderr, backend, index, outcome), allowInitFailure);
      };
      if (ordinal === null) {
        console.log("The runner exposes no Vulkan device. Only the invalid ordinal will be tested on this runner.");
      } else {
        gpuRun(backend, ordinal, "selected");
        console.log(`-dev ${ordinal}: confirmed ${GPU_NAMES[backend]}${ordinal} inference.`);
      }
      gpuRun(`${backend}-invalid`, INVALID_GPU_ORDINAL, "missing");
      console.log(`-dev ${INVALID_GPU_ORDINAL}: confirmed no GPU found and CPU fallback.`);
      if (backend === "cuda") {
        gpuRun("cuda-hidden", ordinal, "cuda-init-failed", { CUDA_VISIBLE_DEVICES: "-1" });
        console.log("Confirmed CUDA reports initialization failure and falls back to CPU with GPU visibility disabled.");
      } else if (backend === "metal") {
        gpuRun("metal-init-failure", ordinal, "metal-init-failed", {
          DYLD_INSERT_LIBRARIES: gpu.failureLibrary,
          // Model loading precedes backend init. Use shared weights so that
          // loading can finish without the command queue that we are denying.
          GGML_METAL_SHARED_BUFFERS_ENABLE: "1",
        }, true);
        console.log("Confirmed Metal reports backend initialization failure when command queue creation fails.");
      }
    }
  } finally {
    if (dirname(realpathSync(scratch)) !== temporaryRoot || !basename(scratch).startsWith("whispertube-inference-")) {
      throw new Error("Refusing cleanup outside smoke-test scratch.");
    }
    rmSync(scratch, { recursive: true, force: true });
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    const [model, mode, engine, ordinal] = process.argv.slice(2);
    if (process.argv.length === 3) {
      await verifyNativeInference(model);
    } else if (process.argv.length === 6 && engine && mode === "--vulkan" &&
        (ordinal === "none" || (/^(0|[1-9]\d*)$/.test(ordinal) && Number(ordinal) < INVALID_GPU_ORDINAL))) {
      await verifyNativeInference(model, { backend: "vulkan", engine, ordinal: ordinal === "none" ? null : Number(ordinal) });
    } else if (process.argv.length === 6 && engine && mode === "--cuda" &&
        /^GPU-[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(ordinal)) {
      await verifyNativeInference(model, { backend: "cuda", engine, ordinal: 0, uuid: ordinal });
    } else if (process.argv.length === 6 && engine && mode === "--metal" && ordinal) {
      await verifyNativeInference(model, { backend: "metal", engine, ordinal: 0, failureLibrary: resolve(ordinal) });
    } else {
      throw new Error("Usage: node scripts/verify-native-inference.mjs <ggml-base.bin> [--vulkan <engine> <ordinal|none> | --cuda <engine> <GPU-UUID> | --metal <engine> <failure-library>]");
    }
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
