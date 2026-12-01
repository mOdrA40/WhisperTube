import assert from "node:assert/strict";
import { test } from "node:test";
import { validateInferenceResult, validateGpuSelection } from "./verify-native-inference.mjs";

test("native smoke check requires real structured output, not just process exit zero", () => {
  validateInferenceResult({ transcription: [] });
  validateInferenceResult({ transcription: [{ text: "fixture", offsets: { from: 0, to: 1000 } }] });
  for (const result of [null, {}, { transcription: "not an array" }, { transcription: Array(101).fill({}) },
    { transcription: [{ text: "bad", offsets: { from: 10, to: 0 } }] },
    { transcription: [{ text: "bad", offsets: { from: 0, to: NaN } }] },
    { transcription: [{ text: 10, offsets: { from: 0, to: 1000 } }] }]) {
    assert.throws(() => validateInferenceResult(result));
  }
  assert.throws(() => validateInferenceResult({ transcription: [null] }), /invalid transcript segment/);
});

test("a valid Vulkan ordinal requires the corresponding initialized backend", () => {
  const requested = "whisper_init_with_params_no_state: gpu_device = 1";
  const selected = "whisper_backend_init_gpu: using Vulkan1 backend";
  validateGpuSelection(`${requested}\r\n${selected}\r\n`, "vulkan", 1, "selected");
  assert.throws(() => validateGpuSelection(selected, "vulkan", 1, "selected"), /did not log the requested ordinal/);
  for (const stderr of [
    "",
    "whisper_backend_init_gpu: using Vulkan10 backend",
    `${selected}\nwhisper_backend_init_gpu: using CUDA1 backend`,
    `${selected}\nwhisper_backend_init_gpu: failed to initialize Vulkan1 backend`,
    `${selected}\nwhisper_backend_init_gpu: no GPU found`,
  ]) {
    assert.throws(() => validateGpuSelection(`${requested}\n${stderr}`, "vulkan", 1, "selected"), /expected GPU outcome selected/);
  }
});

test("an invalid Vulkan ordinal must fall back without selecting any GPU backend", () => {
  const invalidOrdinal = 2_147_483_647;
  const requested = `whisper_init_with_params_no_state: gpu_device = ${invalidOrdinal}`;
  const missing = "whisper_backend_init_gpu: no GPU found";
  validateGpuSelection(`${requested}\nggml_vulkan: Found 1 Vulkan devices:\n${missing}\n`, "vulkan", invalidOrdinal, "missing");
  assert.throws(() => validateGpuSelection(`whisper_init_with_params_no_state: gpu_device = 0\n${missing}`, "vulkan", invalidOrdinal, "missing"),
    /did not log the requested ordinal/);
  for (const stderr of ["", `${missing}\nwhisper_backend_init_gpu: using Vulkan0 backend`]) {
    assert.throws(() => validateGpuSelection(`${requested}\n${stderr}`, "vulkan", invalidOrdinal, "missing"), /expected GPU outcome missing/);
  }
});

test("CUDA requires its own selection and an initialization diagnostic when hidden", () => {
  const requested = "whisper_init_with_params_no_state: gpu_device = 0";
  const cuda = "whisper_backend_init_gpu: using CUDA0 backend";
  const missing = "whisper_backend_init_gpu: no GPU found";
  validateGpuSelection(`${requested}\n${cuda}`, "cuda", 0, "selected");
  assert.throws(() => validateGpuSelection(`${requested}\n${cuda.replace("CUDA0", "CUDA1")}`, "cuda", 0, "selected"));
  const diagnostic = "ggml_cuda_init: failed to initialize CUDA: no CUDA-capable device is detected";
  validateGpuSelection(`${requested}\n${diagnostic}\n${missing}`, "cuda", 0, "cuda-init-failed");
  assert.throws(() => validateGpuSelection(`${requested}\n${diagnostic}\n${cuda}`, "cuda", 0, "cuda-init-failed"));
  assert.throws(() => validateGpuSelection(`${requested}\n${missing}`, "cuda", 0, "cuda-init-failed"));
});

test("Metal distinguishes a selected GPU from a failure to initialize that device", () => {
  const requested = "whisper_init_with_params_no_state: gpu_device = 0";
  const selected = `${requested}\nwhisper_backend_init_gpu: using MTL0 backend`;
  const failed = `${selected}\nggml_metal_init: error: failed to create command queue\nwhisper_backend_init_gpu: failed to initialize MTL0 backend`;
  validateGpuSelection(selected, "metal", 0, "selected");
  validateGpuSelection(failed, "metal", 0, "metal-init-failed");
  assert.throws(() => validateGpuSelection(failed, "metal", 0, "selected"));
  assert.throws(() => validateGpuSelection(selected, "metal", 0, "metal-init-failed"));
  assert.throws(() => validateGpuSelection(`${selected}\nwhisper_backend_init_gpu: failed to initialize MTL0 backend`,
    "metal", 0, "metal-init-failed"));
  assert.throws(() => validateGpuSelection(failed.replace("initialize MTL0", "initialize MTL1"), "metal", 0, "metal-init-failed"));
});
