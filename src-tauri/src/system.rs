use std::{
    path::Path,
    process::{Command, Output},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use std::fs;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tauri::AppHandle;

use crate::{
    accelerators, models,
    paths::{engine_for_status, is_regular_file, runtime_dir, tool_path},
    types::{ComputeDeviceInfo, SystemStatus},
};

const USAGE_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const MIN_AVAILABLE_MEMORY_AFTER_START_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SYSTEM_PROBE_STDOUT_BYTES: usize = 1024 * 1024;
pub const MIN_CUDA_DRIVER_VERSION: &str = "528.33";

static NVIDIA_SMI_PROGRAM: OnceLock<Mutex<Option<NvidiaSmiProbe>>> = OnceLock::new();
const NVIDIA_SMI_MISSING_TTL: Duration = Duration::from_secs(15);

struct NvidiaSmiProbe {
    program: Option<String>,
    checked: Instant,
}

impl NvidiaSmiProbe {
    fn reusable(&self, now: Instant) -> bool {
        self.program.is_some() || now.duration_since(self.checked) < NVIDIA_SMI_MISSING_TTL
    }
}

#[derive(Clone, Debug)]
pub struct GpuInfo {
    pub name: String,
    pub total_memory_mb: Option<u64>,
    pub free_memory_mb: Option<u64>,
    pub uuid: Option<String>,
    /// Physical index reported by NVIDIA Management Library / nvidia-smi.
    pub device_index: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct UsageSnapshot {
    pub cpu_usage_percent: Option<f64>,
    pub gpu_usage_percent: Option<f64>,
    pub available_memory_bytes: Option<u64>,
    pub process_memory_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageTarget {
    pub backend: String,
    pub device_index: Option<usize>,
}

pub struct UsageMonitor {
    snapshot: Arc<Mutex<UsageSnapshot>>,
    target: Arc<Mutex<Option<Arc<UsageTarget>>>>,
    process_id: Arc<Mutex<Option<u32>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

pub struct ProcessMonitorGuard<'a> {
    monitor: &'a UsageMonitor,
    process_id: u32,
}

#[derive(Default)]
struct CpuSampler {
    #[cfg(target_os = "windows")]
    previous: Option<CpuTimes>,
    #[cfg(target_os = "linux")]
    linux: LinuxCpuSampler,
}

// /proc/stat aggregate counters already include all CPUs. Guest time is
// included in user/nice, so only the first eight counters are summed.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct LinuxCpuSampler {
    previous: Option<[u64; 8]>,
}

#[cfg(any(target_os = "linux", test))]
impl LinuxCpuSampler {
    fn sample(&mut self, stat: &str) -> Option<f64> {
        let current = stat.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            if fields.next()? != "cpu" {
                return None;
            }
            let mut counters = [0; 8];
            let mut count = 0;
            for (slot, field) in counters.iter_mut().zip(fields) {
                *slot = field.parse::<u64>().ok()?;
                count += 1;
            }
            (count >= 4).then_some(counters)
        });
        let previous = std::mem::replace(&mut self.previous, current)?;
        let current = current?;
        let mut deltas = [0; 8];
        for ((delta, current), previous) in deltas.iter_mut().zip(current).zip(previous) {
            // A reset, rollover or decreasing iowait invalidates this interval.
            *delta = current.checked_sub(previous)?;
        }
        let total = deltas.into_iter().try_fold(0u64, u64::checked_add)?;
        let idle = deltas[3].checked_add(deltas[4])?;
        if total == 0 {
            return None;
        }
        Some(((total - idle) as f64 / total as f64 * 100.0).clamp(0.0, 100.0))
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
struct CpuTimes {
    idle: u64,
    total: u64,
}

#[cfg(target_os = "windows")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemTimes(
        idle_time: *mut FileTime,
        kernel_time: *mut FileTime,
        user_time: *mut FileTime,
    ) -> i32;
}

impl UsageMonitor {
    pub fn start() -> Self {
        let snapshot = Arc::new(Mutex::new(UsageSnapshot::default()));
        let target = Arc::new(Mutex::new(None::<Arc<UsageTarget>>));
        let process_id = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_snapshot = Arc::clone(&snapshot);
        let thread_target = Arc::clone(&target);
        let thread_process_id = Arc::clone(&process_id);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut cpu_sampler = CpuSampler::default();
            let mut memory_sampler = System::new();
            let mut sampled_pid = None;
            while !thread_stop.load(Ordering::SeqCst) {
                let target = thread_target.lock().ok().and_then(|value| value.clone());
                let process_id = thread_process_id.lock().ok().and_then(|value| *value);
                if process_id != sampled_pid {
                    // A PID-scoped refresh only evicts IDs included in that
                    // refresh. Release the former child's sampled resources.
                    memory_sampler = System::new();
                    sampled_pid = process_id;
                }
                let mut current = sample_usage_uncached(
                    &mut cpu_sampler,
                    &mut memory_sampler,
                    target.as_deref(),
                    process_id,
                    &thread_stop,
                );
                if let Ok(active) = thread_target.lock() {
                    if !same_sample_target(target.as_ref(), active.as_ref()) {
                        current.gpu_usage_percent = None;
                    }
                    if let Ok(mut cached) = thread_snapshot.lock() {
                        *cached = current;
                    }
                }
                let next_sample = Instant::now() + USAGE_SAMPLE_INTERVAL;
                while let Some(remaining) = next_sample.checked_duration_since(Instant::now()) {
                    if thread_stop.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::park_timeout(remaining);
                }
            }
        });
        Self {
            snapshot,
            target,
            process_id,
            stop,
            thread: Some(thread),
        }
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        self.snapshot
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }

    pub fn set_target(&self, backend: &str, device_index: Option<usize>) {
        if let Ok(mut target) = self.target.lock() {
            let next = UsageTarget {
                backend: backend.to_string(),
                device_index,
            };
            if target.as_deref() != Some(&next) {
                *target = Some(Arc::new(next));
                if let Ok(mut snapshot) = self.snapshot.lock() {
                    snapshot.gpu_usage_percent = None;
                }
            }
        }
    }

    pub fn track_process(&self, process_id: u32) -> ProcessMonitorGuard<'_> {
        if let Ok(mut current) = self.process_id.lock() {
            *current = Some(process_id);
        }
        ProcessMonitorGuard {
            monitor: self,
            process_id,
        }
    }

    pub fn memory_pressure(&self) -> Option<String> {
        memory_pressure_message(&self.snapshot())
    }
}

fn same_sample_target(
    sampled: Option<&Arc<UsageTarget>>,
    active: Option<&Arc<UsageTarget>>,
) -> bool {
    match (sampled, active) {
        (None, None) => true,
        (Some(sampled), Some(active)) => Arc::ptr_eq(sampled, active),
        _ => false,
    }
}

impl Drop for ProcessMonitorGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut current) = self.monitor.process_id.lock() {
            if *current == Some(self.process_id) {
                *current = None;
            }
        }
    }
}

fn memory_pressure_message(snapshot: &UsageSnapshot) -> Option<String> {
    let available = snapshot.available_memory_bytes?;
    if available >= MIN_AVAILABLE_MEMORY_AFTER_START_BYTES {
        return None;
    }
    let process_detail = snapshot
        .process_memory_bytes
        .map(|memory| {
            format!(
                " Proses Whisper memakai sekitar {:.1} MiB.",
                memory as f64 / 1024.0 / 1024.0
            )
        })
        .unwrap_or_default();
    Some(format!(
            "Transkripsi dihentikan karena RAM tersedia turun di bawah batas aman ({:.1} MiB tersedia).{} Tutup aplikasi lain lalu coba lagi.",
            available as f64 / 1024.0 / 1024.0,
            process_detail
        ))
}

impl Drop for UsageMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

impl GpuInfo {
    pub fn available_memory_mb(&self) -> Option<u64> {
        self.free_memory_mb
    }
}

fn format_vram(memory_mb: Option<u64>) -> String {
    memory_mb
        .map(|value| format!("{value} MB VRAM bebas"))
        .unwrap_or_else(|| "VRAM tidak terbaca".into())
}

pub fn detect_nvidia(cancelled: Option<&AtomicBool>) -> Option<GpuInfo> {
    let devices = detect_nvidia_devices(cancelled);
    select_nvidia_device(&devices)
}

pub fn detect_nvidia_device(
    device_index: usize,
    cancelled: Option<&AtomicBool>,
) -> Option<GpuInfo> {
    detect_nvidia_device_from(&detect_nvidia_devices(cancelled), device_index)
}

fn detect_nvidia_device_from(devices: &[GpuInfo], device_index: usize) -> Option<GpuInfo> {
    devices
        .iter()
        .find(|device| device.device_index == Some(device_index))
        .cloned()
}

fn detect_nvidia_devices(cancelled: Option<&AtomicBool>) -> Vec<GpuInfo> {
    let (devices, _) = detect_nvidia_snapshot(cancelled);
    cuda_visible_nvidia_devices(&devices)
}

fn detect_nvidia_snapshot(cancelled: Option<&AtomicBool>) -> (Vec<GpuInfo>, Option<String>) {
    let Some(program) = nvidia_smi_program(cancelled) else {
        return (Vec::new(), None);
    };
    let output = {
        let mut command = Command::new(&program);
        crate::process::hide_console(&mut command);
        command.args([
            "--query-gpu=index,name,uuid,memory.total,memory.free,driver_version",
            "--format=csv,noheader,nounits",
        ]);
        command_output_with_timeout(command, Duration::from_secs(2), cancelled)
    };
    match output {
        Some(out) => parse_nvidia_snapshot(&out.stdout),
        None => {
            if !cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                clear_nvidia_smi_program();
            }
            (Vec::new(), None)
        }
    }
}

fn parse_nvidia_snapshot(output: &[u8]) -> (Vec<GpuInfo>, Option<String>) {
    parse_nvidia_snapshot_output(output)
}

fn parse_nvidia_snapshot_output(output: &[u8]) -> (Vec<GpuInfo>, Option<String>) {
    let driver = String::from_utf8_lossy(output)
        .lines()
        .filter_map(|line| line.split(',').nth(5).map(str::trim))
        .find(|value| parse_driver_version(value).is_some())
        .map(str::to_string);
    (parse_nvidia_devices(output), driver)
}

fn parse_driver_version(value: &str) -> Option<(u32, u32, u32)> {
    let mut parts = value.trim().split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ))
}

pub fn cuda_driver_is_compatible(version: &str) -> bool {
    let Some(actual) = parse_driver_version(version) else {
        return false;
    };
    let required = parse_driver_version(MIN_CUDA_DRIVER_VERSION).expect("minimum driver is valid");
    actual >= required
}

pub fn ensure_cuda_install_supported(cancelled: Option<&AtomicBool>) -> Result<(), String> {
    if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        return Err("Download CUDA otomatis saat ini hanya didukung di Windows x64.".into());
    }
    let (devices, driver) = detect_nvidia_snapshot(cancelled);
    if let Some(cancelled) = cancelled {
        crate::io_cancel::check(cancelled)?;
    }
    if devices.is_empty() {
        return Err("NVIDIA GPU/driver tidak terdeteksi. CUDA engine tidak perlu dipasang.".into());
    }
    let Some(driver_version) = driver else {
        return Err(
            "Versi driver NVIDIA tidak dapat diverifikasi. Update driver NVIDIA lalu coba lagi."
                .into(),
        );
    };
    if !cuda_driver_is_compatible(&driver_version) {
        return Err(format!(
            "Driver NVIDIA {driver_version} terlalu lama untuk CUDA 12.x. Minimal driver Windows yang didukung adalah {MIN_CUDA_DRIVER_VERSION}. Update driver sebelum mengunduh CUDA."
        ));
    }
    Ok(())
}

fn select_nvidia_device(devices: &[GpuInfo]) -> Option<GpuInfo> {
    ordered_nvidia_devices(devices).into_iter().next()
}

fn select_nvidia_display_device(devices: &[GpuInfo]) -> Option<GpuInfo> {
    devices.iter().cloned().max_by_key(|device| {
        (
            device.free_memory_mb.is_some(),
            device.free_memory_mb.unwrap_or(0),
            device.total_memory_mb.unwrap_or(0),
        )
    })
}

pub fn cuda_inventory(cancelled: Option<&AtomicBool>) -> (Vec<GpuInfo>, Option<String>) {
    let (devices, driver) = detect_nvidia_snapshot(cancelled);
    (
        ordered_nvidia_devices(&cuda_visible_nvidia_devices(&devices)),
        driver,
    )
}

pub fn configure_cuda_command(command: &mut Command, gpu: &GpuInfo) -> Result<(), String> {
    let uuid = gpu
        .uuid
        .as_deref()
        .filter(|uuid| is_cuda_gpu_uuid(uuid))
        .ok_or_else(|| format!("UUID NVIDIA untuk {} tidak dapat diverifikasi.", gpu.name))?;
    // Restrict this child process to the selected physical GPU. Its CUDA
    // ordinal is then always zero, regardless of CUDA_VISIBLE_DEVICES ordering.
    command.env("CUDA_VISIBLE_DEVICES", uuid);
    Ok(())
}

fn nvidia_compute_capability_command(program: &str, gpu: &GpuInfo) -> Result<Command, String> {
    let uuid = gpu
        .uuid
        .as_deref()
        .filter(|uuid| is_cuda_gpu_uuid(uuid))
        .ok_or("UUID NVIDIA tidak valid untuk pemeriksaan compute capability.")?;
    let mut command = Command::new(program);
    crate::process::hide_console(&mut command);
    // NVML physical indices and CUDA ordinals can differ. Query the same UUID
    // that configure_cuda_command exposes to the inference child.
    command.arg(format!("--id={uuid}")).args([
        "--query-gpu=uuid,compute_cap",
        "--format=csv,noheader,nounits",
    ]);
    Ok(command)
}

fn parse_nvidia_compute_capability(output: &[u8], uuid: &str) -> Option<(u32, u32)> {
    let output = std::str::from_utf8(output).ok()?;
    let mut lines = output.trim().lines();
    let (actual_uuid, capability) = lines.next()?.split_once(',')?;
    if lines.next().is_some() || !actual_uuid.trim().eq_ignore_ascii_case(uuid) {
        return None;
    }
    let (major, minor) = capability.trim().split_once('.')?;
    if [major, minor]
        .iter()
        .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let (major, minor) = (major.parse().ok()?, minor.parse().ok()?);
    (major > 0 && minor < 10).then_some((major, minor))
}

pub fn nvidia_compute_capability(
    gpu: &GpuInfo,
    cancelled: Option<&AtomicBool>,
) -> Result<(u32, u32), String> {
    let program = nvidia_smi_program(cancelled).ok_or("nvidia-smi tidak tersedia.")?;
    let command = nvidia_compute_capability_command(&program, gpu)?;
    let output = command_output_with_timeout(command, Duration::from_secs(2), cancelled)
        .ok_or_else(|| {
            format!(
                "Gagal membaca compute capability NVIDIA untuk {}.",
                gpu.name
            )
        })?;
    parse_nvidia_compute_capability(&output.stdout, gpu.uuid.as_deref().unwrap()).ok_or_else(|| {
        format!(
            "Compute capability NVIDIA untuk {} tidak dapat diverifikasi.",
            gpu.name
        )
    })
}

fn ordered_nvidia_devices(devices: &[GpuInfo]) -> Vec<GpuInfo> {
    let mut visible = devices.to_vec();
    visible.sort_by(|left, right| {
        right
            .free_memory_mb
            .is_some()
            .cmp(&left.free_memory_mb.is_some())
            .then_with(|| {
                right
                    .free_memory_mb
                    .unwrap_or(0)
                    .cmp(&left.free_memory_mb.unwrap_or(0))
            })
            .then_with(|| left.device_index.cmp(&right.device_index))
    });
    visible
}

fn cuda_visible_nvidia_devices(devices: &[GpuInfo]) -> Vec<GpuInfo> {
    #[cfg(all(
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    ))]
    {
        filter_cuda_visibility(
            devices,
            std::env::var_os("CUDA_VISIBLE_DEVICES").as_deref(),
            cuda_visible_device_uuids,
        )
    }
    #[cfg(not(all(
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    )))]
    {
        nvidia_devices_for_cuda_uuids(devices, None)
    }
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    ),
    test
))]
fn filter_cuda_visibility(
    devices: &[GpuInfo],
    mask: Option<&std::ffi::OsStr>,
    query_uuids: impl FnOnce() -> Result<Vec<String>, String>,
) -> Vec<GpuInfo> {
    let Some(mask) = mask else {
        return nvidia_devices_for_cuda_uuids(devices, None);
    };
    // Some Windows drivers treat an empty mask as unset.
    if mask.is_empty() || mask.to_str().is_none() || devices.is_empty() {
        return Vec::new();
    }
    // Let CUDA interpret the mask in its own enumeration order, including
    // CUDA_DEVICE_ORDER. Only the returned UUIDs may identify physical GPUs.
    match query_uuids() {
        Ok(uuids) => nvidia_devices_for_cuda_uuids(devices, Some(&uuids)),
        Err(error) => {
            eprintln!("WhisperTube: visibilitas perangkat CUDA tidak dapat diperiksa: {error}");
            Vec::new()
        }
    }
}

fn nvidia_devices_for_cuda_uuids(
    devices: &[GpuInfo],
    visible_uuids: Option<&[String]>,
) -> Vec<GpuInfo> {
    let valid = |device: &&GpuInfo| {
        device.device_index.is_some() && device.uuid.as_deref().is_some_and(is_cuda_gpu_uuid)
    };
    let Some(visible_uuids) = visible_uuids else {
        return devices.iter().filter(valid).cloned().collect();
    };
    visible_uuids
        .iter()
        .filter_map(|uuid| {
            let mut matches = devices.iter().filter(valid).filter(|device| {
                device
                    .uuid
                    .as_deref()
                    .is_some_and(|physical_uuid| physical_uuid.eq_ignore_ascii_case(uuid))
            });
            let device = matches.next()?;
            matches.next().is_none().then(|| device.clone())
        })
        .collect()
}

#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_arch = "x86_64"
))]
fn cuda_visible_device_uuids() -> Result<Vec<String>, String> {
    type CuInit = unsafe extern "system" fn(u32) -> i32;
    type CuDeviceGetCount = unsafe extern "system" fn(*mut i32) -> i32;
    type CuDeviceGet = unsafe extern "system" fn(*mut i32, i32) -> i32;
    type CuDeviceGetUuid = unsafe extern "system" fn(*mut [u8; 16], i32) -> i32;
    let driver_error = |error| format!("CUDA Driver API tidak tersedia: {error}");
    // SAFETY: load the NVIDIA driver from System32 on Windows or through the
    // platform loader on Linux (which also finds distro and WSL driver installs).
    #[cfg(target_os = "windows")]
    let library = unsafe {
        use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
        Library::load_with_flags("nvcuda.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)
    }
    .map(libloading::Library::from)
    .map_err(driver_error)?;
    #[cfg(target_os = "linux")]
    let library = unsafe { libloading::Library::new("libcuda.so.1") }.map_err(driver_error)?;

    // SAFETY: signatures match the CUDA Driver API, including the 16-byte CUuuid.
    // The symbols borrow the library, which stays loaded for every call below.
    let (init, get_count, get_device, get_uuid) = unsafe {
        (
            library.get::<CuInit>(b"cuInit\0").map_err(driver_error)?,
            library
                .get::<CuDeviceGetCount>(b"cuDeviceGetCount\0")
                .map_err(driver_error)?,
            library
                .get::<CuDeviceGet>(b"cuDeviceGet\0")
                .map_err(driver_error)?,
            library
                .get::<CuDeviceGetUuid>(b"cuDeviceGetUuid_v2\0")
                .map_err(driver_error)?,
        )
    };
    // SAFETY: initialization takes no pointers; flags must be zero.
    let status = unsafe { init(0) };
    if status == 100 {
        return Ok(Vec::new()); // CUDA_ERROR_NO_DEVICE, including a masked device set.
    }
    if status != 0 {
        return Err(format!("cuInit gagal (kode {status})."));
    }
    let mut count = 0;
    // SAFETY: count is a writable i32 output.
    let status = unsafe { get_count(&mut count) };
    if status != 0 || count < 0 {
        return Err(format!("cuDeviceGetCount gagal (kode {status})."));
    }
    let mut uuids = Vec::new();
    for ordinal in 0..count {
        let mut device = 0;
        let mut uuid = [0u8; 16];
        // SAFETY: both outputs have the documented sizes and remain valid.
        let status = unsafe { get_device(&mut device, ordinal) };
        if status != 0 {
            return Err(format!("cuDeviceGet gagal (kode {status})."));
        }
        // SAFETY: uuid is writable for all 16 bytes of CUuuid.
        let status = unsafe { get_uuid(&mut uuid, device) };
        if status != 0 {
            return Err(format!("cuDeviceGetUuid_v2 gagal (kode {status})."));
        }
        uuids.push(format!("GPU-{}", uuid::Uuid::from_bytes(uuid)));
    }
    Ok(uuids)
}

fn is_cuda_gpu_uuid(value: &str) -> bool {
    cuda_gpu_uuid_suffix(value).is_some_and(|suffix| {
        suffix.len() >= 8
            && suffix
                .chars()
                .all(|character| character.is_ascii_hexdigit() || character == '-')
    })
}

fn cuda_gpu_uuid_suffix(value: &str) -> Option<&str> {
    let prefix = value.get(..4)?;
    prefix.eq_ignore_ascii_case("GPU-").then(|| &value[4..])
}

fn parse_nvidia_devices(output: &[u8]) -> Vec<GpuInfo> {
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            let device_index = fields.next()?.parse().ok();
            let name = fields.next()?.to_string();
            let uuid = fields.next().map(str::to_string);
            let total_memory_mb = fields.next().and_then(|value| value.parse().ok());
            let free_memory_mb = fields.next().and_then(|value| value.parse().ok());
            (!name.is_empty()).then_some(GpuInfo {
                name,
                total_memory_mb,
                free_memory_mb,
                uuid,
                device_index,
            })
        })
        .collect()
}

#[cfg(test)]
fn parse_nvidia_gpus(output: &[u8]) -> Option<GpuInfo> {
    select_nvidia_device(&parse_nvidia_devices(output))
}

fn nvidia_smi_program(cancelled: Option<&AtomicBool>) -> Option<String> {
    let cache = NVIDIA_SMI_PROGRAM.get_or_init(|| Mutex::new(None));
    if let Ok(cached) = cache.lock() {
        if let Some(probe) = cached
            .as_ref()
            .filter(|probe| probe.reusable(Instant::now()))
        {
            return probe.program.clone();
        }
    }
    let candidates = [
        "nvidia-smi",
        #[cfg(target_os = "windows")]
        r"C:\Windows\System32\nvidia-smi.exe",
        #[cfg(target_os = "windows")]
        r"C:\Program Files\NVIDIA Corporation\NVSMI\nvidia-smi.exe",
    ];
    let found = candidates
        .into_iter()
        .find(|program| {
            let mut command = Command::new(program);
            crate::process::hide_console(&mut command);
            command.arg("--version");
            command_output_with_timeout(command, Duration::from_secs(2), cancelled).is_some()
        })
        .map(str::to_owned);
    if cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return None;
    }
    if let Ok(mut cached) = cache.lock() {
        *cached = Some(NvidiaSmiProbe {
            program: found.clone(),
            checked: Instant::now(),
        });
        return found;
    }
    None
}

fn clear_nvidia_smi_program() {
    if let Some(cache) = NVIDIA_SMI_PROGRAM.get() {
        if let Ok(mut cached) = cache.lock() {
            *cached = None;
        }
    }
}

fn vulkan_vendor(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia") {
        "nvidia"
    } else if lower.contains("amd") || lower.contains("radeon") {
        "amd"
    } else if lower.contains("intel") {
        "intel"
    } else {
        "unknown"
    }
}

fn is_software_vulkan_device(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "llvmpipe",
        "lavapipe",
        "swiftshader",
        "software rasterizer",
        "software adapter",
        "microsoft basic render",
        "warp",
        "virtual display",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn parse_vulkan_devices(stderr: &str, prefix: &str) -> Vec<ComputeDeviceInfo> {
    stderr
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix(prefix)?;
            let (index, rest) = rest.split_once(" = ")?;
            let device_index = index.trim().parse::<usize>().ok()?;
            let (name, capabilities) = rest.split_once(" | ").unwrap_or((rest, ""));
            let name = name.trim();
            if name.is_empty() || is_software_vulkan_device(name) {
                return None;
            }
            Some(ComputeDeviceInfo {
                id: format!("vulkan:{device_index}"),
                backend: "vulkan".into(),
                name: name.into(),
                vendor: vulkan_vendor(name).into(),
                device_index: Some(device_index),
                integrated: capabilities.contains("uma: 1"),
                total_memory_mb: None,
                free_memory_mb: None,
            })
        })
        .collect()
}

const VULKAN_LIST_OPTION: &str = "--list-vulkan-devices";
const VULKAN_INVENTORY_MARKER: &str = "whispertube_vulkan_devices_v2";
const VULKAN_INIT_FAILED_MARKER: &str = "whispertube_vulkan_init_failed";
const VULKAN_INIT_FAILED_ERROR: &str =
    "Backend Vulkan gagal diinisialisasi. Periksa loader, driver, dan visibilitas perangkat.";
const VULKAN_INVENTORY_TIMEOUT: Duration = Duration::from_secs(10);

fn complete_legacy_vulkan_inventory(output: &str) -> Option<Vec<ComputeDeviceInfo>> {
    const LEGACY_PREFIX: &str = "ggml_vulkan: ";
    if output
        .lines()
        .any(|line| line == "ggml_vulkan: No devices found.")
    {
        return Some(Vec::new());
    }
    let expected = output.lines().find_map(|line| {
        line.strip_prefix("ggml_vulkan: Found ")?
            .strip_suffix(" Vulkan devices:")?
            .parse::<usize>()
            .ok()
    })?;
    // Count software adapters too. They belong to the engine's reported
    // inventory even though the application filters them out for inference.
    let reported = output.lines().filter_map(|line| {
        let (ordinal, name) = line.strip_prefix(LEGACY_PREFIX)?.split_once(" = ")?;
        if name.trim().is_empty() {
            return None;
        }
        ordinal.trim().parse::<usize>().ok()
    });
    (reported.count() == expected).then(|| parse_vulkan_devices(output, LEGACY_PREFIX))
}

fn probe_vulkan_devices(
    mut run: impl FnMut(&str) -> Result<(bool, String), String>,
) -> Result<Vec<ComputeDeviceInfo>, String> {
    let (success, output) = run(VULKAN_LIST_OPTION)?;
    if output.lines().any(|line| line == VULKAN_INIT_FAILED_MARKER) {
        return Err(VULKAN_INIT_FAILED_ERROR.into());
    }
    if success && output.lines().any(|line| line == VULKAN_INVENTORY_MARKER) {
        return Ok(parse_vulkan_devices(&output, "whispertube_vulkan_device: "));
    }
    if success
        && output
            .lines()
            .any(|line| line == "whispertube_vulkan_devices_v1")
    {
        // Published v1 packs print the marker even when registration fails.
        // A device row or a completed upstream inventory proves enumeration.
        let devices = parse_vulkan_devices(&output, "whispertube_vulkan_device: ");
        return if !devices.is_empty() || complete_legacy_vulkan_inventory(&output).is_some() {
            Ok(devices)
        } else {
            Err(VULKAN_INIT_FAILED_ERROR.into())
        };
    }
    // v1.9.2 prints an unknown-argument error but exits with status zero.
    // A failed or incomplete new probe must not be treated as a legacy pack.
    if output
        .lines()
        .any(|line| line.strip_prefix("error: unknown argument: ") == Some(VULKAN_LIST_OPTION))
    {
        if success {
            if let Some(devices) = complete_legacy_vulkan_inventory(&output) {
                return Ok(devices);
            }
        }
        let (success, legacy_output) = run("--help")?;
        if success {
            return complete_legacy_vulkan_inventory(&legacy_output)
                .ok_or_else(|| VULKAN_INIT_FAILED_ERROR.into());
        }
    }
    Err("Engine Vulkan gagal menyelesaikan inventaris perangkat.".into())
}

pub fn detect_vulkan_devices_from_engine(
    engine: &Path,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<ComputeDeviceInfo>, String> {
    if let Some(cancelled) = cancelled {
        crate::io_cancel::check(cancelled)?;
    }
    if !is_regular_file(engine) {
        return Err("Engine Vulkan tidak tersedia untuk pemeriksaan perangkat.".into());
    }
    probe_vulkan_devices(|option| {
        let mut command = crate::paths::whisper_cli_command(engine);
        command.arg(option);
        let result = match cancelled {
            Some(cancelled) => crate::process::run_with_timeout_captured_cancelable(
                &mut command,
                VULKAN_INVENTORY_TIMEOUT,
                256 * 1024,
                cancelled,
            ),
            None => crate::process::run_with_timeout_captured(
                &mut command,
                VULKAN_INVENTORY_TIMEOUT,
                256 * 1024,
            ),
        };
        result
            .map(|(status, stderr)| (status.success(), stderr))
            .map_err(|error| {
                if crate::process::is_process_timeout(&error) {
                    "Pemeriksaan perangkat Vulkan melewati batas waktu.".into()
                } else {
                    error
                }
            })
    })
}

pub fn detect_vulkan_devices(
    app: &AppHandle,
    cancelled: &AtomicBool,
) -> Result<Vec<ComputeDeviceInfo>, String> {
    let (engine, _snapshot) = crate::paths::engine_with_snapshot(app, "vulkan", cancelled)?;
    detect_vulkan_devices_from_engine(&engine, Some(cancelled))
}

fn clean_gpu_name(value: &str) -> Option<String> {
    let name = value.trim();
    if name.is_empty() {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let ignored = [
        "microsoft basic display",
        "remote display",
        "virtual display",
        "indirect display",
        "software adapter",
    ];
    if ignored.iter().any(|item| lower.contains(item)) {
        return None;
    }
    Some(name.to_string())
}

#[cfg(target_os = "windows")]
fn detect_generic_gpu(_cancelled: Option<&AtomicBool>) -> Option<GpuInfo> {
    #[repr(C)]
    struct DisplayDevice {
        size: u32,
        name: [u16; 32],
        description: [u16; 128],
        flags: u32,
        id: [u16; 128],
        key: [u16; 128],
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplayDevicesW(
            device: *const u16,
            index: u32,
            output: *mut DisplayDevice,
            flags: u32,
        ) -> i32;
    }
    for index in 0.. {
        let mut device = DisplayDevice {
            size: std::mem::size_of::<DisplayDevice>() as u32,
            name: [0; 32],
            description: [0; 128],
            flags: 0,
            id: [0; 128],
            key: [0; 128],
        };
        // SAFETY: cb and the repr(C) layout match DISPLAY_DEVICEW. A null input
        // enumerates adapters, and output points to a complete writable struct.
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut device, 0) } == 0 {
            return None;
        }
        if device.flags & 0x8 != 0 {
            continue;
        } // DISPLAY_DEVICE_MIRRORING_DRIVER
        let length = device
            .description
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(device.description.len());
        if let Some(name) = clean_gpu_name(&String::from_utf16_lossy(&device.description[..length]))
        {
            return Some(GpuInfo {
                name,
                total_memory_mb: None,
                free_memory_mb: None,
                uuid: None,
                device_index: None,
            });
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn detect_generic_gpu(cancelled: Option<&AtomicBool>) -> Option<GpuInfo> {
    let mut command = Command::new("system_profiler");
    crate::process::hide_console(&mut command);
    command.args(["SPDisplaysDataType", "-detailLevel", "basic"]);
    let name = command_output_with_timeout(command, Duration::from_secs(5), cancelled)
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .and_then(|output| {
            output.lines().find_map(|line| {
                line.split_once(':')
                    .filter(|(key, _)| key.trim() == "Chipset Model")
                    .and_then(|(_, value)| clean_gpu_name(value))
            })
        })
        .unwrap_or_else(|| "Mac graphics processor".into());
    Some(GpuInfo {
        name,
        total_memory_mb: None,
        free_memory_mb: None,
        uuid: None,
        device_index: None,
    })
}

#[cfg(target_os = "linux")]
fn detect_generic_gpu(cancelled: Option<&AtomicBool>) -> Option<GpuInfo> {
    let drm_root = fs::read_dir("/sys/class/drm").ok()?;
    for entry in drm_root.flatten() {
        let file_name = entry.file_name().to_string_lossy().to_string();
        if !file_name.starts_with("card") || file_name.contains('-') {
            continue;
        }
        let vendor = fs::read_to_string(entry.path().join("device/vendor"))
            .ok()
            .map(|value| value.trim().to_ascii_lowercase());
        let name = match vendor.as_deref() {
            Some("0x10de") => "NVIDIA GPU",
            Some("0x1002") => "AMD GPU",
            Some("0x8086") => "Intel GPU",
            Some(_) => "Compatible GPU",
            None => continue,
        };
        return Some(GpuInfo {
            name: name.into(),
            total_memory_mb: None,
            free_memory_mb: None,
            uuid: None,
            device_index: None,
        });
    }
    let output =
        command_output_with_timeout(Command::new("lspci"), Duration::from_secs(2), cancelled)?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("vga")
                || lower.contains("3d controller")
                || lower.contains("display controller")
        })
        .and_then(clean_gpu_name)
        .map(|name| GpuInfo {
            name,
            total_memory_mb: None,
            free_memory_mb: None,
            uuid: None,
            device_index: None,
        })
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn detect_generic_gpu(_cancelled: Option<&AtomicBool>) -> Option<GpuInfo> {
    None
}

fn command_output_with_timeout(
    mut command: Command,
    timeout: Duration,
    cancelled: Option<&AtomicBool>,
) -> Option<Output> {
    let mut stdout = Vec::with_capacity(64 * 1024);
    let status = crate::process::run_piped(
        &mut command,
        Some(timeout),
        cancelled,
        |_| Ok(()),
        |event| {
            if let crate::process::OutputEvent::Data(crate::process::OutputStream::Stdout, bytes) =
                event
            {
                if stdout.len().saturating_add(bytes.len()) > MAX_SYSTEM_PROBE_STDOUT_BYTES {
                    return Err("Output system probe terlalu besar.".into());
                }
                stdout.extend_from_slice(bytes);
            }
            Ok(())
        },
    )
    .ok()?;
    status.success().then_some(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

#[cfg(target_os = "windows")]
fn parse_percent(output: &[u8]) -> Option<f64> {
    String::from_utf8_lossy(output)
        .lines()
        .find_map(|line| line.trim().trim_end_matches('%').parse::<f64>().ok())
        .map(|value| value.clamp(0.0, 100.0))
}

#[cfg(target_os = "windows")]
fn file_time_to_u64(value: FileTime) -> u64 {
    (u64::from(value.high) << 32) | u64::from(value.low)
}

#[cfg(target_os = "windows")]
fn read_cpu_times() -> Option<CpuTimes> {
    let mut idle = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let success = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
    if !success {
        return None;
    }
    Some(CpuTimes {
        idle: file_time_to_u64(idle),
        total: file_time_to_u64(kernel).saturating_add(file_time_to_u64(user)),
    })
}

#[cfg(target_os = "windows")]
fn sample_cpu_usage(sampler: &mut CpuSampler, _stop: &AtomicBool) -> Option<f64> {
    let current = read_cpu_times()?;
    let previous = sampler.previous.replace(current)?;
    let total_delta = current.total.saturating_sub(previous.total);
    let idle_delta = current.idle.saturating_sub(previous.idle).min(total_delta);
    if total_delta == 0 {
        return None;
    }
    Some(((total_delta - idle_delta) as f64 / total_delta as f64 * 100.0).clamp(0.0, 100.0))
}

#[cfg(target_os = "linux")]
fn sample_cpu_usage(sampler: &mut CpuSampler, _stop: &AtomicBool) -> Option<f64> {
    match fs::read_to_string("/proc/stat") {
        Ok(stat) => sampler.linux.sample(&stat),
        Err(_) => {
            // Do not reuse an old baseline after an unavailable sample.
            sampler.linux.previous = None;
            None
        }
    }
}

#[cfg(target_os = "macos")]
fn sample_cpu_usage(_sampler: &mut CpuSampler, stop: &AtomicBool) -> Option<f64> {
    let mut command = Command::new("/bin/ps");
    crate::process::hide_console(&mut command);
    command.args(["-A", "-o", "%cpu="]);
    let output = command_output_with_timeout(command, Duration::from_secs(2), Some(stop))?;
    let total: f64 = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<f64>().ok())
        .sum();
    let cores = std::thread::available_parallelism()
        .map(|value| value.get() as f64)
        .unwrap_or(1.0);
    Some((total / cores).clamp(0.0, 100.0))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn sample_cpu_usage(_sampler: &mut CpuSampler, _stop: &AtomicBool) -> Option<f64> {
    None
}

#[cfg(target_os = "windows")]
fn sample_gpu_usage(target: Option<&UsageTarget>, stop: &AtomicBool) -> Option<f64> {
    if target.is_none_or(|value| value.backend == "cpu") {
        return None;
    }
    if target.is_some_and(|value| value.backend == "cuda") {
        if let Some(program) = nvidia_smi_program(Some(stop)) {
            let mut command = Command::new(&program);
            crate::process::hide_console(&mut command);
            if let Some(index) = target.and_then(|value| value.device_index) {
                command.arg(format!("--id={index}"));
            }
            command.args([
                "--query-gpu=utilization.gpu",
                "--format=csv,noheader,nounits",
            ]);
            if let Some(value) =
                command_output_with_timeout(command, Duration::from_secs(2), Some(stop))
                    .and_then(|output| parse_percent(&output.stdout))
            {
                return Some(value);
            }
        }
        return None;
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_gpu_busy_percent() -> Option<f64> {
    let mut primary_card_count = 0usize;
    let mut card_values = Vec::new();
    for entry in fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        primary_card_count = primary_card_count.saturating_add(1);
        let device = entry.path().join("device");
        let direct = fs::read_to_string(device.join("gpu_busy_percent"))
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok());
        let intel = fs::read_dir(device.join("gt"))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|gt| fs::read_to_string(gt.path().join("busy_percent")).ok())
            .filter_map(|value| value.trim().parse::<f64>().ok())
            .max_by(|left, right| left.total_cmp(right));
        if let Some(value) = direct.or(intel) {
            card_values.push(value.clamp(0.0, 100.0));
        }
    }
    // A single readable metric is not enough: a hybrid system may expose a
    // metric for only one of several adapters. Without a PCI/Vulkan mapping,
    // report unavailable rather than attaching that value to the wrong GPU.
    (primary_card_count == 1 && card_values.len() == 1).then(|| card_values[0])
}

#[cfg(target_os = "linux")]
fn sample_gpu_usage(target: Option<&UsageTarget>, _stop: &AtomicBool) -> Option<f64> {
    if target.is_none_or(|value| value.backend == "cpu") {
        return None;
    }
    // Vulkan indices do not map portably to DRM cards. The helper therefore
    // reports a value only when the host exposes exactly one primary adapter.
    linux_gpu_busy_percent()
}

#[cfg(any(
    target_os = "macos",
    not(any(target_os = "windows", target_os = "linux"))
))]
fn sample_gpu_usage(_target: Option<&UsageTarget>, _stop: &AtomicBool) -> Option<f64> {
    // macOS has no stable, non-privileged GPU utilization API that can be
    // mapped to the selected Metal device without guessing.
    None
}

fn sample_usage_uncached(
    cpu_sampler: &mut CpuSampler,
    memory_sampler: &mut System,
    target: Option<&UsageTarget>,
    process_id: Option<u32>,
    stop: &AtomicBool,
) -> UsageSnapshot {
    memory_sampler.refresh_memory();
    let process_memory_bytes = process_id.and_then(|process_id| {
        let pid = Pid::from_u32(process_id);
        memory_sampler.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_memory(),
        );
        memory_sampler.process(pid).map(|process| process.memory())
    });
    UsageSnapshot {
        cpu_usage_percent: sample_cpu_usage(cpu_sampler, stop),
        gpu_usage_percent: sample_gpu_usage(target, stop),
        available_memory_bytes: Some(memory_sampler.available_memory()),
        process_memory_bytes,
    }
}

fn non_nvidia_recommendation(
    model_id: String,
    cpu_threads: usize,
    gpu_ready: bool,
) -> (String, String, String) {
    let message = if gpu_ready {
        format!("Accelerator GPU siap. Auto akan mencoba GPU; {model_id} direkomendasikan.")
    } else if cpu_threads >= 12 {
        "CPU cukup kuat. Mulai dengan Balanced; gunakan Fast jika terlalu lambat.".into()
    } else {
        "Gunakan Fast untuk mesin ini agar responsif.".into()
    };
    (message, model_id, "auto".into())
}

pub fn system_status(app: &AppHandle) -> Result<SystemStatus, String> {
    let runtime = runtime_dir(app)?;
    let yt_dlp = crate::paths::is_regular_file(&tool_path(app, "yt-dlp")?);
    let ffmpeg = crate::paths::is_regular_file(&tool_path(app, "ffmpeg")?);
    let cpu_engine = engine_for_status(app, "cpu")?.is_some();
    let cuda_engine = engine_for_status(app, "cuda")?.is_some();
    let (nvidia_devices, nvidia_driver_version) = detect_nvidia_snapshot(None);
    let nvidia_gpu = select_nvidia_display_device(&nvidia_devices);
    let cuda_devices = cuda_visible_nvidia_devices(&nvidia_devices);
    let cuda_gpu = select_nvidia_device(&cuda_devices);
    let gpu = cuda_gpu
        .clone()
        .or_else(|| nvidia_gpu.clone())
        .or_else(|| detect_generic_gpu(None));
    let nvidia = nvidia_gpu.is_some();
    let cuda_supported = cfg!(all(target_os = "windows", target_arch = "x86_64")) && nvidia;
    let nvidia_driver_version = nvidia.then_some(nvidia_driver_version).flatten();
    let cuda_installable = cuda_supported
        && nvidia_driver_version
            .as_deref()
            .is_some_and(cuda_driver_is_compatible);
    let gpu_memory_mb = gpu.as_ref().and_then(|info| info.total_memory_mb);
    let gpu_free_memory_mb = gpu.as_ref().and_then(|info| info.free_memory_mb);
    let available_memory_mb = crate::resources::available_memory_mb();
    let available_vram_mb = cuda_gpu
        .as_ref()
        .or(gpu.as_ref())
        .and_then(GpuInfo::available_memory_mb);
    let vulkan_engine = if cfg!(any(target_os = "windows", target_os = "linux")) {
        engine_for_status(app, "vulkan")?
    } else {
        None
    };
    let vulkan_path = vulkan_engine
        .as_ref()
        .map(|(path, _snapshot)| path.as_path());
    let vulkan_devices = vulkan_path
        .map(|engine| {
            detect_vulkan_devices_from_engine(engine, None).unwrap_or_else(|error| {
                eprintln!("WhisperTube: pemeriksaan perangkat Vulkan gagal: {error}");
                Vec::new()
            })
        })
        .unwrap_or_default();
    let gpu_name = gpu
        .as_ref()
        .map(|info| info.name.clone())
        .or_else(|| vulkan_devices.first().map(|device| device.name.clone()));
    let accelerators = accelerators::catalog(app, vulkan_path);
    let job_storage_bytes = match crate::history::job_storage_bytes(app) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            eprintln!("WhisperTube: gagal membaca pemakaian storage job: {error}");
            None
        }
    };
    let vulkan_installed = accelerators
        .iter()
        .any(|accelerator| accelerator.backend == "vulkan" && accelerator.installed);
    let mut compute_devices = Vec::new();
    if cuda_installable && cuda_engine {
        compute_devices.extend(cuda_devices.iter().filter_map(|device| {
            let index = device.device_index?;
            Some(ComputeDeviceInfo {
                id: format!("cuda:{index}"),
                backend: "cuda".into(),
                name: device.name.clone(),
                vendor: "nvidia".into(),
                device_index: Some(index),
                integrated: false,
                total_memory_mb: device.total_memory_mb,
                free_memory_mb: device.free_memory_mb,
            })
        }));
    }
    if vulkan_installed {
        compute_devices.extend(vulkan_devices);
    }
    let cpu_threads = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1);
    let has_discrete_vulkan = compute_devices
        .iter()
        .any(|device| device.backend == "vulkan" && !device.integrated);
    let metal_installed = accelerators
        .iter()
        .any(|accelerator| accelerator.backend == "metal" && accelerator.installed);
    let recommended_id = models::recommended_model_id_for_system(
        available_vram_mb,
        nvidia && cuda_installable && cuda_engine && cuda_gpu.is_some(),
        has_discrete_vulkan,
        metal_installed,
        cpu_threads,
    );

    let (recommendation, recommended_model_id, recommended_backend) = if nvidia
        && cuda_installable
        && cuda_engine
        && cuda_gpu.is_some()
    {
        (
            format!(
                "{} terdeteksi dengan {}. Auto akan mencoba CUDA; {} direkomendasikan.",
                gpu_name.clone().unwrap_or_else(|| "NVIDIA GPU".into()),
                format_vram(cuda_gpu.as_ref().and_then(GpuInfo::available_memory_mb)),
                recommended_id,
            ),
            recommended_id,
            "auto".to_string(),
        )
    } else if nvidia && cuda_supported && !cuda_installable {
        (
            format!(
                "NVIDIA terdeteksi, tetapi driver {} tidak memenuhi syarat CUDA 12.x (minimal {}). Update driver sebelum memasang CUDA.",
                nvidia_driver_version.as_deref().unwrap_or("tidak terbaca"),
                MIN_CUDA_DRIVER_VERSION,
            ),
            recommended_id,
            "auto".to_string(),
        )
    } else if nvidia && cuda_supported && !cuda_engine && vulkan_installed {
        (
            format!(
                "NVIDIA terdeteksi ({}). Auto akan mencoba Vulkan; pasang CUDA jika ingin backend CUDA.",
                format_vram(gpu_free_memory_mb),
            ),
            recommended_id,
            "auto".to_string(),
        )
    } else if nvidia && cuda_supported && cuda_engine && cuda_gpu.is_none() {
        (
            "NVIDIA terdeteksi, tetapi CUDA tidak menampilkan perangkat yang dapat dipetakan ke engine. Auto akan mencoba Vulkan atau CPU.".into(),
            recommended_id,
            "auto".to_string(),
        )
    } else if nvidia && cuda_supported && !cuda_engine {
        (
            format!(
                "NVIDIA terdeteksi ({}). Pasang CUDA acceleration agar tidak memakai CPU.",
                format_vram(gpu_free_memory_mb),
            ),
            recommended_id,
            "auto".to_string(),
        )
    } else if nvidia && !cuda_supported {
        (
            "NVIDIA terdeteksi, tetapi CUDA package ini hanya tersedia di Windows. Gunakan accelerator yang sesuai atau CPU.".into(),
            recommended_id,
            "auto".to_string(),
        )
    } else {
        non_nvidia_recommendation(
            recommended_id,
            cpu_threads,
            has_discrete_vulkan || metal_installed,
        )
    };

    let _ = runtime;
    Ok(SystemStatus {
        qwen_runtime: crate::qwen::installed(app),
        qwen_backends: crate::qwen::advertised_backends(),
        yt_dlp,
        ffmpeg,
        cpu_engine,
        cuda_engine,
        nvidia,
        gpu_name,
        gpu_memory_mb,
        gpu_free_memory_mb,
        available_memory_mb,
        nvidia_driver_version,
        cuda_installable,
        cpu_threads,
        recommendation,
        recommended_model_id,
        recommended_backend,
        cuda_supported,
        accelerators,
        compute_devices,
        job_storage_bytes,
        job_storage_limit_bytes: crate::history::MAX_JOB_STORAGE_BYTES,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn compute_capability_query_uses_physical_uuid_instead_of_a_cuda_ordinal() {
        let gpu = super::GpuInfo {
            name: "Selected GPU".into(),
            total_memory_mb: Some(8192),
            free_memory_mb: Some(6144),
            uuid: Some("GPU-aaaaaaaa".into()),
            device_index: Some(3),
        };
        let command = super::nvidia_compute_capability_command("nvidia-smi", &gpu).unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                "--id=GPU-aaaaaaaa",
                "--query-gpu=uuid,compute_cap",
                "--format=csv,noheader,nounits",
            ]
        );
        for uuid in [None, Some("3"), Some("--query-gpu=name")] {
            let mut invalid = gpu.clone();
            invalid.uuid = uuid.map(str::to_owned);
            assert!(super::nvidia_compute_capability_command("nvidia-smi", &invalid).is_err());
        }
    }

    #[test]
    fn compute_capability_requires_one_valid_result_for_the_selected_uuid() {
        for (output, expected) in [
            ("GPU-aaaaaaaa, 6.1\n", (6, 1)),
            ("GPU-AAAAAAAA, 7.5\r\n", (7, 5)),
            ("GPU-aaaaaaaa, 8.9\n", (8, 9)),
            ("GPU-aaaaaaaa, 12.0\n", (12, 0)),
        ] {
            assert_eq!(
                super::parse_nvidia_compute_capability(output.as_bytes(), "GPU-aaaaaaaa"),
                Some(expected)
            );
        }
        for output in [
            "",
            "GPU-bbbbbbbb, 8.9",
            "GPU-aaaaaaaa, N/A",
            "GPU-aaaaaaaa, 8",
            "GPU-aaaaaaaa, 0.0",
            "GPU-aaaaaaaa, 8.10",
            "GPU-aaaaaaaa, 8.9.0",
            "GPU-aaaaaaaa, 8.9, extra",
            "GPU-aaaaaaaa, -8.9",
            "GPU-aaaaaaaa, 8.+9",
            "GPU-aaaaaaaa, 8.9\nGPU-bbbbbbbb, 9.0",
        ] {
            assert_eq!(
                super::parse_nvidia_compute_capability(output.as_bytes(), "GPU-aaaaaaaa"),
                None,
                "{output}"
            );
        }
    }

    #[test]
    fn cuda_masks_use_driver_uuids_without_guessing_physical_indices() {
        let devices = super::parse_nvidia_devices(
            b"0, GPU A, GPU-aaaaaaaa, 8192, 7000, 535.54\n1, GPU B, GPU-bbbbbbbb, 16384, 6000, 535.54\n",
        );
        for mask in ["0", "GPU-bbbbbbbb", "0,-1,1"] {
            // The driver reports ordinal 0 as GPU B, e.g. with FASTEST_FIRST.
            let selected = super::filter_cuda_visibility(&devices, Some(mask.as_ref()), || {
                Ok(vec!["GPU-bbbbbbbb".into()])
            });
            assert_eq!(selected.len(), 1, "{mask}");
            assert_eq!(selected[0].device_index, Some(1), "{mask}");
            let mut worker = std::process::Command::new("whispertube");
            super::configure_cuda_command(&mut worker, &selected[0]).unwrap();
            assert_eq!(
                worker.get_envs().next(),
                Some((
                    "CUDA_VISIBLE_DEVICES".as_ref(),
                    Some("GPU-bbbbbbbb".as_ref())
                ))
            );
        }
        assert_eq!(
            super::filter_cuda_visibility(&devices, None, || panic!("no mask")).len(),
            2
        );
        assert!(
            super::filter_cuda_visibility(&devices, Some("".as_ref()), || { panic!("empty mask") })
                .is_empty()
        );
        assert!(
            super::filter_cuda_visibility(&devices, Some("0".as_ref()), || {
                Err("driver unavailable".into())
            })
            .is_empty()
        );
    }

    #[test]
    fn combined_nvidia_query_preserves_devices_and_driver_validation() {
        let output = b"0, GPU A, GPU-aaaaaaaa, 8192, 0, 528.33\n1, GPU B, GPU-bbbbbbbb, 16384, 8192, 528.33\n";
        let (devices, driver) = super::parse_nvidia_snapshot_output(output);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].free_memory_mb, Some(0));
        assert_eq!(
            super::select_nvidia_device(&devices).unwrap().device_index,
            Some(1)
        );
        assert_eq!(devices[1].uuid.as_deref(), Some("GPU-bbbbbbbb"));
        assert_eq!(driver.as_deref(), Some("528.33"));
        assert!(super::cuda_driver_is_compatible(driver.as_deref().unwrap()));
        let (_, driver) =
            super::parse_nvidia_snapshot_output(b"0, GPU, GPU-aaaaaaaa, 8192, 4096, N/A\n");
        assert!(driver.is_none());
    }

    #[test]
    fn cuda_uuid_visibility_preserves_physical_ids_when_cuda_ordinals_differ() {
        let devices = super::parse_nvidia_devices(
            b"0, GPU A, GPU-aaaaaaaa, 8192, 7000, 528.33\n1, GPU B, GPU-bbbbbbbb, 16384, 6000, 528.33\n",
        );
        // CUDA ordinal 0 is NVML index 1, e.g. under FASTEST_FIRST. The driver
        // resolves the mask; only its returned UUIDs may identify physical GPUs.
        let visible = super::nvidia_devices_for_cuda_uuids(
            &devices,
            Some(&["GPU-bbbbbbbb".into(), "GPU-aaaaaaaa".into()]),
        );
        assert_eq!(
            visible
                .iter()
                .map(|device| device.device_index)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(0)]
        );
        assert_eq!(
            super::nvidia_devices_for_cuda_uuids(&devices, Some(&["GPU-bbbbbbbb".into()]))[0]
                .device_index,
            Some(1)
        );
    }

    #[test]
    fn cuda_uuid_visibility_empty_or_unmappable_fails_closed() {
        let devices = super::parse_nvidia_devices(
            b"0, GPU A, GPU-aaaaaaaa, 8192, 7000, 528.33\n1, GPU B, GPU-bbbbbbbb, 16384, 6000, 528.33\n",
        );
        assert!(super::nvidia_devices_for_cuda_uuids(&devices, Some(&[])).is_empty());
        assert!(
            super::nvidia_devices_for_cuda_uuids(&devices, Some(&["GPU-cccccccc".into()]),)
                .is_empty()
        );
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    ))]
    #[test]
    fn native_cuda_driver_uuids_match_physical_inventory() {
        let (devices, driver) = super::detect_nvidia_snapshot(None);
        if devices.is_empty()
            || !driver
                .as_deref()
                .is_some_and(super::cuda_driver_is_compatible)
        {
            return;
        }
        let uuids =
            super::cuda_visible_device_uuids().expect("compatible CUDA driver should enumerate");
        let matched = super::nvidia_devices_for_cuda_uuids(&devices, Some(&uuids));
        assert_eq!(
            matched.len(),
            uuids.len(),
            "CUDA UUID did not map to NVML inventory"
        );
        for gpu in &matched {
            let capability = super::nvidia_compute_capability(gpu, None)
                .expect("compatible NVIDIA driver should report compute capability by UUID");
            eprintln!(
                "{}: compute capability {}.{}",
                gpu.name, capability.0, capability.1
            );
        }
        let visible = super::cuda_visible_nvidia_devices(&devices);
        if std::env::var_os("CUDA_VISIBLE_DEVICES").is_some_and(|mask| mask.is_empty()) {
            assert!(visible.is_empty());
        }
        eprintln!(
            "Physical NVIDIA GPUs: {}; CUDA-visible GPUs: {}",
            devices.len(),
            visible.len()
        );
    }

    #[test]
    fn cuda_child_is_restricted_to_the_selected_gpu_uuid() {
        let gpu = super::GpuInfo {
            name: "Selected GPU".into(),
            total_memory_mb: Some(8192),
            free_memory_mb: Some(4096),
            uuid: Some("GPU-aaaaaaaa".into()),
            device_index: Some(3),
        };
        let mut command = std::process::Command::new("whisper-cli");

        super::configure_cuda_command(&mut command, &gpu).unwrap();

        let selected_uuid = command
            .get_envs()
            .find(|(key, _)| key == &std::ffi::OsStr::new("CUDA_VISIBLE_DEVICES"))
            .and_then(|(_, value)| value)
            .expect("CUDA child should receive the selected GPU UUID");
        assert_eq!(selected_uuid, std::ffi::OsStr::new("GPU-aaaaaaaa"));
    }

    #[test]
    fn known_free_vram_is_ranked_before_unknown_free_vram() {
        let devices = super::parse_nvidia_devices(
            b"0, Unknown-free GPU, GPU-aaaaaaaa, 24576, N/A, 528.33\n1, Usable GPU, GPU-bbbbbbbb, 12288, 8192, 528.33\n",
        );
        let ordered = super::ordered_nvidia_devices(&devices);
        assert_eq!(ordered[0].name, "Usable GPU");
        assert_eq!(ordered[1].name, "Unknown-free GPU");
        assert_eq!(
            super::select_nvidia_device(&devices)
                .unwrap()
                .free_memory_mb,
            Some(8192)
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_display_adapter_probe_handles_present_or_headless_sessions() {
        if let Some(gpu) = super::detect_generic_gpu(None) {
            assert!(!gpu.name.is_empty());
            assert_eq!(super::clean_gpu_name(&gpu.name), Some(gpu.name.clone()));
        }
    }
    #[test]
    fn non_nvidia_status_preserves_gpu_model_policy_with_fewer_cpu_threads() {
        for (vulkan, metal, threads, expected) in [
            (true, false, 8, "large-v3-turbo-q5_0"),
            (false, true, 8, "large-v3-turbo-q5_0"),
            (false, false, 8, "base"),
            (false, false, 12, "large-v3-turbo-q5_0"),
        ] {
            let model =
                crate::models::recommended_model_id_for_system(None, false, vulkan, metal, threads);
            let (message, actual, backend) =
                super::non_nvidia_recommendation(model, threads, vulkan || metal);
            assert_eq!(actual, expected);
            assert_eq!(backend, "auto");
            if vulkan || metal {
                assert!(message.contains("GPU siap"));
            }
        }
    }
    use super::{
        cuda_driver_is_compatible, memory_pressure_message, parse_nvidia_gpus,
        parse_vulkan_devices, UsageMonitor, UsageSnapshot,
    };

    #[test]
    fn linux_cpu_usage_uses_interval_aggregate_and_excludes_guest_time() {
        let mut sampler = super::LinuxCpuSampler::default();
        assert_eq!(
            sampler.sample("cpu 100 0 0 900 0 0 0 0 100 0\ncpu0 100 0 0 900"),
            None
        );
        assert_eq!(sampler.sample("cpu 150 0 0 950 0 0 0 0 150 0"), Some(50.0));
        assert_eq!(sampler.sample("cpu 150 0 0 1050 0 0 0 0"), Some(0.0));
        assert_eq!(sampler.sample("cpu 250 0 0 1050 0 0 0 0"), Some(100.0));
    }

    #[test]
    fn linux_cpu_usage_rebaselines_after_missing_invalid_or_reset_counters() {
        let mut sampler = super::LinuxCpuSampler::default();
        assert_eq!(sampler.sample("cpu 100 0 0 100 10 0 0 0"), None);
        assert_eq!(sampler.sample("cpu 100 0 0 100 10 0 0 0"), None);
        assert_eq!(sampler.sample("cpu 110 0 0 110 9 0 0 0"), None);
        assert!(sampler
            .sample("cpu 120 0 0 120 9 0 0 0")
            .unwrap()
            .is_finite());
        for invalid in [
            "",
            "cpu0 1 2 3 4",
            "cpu 1 2 3",
            "cpu 1 2 3 -1",
            "cpu 1 2 3 nope",
        ] {
            assert_eq!(sampler.sample(invalid), None);
            assert_eq!(sampler.sample("cpu 1 0 0 1"), None);
            assert_eq!(sampler.sample("cpu 2 0 0 2"), Some(50.0));
        }
        assert_eq!(sampler.sample("cpu 0 0 0 0"), None);
        assert_eq!(sampler.sample("cpu 1 0 0 1"), Some(50.0));
        assert_eq!(
            sampler.sample(&format!("cpu {} 0 0 {}", u64::MAX, u64::MAX)),
            None
        );
        assert_eq!(sampler.sample("cpu 0 0 0 0"), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn vulkan_probe_child_has_no_console_and_captures_stderr() {
        const CHILD: &str = "WHISPERTUBE_VULKAN_CONSOLE_TEST_CHILD";
        if let Some(mode) = std::env::var_os(CHILD) {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetConsoleWindow() -> *mut std::ffi::c_void;
            }
            assert!(unsafe { GetConsoleWindow() }.is_null());
            eprintln!("hidden-probe-ok");
            if mode == "sleep" {
                std::thread::sleep(std::time::Duration::from_secs(10));
            }
            return;
        }
        let mut command = crate::paths::whisper_cli_command(&std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "system::tests::vulkan_probe_child_has_no_console_and_captures_stderr",
                "--nocapture",
            ])
            .env(CHILD, "1");
        let (status, stderr) = crate::process::run_with_timeout_captured(
            &mut command,
            std::time::Duration::from_secs(10),
            4096,
        )
        .unwrap();
        assert!(status.success(), "{stderr}");
        assert!(stderr.contains("hidden-probe-ok"));

        command.env(CHILD, "sleep");
        let error = crate::process::run_with_timeout_captured(
            &mut command,
            std::time::Duration::from_millis(250),
            4096,
        )
        .unwrap_err();
        assert!(error.contains("melewati batas waktu"));

        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let error = crate::process::run_with_timeout_captured_cancelable(
            &mut command,
            std::time::Duration::from_secs(10),
            4096,
            &cancelled,
        )
        .unwrap_err();
        assert!(error.contains("dibatalkan"));
    }

    #[test]
    fn selects_nvidia_device_with_the_most_free_memory() {
        let output = b"0,Small GPU,GPU-aaaaaaaa,4096,512\n1,Large GPU,GPU-bbbbbbbb,12288,8192\n";
        let gpu = parse_nvidia_gpus(output).expect("GPU should be parsed");
        assert_eq!(gpu.name, "Large GPU");
        assert_eq!(gpu.device_index, Some(1));
        assert_eq!(gpu.free_memory_mb, Some(8192));
    }

    #[test]
    fn keeps_first_device_when_memory_is_unavailable_or_tied() {
        let output = b"0,First GPU,GPU-aaaaaaaa,N/A,N/A\n1,Second GPU,GPU-bbbbbbbb,N/A,N/A\n";
        let gpu = parse_nvidia_gpus(output).expect("GPU should be parsed");
        assert_eq!(gpu.name, "First GPU");
        assert_eq!(gpu.device_index, Some(0));
    }

    #[test]
    fn enforces_cuda_driver_minimum() {
        assert!(!cuda_driver_is_compatible("528.32"));
        assert!(cuda_driver_is_compatible("528.33"));
        assert!(cuda_driver_is_compatible("551.61"));
        assert!(!cuda_driver_is_compatible("not-a-version"));
    }

    #[test]
    fn parses_vulkan_devices_and_marks_integrated_gpu() {
        let output = "ggml_vulkan: Found 2 Vulkan devices:\n\
            ggml_vulkan: 0 = AMD Radeon 780M Graphics (AMD proprietary driver) | uma: 1 | fp16: 1\n\
            ggml_vulkan: 1 = NVIDIA GeForce RTX 4050 Laptop GPU (NVIDIA) | uma: 0 | fp16: 1\n";
        let devices = parse_vulkan_devices(output, "ggml_vulkan: ");
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "vulkan:0");
        assert_eq!(devices[0].vendor, "amd");
        assert!(devices[0].integrated);
        assert_eq!(devices[1].vendor, "nvidia");
        assert!(!devices[1].integrated);
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    #[ignore = "Requires a verified Vulkan pack and a physical GPU"]
    fn native_vulkan_pack_reports_physical_gpu_through_app_probe() {
        let engine = std::path::PathBuf::from(
            std::env::var_os("WHISPERTUBE_QA_VULKAN_ENGINE")
                .expect("A verified engine is required"),
        );
        let expected_name = std::env::var("WHISPERTUBE_QA_VULKAN_DEVICE")
            .expect("A physical device name is required");
        assert!(engine.is_absolute(), "Use an absolute executable path");
        assert!(!expected_name.trim().is_empty());

        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let devices = super::detect_vulkan_devices_from_engine(&engine, Some(&cancelled))
            .expect("Vulkan inventory probe failed");
        let ids: std::collections::HashSet<_> = devices.iter().map(|device| &device.id).collect();
        assert_eq!(ids.len(), devices.len(), "Duplicate Vulkan device IDs");

        let mut matching = devices
            .iter()
            .filter(|device| device.name.contains(&expected_name));
        let device = matching
            .next()
            .expect("Physical Vulkan GPU was not reported");
        let ordinal = device
            .device_index
            .expect("Vulkan device ordinal is missing");
        assert_eq!(device.id, format!("vulkan:{ordinal}"));
        assert!(matching.next().is_none(), "Device name is ambiguous");
        println!(
            "Physical Vulkan device reported by app: {} ({})",
            device.name, device.id
        );
    }

    #[test]
    fn dedicated_vulkan_probe_uses_only_completed_inventory() {
        let output = concat!(
            "ggml_vulkan: 1 = Intel Graphics | uma: 1\n",
            "whispertube_vulkan_device: 1 = Intel Graphics | uma: 1\n",
            "whispertube_vulkan_devices_v2\n",
        );
        for (response, expected) in [(output, 1), ("whispertube_vulkan_devices_v2\n", 0)] {
            let mut calls = Vec::new();
            let devices = super::probe_vulkan_devices(|option| {
                calls.push(option.to_owned());
                Ok((true, response.to_owned()))
            })
            .unwrap();
            assert_eq!(calls, ["--list-vulkan-devices"]);
            assert_eq!(devices.len(), expected);
            if let Some(device) = devices.first() {
                assert_eq!(device.device_index, Some(1));
                assert!(device.integrated);
            }
        }
    }

    #[test]
    fn failed_vulkan_inventory_never_becomes_an_empty_inventory() {
        const INCOMPLETE: &str = "Engine Vulkan gagal menyelesaikan inventaris perangkat.";
        for (response, error) in [
            (
                Ok((false, "whispertube_vulkan_devices_v2".into())),
                INCOMPLETE,
            ),
            (
                Ok((false, "whispertube_vulkan_init_failed".into())),
                super::VULKAN_INIT_FAILED_ERROR,
            ),
            (
                Ok((true, "whispertube_vulkan_devices_v1\n".into())),
                super::VULKAN_INIT_FAILED_ERROR,
            ),
            (Ok((true, "unexpected response".into())), INCOMPLETE),
            (Err("Proses dibatalkan.".into()), "Proses dibatalkan."),
            (
                Err("Pemeriksaan perangkat Vulkan melewati batas waktu.".into()),
                "Pemeriksaan perangkat Vulkan melewati batas waktu.",
            ),
        ] {
            let result = super::probe_vulkan_devices(|option| {
                assert_eq!(option, "--list-vulkan-devices");
                response.clone()
            });
            assert_eq!(result.err().as_deref(), Some(error));
        }
    }

    #[test]
    fn published_vulkan_pack_requires_evidence_for_an_empty_inventory() {
        for response in [
            "ggml_vulkan: No devices found.\nwhispertube_vulkan_devices_v1\n",
            "ggml_vulkan: Found 0 Vulkan devices:\nwhispertube_vulkan_devices_v1\n",
            concat!(
                "ggml_vulkan: Found 1 Vulkan devices:\n",
                "ggml_vulkan: 0 = llvmpipe | uma: 1\n",
                "whispertube_vulkan_device: 0 = llvmpipe | uma: 0\n",
                "whispertube_vulkan_devices_v1\n",
            ),
        ] {
            let devices = super::probe_vulkan_devices(|option| {
                assert_eq!(option, "--list-vulkan-devices");
                Ok((true, response.into()))
            })
            .unwrap();
            assert!(devices.is_empty());
        }

        let devices = super::probe_vulkan_devices(|_| {
            Ok((
                true,
                concat!(
                    "whispertube_vulkan_device: 0 = Radeon RX 7600 | uma: 0\n",
                    "whispertube_vulkan_devices_v1\n",
                )
                .into(),
            ))
        })
        .unwrap();
        assert_eq!(devices[0].id, "vulkan:0");
    }

    #[test]
    fn legacy_vulkan_probe_recognizes_unknown_option_even_with_successful_exit() {
        let mut calls = Vec::new();
        let devices = super::probe_vulkan_devices(|option| {
            calls.push(option.to_owned());
            Ok((
                true,
                match option {
                    "--list-vulkan-devices" => {
                        "error: unknown argument: --list-vulkan-devices\nusage: whisper-cli"
                    }
                    "--help" => concat!(
                        "ggml_vulkan: Found 1 Vulkan devices:\n",
                        "ggml_vulkan: 2 = Radeon RX 7600 | uma: 0\n",
                    ),
                    _ => panic!("Unexpected Vulkan probe option: {option}"),
                }
                .into(),
            ))
        })
        .unwrap();
        assert_eq!(calls, ["--list-vulkan-devices", "--help"]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_index, Some(2));
        assert!(!devices[0].integrated);
    }

    #[test]
    fn legacy_vulkan_probe_reuses_a_completed_inventory_without_starting_help() {
        let devices = super::probe_vulkan_devices(|option| {
            assert_eq!(option, "--list-vulkan-devices");
            Ok((
                true,
                concat!(
                    "ggml_vulkan: Found 2 Vulkan devices:\n",
                    "ggml_vulkan: 0 = Intel Graphics | uma: 1\n",
                    "ggml_vulkan: 1 = llvmpipe | uma: 0\n",
                    "error: unknown argument: --list-vulkan-devices\n",
                )
                .into(),
            ))
        })
        .unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "vulkan:0");
    }

    #[test]
    fn incomplete_legacy_vulkan_inventory_still_uses_help() {
        let devices = super::probe_vulkan_devices(|option| {
            Ok((
                true,
                match option {
                    "--list-vulkan-devices" => concat!(
                        "ggml_vulkan: Found 2 Vulkan devices:\n",
                        "ggml_vulkan: 0 = Intel Graphics | uma: 1\n",
                        "error: unknown argument: --list-vulkan-devices\n",
                    ),
                    "--help" => concat!(
                        "ggml_vulkan: Found 1 Vulkan devices:\n",
                        "ggml_vulkan: 1 = Radeon RX 7600 | uma: 0\n",
                    ),
                    _ => panic!("Unexpected Vulkan probe option: {option}"),
                }
                .into(),
            ))
        })
        .unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "vulkan:1");
    }

    #[test]
    fn legacy_help_without_enumeration_is_an_error() {
        let result = super::probe_vulkan_devices(|option| {
            let output = match option {
                "--list-vulkan-devices" => "error: unknown argument: --list-vulkan-devices\n",
                "--help" => "usage: whisper-cli",
                _ => panic!("Unexpected Vulkan probe option: {option}"),
            };
            Ok((true, output.into()))
        });
        assert_eq!(
            result.err().as_deref(),
            Some(super::VULKAN_INIT_FAILED_ERROR)
        );
    }

    #[test]
    fn filters_software_vulkan_devices() {
        let output = "ggml_vulkan: 0 = llvmpipe (LLVM 17.0.6, 256 bits) | uma: 1 | fp16: 1\n\
            ggml_vulkan: 1 = AMD Radeon 780M Graphics (AMD proprietary driver) | uma: 1 | fp16: 1\n";
        let devices = parse_vulkan_devices(output, "ggml_vulkan: ");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "vulkan:1");
    }

    #[test]
    fn system_probe_output_is_bounded() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::tests::captured_probe_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_CAPTURE_CHILD", "large-stdout");
        assert!(super::command_output_with_timeout(
            command,
            std::time::Duration::from_secs(8),
            None
        )
        .is_none());
    }

    #[test]
    fn reports_memory_pressure_below_safe_floor() {
        let message = memory_pressure_message(&UsageSnapshot {
            available_memory_bytes: Some(128 * 1024 * 1024),
            process_memory_bytes: Some(512 * 1024 * 1024),
            ..UsageSnapshot::default()
        })
        .expect("low available memory should be reported");
        assert!(message.contains("RAM tersedia turun"));
        assert!(message.contains("512.0 MiB"));
    }

    #[test]
    fn process_monitor_guard_clears_the_tracked_pid() {
        let monitor = UsageMonitor::start();
        monitor.set_target("vulkan", Some(0));
        {
            let _guard = monitor.track_process(1234);
            assert_eq!(*monitor.process_id.lock().unwrap(), Some(1234));
        }
        assert_eq!(*monitor.process_id.lock().unwrap(), None);
    }
}
