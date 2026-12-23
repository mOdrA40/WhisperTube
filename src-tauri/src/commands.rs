use tauri::{AppHandle, State};

use crate::{
    accelerators, completion_notifications, history, job_cache, models, sources,
    state::{AppState, JobGuard, OperationGuard},
    system, transcription,
    types::{
        ErrorPayload, HistoryDeleteOutcome, HistoryPageResult, ModelInfo, SystemStatus,
        TranscriptRequest, TranscriptResult, VideoMetadata,
    },
    user_data,
};

type CommandResult<T> = Result<T, ErrorPayload>;

// Keep the reservation inside the blocking worker even if its awaiting IPC
// future is dropped. A cancel during preflight must prevent the transfer.
async fn run_preflight(
    operation: OperationGuard,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    preflight: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<OperationGuard, String> {
    tokio::task::spawn_blocking(move || {
        crate::io_cancel::check(&cancelled)?;
        let result = preflight();
        crate::io_cancel::check(&cancelled)?;
        result?;
        Ok(operation)
    })
    .await
    .map_err(|error| format!("Pemeriksaan awal operasi gagal dijalankan: {error}"))?
}

#[tauri::command]
pub async fn history_files(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<Vec<crate::types::HistoryFileInfo>> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_read(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        crate::history_files::list(&app, id)
    })
    .await
    .map_err(|e| format!("Pembacaan file history gagal: {e}"))??)
}

#[tauri::command]
pub async fn delete_history_files(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
    scope: crate::types::HistoryFileScope,
) -> CommandResult<crate::types::HistoryFilesDeleteOutcome> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_delete(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        crate::history_files::delete(&app, &ids, scope)
    })
    .await
    .map_err(|e| format!("Penghapusan file history gagal: {e}"))??)
}

#[tauri::command]
pub async fn reveal_history_file(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
    kind: crate::types::HistoryFileKind,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_reveal(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        crate::history_files::reveal(&app, id, kind)
    })
    .await
    .map_err(|e| format!("Gagal membuka lokasi file history: {e}"))??)
}

#[tauri::command]
pub async fn list_job_cache(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<Vec<crate::types::JobCacheEntry>> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_read(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        job_cache::list(&app)
    })
    .await
    .map_err(|e| format!("Pembacaan cache job gagal: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn discard_job_cache(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_delete(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        job_cache::discard(&app, &id)
    })
    .await
    .map_err(|e| format!("Pembersihan cache job gagal: {e}"))??)
}

#[tauri::command]
pub async fn system_status(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<SystemStatus> {
    crate::wait_for_startup(&app).await;
    let runtime_access = state.runtime_access.clone().read_owned().await;
    Ok(tokio::task::spawn_blocking(move || {
        let _runtime_access = runtime_access;
        system::system_status(&app)
    })
    .await
    .map_err(|error| format!("Pemeriksaan sistem gagal dijalankan: {error}"))??)
}

#[tauri::command]
pub async fn job_storage_usage(app: AppHandle, state: State<'_, AppState>) -> CommandResult<u64> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_read(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        history::job_storage_bytes(&app)
    })
    .await
    .map_err(|error| format!("Pemeriksaan penyimpanan job gagal: {error}"))??)
}

#[tauri::command]
pub async fn list_models(
    app: AppHandle,
    state: State<'_, AppState>,
    qwen_runtime: Option<bool>,
) -> CommandResult<Vec<ModelInfo>> {
    crate::wait_for_startup(&app).await;
    let runtime_access = state.runtime_access.clone().read_owned().await;
    Ok(tokio::task::spawn_blocking(move || {
        let _runtime_access = runtime_access;
        models::list_models(&app, qwen_runtime)
    })
    .await
    .map_err(|error| format!("Pembacaan model gagal dijalankan: {error}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn download_model(
    app: AppHandle,
    state: State<'_, AppState>,
    model_id: String,
    compute_device_id: Option<String>,
    operation_id: Option<String>,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(operation_id.as_deref())?;
    let operation =
        OperationGuard::reserve_model_download(&state, model_id.clone(), operation_id.as_deref())?;
    let access = state.runtime_access.clone();
    let cancelled = state.model_cancelled.clone();
    // The task owns the reservation and runtime lock until any blocking
    // activation finishes, even if the IPC caller drops its reply.
    Ok(tokio::spawn(async move {
        let _runtime_access = if crate::qwen::is_qwen(&model_id) {
            Some(access.write_owned().await)
        } else {
            None
        };
        let preflight_app = app.clone();
        let preflight_model = model_id.clone();
        let preflight_cancelled = cancelled.clone();
        let _operation = run_preflight(operation, cancelled.clone(), move || {
            models::ensure_download_supported(
                &preflight_app,
                &preflight_model,
                compute_device_id.as_deref(),
                &preflight_cancelled,
            )
        })
        .await?;
        models::download_model(app, model_id, cancelled, operation_id.as_deref()).await
    })
    .await
    .map_err(|error| format!("Unduhan model gagal dijalankan: {error}"))??)
}

#[tauri::command]
pub async fn install_cuda_engine(
    app: AppHandle,
    state: State<'_, AppState>,
    operation_id: Option<String>,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(operation_id.as_deref())?;
    let operation =
        OperationGuard::reserve_runtime_install(&state, "cuda".into(), operation_id.as_deref())?;
    let access = state.runtime_access.clone();
    let cancelled = state.runtime_cancelled.clone();
    Ok(tokio::spawn(async move {
        let _runtime_access = access.write_owned().await;
        let preflight_cancelled = cancelled.clone();
        let _operation = run_preflight(operation, cancelled.clone(), move || {
            system::ensure_cuda_install_supported(Some(&preflight_cancelled))
        })
        .await?;
        models::install_cuda_engine(app, cancelled, operation_id).await
    })
    .await
    .map_err(|error| format!("Pemasangan CUDA gagal dijalankan: {error}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn install_accelerator(
    app: AppHandle,
    state: State<'_, AppState>,
    backend: String,
    operation_id: Option<String>,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(operation_id.as_deref())?;
    let operation =
        OperationGuard::reserve_runtime_install(&state, backend.clone(), operation_id.as_deref())?;
    let access = state.runtime_access.clone();
    let cancelled = state.runtime_cancelled.clone();
    Ok(tokio::spawn(async move {
        let _runtime_access = access.write_owned().await;
        let preflight_backend = backend.clone();
        let _operation = run_preflight(operation, cancelled.clone(), move || {
            accelerators::ensure_install_memory(&preflight_backend)
        })
        .await?;
        accelerators::install(app, backend, cancelled, operation_id).await
    })
    .await
    .map_err(|error| format!("Pemasangan akselerator gagal dijalankan: {error}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn delete_model(
    app: AppHandle,
    state: State<'_, AppState>,
    model_id: String,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_model_delete(&state, model_id.clone())?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        models::delete_model(&app, &model_id)
    })
    .await
    .map_err(|error| format!("Penghapusan model gagal dijalankan: {error}"))??)
}

#[tauri::command]
pub async fn reset_user_data(app: AppHandle, state: State<'_, AppState>) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_data_reset(&state)?;
    let runtime_access = state.runtime_access.clone().write_owned().await;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        let _runtime_access = runtime_access;
        user_data::reset(&app)
    })
    .await
    .map_err(|error| format!("Reset data gagal dijalankan: {error}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn inspect_local_audio(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    operation_id: Option<String>,
) -> CommandResult<VideoMetadata> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(operation_id.as_deref())?;
    let operation = OperationGuard::reserve_inspecting(&state, operation_id.as_deref())?;
    let active_pid = state.active_pid.clone();
    let cancelled = state.inspect_cancelled.clone();
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::local::inspect(&app, std::path::Path::new(&path), &active_pid, &cancelled)
    })
    .await
    .map_err(|e| format!("Pemeriksaan audio gagal: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn choose_download_folder(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_export(&state)?;
    Ok(tokio::task::spawn_blocking(move || -> Result<_, String> {
        let _operation = operation;
        let Some(folder) = app.dialog().file().blocking_pick_folder() else {
            return Ok(None);
        };
        let path = folder
            .into_path()
            .map_err(|e| format!("Lokasi tidak valid: {e}"))?;
        if !path.is_absolute() || !path.is_dir() {
            return Err("Folder tidak tersedia.".into());
        }
        let label = path.to_str().ok_or("Nama folder tidak valid.")?.to_owned();
        sources::queue::set_folder(&history::open_connection(&app)?, &label)?;
        Ok(Some(label))
    })
    .await
    .map_err(|e| format!("Gagal memilih folder: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn download_queue(
    app: AppHandle,
    state: State<'_, AppState>,
    action: sources::queue::Action,
) -> CommandResult<sources::queue::Snapshot> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_export(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::queue::apply(
            &mut history::open_connection(&app)?,
            &crate::paths::app_data_dir(&app)?,
            action,
        )
    })
    .await
    .map_err(|e| format!("Gagal mengakses antrean unduhan: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn read_playlist(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    cookies_path: Option<String>,
    operation_id: String,
    offset: u32,
) -> CommandResult<sources::video::Playlist> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(Some(&operation_id))?;
    let operation = OperationGuard::reserve_inspecting(&state, Some(&operation_id))?;
    let pid = state.active_pid.clone();
    let cancelled = state.inspect_cancelled.clone();
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::video::playlist(
            &app,
            &url,
            cookies_path.as_deref(),
            offset,
            &pid,
            &cancelled,
        )
    })
    .await
    .map_err(|e| format!("Gagal membaca playlist: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn list_downloads(
    app: AppHandle,
    state: State<'_, AppState>,
    before_id: Option<i64>,
) -> CommandResult<Vec<sources::video::Record>> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_read(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::video::records(&history::open_connection(&app)?, before_id)
    })
    .await
    .map_err(|e| format!("Gagal membaca riwayat unduhan: {e}"))??)
}

#[tauri::command]
pub async fn forget_download(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_delete(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::video::forget(&history::open_connection(&app)?, id)
    })
    .await
    .map_err(|e| format!("Gagal menghapus catatan: {e}"))??)
}

#[tauri::command]
pub async fn reveal_download(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_reveal(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::video::reveal(&app, id)
    })
    .await
    .map_err(|e| format!("Gagal membuka folder: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn download_video(
    app: AppHandle,
    url: String,
    title: String,
    options: Option<sources::video::Options>,
    cookies_path: Option<String>,
    operation_id: String,
    on_progress: tauri::ipc::Channel<sources::video::Progress>,
) -> CommandResult<Option<String>> {
    use tauri::Manager;
    let state = app.state::<AppState>();
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(Some(&operation_id))?;
    let (operation, active_pid, cancelled) = if let Some(item) = &options {
        let cancelled = std::sync::Arc::default();
        (
            OperationGuard::reserve_download(
                &state,
                &operation_id,
                &item.id,
                std::sync::Arc::clone(&cancelled),
            )?,
            Default::default(),
            cancelled,
        )
    } else {
        (
            OperationGuard::reserve_inspecting(&state, Some(&operation_id))?,
            state.active_pid.clone(),
            state.inspect_cancelled.clone(),
        )
    };
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        sources::video::download(
            &app,
            sources::video::Request {
                url,
                title,
                options,
                cookies_path,
            },
            &active_pid,
            &cancelled,
            on_progress,
        )
    })
    .await
    .map_err(|e| format!("Unduhan video gagal dijalankan: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn inspect_media(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    cookies_path: Option<String>,
    operation_id: Option<String>,
    for_download: Option<bool>,
) -> CommandResult<VideoMetadata> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(operation_id.as_deref())?;
    let operation = OperationGuard::reserve_inspecting(&state, operation_id.as_deref())?;
    Ok(sources::inspect_media(
        app,
        url,
        cookies_path,
        state.active_pid.clone(),
        state.inspect_cancelled.clone(),
        operation,
        for_download.unwrap_or(false),
    )
    .await?)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn transcription_resume_stage(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    duration: f64,
) -> CommandResult<Option<crate::types::TranscriptionResumeStage>> {
    crate::wait_for_startup(&app).await;
    run_resume_lookup(&state, move || {
        transcription::resume_stage(&app, &url, duration)
    })
    .await
}

async fn run_resume_lookup(
    state: &AppState,
    lookup: impl FnOnce() -> Result<Option<crate::types::TranscriptionResumeStage>, String>
        + Send
        + 'static,
) -> CommandResult<Option<crate::types::TranscriptionResumeStage>> {
    let operation = OperationGuard::reserve_history_read(state).map_err(|error| {
        // A poisoned state is an internal failure, not a benign advisory
        // conflict that the frontend may ignore.
        if state.operation.is_poisoned() {
            ErrorPayload::from(error)
        } else {
            ErrorPayload::from(format!("operation_conflict:{error}"))
        }
    })?;
    Ok(tokio::task::spawn_blocking(move || {
        // The reader must outlive its IPC future: Reset cannot delete storage
        // while this worker still owns a SQLite connection or an audio handle.
        let _operation = operation;
        lookup()
    })
    .await
    .map_err(|e| format!("Pemeriksaan progres tersimpan gagal: {e}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn start_transcription(
    app: AppHandle,
    state: State<'_, AppState>,
    request: TranscriptRequest,
    completion_message: Option<String>,
    notifications: Option<completion_notifications::TranscriptionNotifications>,
    operation_id: Option<String>,
) -> CommandResult<TranscriptResult> {
    crate::wait_for_startup(&app).await;
    validate_progress_operation_id(operation_id.as_deref())?;
    let mut job_guard = JobGuard::reserve(&state, operation_id.as_deref())?;
    let active_pid = state.active_pid.clone();
    let cancelled = state.cancelled.clone();
    let capability_probe = state.capability_probe.clone();
    Ok(tokio::task::spawn_blocking(move || {
        let cancellation = cancelled.clone();
        let result = completion_notifications::run_worker(|| {
            job_guard.mark_running()?;
            transcription::pipeline(
                app.clone(),
                active_pid,
                cancelled,
                capability_probe,
                request,
                &mut job_guard,
                operation_id.as_deref(),
            )
        });
        let result = completion_notifications::finish(
            &app,
            result,
            cancellation.load(std::sync::atomic::Ordering::SeqCst),
            notifications.as_ref(),
            completion_message.as_deref(),
        );
        // Keep the reservation until classification and delivery have finished.
        drop(job_guard);
        result
    })
    .await
    .map_err(|e| format!("Transcription task gagal: {e}"))??)
}

fn validate_progress_operation_id(operation_id: Option<&str>) -> Result<(), String> {
    if operation_id.is_some_and(|id| id.is_empty() || id.len() > 64) {
        return Err("Identitas operasi progress tidak valid.".into());
    }
    Ok(())
}

#[tauri::command]
pub fn cancel_job(state: State<'_, AppState>, operation_id: Option<String>) -> CommandResult<()> {
    validate_progress_operation_id(operation_id.as_deref())?;
    OperationGuard::request_cancel(&state, operation_id.as_deref())?;
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
pub async fn list_history(
    app: AppHandle,
    state: State<'_, AppState>,
    before_id: Option<i64>,
    include_count: Option<bool>,
) -> CommandResult<HistoryPageResult> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_read(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        history::list_history(&app, before_id, include_count.unwrap_or(true))
    })
    .await
    .map_err(|error| format!("Pembacaan history gagal dijalankan: {error}"))??)
}

#[tauri::command]
pub async fn load_history(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<TranscriptResult> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_read(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        history::load_history(&app, id)
    })
    .await
    .map_err(|error| format!("Pemuatan history gagal dijalankan: {error}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn delete_history(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
) -> CommandResult<HistoryDeleteOutcome> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_delete(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        history::delete_history(&app, &ids)
    })
    .await
    .map_err(|error| format!("Penghapusan history gagal dijalankan: {error}"))??)
}

#[tauri::command]
pub async fn copy_export(
    app: AppHandle,
    state: State<'_, AppState>,
    source: String,
    target: String,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_export(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        history::copy_export(&app, &source, &target)
    })
    .await
    .map_err(|error| format!("Export history gagal dijalankan: {error}"))??)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn reveal_audio(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> CommandResult<()> {
    crate::wait_for_startup(&app).await;
    let operation = OperationGuard::reserve_history_reveal(&state)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _operation = operation;
        history::reveal_audio(&app, &path)
    })
    .await
    .map_err(|e| format!("Gagal membuka lokasi audio history: {e}"))??)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::Ordering, Arc};

    #[tokio::test]
    async fn resume_reader_blocks_reset_until_database_closes_even_if_ipc_is_dropped() {
        for abort_ipc in [false, true] {
            let state = Arc::new(AppState::default());
            let database = std::env::temp_dir()
                .join(format!("whispertube-resume-{}.db", uuid::Uuid::new_v4()));
            let path = database.clone();
            let reader_state = state.clone();
            let (entered, waiting) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let reader = tokio::spawn(async move {
                run_resume_lookup(&reader_state, move || {
                    let _connection = rusqlite::Connection::open(path).unwrap();
                    entered.send(()).unwrap();
                    resume.recv().unwrap();
                    Ok(None)
                })
                .await
            });
            waiting.await.unwrap();
            assert!(OperationGuard::reserve_data_reset(&state).is_err());
            assert!(OperationGuard::reserve_history_delete(&state).is_err());
            if abort_ipc {
                reader.abort();
                assert!(reader.await.err().unwrap().is_cancelled());
                assert!(OperationGuard::reserve_data_reset(&state).is_err());
            } else {
                release.send(()).unwrap();
                assert!(reader.await.unwrap().is_ok());
                assert!(OperationGuard::reserve_data_reset(&state).is_ok());
                std::fs::remove_file(database).unwrap();
                continue;
            }
            release.send(()).unwrap();
            let operation = state.operation.clone();
            tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while *operation.lock().unwrap() != crate::state::OperationState::Idle {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
            })
            .await
            .unwrap();
            assert!(OperationGuard::reserve_data_reset(&state).is_ok());
            // On Windows this also proves that the blocking reader released
            // its SQLite handle before reset became available again.
            std::fs::remove_file(database).unwrap();
        }
    }

    #[tokio::test]
    async fn resume_lookup_rejects_competing_operations_and_releases_on_failure() {
        let state = AppState::default();
        let reset = OperationGuard::reserve_data_reset(&state).unwrap();
        let error = run_resume_lookup(&state, || panic!("lookup must not run during reset"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "operation_conflict");
        drop(reset);
        let error = run_resume_lookup(&state, || Err("fixture read error".into()))
            .await
            .err()
            .unwrap();
        assert_eq!(error.detail.as_deref(), Some("fixture read error"));
        assert!(OperationGuard::reserve_data_reset(&state).is_ok());
    }

    #[tokio::test]
    async fn resume_lookup_preserves_internal_state_errors_instead_of_hiding_them_as_conflicts() {
        let state = AppState::default();
        assert!(std::panic::catch_unwind(|| {
            let _operation = state.operation.lock().unwrap();
            panic!("fixture poisoned operation state");
        })
        .is_err());
        let error = run_resume_lookup(&state, || panic!("lookup must not run with poisoned state"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "backend_error");
        assert_eq!(error.detail.as_deref(), Some("State operasi terkunci"));
    }

    #[tokio::test]
    async fn cancellation_during_preflight_prevents_transfer_for_every_download_kind() {
        for kind in ["model-cuda", "model-vulkan", "cuda", "vulkan"] {
            let state = AppState::default();
            let model = kind.starts_with("model");
            let operation = if model {
                OperationGuard::reserve_model_download(&state, kind.into(), None).unwrap()
            } else {
                OperationGuard::reserve_runtime_install(&state, kind.into(), None).unwrap()
            };
            let cancelled = if model {
                state.model_cancelled.clone()
            } else {
                state.runtime_cancelled.clone()
            };
            let (entered, waiting) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let worker = tokio::spawn(run_preflight(operation, cancelled.clone(), move || {
                entered.send(()).unwrap();
                resume.recv().unwrap();
                Ok(())
            }));
            waiting.await.unwrap();
            assert!(OperationGuard::reserve_model_delete(&state, "base".into()).is_err());
            OperationGuard::request_cancel(&state, None).unwrap();
            release.send(()).unwrap();
            let result = worker.await.unwrap();
            assert!(result.err().unwrap().contains("dibatalkan"), "{kind}");
            assert!(cancelled.load(Ordering::SeqCst));
            assert_eq!(
                *state.operation.lock().unwrap(),
                crate::state::OperationState::Idle
            );
        }
    }

    #[tokio::test]
    async fn preflight_releases_on_failure_but_holds_reservation_on_success() {
        let state = AppState::default();
        let operation =
            OperationGuard::reserve_model_download(&state, "base".into(), None).unwrap();
        let error = run_preflight(operation, state.model_cancelled.clone(), || {
            Err("unsupported".into())
        })
        .await;
        assert_eq!(error.err().unwrap(), "unsupported");
        let operation =
            OperationGuard::reserve_runtime_install(&state, "cuda".into(), None).unwrap();
        let guard = run_preflight(operation, state.runtime_cancelled.clone(), || Ok(()))
            .await
            .unwrap();
        assert!(OperationGuard::reserve_history_read(&state).is_err());
        drop(guard);
        assert!(OperationGuard::reserve_history_read(&state).is_ok());
    }

    #[tokio::test]
    async fn cancelled_before_worker_start_never_runs_preflight() {
        let state = AppState::default();
        let operation =
            OperationGuard::reserve_model_download(&state, "base".into(), None).unwrap();
        OperationGuard::request_cancel(&state, None).unwrap();
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = called.clone();
        assert!(
            run_preflight(operation, state.model_cancelled.clone(), move || {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .is_err()
        );
        assert!(!called.load(Ordering::SeqCst));
        assert!(OperationGuard::reserve_history_read(&state).is_ok());
    }

    #[tokio::test]
    async fn dropped_ipc_future_does_not_release_a_running_preflight() {
        let state = AppState::default();
        let operation =
            OperationGuard::reserve_runtime_install(&state, "cuda".into(), None).unwrap();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let worker = tokio::spawn(run_preflight(
            operation,
            state.runtime_cancelled.clone(),
            move || {
                entered.send(()).unwrap();
                resume.recv().unwrap();
                Ok(())
            },
        ));
        waiting.await.unwrap();
        worker.abort();
        assert!(worker.await.err().unwrap().is_cancelled());
        assert!(OperationGuard::reserve_history_read(&state).is_err());
        release.send(()).unwrap();
        // Boundedly wait for the detached worker to release its reservation.
        let operation_state = state.operation.clone();
        tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while *operation_state.lock().unwrap() != crate::state::OperationState::Idle {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        })
        .await
        .unwrap();
        assert!(OperationGuard::reserve_history_read(&state).is_ok());
    }
}
