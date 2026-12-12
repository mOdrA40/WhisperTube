//! Durable transcription checkpoints. A CLI process cannot resume its decoder
//! state, so only completed, validated chunks are committed. A retry redoes at
//! most the interrupted chunk, with bounded audio memory.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::types::{
    Segment, TranscriptRequest, MAX_TRANSCRIPT_RESULT_BYTES, MAX_TRANSCRIPT_SEGMENTS,
    MAX_TRANSCRIPT_TEXT_BYTES,
};

pub const SAMPLE_RATE: u64 = 16_000;
pub const CHUNK_SECONDS: u64 = 300;
pub const MAX_CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CHUNK_SAMPLES: u64 = SAMPLE_RATE * CHUNK_SECONDS;
const CHECKPOINT_VERSION: u8 = 1;
// whisper.cpp decodes 30-second windows (WHISPER_CHUNK_SIZE in whisper.h).
// Its final timestamp can include the unused tail of that decoder window.
const WHISPER_DECODE_WINDOW_MS: u64 = 30_000;

pub struct PcmAudio {
    path: PathBuf,
    data_offset: u64,
    pub samples: u64,
    digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AudioChunk {
    pub index: usize,
    pub start: u64,
    pub end: u64,
}

#[derive(Deserialize, Serialize)]
pub struct ChunkOutput {
    pub language: String,
    pub backend: String,
    pub segments: Vec<Segment>,
}

#[derive(Deserialize, Serialize)]
struct SavedChunk {
    version: u8,
    key: String,
    chunk: AudioChunk,
    inference_language: String,
    output: ChunkOutput,
}

pub struct CompletedTranscript {
    pub language: String,
    pub backend: String,
    pub segments: Vec<Segment>,
    pub text: String,
}

fn ordinary_file(path: &Path) -> Result<File, String> {
    crate::durable::open_regular_read(path).map_err(|e| format!("Gagal membuka file resume: {e}"))
}

impl PcmAudio {
    pub fn duration_seconds(&self) -> f64 {
        self.samples as f64 / SAMPLE_RATE as f64
    }

    pub fn inspect(
        path: &Path,
        duration: f64,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, String> {
        let mut file = ordinary_file(path)?;
        let size = file
            .metadata()
            .map_err(|e| format!("Gagal membaca ukuran WAV: {e}"))?
            .len();
        let mut header = [0; 12];
        file.read_exact(&mut header)
            .map_err(|e| format!("Header WAV tidak lengkap: {e}"))?;
        if &header[..4] != b"RIFF"
            || &header[8..] != b"WAVE"
            || u32::from_le_bytes(header[4..8].try_into().unwrap()) as u64 + 8 != size
        {
            return Err("WAV tidak lengkap atau bukan RIFF/WAVE PCM yang didukung.".into());
        }
        let mut valid_format = false;
        let mut data = None;
        let mut offset = 12u64;
        while offset + 8 <= size {
            if cancelled() {
                return Err("Job dibatalkan.".into());
            }
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| format!("Gagal membaca WAV: {e}"))?;
            let mut chunk_header = [0; 8];
            file.read_exact(&mut chunk_header)
                .map_err(|e| format!("Chunk WAV tidak lengkap: {e}"))?;
            let length = u32::from_le_bytes(chunk_header[4..].try_into().unwrap()) as u64;
            let end = offset + 8 + length;
            if end > size {
                return Err("Data WAV terpotong.".into());
            }
            match &chunk_header[..4] {
                b"fmt " if length >= 16 => {
                    let mut format = [0; 16];
                    file.read_exact(&mut format)
                        .map_err(|e| format!("Format WAV tidak lengkap: {e}"))?;
                    valid_format = u16::from_le_bytes(format[0..2].try_into().unwrap()) == 1
                        && u16::from_le_bytes(format[2..4].try_into().unwrap()) == 1
                        && u32::from_le_bytes(format[4..8].try_into().unwrap())
                            == SAMPLE_RATE as u32
                        && u32::from_le_bytes(format[8..12].try_into().unwrap())
                            == SAMPLE_RATE as u32 * 2
                        && u16::from_le_bytes(format[12..14].try_into().unwrap()) == 2
                        && u16::from_le_bytes(format[14..16].try_into().unwrap()) == 16;
                }
                b"data" => {
                    if !valid_format || data.is_some() || length < 2 || !length.is_multiple_of(2) {
                        return Err("Format atau data PCM WAV tidak valid.".into());
                    }
                    data = Some((offset + 8, length / 2));
                }
                _ => {}
            }
            offset = end + length % 2;
        }
        let (data_offset, samples) = data.ok_or("WAV tidak memiliki data PCM.")?;
        if !duration.is_finite()
            || duration <= 0.0
            || duration > crate::transcription::MAX_MEDIA_DURATION_SECONDS
            || samples
                > ((duration + crate::transcription::MEDIA_DURATION_TOLERANCE_SECONDS)
                    .min(crate::transcription::MAX_MEDIA_DURATION_SECONDS)
                    * SAMPLE_RATE as f64) as u64
        {
            return Err("Durasi WAV berada di luar batas media.".into());
        }
        Ok(Self {
            path: path.into(),
            data_offset,
            samples,
            digest: String::new(),
        })
    }

    pub fn open(path: &Path, duration: f64, cancelled: impl Fn() -> bool) -> Result<Self, String> {
        let mut audio = Self::inspect(path, duration, &cancelled)?;
        let mut file = ordinary_file(path)?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            if cancelled() {
                return Err("Job dibatalkan.".into());
            }
            let read = file
                .read(&mut buffer)
                .map_err(|e| format!("Gagal membaca fingerprint audio: {e}"))?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
        audio.digest = format!("{:x}", hash.finalize());
        Ok(audio)
    }

    pub(crate) fn matches_samples(
        &self,
        other: &Self,
        cancelled: impl Fn() -> bool,
    ) -> Result<bool, String> {
        if self.samples != other.samples {
            return Ok(false);
        }
        let mut left = ordinary_file(&self.path)?;
        let mut right = ordinary_file(&other.path)?;
        left.seek(SeekFrom::Start(self.data_offset))
            .and_then(|_| right.seek(SeekFrom::Start(other.data_offset)))
            .map_err(|e| format!("Gagal menemukan data PCM: {e}"))?;
        let mut left_buffer = [0; 64 * 1024];
        let mut right_buffer = [0; 64 * 1024];
        let mut remaining = self.samples * 2;
        while remaining > 0 {
            if cancelled() {
                return Err("Job dibatalkan.".into());
            }
            let len = remaining.min(left_buffer.len() as u64) as usize;
            left.read_exact(&mut left_buffer[..len])
                .and_then(|()| right.read_exact(&mut right_buffer[..len]))
                .map_err(|e| format!("Gagal membandingkan sampel PCM: {e}"))?;
            if left_buffer[..len] != right_buffer[..len] {
                return Ok(false);
            }
            remaining -= len as u64;
        }
        Ok(true)
    }

    pub fn plan(&self, cancelled: impl Fn() -> bool) -> Result<Vec<AudioChunk>, String> {
        let mut file = ordinary_file(&self.path)?;
        let mut chunks = Vec::new();
        let mut start = 0;
        while start < self.samples {
            if cancelled() {
                return Err("Job dibatalkan.".into());
            }
            // Absorb a tiny tail; no chunk exceeds 301 seconds.
            let target = if self.samples - start <= MAX_CHUNK_SAMPLES + SAMPLE_RATE {
                self.samples
            } else {
                start + MAX_CHUNK_SAMPLES
            };
            let mut end = target;
            if target < self.samples {
                // Prefer a quiet 200 ms window in the last 10 seconds. With no
                // silence, use the hard boundary; never invent missing audio.
                let scan_start = target - 10 * SAMPLE_RATE;
                file.seek(SeekFrom::Start(self.data_offset + scan_start * 2))
                    .map_err(|e| format!("Gagal mencari jeda audio: {e}"))?;
                let mut bytes = vec![0; (10 * SAMPLE_RATE * 2) as usize];
                file.read_exact(&mut bytes)
                    .map_err(|e| format!("Gagal membaca jeda audio: {e}"))?;
                let (samples, _) = bytes.as_chunks::<2>();
                let values = samples
                    .iter()
                    .map(|&sample| i16::from_le_bytes(sample) as i64)
                    .collect::<Vec<_>>();
                let window = (SAMPLE_RATE / 5) as usize;
                let mut energy = values[..window].iter().map(|v| v * v).sum::<i64>();
                for index in 0..=values.len() - window {
                    if energy <= 200 * 200 * window as i64 {
                        end = scan_start + index as u64 + window as u64 / 2;
                    }
                    if index + window < values.len() {
                        energy += values[index + window].pow(2) - values[index].pow(2);
                    }
                }
            }
            chunks.push(AudioChunk {
                index: chunks.len(),
                start,
                end,
            });
            start = end;
        }
        Ok(chunks)
    }

    fn write_chunk(&self, chunk: &AudioChunk, path: &Path) -> Result<(), String> {
        let mut input = ordinary_file(&self.path)?;
        input
            .seek(SeekFrom::Start(self.data_offset + chunk.start * 2))
            .map_err(|e| format!("Gagal membaca potongan audio: {e}"))?;
        let samples = chunk.end - chunk.start;
        let padded_samples = samples.max(SAMPLE_RATE);
        let mut bytes = Vec::with_capacity((padded_samples * 2 + 44) as usize);
        write_wav_header(&mut bytes, padded_samples * 2)?;
        let read = input
            .take(samples * 2)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("Gagal membaca potongan audio: {e}"))?;
        if read as u64 != samples * 2 {
            return Err("Audio berubah atau terpotong selama transkripsi.".into());
        }
        bytes.resize((padded_samples * 2 + 44) as usize, 0);
        atomic_write(path, &bytes)
    }
}

pub(crate) fn write_wav_header(writer: &mut impl Write, bytes: u64) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        writer.write_all(b"RIFF")?;
        writer.write_all(&((bytes + 36) as u32).to_le_bytes())?;
        writer.write_all(b"WAVEfmt ")?;
        writer.write_all(&16u32.to_le_bytes())?;
        writer.write_all(&1u16.to_le_bytes())?;
        writer.write_all(&1u16.to_le_bytes())?;
        writer.write_all(&(SAMPLE_RATE as u32).to_le_bytes())?;
        writer.write_all(&(SAMPLE_RATE as u32 * 2).to_le_bytes())?;
        writer.write_all(&2u16.to_le_bytes())?;
        writer.write_all(&16u16.to_le_bytes())?;
        writer.write_all(b"data")?;
        writer.write_all(&(bytes as u32).to_le_bytes())
    };
    let mut write = write;
    write().map_err(|e| format!("Gagal membuat header potongan WAV: {e}"))
}

fn owned_directory(path: &Path) -> Result<(), String> {
    match fs::create_dir(path) {
        Ok(()) => {
            crate::durable::sync_parent(path).map_err(|e| format!("Gagal flush folder resume: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)
                .map_err(|e| format!("Gagal memvalidasi folder resume: {e}"))?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                crate::durable::sync_parent(path)
                    .map_err(|e| format!("Gagal flush folder resume: {e}"))
            } else {
                Err("Folder resume bukan direktori biasa.".into())
            }
        }
        Err(e) => Err(format!("Gagal membuat folder resume: {e}")),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write_with(path, |file| file.write_all(bytes))
}

pub(crate) fn atomic_write_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<(), String> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| format!("Gagal membuat checkpoint sementara: {e}"))?;
        write(&mut file)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("Gagal menyimpan checkpoint: {e}"))?;
        drop(file);
        crate::durable::publish(&temporary, path)
            .map_err(|e| format!("Gagal mengaktifkan checkpoint: {e}"))
    })();
    if result.is_err() {
        if let Err(error) = fs::remove_file(&temporary) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("WhisperTube checkpoint cleanup warning: {error}");
            }
        }
    }
    result
}

fn timestamp_ms(value: &str) -> Result<u64, String> {
    let parts = value.split([':', ',', '.']).collect::<Vec<_>>();
    if parts.len() != 4
        || parts
            .iter()
            .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("Timestamp checkpoint tidak valid.".into());
    }
    let numbers = parts
        .iter()
        .map(|s| s.parse::<u64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "Timestamp checkpoint di luar batas.".to_string())?;
    if numbers[0] > 24
        || numbers[1] >= 60
        || numbers[2] >= 60
        || numbers[3] >= 1000
        || parts[3].len() != 3
    {
        return Err("Timestamp checkpoint di luar batas.".into());
    }
    Ok(((numbers[0] * 60 + numbers[1]) * 60 + numbers[2]) * 1000 + numbers[3])
}

fn timestamp(value: u64, separator: char) -> String {
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        value / 3_600_000,
        value / 60_000 % 60,
        value / 1000 % 60,
        value % 1000
    )
}

fn validate_output(output: &ChunkOutput, chunk: &AudioChunk) -> Result<(), String> {
    if output.language.is_empty()
        || output.language.len() > 16
        || !output
            .language
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'-')
        || !matches!(output.backend.as_str(), "cpu" | "cuda" | "metal" | "vulkan")
        || output.segments.len() > MAX_TRANSCRIPT_SEGMENTS.min(10_000)
    {
        return Err("Metadata hasil checkpoint tidak valid.".into());
    }
    let duration_ms = (chunk.end - chunk.start).max(SAMPLE_RATE) * 1000 / SAMPLE_RATE;
    let mut previous_start = 0;
    let mut text_bytes = 0usize;
    for segment in &output.segments {
        let start = timestamp_ms(&segment.from)?;
        let end = timestamp_ms(&segment.to)?;
        if start < previous_start || end <= start || end > duration_ms + 1000 {
            return Err("Rentang timestamp checkpoint tidak valid.".into());
        }
        previous_start = start;
        text_bytes = text_bytes.saturating_add(segment.text.len() + 1);
        if text_bytes > MAX_TRANSCRIPT_TEXT_BYTES {
            return Err("Teks checkpoint terlalu besar.".into());
        }
    }
    Ok(())
}

fn normalize_engine_output(output: &mut ChunkOutput, chunk: &AudioChunk) -> Result<(), String> {
    let duration_ms = (chunk.end - chunk.start) * 1000 / SAMPLE_RATE;
    let decoder_duration_ms = duration_ms.max(1000);
    let mut previous_start = 0;
    // Native Whisper can emit text at a single timestamp (including chunk edges).
    // Keep boundary points in real audio, but drop segments entirely in padding.
    let mut segments = Vec::with_capacity(output.segments.len());
    for mut segment in std::mem::take(&mut output.segments) {
        let start = timestamp_ms(&segment.from)?;
        let end = timestamp_ms(&segment.to)?;
        if start < previous_start || end < start {
            return Err("Rentang timestamp checkpoint tidak valid.".into());
        }
        previous_start = start;
        if duration_ms > 0 && start == end && start <= duration_ms {
            let bounded_start = start.min(duration_ms - 1);
            segment.from = timestamp(bounded_start, ',');
            segment.to = timestamp(bounded_start + 1, ',');
        } else if (start >= duration_ms && end <= decoder_duration_ms)
            || (start == duration_ms && end <= decoder_duration_ms + 1000)
        {
            continue;
        }
        segments.push(segment);
    }
    output.segments = segments;
    if let Some(last) = output.segments.last_mut() {
        let start = timestamp_ms(&last.from)?;
        let end = timestamp_ms(&last.to)?;
        // Only repair the final decoder endpoint when its segment starts in
        // real audio and fits one native decoding window. Do not normalize
        // persisted checkpoints, earlier outliers, reversed or unordered ranges.
        // Clipping before saving preserves the text and makes resume validate
        // the same bounded timestamps that will appear in the merged exports.
        if start < duration_ms && end > duration_ms && end - start <= WHISPER_DECODE_WINDOW_MS {
            eprintln!(
                "WhisperTube: timestamp akhir bagian {} dibatasi dari {end} ms ke {duration_ms} ms sesuai durasi audio.",
                chunk.index + 1
            );
            last.to = timestamp(duration_ms, ',');
        }
    }
    validate_output(output, chunk)
}

fn checkpoint_key(
    audio: &PcmAudio,
    request: &TranscriptRequest,
    version: &str,
    source: &str,
) -> Result<String, String> {
    let mut identity = serde_json::to_vec(&(
        CHECKPOINT_VERSION,
        version,
        &audio.digest,
        audio.samples,
        source,
        request.duration.to_bits(),
        crate::models::model_spec(&request.model_id)?.sha256,
        &request.language,
        &request.backend,
        &request.compute_device_id,
        CHUNK_SECONDS,
    ))
    .map_err(|e| format!("Gagal membuat identitas checkpoint: {e}"))?;
    if crate::qwen::is_qwen(&request.model_id) {
        identity.extend_from_slice(b"qwen/transcribe-0.4.1/quiet-20s/ctx2048/v1");
        if request.language == "auto" {
            // Old Qwen Auto checkpoints forced one language into later audio.
            identity.extend_from_slice(b"/auto-per-section/v2");
        }
    }
    Ok(format!("{:x}", Sha256::digest(identity)))
}

fn read_saved_chunk(
    directory: &Path,
    key: &str,
    chunk: &AudioChunk,
    inference_language: &str,
) -> Result<Option<SavedChunk>, String> {
    let path = directory.join(format!("{:04}.json", chunk.index));
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Gagal membaca checkpoint: {e}")),
        Ok(metadata) if metadata.len() > MAX_CHECKPOINT_BYTES => {
            eprintln!(
                "WhisperTube: checkpoint bagian {} terlalu besar; bagian ini akan diproses ulang.",
                chunk.index + 1
            );
            return Ok(None);
        }
        Ok(_) => {}
    }
    let mut bytes = Vec::new();
    ordinary_file(&path)?
        .take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Gagal membaca checkpoint: {e}"))?;
    let decoded = serde_json::from_slice::<SavedChunk>(&bytes)
        .ok()
        .filter(|saved| {
            bytes.len() as u64 <= MAX_CHECKPOINT_BYTES
                && saved.version == CHECKPOINT_VERSION
                && saved.key == key
                && &saved.chunk == chunk
                && saved.inference_language == inference_language
                && validate_output(&saved.output, chunk).is_ok()
        });
    if decoded.is_none() {
        eprintln!(
            "WhisperTube: checkpoint bagian {} tidak valid; bagian ini akan diproses ulang.",
            chunk.index + 1
        );
    }
    Ok(decoded)
}

pub(crate) struct CheckpointRequest<'a> {
    pub request: &'a TranscriptRequest,
    pub verified_legacy_source: Option<&'a str>,
    pub inference_model_bytes: Option<u64>,
}

/// The callback runs only missing/invalid chunks. It must return only after the
/// native child exits successfully and its complete JSON has been decoded.
pub(crate) fn transcribe_with_budget<F, C, P>(
    audio: &PcmAudio,
    job_dir: &Path,
    checkpoint: CheckpointRequest<'_>,
    mut run: F,
    cancelled: C,
    mut progress: P,
    check_growth: impl Fn(u64) -> Result<(), String>,
) -> Result<CompletedTranscript, String>
where
    F: FnMut(&Path, &Path, &str, (f64, f64)) -> Result<ChunkOutput, String>,
    C: Fn() -> bool,
    P: FnMut(f64, bool),
{
    let request = checkpoint.request;
    let chunks = audio.plan(&cancelled)?;
    let key = checkpoint_key(audio, request, env!("CARGO_PKG_VERSION"), &request.url)?;
    let root = job_dir.join(".checkpoints");
    owned_directory(&root)?;
    let directory = root.join(&key);
    owned_directory(&directory)?;
    let mut legacy_dirs = Vec::new();
    if let Some(source) = checkpoint.verified_legacy_source {
        // These releases used metadata-based local URLs with this checkpoint
        // format. Read them only for the WAV that passed PCM verification.
        for version in ["0.2.5", "0.2.4", "0.2.3", "0.2.2", "0.2.1"] {
            let legacy_key = checkpoint_key(audio, request, version, source)?;
            let legacy_dir = root.join(&legacy_key);
            if crate::durable::require_plain_directory(&legacy_dir).is_ok() {
                legacy_dirs.push((legacy_dir, legacy_key));
            }
        }
    }
    let chunk_audio = directory.join("current.wav");
    let prefix = directory.join("current");
    let mut segments = Vec::new();
    let mut text_bytes = 0usize;
    let mut detected_language = None;
    let mut backends = std::collections::BTreeSet::new();
    for chunk in chunks {
        if cancelled() {
            return Err("Job dibatalkan.".into());
        }
        let inference_language =
            if request.language == "auto" && !crate::qwen::is_qwen(&request.model_id) {
                detected_language.as_deref().unwrap_or("auto")
            } else {
                &request.language
            };
        let path = directory.join(format!("{:04}.json", chunk.index));
        let mut saved = read_saved_chunk(&directory, &key, &chunk, inference_language)?;
        if saved.is_none() {
            for (legacy_dir, legacy_key) in &legacy_dirs {
                match read_saved_chunk(legacy_dir, legacy_key, &chunk, inference_language) {
                    Ok(Some(legacy_chunk)) => {
                        saved = Some(legacy_chunk);
                        break;
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("WhisperTube legacy checkpoint skipped: {error}"),
                }
            }
        }
        let start_percent = chunk.start as f64 / audio.samples as f64 * 100.0;
        let end_percent = chunk.end as f64 / audio.samples as f64 * 100.0;
        let reused = saved.is_some();
        let output = if let Some(saved) = saved {
            saved.output
        } else {
            progress(start_percent, false);
            // An interrupted attempt can leave a scratch WAV and engine outputs.
            // Reclaim their space before budgeting the full padded staging WAV.
            clear_chunk_scratch(&prefix)?;
            let chunk_bytes = (chunk.end - chunk.start).max(SAMPLE_RATE) * 2 + 44;
            if let Some(model_bytes) = checkpoint.inference_model_bytes {
                let required = chunk_bytes
                    .saturating_mul(2)
                    .saturating_add(model_bytes)
                    .saturating_add(512 * 1024 * 1024);
                crate::resources::require_memory(required, "inference potongan transkripsi")?;
            }
            check_growth(chunk_bytes)?;
            audio.write_chunk(&chunk, &chunk_audio)?;
            let mut output = run(
                &chunk_audio,
                &prefix,
                inference_language,
                (start_percent, end_percent),
            )?;
            normalize_engine_output(&mut output, &chunk)?;
            // The source WAV and prior checkpoints are sufficient for resume.
            // Reclaim scratch space before allocating the durable checkpoint.
            clear_chunk_scratch(&prefix)?;
            let saved = SavedChunk {
                version: CHECKPOINT_VERSION,
                key: key.clone(),
                chunk: chunk.clone(),
                inference_language: inference_language.into(),
                output,
            };
            let bytes = serde_json::to_vec(&saved)
                .map_err(|e| format!("Gagal serialize checkpoint: {e}"))?;
            if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
                return Err("Checkpoint terlalu besar.".into());
            }
            check_growth(bytes.len() as u64)?;
            atomic_write(&path, &bytes)?;
            // Rename in the parent job directory renews its retention age.
            // Writes inside the nested checkpoint directory alone do not.
            check_growth(b"checkpoint".len() as u64)?;
            atomic_write(&job_dir.join(".in-progress"), b"checkpoint")?;
            saved.output
        };
        progress(end_percent, reused);
        if detected_language.is_none()
            && !output.language.is_empty()
            && output.language != "unknown"
            && output
                .segments
                .iter()
                .any(|segment| !segment.text.trim().is_empty())
        {
            detected_language = Some(output.language.clone());
        }
        backends.insert(output.backend);
        let offset_ms = chunk.start * 1000 / SAMPLE_RATE;
        let end_ms = chunk.end * 1000 / SAMPLE_RATE;
        for mut segment in output.segments {
            let start = (timestamp_ms(&segment.from)? + offset_ms).min(end_ms);
            let end = (timestamp_ms(&segment.to)? + offset_ms).min(end_ms);
            if start >= end {
                continue;
            }
            segment.from = timestamp(start, ',');
            segment.to = timestamp(end, ',');
            text_bytes = text_bytes.saturating_add(segment.text.len() + 1);
            if text_bytes > MAX_TRANSCRIPT_TEXT_BYTES || segments.len() >= MAX_TRANSCRIPT_SEGMENTS {
                return Err("Hasil gabungan transkripsi melebihi batas ukuran aman.".into());
            }
            segments.push(segment);
        }
    }
    let text = segments
        .iter()
        .map(|s: &Segment| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(CompletedTranscript {
        language: detected_language.unwrap_or_else(|| "unknown".into()),
        backend: backends.into_iter().collect::<Vec<_>>().join("+"),
        segments,
        text,
    })
}

fn clear_chunk_scratch(prefix: &Path) -> Result<(), String> {
    for extension in ["json", "txt", "srt", "vtt", "wav"] {
        match fs::remove_file(prefix.with_extension(extension)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "Gagal membersihkan file sementara potongan ({extension}): {e}"
                ))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn transcribe<F, C, P>(
    audio: &PcmAudio,
    job_dir: &Path,
    request: &TranscriptRequest,
    run: F,
    cancelled: C,
    progress: P,
) -> Result<CompletedTranscript, String>
where
    F: FnMut(&Path, &Path, &str, (f64, f64)) -> Result<ChunkOutput, String>,
    C: Fn() -> bool,
    P: FnMut(f64, bool),
{
    transcribe_with_budget(
        audio,
        job_dir,
        CheckpointRequest {
            request,
            verified_legacy_source: None,
            inference_model_bytes: None,
        },
        run,
        cancelled,
        progress,
        |_| Ok(()),
    )
}

pub(crate) fn measure_transcript_output(
    write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
) -> Result<u64, String> {
    struct Counter(u64);
    impl Write for Counter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let next = self.0.saturating_add(data.len() as u64);
            if next > MAX_TRANSCRIPT_RESULT_BYTES {
                return Err(std::io::Error::other(
                    "Hasil transcript melebihi batas ukuran aman.",
                ));
            }
            self.0 = next;
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter(0);
    write(&mut counter).map_err(|e| format!("Gagal menyiapkan keluaran transkrip: {e}"))?;
    Ok(counter.0)
}

fn write_subtitles(
    output: &mut dyn Write,
    segments: &[Segment],
    web_vtt: bool,
) -> std::io::Result<()> {
    if web_vtt {
        writeln!(output, "WEBVTT\n")?;
    }
    let mut cue_number = 0;
    for segment in segments {
        // Empty lines delimit cues, including those originating as CRLF or CR.
        let mut lines = segment
            .text
            .split(['\r', '\n'])
            .filter(|line| !line.trim().is_empty())
            .peekable();
        if lines.peek().is_none() {
            continue;
        }
        if web_vtt {
            writeln!(
                output,
                "{} --> {}",
                segment.from.replace(',', "."),
                segment.to.replace(',', ".")
            )?;
        } else {
            cue_number += 1;
            writeln!(output, "{cue_number}\n{} --> {}", segment.from, segment.to)?;
        }
        for line in lines {
            let text = if web_vtt {
                line.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            } else {
                // SubRip players may interpret HTML-like tags without decoding HTML entities.
                line.replace('<', "<\u{200B}").replace("-->", "-\u{200B}->")
            };
            writeln!(output, "{text}")?;
        }
        writeln!(output)?;
    }
    Ok(())
}

pub(crate) fn write_exports_with_budget(
    prefix: &Path,
    text: &str,
    segments: &[Segment],
    check_growth: impl Fn(u64) -> Result<(), String>,
) -> Result<(), String> {
    let txt_bytes = measure_transcript_output(|out| out.write_all(text.as_bytes()))?;
    let srt_bytes = measure_transcript_output(|out| write_subtitles(out, segments, false))?;
    let vtt_bytes = measure_transcript_output(|out| write_subtitles(out, segments, true))?;

    check_growth(txt_bytes)?;
    atomic_write(&prefix.with_extension("txt"), text.as_bytes())?;
    for (extension, bytes, web_vtt) in [("srt", srt_bytes, false), ("vtt", vtt_bytes, true)] {
        check_growth(bytes)?;
        atomic_write_with(&prefix.with_extension(extension), |file| {
            let mut out = std::io::BufWriter::new(file);
            write_subtitles(&mut out, segments, web_vtt)?;
            out.flush()
        })?;
    }
    Ok(())
}

#[cfg(test)]
fn write_exports(prefix: &Path, result: &CompletedTranscript) -> Result<(), String> {
    write_exports_with_budget(prefix, &result.text, &result.segments, |_| Ok(()))
}

/// Remove temporary PCM without discarding checkpoint text used for recovery.
pub fn cleanup_audio(job_dir: &Path) -> Result<(), String> {
    let root = job_dir.join(".checkpoints");
    match fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Gagal memeriksa audio checkpoint: {e}")),
        Ok(meta) if !meta.is_dir() || crate::durable::is_link(&meta) => {
            return Err("Folder checkpoint bukan direktori biasa.".into())
        }
        Ok(_) => {}
    }
    for entry in fs::read_dir(root).map_err(|e| format!("Gagal membaca checkpoint: {e}"))? {
        let entry = entry.map_err(|e| format!("Gagal membaca checkpoint: {e}"))?;
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("Gagal memeriksa checkpoint: {e}"))?;
        if crate::durable::is_link(&metadata) {
            return Err("Checkpoint berisi symbolic link.".into());
        }
        if metadata.is_dir() {
            let audio = entry.path().join("current.wav");
            match fs::remove_file(&audio) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Gagal menghapus audio checkpoint: {e}")),
            }
            crate::durable::sync_parent(&audio)
                .map_err(|e| format!("Gagal menyinkronkan penghapusan audio checkpoint: {e}"))?;
        }
    }
    Ok(())
}

pub fn cleanup(job_dir: &Path) -> Result<(), String> {
    let directory = job_dir.join(".checkpoints");
    match fs::symlink_metadata(&directory) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Gagal membaca checkpoint: {e}")),
        Ok(meta) if meta.is_dir() && !crate::durable::is_link(&meta) => {
            fs::remove_dir_all(directory).map_err(|e| format!("Gagal membersihkan checkpoint: {e}"))
        }
        Ok(_) => Err("Folder checkpoint bukan direktori biasa.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn subtitle_writers_keep_literal_markup_and_line_breaks_inside_the_cue() {
        let mut data = output("<b> & -->\r\n\r\nsecond\rthird");
        data.segments.push(Segment {
            from: "00:00:02,000".into(),
            to: "00:00:03,000".into(),
            text: "next cue".into(),
        });
        for (web_vtt, literal_text) in [
            (true, "&lt;b&gt; &amp; --&gt;"),
            (false, "<\u{200B}b> & -\u{200B}->"),
        ] {
            let mut encoded = Vec::new();
            write_subtitles(&mut encoded, &data.segments, web_vtt).unwrap();
            let encoded = String::from_utf8(encoded).unwrap();
            assert!(encoded.contains(&format!("\n{literal_text}\nsecond\nthird\n\n")));
            assert!(encoded.ends_with("\nnext cue\n\n"));
            assert_eq!(encoded.matches(" --> ").count(), 2);
        }
    }

    #[test]
    fn native_whisper_point_segment_between_timed_segments_is_preserved() {
        let mut output = ChunkOutput {
            language: "id".into(),
            backend: "cpu".into(),
            segments: vec![
                Segment {
                    from: "00:01:00,000".into(),
                    to: "00:01:01,980".into(),
                    text: "before".into(),
                },
                Segment {
                    from: "00:01:01,980".into(),
                    to: "00:01:01,980".into(),
                    text: "point".into(),
                },
                Segment {
                    from: "00:01:03,980".into(),
                    to: "00:01:04,220".into(),
                    text: "after".into(),
                },
            ],
        };
        let chunk = AudioChunk {
            index: 1,
            start: SAMPLE_RATE * 300,
            end: SAMPLE_RATE * 600,
        };
        normalize_engine_output(&mut output, &chunk).unwrap();
        assert_eq!(output.segments.len(), 3);
        assert_eq!(output.segments[1].text, "point");
        assert_eq!(output.segments[1].to, "00:01:01,981");
        assert_eq!(output.segments[0].to, "00:01:01,980");
        assert_eq!(output.segments[2].from, "00:01:03,980");
    }

    #[test]
    fn boundary_point_after_padding_is_preserved_without_reversing_timestamps() {
        let chunk = AudioChunk {
            index: 0,
            start: 0,
            end: 2 * SAMPLE_RATE,
        };
        let mut output = output("real");
        output.segments.extend([
            Segment {
                from: "00:00:02,000".into(),
                to: "00:00:02,200".into(),
                text: "outside chunk".into(),
            },
            Segment {
                from: "00:00:02,000".into(),
                to: "00:00:02,000".into(),
                text: "boundary point".into(),
            },
        ]);
        normalize_engine_output(&mut output, &chunk).unwrap();
        assert_eq!(output.segments.len(), 2);
        assert_eq!(output.segments[1].text, "boundary point");
        assert_eq!(output.segments[1].from, "00:00:01,999");
        assert_eq!(output.segments[1].to, "00:00:02,000");
    }

    #[test]
    fn point_inside_decoder_padding_does_not_lose_valid_output() {
        let chunk = AudioChunk {
            index: 0,
            start: 0,
            end: SAMPLE_RATE / 2,
        };
        let mut output = output("real");
        output.segments.push(Segment {
            from: "00:00:00,600".into(),
            to: "00:00:00,600".into(),
            text: "inside padding".into(),
        });
        normalize_engine_output(&mut output, &chunk).unwrap();
        assert_eq!(output.segments.len(), 1);
        assert_eq!(output.segments[0].text, "real");
    }

    #[test]
    fn native_point_timestamps_preserve_text_through_checkpoint_and_resume() {
        let fixture = Fixture::new(1);
        let audio = fixture.audio();
        let result = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                Ok(ChunkOutput {
                    language: "en".into(),
                    backend: "cpu".into(),
                    segments: ["00:00:00,000", "00:00:00,500", "00:00:01,000"]
                        .into_iter()
                        .map(|time| Segment {
                            from: time.into(),
                            to: time.into(),
                            text: "must not disappear".into(),
                        })
                        .collect(),
                })
            },
            || false,
            |_, _| {},
        );
        let result = result.unwrap();
        assert_eq!(result.segments.len(), 3);
        assert_eq!(
            result.text,
            "must not disappear\nmust not disappear\nmust not disappear"
        );
        assert_eq!(result.segments[0].to, "00:00:00,001");
        assert_eq!(result.segments[2].from, "00:00:00,999");
        let resumed = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| panic!("valid checkpoint must be reused"),
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(resumed.text, result.text);
    }

    struct Fixture {
        root: PathBuf,
        wav: PathBuf,
        request: TranscriptRequest,
    }
    impl Fixture {
        fn new(seconds: u64) -> Self {
            let root = std::env::temp_dir()
                .join(format!("whispertube-checkpoint-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            fs::write(root.join(".in-progress"), b"").unwrap();
            let wav = root.join("audio.wav");
            let mut file = File::create(&wav).unwrap();
            write_wav_header(&mut file, seconds * SAMPLE_RATE * 2).unwrap();
            file.set_len(seconds * SAMPLE_RATE * 2 + 44).unwrap();
            Self {
                root,
                wav,
                request: TranscriptRequest {
                    url: "https://www.youtube.com/watch?v=resume-test".into(),
                    title: "Fixture".into(),
                    channel: "Tests".into(),
                    duration: seconds as f64,
                    cookies_path: None,
                    backend: "cpu".into(),
                    compute_device_id: None,
                    language: "id".into(),
                    model_id: "base".into(),
                    keep_audio: false,
                },
            }
        }
        fn audio(&self) -> PcmAudio {
            PcmAudio::open(&self.wav, self.request.duration, || false).unwrap()
        }
        fn checkpoint_directory(&self) -> PathBuf {
            fs::read_dir(self.root.join(".checkpoints"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }
    fn output(text: &str) -> ChunkOutput {
        ChunkOutput {
            language: "id".into(),
            backend: "cpu".into(),
            segments: vec![Segment {
                from: "00:00:00,000".into(),
                to: "00:00:01,000".into(),
                text: text.into(),
            }],
        }
    }

    #[test]
    fn verified_legacy_source_reuses_a_released_checkpoint_with_matching_settings() {
        let mut fixture = Fixture::new(1);
        let old_source = "file:///recording.wav?size=32044&modified=101&identity=ab-cd-0-10-1";
        fixture.request.url = format!(
            "file:///recording.wav?size=32044&modified=101&identity={}",
            "a".repeat(64)
        );
        let audio = fixture.audio();
        let old_identity = serde_json::to_vec(&(
            1u8,
            "0.2.4",
            &audio.digest,
            audio.samples,
            old_source,
            fixture.request.duration.to_bits(),
            crate::models::model_spec("base").unwrap().sha256,
            "id",
            "cpu",
            Option::<String>::None,
            CHUNK_SECONDS,
        ))
        .unwrap();
        let key = format!("{:x}", Sha256::digest(old_identity));
        let legacy_dir = fixture.root.join(".checkpoints").join(&key);
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("0000.json"),
            serde_json::to_vec(&SavedChunk {
                version: 1,
                key,
                chunk: audio.plan(|| false).unwrap().remove(0),
                inference_language: "id".into(),
                output: output("legacy transcript"),
            })
            .unwrap(),
        )
        .unwrap();
        let run = |request: &TranscriptRequest, legacy_source| {
            transcribe_with_budget(
                &audio,
                &fixture.root,
                CheckpointRequest {
                    request,
                    verified_legacy_source: legacy_source,
                    inference_model_bytes: None,
                },
                |_, _, _, _| Err("inference required".into()),
                || false,
                |_, _| {},
                |_| Ok(()),
            )
        };
        assert!(run(&fixture.request, None).is_err());
        let mut changed = fixture.request.clone();
        changed.language = "en".into();
        assert!(run(&changed, Some(old_source)).is_err());
        let resumed = run(&fixture.request, Some(old_source)).unwrap();
        assert_eq!(resumed.text, "legacy transcript");
    }

    #[test]
    fn completed_chunks_survive_failure_and_restart_without_repeating_work() {
        let fixture = Fixture::new(620);
        let audio = fixture.audio();
        let mut calls = 0;
        let failed = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, prefix, _, _| {
                calls += 1;
                if calls == 2 {
                    fs::write(prefix.with_extension("json"), b"partial output").unwrap();
                    Err("RAM tidak cukup".into())
                } else {
                    Ok(output("pertama"))
                }
            },
            || false,
            |_, _| {},
        );
        assert!(failed.is_err());
        assert_eq!(calls, 2);
        assert!(fixture.checkpoint_directory().join("0000.json").exists());
        assert!(!fixture.checkpoint_directory().join("0001.json").exists());
        assert!(fixture.checkpoint_directory().join("current.wav").exists());
        // The cache is at quota after the failed attempt. Reclaiming scratch
        // must make room for the replacement without deleting the first checkpoint.
        let limit = crate::history::storage_tree_bytes(&fixture.root).unwrap();
        let budget =
            crate::history::JobStorageBudget::new(&fixture.root, &fixture.root, limit).unwrap();
        drop(audio); // Retry reconstructs everything from disk, not retained state.
        let audio = fixture.audio();
        let mut resumed_calls = 0;
        let mut reused = 0;
        let resumed = transcribe_with_budget(
            &audio,
            &fixture.root,
            CheckpointRequest {
                request: &fixture.request,
                verified_legacy_source: None,
                inference_model_bytes: None,
            },
            |chunk, prefix, _, _| {
                assert!(!prefix.with_extension("json").exists());
                assert!(PcmAudio::open(chunk, 301.0, || false).is_ok());
                resumed_calls += 1;
                Ok(output("lanjutan"))
            },
            || false,
            |_, saved| {
                reused += usize::from(saved);
            },
            |bytes| budget.check_growth(bytes),
        )
        .unwrap();
        assert_eq!(resumed_calls, 2);
        assert_eq!(reused, 1);
        assert_eq!(resumed.segments.len(), 3);
        assert_eq!(resumed.text, "pertama\nlanjutan\nlanjutan");
        assert_eq!(resumed.segments[1].from, "00:04:59,900");
        assert_eq!(resumed.segments[2].from, "00:09:59,800");
        write_exports(&fixture.root.join("transcript"), &resumed).unwrap();
        let srt = fs::read_to_string(fixture.root.join("transcript.srt")).unwrap();
        let vtt = fs::read_to_string(fixture.root.join("transcript.vtt")).unwrap();
        assert!(srt.contains("2\n00:04:59,900 --> 00:05:00,900"));
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:04:59.900 --> 00:05:00.900"));
        // Finalization retry never invokes the engine again.
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| panic!("committed chunks must be reused"),
            || false,
            |_, _| {},
        )
        .unwrap();
        cleanup(&fixture.root).unwrap();
        assert!(!fixture.root.join(".checkpoints").exists());
    }

    #[test]
    fn cancellation_preserves_completed_chunk_and_retry_continues() {
        let fixture = Fixture::new(620);
        let audio = fixture.audio();
        let cancelled = Cell::new(false);
        let mut calls = 0;
        assert!(transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("saved"))
            },
            || cancelled.get(),
            |percent, _| {
                if percent > 0.0 {
                    cancelled.set(true);
                }
            }
        )
        .is_err());
        assert_eq!(calls, 1);
        let mut calls = 0;
        transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("retry"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(calls, 2);
    }

    #[test]
    fn corrupted_checkpoint_recomputes_only_its_chunk() {
        let fixture = Fixture::new(620);
        let audio = fixture.audio();
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| Ok(output("good")),
            || false,
            |_, _| {},
        )
        .unwrap();
        fs::write(
            fixture.checkpoint_directory().join("0001.json"),
            b"{truncated",
        )
        .unwrap();
        let mut calls = 0;
        let completed = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("repaired"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(completed.text, "good\nrepaired\ngood");
    }

    #[test]
    fn fingerprint_rejects_different_model_language_backend_or_audio() {
        let fixture = Fixture::new(2);
        let audio = fixture.audio();
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| Ok(output("old")),
            || false,
            |_, _| {},
        )
        .unwrap();
        for (model, language, backend) in [
            ("large-v3-turbo-q5_0", "id", "cpu"),
            (crate::qwen::MODEL_ID, "id", "cpu"),
            ("base", "en", "cpu"),
            ("base", "id", "auto"),
        ] {
            let request = TranscriptRequest {
                model_id: model.into(),
                language: language.into(),
                backend: backend.into(),
                ..fixture.request.clone()
            };
            let mut calls = 0;
            transcribe(
                &audio,
                &fixture.root,
                &request,
                |_, _, _, _| {
                    calls += 1;
                    Ok(output("new"))
                },
                || false,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(calls, 1);
        }
        let mut file = OpenOptions::new().write(true).open(&fixture.wav).unwrap();
        file.seek(SeekFrom::Start(44)).unwrap();
        file.write_all(&[1, 0]).unwrap();
        drop(file);
        let mut calls = 0;
        transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("changed audio"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(calls, 1);
    }

    #[test]
    fn qwen_sections_resume_and_export_through_the_shared_pipeline() {
        let mut fixture = Fixture::new(2);
        fixture.request.model_id = crate::qwen::MODEL_ID.into();
        let audio = fixture.audio();
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| Ok(output("Teks Qwen")),
            || false,
            |_, _| {},
        )
        .unwrap();
        let resumed = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| panic!("a completed Qwen section must be reused"),
            || false,
            |_, _| {},
        )
        .unwrap();
        let prefix = fixture.root.join("qwen-export");
        write_exports(&prefix, &resumed).unwrap();
        assert_eq!(
            fs::read_to_string(prefix.with_extension("txt")).unwrap(),
            "Teks Qwen"
        );
        assert!(fs::read_to_string(prefix.with_extension("srt"))
            .unwrap()
            .contains("00:00:00,000 --> 00:00:01,000\nTeks Qwen"));
        assert!(fs::read_to_string(prefix.with_extension("vtt"))
            .unwrap()
            .contains("00:00:00.000 --> 00:00:01.000\nTeks Qwen"));
    }

    #[test]
    fn auto_language_is_carried_across_chunks_and_resume() {
        let mut fixture = Fixture::new(620);
        fixture.request.language = "auto".into();
        let mut languages = Vec::new();
        transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, language, _| {
                languages.push(language.to_string());
                if languages.len() == 2 {
                    Err("interrupted".into())
                } else {
                    Ok(output("saved"))
                }
            },
            || false,
            |_, _| {},
        )
        .err()
        .unwrap();
        assert_eq!(languages, ["auto", "id"]);
        let mut languages = Vec::new();
        transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, language, _| {
                languages.push(language.to_string());
                Ok(output("resumed"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(languages, ["id", "id"]);
    }

    #[test]
    fn silent_chunk_does_not_lock_whisper_auto_language() {
        let mut fixture = Fixture::new(620);
        fixture.request.language = "auto".into();
        let mut languages = Vec::new();
        let result = transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, language, _| {
                languages.push(language.to_string());
                if languages.len() == 1 {
                    let mut silent = output("discarded");
                    silent.language = "en".into();
                    silent.segments.clear();
                    Ok(silent)
                } else {
                    Ok(output("spoken"))
                }
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(languages, ["auto", "auto", "id"]);
        assert_eq!(result.language, "id");
    }

    #[test]
    fn qwen_auto_is_not_locked_to_the_first_language_even_after_resume() {
        let mut fixture = Fixture::new(620);
        fixture.request.language = "auto".into();
        fixture.request.model_id = crate::qwen::MODEL_ID.into();
        let mut languages = Vec::new();
        assert!(transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, language, _| {
                languages.push(language.to_owned());
                if languages.len() == 2 {
                    Err("interrupted".into())
                } else {
                    Ok(output("saved"))
                }
            },
            || false,
            |_, _| {}
        )
        .is_err());
        assert_eq!(languages, ["auto", "auto"]);
        let mut languages = Vec::new();
        transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, language, _| {
                languages.push(language.to_owned());
                Ok(output("resumed"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(languages, ["auto", "auto"]);
    }

    #[test]
    fn plan_covers_audio_once_and_prefers_a_silent_boundary() {
        let fixture = Fixture::new(620);
        let mut file = OpenOptions::new().write(true).open(&fixture.wav).unwrap();
        file.seek(SeekFrom::Start(44 + 290 * SAMPLE_RATE * 2))
            .unwrap();
        let noise = [0xd0, 0x07].repeat((10 * SAMPLE_RATE) as usize); // constant +2000
        file.write_all(&noise).unwrap();
        file.seek(SeekFrom::Start(44 + 295 * SAMPLE_RATE * 2))
            .unwrap();
        file.write_all(&vec![0; (SAMPLE_RATE * 2 / 2) as usize])
            .unwrap(); // 0.5s quiet
        drop(file);
        let audio = fixture.audio();
        let chunks = audio.plan(|| false).unwrap();
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks.last().unwrap().end, audio.samples);
        assert!(chunks[0].end > 295 * SAMPLE_RATE && chunks[0].end < 296 * SAMPLE_RATE);
        for chunk in &chunks {
            assert!(chunk.end > chunk.start && chunk.end - chunk.start <= 301 * SAMPLE_RATE);
        }
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
    }

    #[test]
    fn decoder_tail_overrun_is_clipped_before_checkpoint_and_reused_on_retry() {
        let fixture = Fixture::new(299);
        // Reproduce the observed engine output on a 298.4453125-second chunk.
        let samples = 4_775_125;
        let mut wav = OpenOptions::new().write(true).open(&fixture.wav).unwrap();
        write_wav_header(&mut wav, samples * 2).unwrap();
        wav.set_len(samples * 2 + 44).unwrap();
        drop(wav);
        let audio = fixture.audio();
        let completed = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                Ok(ChunkOutput {
                    language: "en".into(),
                    backend: "cpu".into(),
                    segments: vec![
                        Segment {
                            from: "00:04:55,780".into(),
                            to: "00:04:58,040".into(),
                            text: "before tail".into(),
                        },
                        Segment {
                            from: "00:04:58,040".into(),
                            to: "00:05:28,020".into(),
                            text: "tail".into(),
                        },
                    ],
                })
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(completed.segments.len(), 2);
        assert_eq!(completed.segments[0].to, "00:04:58,040");
        assert_eq!(completed.segments[1].from, "00:04:58,040");
        assert_eq!(completed.segments[1].to, "00:04:58,445");
        assert_eq!(completed.text, "before tail\ntail");
        let saved: SavedChunk = serde_json::from_slice(
            &fs::read(fixture.checkpoint_directory().join("0000.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.output.segments[1].to, "00:04:58,445");
        let resumed = transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| panic!("normalized checkpoint must be reusable"),
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(resumed.text, completed.text);
        assert_eq!(resumed.segments[1].to, "00:04:58,445");
    }

    #[test]
    fn decoder_tail_normalization_does_not_accept_other_invalid_ranges() {
        let chunk = AudioChunk {
            index: 0,
            start: 0,
            end: 300 * SAMPLE_RATE,
        };
        for (from, to) in [
            ("00:04:59,000", "00:05:29,001"), // More than one decoder window.
            ("00:05:01,010", "00:05:29,000"), // Starts outside actual audio.
            ("00:04:59,000", "00:04:58,000"), // Reversed.
            ("00:04:59,000", "00:05:90,000"), // Malformed.
        ] {
            let mut invalid = output("invalid");
            invalid.segments[0].from = from.into();
            invalid.segments[0].to = to.into();
            assert!(
                normalize_engine_output(&mut invalid, &chunk).is_err(),
                "{from} -> {to}"
            );
        }
        let mut out_of_order = output("first");
        out_of_order.segments[0].from = "00:04:59,500".into();
        out_of_order.segments[0].to = "00:04:59,600".into();
        out_of_order.segments.push(Segment {
            from: "00:04:59,000".into(),
            to: "00:05:29,000".into(),
            text: "backwards".into(),
        });
        assert!(normalize_engine_output(&mut out_of_order, &chunk).is_err());
        let mut earlier_outlier = output("earlier outlier");
        earlier_outlier.segments[0].to = "00:05:29,000".into();
        earlier_outlier.segments.push(Segment {
            from: "00:04:59,000".into(),
            to: "00:05:29,000".into(),
            text: "tail".into(),
        });
        assert!(normalize_engine_output(&mut earlier_outlier, &chunk).is_err());
        let mut raw_tail = output("must not repair saved checkpoints");
        raw_tail.segments[0].from = "00:04:59,000".into();
        raw_tail.segments[0].to = "00:05:29,000".into();
        assert!(validate_output(&raw_tail, &chunk).is_err());
        normalize_engine_output(&mut raw_tail, &chunk).unwrap();
        assert_eq!(raw_tail.segments[0].to, "00:05:00,000");
    }

    #[test]
    fn rejects_truncated_wav_and_invalid_output_timestamps() {
        let fixture = Fixture::new(2);
        let mut invalid = output("bad");
        invalid.segments[0].to = "00:00:90,000".into();
        assert!(transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, _, _| Ok(ChunkOutput {
                language: invalid.language.clone(),
                backend: invalid.backend.clone(),
                segments: invalid.segments.clone()
            }),
            || false,
            |_, _| {}
        )
        .is_err());
        assert!(!fixture.checkpoint_directory().join("0000.json").exists());
        File::create(&fixture.wav).unwrap().set_len(50).unwrap();
        assert!(PcmAudio::open(&fixture.wav, 2.0, || false).is_err());
    }

    #[test]
    fn checkpoint_storage_error_is_not_reported_as_success() {
        let fixture = Fixture::new(2);
        fs::write(fixture.root.join(".checkpoints"), b"not a directory").unwrap();
        let mut calls = 0;
        assert!(transcribe(
            &fixture.audio(),
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("wrong"))
            },
            || false,
            |_, _| {}
        )
        .is_err());
        assert_eq!(calls, 0);
    }

    #[test]
    fn oversized_or_forged_checkpoint_is_never_reused() {
        let fixture = Fixture::new(2);
        let audio = fixture.audio();
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| Ok(output("valid")),
            || false,
            |_, _| {},
        )
        .unwrap();
        let path = fixture.checkpoint_directory().join("0000.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["chunk"]["start"] = serde_json::json!(16000);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut calls = 0;
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("recomputed"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(calls, 1);
        File::create(&path)
            .unwrap()
            .set_len(MAX_CHECKPOINT_BYTES + 1)
            .unwrap();
        let mut calls = 0;
        transcribe(
            &audio,
            &fixture.root,
            &fixture.request,
            |_, _, _, _| {
                calls += 1;
                Ok(output("recomputed again"))
            },
            || false,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(calls, 1);
    }
}
