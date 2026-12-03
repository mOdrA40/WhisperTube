#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(status) = whispertube_lib::run_privileged_installer() {
        std::process::exit(status);
    }
    if whispertube_lib::run_qwen_worker() {
        return;
    }
    whispertube_lib::run();
}
