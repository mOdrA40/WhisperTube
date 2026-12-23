use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OperationState {
    #[default]
    Idle,
    Transcribing,
    Finalizing,
    ModelDownloading(String),
    RuntimeInstalling(String),
    ModelDeleting(String),
    Inspecting,
    QueueDownloads,
    HistoryReading,
    HistoryDeleting,
    HistoryExporting,
    HistoryRevealing,
    AppUpdateDownloading,
    AppUpdating,
    ResettingData,
}

pub struct OperationGuard {
    state: Arc<Mutex<OperationState>>,
    operation: OperationState,
    download_id: Option<String>,
    cancellation_ids: Arc<Mutex<CancellationIds>>,
}

#[derive(Default)]
struct CancellationIds {
    active: Option<String>,
    downloads: HashMap<String, (String, Arc<AtomicBool>)>,
    before_start: VecDeque<String>,
}

impl OperationGuard {
    fn reserve(
        state: &AppState,
        operation: OperationState,
        cancellation: Option<&AtomicBool>,
        id: Option<&str>,
    ) -> Result<Self, String> {
        Self::reserve_inner(state, operation, cancellation, id, None)
    }

    pub fn reserve_download(
        state: &AppState,
        id: &str,
        item: &str,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        Self::reserve_inner(
            state,
            OperationState::QueueDownloads,
            None,
            Some(id),
            Some((item.to_owned(), cancelled)),
        )
    }

    fn reserve_inner(
        state: &AppState,
        operation: OperationState,
        cancellation: Option<&AtomicBool>,
        id: Option<&str>,
        download: Option<(String, Arc<AtomicBool>)>,
    ) -> Result<Self, String> {
        let mut active = state
            .operation
            .lock()
            .map_err(|_| "State operasi terkunci")?;
        if *active != OperationState::Idle
            && !(download.is_some() && *active == OperationState::QueueDownloads)
        {
            return Err(operation_conflict_message(&active));
        }
        let mut ids = state
            .cancellation_ids
            .lock()
            .map_err(|_| "State pembatalan terkunci")?;
        if let Some(index) =
            id.and_then(|id| ids.before_start.iter().position(|pending| pending == id))
        {
            ids.before_start.remove(index);
            return Err("Job dibatalkan.".into());
        }
        let download_id = if let Some((item, token)) = download {
            let key = id.ok_or("ID unduhan tidak tersedia.")?.to_owned();
            if ids.downloads.len() >= 4
                || ids.downloads.contains_key(&key)
                || ids.downloads.values().any(|(other, _)| other == &item)
            {
                return Err("Batas unduhan paralel tercapai atau video sudah aktif.".into());
            }
            ids.downloads.insert(key.clone(), (item, token));
            Some(key)
        } else {
            ids.active = id.map(str::to_owned);
            None
        };
        *active = operation.clone();
        if let Some(cancellation) = cancellation {
            cancellation.store(false, Ordering::SeqCst);
        }
        Ok(Self {
            state: Arc::clone(&state.operation),
            operation,
            download_id,
            cancellation_ids: Arc::clone(&state.cancellation_ids),
        })
    }

    pub fn reserve_model_download(
        state: &AppState,
        model_id: String,
        id: Option<&str>,
    ) -> Result<Self, String> {
        Self::reserve(
            state,
            OperationState::ModelDownloading(model_id),
            Some(&state.model_cancelled),
            id,
        )
    }

    pub fn reserve_runtime_install(
        state: &AppState,
        operation: String,
        id: Option<&str>,
    ) -> Result<Self, String> {
        Self::reserve(
            state,
            OperationState::RuntimeInstalling(operation),
            Some(&state.runtime_cancelled),
            id,
        )
    }

    pub fn reserve_model_delete(state: &AppState, model_id: String) -> Result<Self, String> {
        Self::reserve(state, OperationState::ModelDeleting(model_id), None, None)
    }

    pub fn reserve_inspecting(state: &AppState, id: Option<&str>) -> Result<Self, String> {
        Self::reserve(
            state,
            OperationState::Inspecting,
            Some(&state.inspect_cancelled),
            id,
        )
    }

    pub fn reserve_history_read(state: &AppState) -> Result<Self, String> {
        Self::reserve(state, OperationState::HistoryReading, None, None)
    }

    pub fn reserve_history_delete(state: &AppState) -> Result<Self, String> {
        Self::reserve(state, OperationState::HistoryDeleting, None, None)
    }

    pub fn reserve_history_export(state: &AppState) -> Result<Self, String> {
        Self::reserve(state, OperationState::HistoryExporting, None, None)
    }

    pub fn reserve_history_reveal(state: &AppState) -> Result<Self, String> {
        Self::reserve(state, OperationState::HistoryRevealing, None, None)
    }

    pub fn reserve_app_update(state: &AppState) -> Result<Self, String> {
        Self::reserve(
            state,
            OperationState::AppUpdateDownloading,
            Some(&state.app_update_cancelled),
            None,
        )
    }

    pub fn cancel_app_update_download(state: &AppState) -> Result<(), String> {
        let active = state
            .operation
            .lock()
            .map_err(|_| "State operasi terkunci")?;
        if *active == OperationState::AppUpdateDownloading {
            state.app_update_cancelled.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn begin_app_update_install(&mut self, cancelled: &AtomicBool) -> Result<(), String> {
        let mut active = self.state.lock().map_err(|_| "State operasi terkunci")?;
        if *active != OperationState::AppUpdateDownloading || self.operation != *active {
            return Err("State pembaruan aplikasi tidak valid.".into());
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err("Pembaruan dibatalkan.".into());
        }
        self.operation = OperationState::AppUpdating;
        *active = OperationState::AppUpdating;
        Ok(())
    }

    pub fn reserve_data_reset(state: &AppState) -> Result<Self, String> {
        Self::reserve(state, OperationState::ResettingData, None, None)
            .map_err(|error| format!("operation_conflict:{error}"))
    }

    pub fn request_cancel(state: &AppState, id: Option<&str>) -> Result<(), String> {
        let active = state
            .operation
            .lock()
            .map_err(|_| "State operasi terkunci")?;
        if let Some(id) = id {
            let mut ids = state
                .cancellation_ids
                .lock()
                .map_err(|_| "State pembatalan terkunci")?;
            if let Some((_, token)) = ids.downloads.get(id) {
                token.store(true, Ordering::SeqCst);
                return Ok(());
            }
            if ids.active.as_deref() != Some(id) {
                if !ids.before_start.iter().any(|pending| pending == id) {
                    // Retain only a bounded number of delayed UI requests.
                    if ids.before_start.len() == 32 {
                        ids.before_start.pop_front();
                    }
                    ids.before_start.push_back(id.to_owned());
                }
                return Ok(());
            }
        }
        let should_cancel = match &*active {
            OperationState::QueueDownloads => {
                for (_, token) in state
                    .cancellation_ids
                    .lock()
                    .map_err(|_| "State pembatalan terkunci")?
                    .downloads
                    .values()
                {
                    token.store(true, Ordering::SeqCst);
                }
                false
            }
            OperationState::Finalizing => {
                return Err(
                    "job_finalizing:Hasil sedang disimpan dan tidak dapat dibatalkan.".into(),
                );
            }
            OperationState::Transcribing => {
                state.cancelled.store(true, Ordering::SeqCst);
                true
            }
            OperationState::ModelDownloading(_) => {
                state.model_cancelled.store(true, Ordering::SeqCst);
                true
            }
            OperationState::RuntimeInstalling(_) => {
                state.runtime_cancelled.store(true, Ordering::SeqCst);
                true
            }
            OperationState::Inspecting => {
                state.inspect_cancelled.store(true, Ordering::SeqCst);
                true
            }
            OperationState::Idle
            | OperationState::ModelDeleting(_)
            | OperationState::HistoryReading
            | OperationState::HistoryDeleting
            | OperationState::HistoryExporting
            | OperationState::HistoryRevealing
            | OperationState::AppUpdateDownloading
            | OperationState::AppUpdating
            | OperationState::ResettingData => false,
        };
        if should_cancel {
            let pid = state
                .active_pid
                .lock()
                .map_err(|_| "State process terkunci")?
                .as_ref()
                .copied();
            if let Some(pid) = pid {
                crate::process::terminate_registered(pid);
            }
        }
        Ok(())
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.state.lock() {
            if *active == self.operation {
                if let Ok(mut ids) = self.cancellation_ids.lock() {
                    if let Some(id) = &self.download_id {
                        ids.downloads.remove(id);
                        if !ids.downloads.is_empty() {
                            return;
                        }
                    }
                    ids.active = None;
                }
                *active = OperationState::Idle;
            }
        }
    }
}

fn operation_conflict_message(operation: &OperationState) -> String {
    match operation {
        OperationState::Idle => "Tidak ada operasi aktif.".into(),
        OperationState::Transcribing => {
            "Transkripsi sedang berjalan. Tunggu sampai selesai atau batalkan terlebih dahulu."
                .into()
        }
        OperationState::Finalizing => {
            "Hasil sedang disimpan. Tunggu sampai selesai terlebih dahulu.".into()
        }
        OperationState::ModelDownloading(model_id) => {
            format!("Download model {model_id} sedang berjalan.")
        }
        OperationState::RuntimeInstalling(operation) => {
            format!("Installer runtime {operation} sedang berjalan.")
        }
        OperationState::ModelDeleting(model_id) => {
            format!("Model {model_id} sedang dihapus.")
        }
        OperationState::QueueDownloads => "Antrean unduhan sedang berjalan.".into(),
        OperationState::Inspecting => "Pemeriksaan metadata sedang berjalan.".into(),
        OperationState::HistoryReading => {
            "History sedang dibaca. Tunggu sampai selesai terlebih dahulu.".into()
        }
        OperationState::HistoryDeleting => {
            "History sedang dihapus. Tunggu sampai selesai terlebih dahulu.".into()
        }
        OperationState::HistoryExporting => {
            "Export transcript sedang berjalan. Tunggu sampai selesai terlebih dahulu.".into()
        }
        OperationState::HistoryRevealing => {
            "Lokasi audio sedang dibuka. Tunggu sampai selesai terlebih dahulu.".into()
        }
        OperationState::AppUpdateDownloading | OperationState::AppUpdating => {
            "Pembaruan aplikasi sedang berjalan. Tunggu sampai selesai terlebih dahulu.".into()
        }
        OperationState::ResettingData => {
            "Penghapusan data aplikasi sedang berjalan. Tunggu sampai selesai terlebih dahulu."
                .into()
        }
    }
}

pub struct JobGuard {
    operation: OperationGuard,
    cancelled: Arc<AtomicBool>,
}

impl JobGuard {
    pub fn reserve(app_state: &AppState, id: Option<&str>) -> Result<Self, String> {
        let operation = OperationGuard::reserve(
            app_state,
            OperationState::Transcribing,
            Some(&app_state.cancelled),
            id,
        )?;
        Ok(Self {
            operation,
            cancelled: app_state.cancelled.clone(),
        })
    }

    pub fn mark_running(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::SeqCst) {
            Err("Job dibatalkan.".into())
        } else {
            Ok(())
        }
    }

    /// Serialize the last cancellation check with request_cancel. Once this
    /// boundary wins, persistence must finish without accepting a late cancel.
    pub fn begin_finalization(&mut self) -> Result<(), String> {
        let mut active = self
            .operation
            .state
            .lock()
            .map_err(|_| "State operasi terkunci")?;
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Job dibatalkan.".into());
        }
        if *active != OperationState::Transcribing {
            return Err("Job tidak berada dalam tahap transkripsi.".into());
        }
        *active = OperationState::Finalizing;
        self.operation.operation = OperationState::Finalizing;
        Ok(())
    }
}

#[derive(Default)]
pub struct AppState {
    // Only the most recently inspected video's ID and format selector.
    pub(crate) youtube_audio: Mutex<Option<crate::sources::YouTubeAudio>>,
    pub operation: Arc<Mutex<OperationState>>,
    cancellation_ids: Arc<Mutex<CancellationIds>>,
    pub(crate) runtime_access: Arc<tokio::sync::RwLock<()>>,
    pub active_pid: Arc<Mutex<Option<u32>>>,
    pub cancelled: Arc<AtomicBool>,
    pub model_cancelled: Arc<AtomicBool>,
    pub runtime_cancelled: Arc<AtomicBool>,
    pub inspect_cancelled: Arc<AtomicBool>,
    pub app_update_cancelled: Arc<AtomicBool>,
    pub capability_probe: Arc<Mutex<HashSet<String>>>,
}

#[cfg(test)]
mod tests {
    use super::{AppState, JobGuard, OperationGuard, OperationState};
    use std::sync::{mpsc, Arc, Barrier};
    use std::thread;

    #[test]
    fn queue_slots_are_bounded_independent_and_exclusive_until_last_drop() {
        let state = AppState::default();
        let reserve =
            |id: &str, item: &str, token| OperationGuard::reserve_download(&state, id, item, token);
        let a = Arc::default();
        let b = Arc::default();
        let first = reserve("a", "1", Arc::clone(&a)).unwrap();
        assert!(reserve("b", "1", Arc::default()).is_err());
        assert!(reserve("a", "2", Arc::default()).is_err());
        OperationGuard::request_cancel(&state, Some("late")).unwrap();
        assert!(reserve("late", "2", Arc::default()).is_err());
        let second = reserve("b", "2", Arc::clone(&b)).unwrap();
        let third = reserve("c", "3", Arc::default()).unwrap();
        let fourth = reserve("d", "4", Arc::default()).unwrap();
        assert!(reserve("e", "5", Arc::default()).is_err());
        OperationGuard::request_cancel(&state, Some("a")).unwrap();
        assert!(a.load(super::Ordering::SeqCst));
        assert!(!b.load(super::Ordering::SeqCst));
        drop((first, third, fourth));
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        OperationGuard::request_cancel(&state, None).unwrap();
        assert!(b.load(super::Ordering::SeqCst));
        drop(second);
        assert!(OperationGuard::reserve_data_reset(&state).is_ok());
    }

    #[test]
    fn cancel_before_reservation_only_applies_to_the_matching_operation() {
        let state = AppState::default();
        OperationGuard::request_cancel(&state, Some("next")).unwrap();
        let unrelated = JobGuard::reserve(&state, Some("other")).unwrap();
        assert!(unrelated.mark_running().is_ok());
        drop(unrelated);
        assert!(JobGuard::reserve(&state, Some("next")).is_err());
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
        assert!(JobGuard::reserve(&state, Some("new")).is_ok());
    }

    #[test]
    fn cancelling_update_download_and_starting_install_are_exclusive() {
        let state = AppState::default();
        let mut download = OperationGuard::reserve_app_update(&state).unwrap();
        OperationGuard::cancel_app_update_download(&state).unwrap();
        assert_eq!(
            download.begin_app_update_install(&state.app_update_cancelled),
            Err("Pembaruan dibatalkan.".into())
        );
        drop(download);

        let mut next = OperationGuard::reserve_app_update(&state).unwrap();
        next.begin_app_update_install(&state.app_update_cancelled)
            .unwrap();
        OperationGuard::cancel_app_update_download(&state).unwrap();
        assert!(!state
            .app_update_cancelled
            .load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            *state.operation.lock().unwrap(),
            OperationState::AppUpdating
        );
        drop(next);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
    }

    #[test]
    fn reserves_only_one_transcription_job() {
        let state = AppState::default();
        let first = JobGuard::reserve(&state, None).expect("first reservation should succeed");
        assert!(JobGuard::reserve(&state, None).is_err());
        drop(first);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
        let second = JobGuard::reserve(&state, None).expect("reservation should be released");
        drop(second);
    }

    #[test]
    fn cancellation_during_start_cannot_become_running() {
        let state = AppState::default();
        let guard = JobGuard::reserve(&state, None).unwrap();
        OperationGuard::request_cancel(&state, None).unwrap();
        assert!(guard.mark_running().is_err());
        assert!(state.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
    }

    #[test]
    fn cancellation_before_finalization_prevents_persistence() {
        let state = AppState::default();
        let mut guard = JobGuard::reserve(&state, None).unwrap();
        OperationGuard::request_cancel(&state, None).unwrap();
        assert_eq!(guard.begin_finalization(), Err("Job dibatalkan.".into()));
        assert_eq!(
            *state.operation.lock().unwrap(),
            OperationState::Transcribing
        );
        drop(guard);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
    }

    #[test]
    fn finalization_rejects_cancel_and_keeps_exclusive_reservation() {
        let state = AppState::default();
        let mut guard = JobGuard::reserve(&state, None).unwrap();
        guard.begin_finalization().unwrap();
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Finalizing);
        assert!(OperationGuard::request_cancel(&state, None)
            .unwrap_err()
            .starts_with("job_finalizing:"));
        assert!(!state.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert!(OperationGuard::reserve_history_read(&state).is_err());
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        assert!(OperationGuard::reserve_app_update(&state).is_err());
        drop(guard);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
        assert!(JobGuard::reserve(&state, None).is_ok());
    }

    #[test]
    fn concurrent_cancel_and_finalization_have_exactly_one_winner() {
        let state = Arc::new(AppState::default());
        let barrier = Arc::new(Barrier::new(2));
        let mut guard = JobGuard::reserve(&state, None).unwrap();
        let worker_barrier = barrier.clone();
        let worker = thread::spawn(move || {
            worker_barrier.wait();
            let result = guard.begin_finalization();
            (guard, result)
        });
        barrier.wait();
        let cancelled = OperationGuard::request_cancel(&state, None);
        // Retain the guard until both results are observed so Idle cannot
        // accept a no-op cancellation after the worker has finished.
        let (guard, finalized) = worker.join().unwrap();
        assert_ne!(cancelled.is_ok(), finalized.is_ok());
        assert_eq!(
            state.cancelled.load(std::sync::atomic::Ordering::SeqCst),
            cancelled.is_ok()
        );
        drop(guard);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
    }

    #[test]
    fn panic_during_finalization_releases_reservation() {
        let state = AppState::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = JobGuard::reserve(&state, None).unwrap();
            guard.begin_finalization().unwrap();
            panic!("simulated persistence panic");
        }));
        assert!(result.is_err());
        assert!(JobGuard::reserve(&state, None).is_ok());
    }

    #[test]
    fn concurrent_start_attempts_have_one_winner() {
        let state = Arc::new(AppState::default());
        let barrier = Arc::new(Barrier::new(2));
        let (sender, receiver) = mpsc::channel();
        let mut handles = Vec::new();

        for _ in 0..2 {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            let sender = sender.clone();
            handles.push(thread::spawn(move || {
                let guard = JobGuard::reserve(&state, None).ok();
                sender.send(guard.is_some()).unwrap();
                barrier.wait();
                drop(guard);
            }));
        }
        drop(sender);

        let winners = receiver.into_iter().filter(|won| *won).count();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(winners, 1);
        assert_eq!(*state.operation.lock().unwrap(), OperationState::Idle);
    }

    #[test]
    fn all_operations_share_one_reservation() {
        let state = AppState::default();
        let _transcription = JobGuard::reserve(&state, None).unwrap();
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert_eq!(
            *state.operation.lock().unwrap(),
            OperationState::Transcribing
        );
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
    }

    #[test]
    fn cancellation_after_reservation_is_not_overwritten_by_a_reset() {
        let state = AppState::default();
        state
            .model_cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let guard = OperationGuard::reserve_model_download(&state, "base".into(), None).unwrap();
        assert!(!state
            .model_cancelled
            .load(std::sync::atomic::Ordering::SeqCst));

        OperationGuard::request_cancel(&state, None).unwrap();
        assert!(state
            .model_cancelled
            .load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);
    }

    #[test]
    fn every_operation_rejects_all_competing_reservations() {
        let state = AppState::default();
        let model = OperationGuard::reserve_model_download(&state, "base".into(), None).unwrap();
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_runtime_install(&state, "cuda".into(), None).is_err());
        assert!(OperationGuard::reserve_model_delete(&state, "base".into()).is_err());
        assert!(OperationGuard::reserve_inspecting(&state, None).is_err());
        assert!(OperationGuard::reserve_app_update(&state).is_err());
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        drop(model);

        let runtime =
            OperationGuard::reserve_runtime_install(&state, "vulkan".into(), None).unwrap();
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert!(OperationGuard::reserve_model_delete(&state, "base".into()).is_err());
        assert!(OperationGuard::reserve_inspecting(&state, None).is_err());
        assert!(OperationGuard::reserve_app_update(&state).is_err());
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        drop(runtime);

        let model_delete = OperationGuard::reserve_model_delete(&state, "base".into()).unwrap();
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert!(OperationGuard::reserve_runtime_install(&state, "cuda".into(), None).is_err());
        assert!(OperationGuard::reserve_inspecting(&state, None).is_err());
        assert!(OperationGuard::reserve_app_update(&state).is_err());
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        drop(model_delete);

        let update = OperationGuard::reserve_app_update(&state).unwrap();
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert!(OperationGuard::reserve_runtime_install(&state, "cuda".into(), None).is_err());
        assert!(OperationGuard::reserve_model_delete(&state, "base".into()).is_err());
        assert!(OperationGuard::reserve_inspecting(&state, None).is_err());
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        drop(update);

        let inspect = OperationGuard::reserve_inspecting(&state, None).unwrap();
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert!(OperationGuard::reserve_runtime_install(&state, "cuda".into(), None).is_err());
        assert!(OperationGuard::reserve_model_delete(&state, "base".into()).is_err());
        assert!(OperationGuard::reserve_app_update(&state).is_err());
        assert!(OperationGuard::reserve_data_reset(&state).is_err());
        drop(inspect);

        let reset = OperationGuard::reserve_data_reset(&state).unwrap();
        assert!(JobGuard::reserve(&state, None).is_err());
        assert!(OperationGuard::reserve_model_download(&state, "base".into(), None).is_err());
        assert!(OperationGuard::reserve_history_read(&state).is_err());
        assert!(OperationGuard::reserve_history_delete(&state).is_err());
        assert!(OperationGuard::reserve_history_export(&state).is_err());
        drop(reset);
    }
}
