mod accelerators;
mod app_update;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use app_update::run_privileged_installer;
mod archive;
mod background_tray;
mod checkpoint;
mod commands;
mod completion_notifications;
mod cookies;
mod durable;
#[cfg(unix)]
mod export_permissions;
mod history;
mod history_files;
mod io_cancel;
mod job_cache;
mod models;
mod network;
mod paths;
mod process;
mod qwen;
pub use qwen::worker_entry as run_qwen_worker;
mod resources;
mod runtime_snapshot;
mod sources;
mod state;
mod system;
mod transcription;
mod types;
mod user_data;

use std::sync::atomic::Ordering;
use tauri::Manager;

struct StartupMaintenance(tokio::sync::Semaphore);

async fn wait_for_startup(app: &tauri::AppHandle) {
    // No permits are added. Closing the gate releases every waiting command
    // after maintenance (including its error paths) has finished.
    let maintenance = app.state::<StartupMaintenance>();
    let _ = maintenance.0.acquire().await;
}

fn stop_active_work(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<state::AppState>() else {
        return;
    };
    state.cancelled.store(true, Ordering::SeqCst);
    state.model_cancelled.store(true, Ordering::SeqCst);
    state.runtime_cancelled.store(true, Ordering::SeqCst);
    state.inspect_cancelled.store(true, Ordering::SeqCst);
    state.app_update_cancelled.store(true, Ordering::SeqCst);
    if let Err(error) = state::OperationGuard::request_cancel(&state, None) {
        eprintln!("WhisperTube shutdown: {error}");
    }
    process::shutdown();
}

fn initialize_storage(handle: &tauri::AppHandle) {
    let history_ready = match history::init_db(handle) {
        Ok(_) => true,
        Err(error) => {
            eprintln!("WhisperTube history startup warning: {error}");
            false
        }
    };
    if let Err(error) = cookies::cleanup_stale(handle) {
        eprintln!("WhisperTube cookie storage cleanup warning: {error}");
    }
    if history_ready {
        if let Err(error) = history::cleanup_job_storage(handle) {
            eprintln!("WhisperTube startup cleanup warning: {error}");
        }
    }
    #[cfg(windows)]
    if let Err(error) = app_update::cleanup_stale_installers(handle) {
        eprintln!("WhisperTube updater staging cleanup warning: {error}");
    }
    if let Err(error) = paths::cleanup_stale_transient_storage(handle) {
        eprintln!("WhisperTube transient storage cleanup warning: {error}");
    }
}

pub fn run() {
    let updater = tauri_plugin_updater::Builder::new();
    #[cfg(target_os = "linux")]
    let updater = updater.default_version_comparator(|current, release| {
        app_update::is_eligible_linux_update(&current, &release.version)
    });
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            background_tray::restore_or_log(app);
        }))
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                background_tray::on_close(window, api);
            }
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(updater.build())
        .manage(state::AppState::default())
        .manage(StartupMaintenance(tokio::sync::Semaphore::new(0)))
        .setup(|app| {
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            if let Some(window) = app.get_webview_window("main") {
                window
                    .set_decorations(false)
                    .map_err(std::io::Error::other)?;
            }
            let handle = app.handle().clone();
            let worker_handle = handle.clone();
            let maintenance =
                tauri::async_runtime::spawn_blocking(move || initialize_storage(&worker_handle));
            tauri::async_runtime::spawn(async move {
                if let Err(error) = maintenance.await {
                    eprintln!("WhisperTube startup maintenance warning: {error}");
                }
                handle.state::<StartupMaintenance>().0.close();
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::system_status,
            commands::job_storage_usage,
            commands::list_models,
            commands::download_model,
            commands::install_cuda_engine,
            commands::install_accelerator,
            commands::delete_model,
            commands::reset_user_data,
            app_update::install_app_update,
            app_update::cancel_app_update_download,
            commands::inspect_media,
            commands::download_video,
            commands::choose_download_folder,
            commands::download_queue,
            commands::read_playlist,
            commands::list_downloads,
            commands::reveal_download,
            commands::forget_download,
            commands::inspect_local_audio,
            commands::start_transcription,
            commands::transcription_resume_stage,
            commands::cancel_job,
            commands::list_history,
            commands::load_history,
            commands::delete_history,
            commands::history_files,
            commands::delete_history_files,
            commands::reveal_history_file,
            commands::list_job_cache,
            commands::discard_job_cache,
            commands::copy_export,
            commands::reveal_audio
        ])
        .build(tauri::generate_context!())
        .expect("error while building WhisperTube")
        .run(|app, event| match event {
            tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } if background_tray::holds_critical_operation(&app.state::<state::AppState>()) => {
                api.prevent_exit();
            }
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => stop_active_work(app),
            _ => {}
        });
}
