mod ownership;
pub use ownership::{shutdown, terminate_registered};

use std::{
    io::Read,
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn hide_console(command: &mut Command) {
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    #[cfg(unix)]
    command.process_group(0);
}

#[cfg(all(windows, test))]
pub fn terminate_process_tree(pid: u32) {
    #[cfg(target_os = "windows")]
    {
        let mut command = Command::new("taskkill");
        hide_console(&mut command);
        let _ = command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn terminate_child(child: &mut ownership::OwnedChild) {
    child.terminate();
}

pub struct ActiveProcessGuard<'a> {
    tracker: &'a std::sync::Mutex<Option<u32>>,
    pid: u32,
}

impl<'a> ActiveProcessGuard<'a> {
    pub fn new(tracker: &'a std::sync::Mutex<Option<u32>>, pid: u32) -> Result<Self, String> {
        *tracker
            .lock()
            .map_err(|_| "Tracker proses tidak tersedia.")? = Some(pid);
        Ok(Self { tracker, pid })
    }
}

impl Drop for ActiveProcessGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.tracker.lock().unwrap_or_else(|error| {
            eprintln!("WhisperTube: tracker proses poisoned saat cleanup.");
            error.into_inner()
        });
        if *active == Some(self.pid) {
            *active = None;
        }
    }
}

// Small optional executable probe, without pipes that descendants could keep
// open. Register its PID so shutdown/cancellation owns it just like media work.
pub fn probe_optional_runtime(
    command: &mut Command,
    timeout: Duration,
    active_pid: &std::sync::Mutex<Option<u32>>,
    cancelled: &AtomicBool,
) -> Result<bool, String> {
    if cancelled.load(Ordering::SeqCst) {
        return Err("Proses dibatalkan.".into());
    }
    hide_console(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = match ownership::spawn(command) {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            eprintln!("WhisperTube: runtime JavaScript tidak tersedia: {error}");
            return Ok(false);
        }
    };
    let _active = ActiveProcessGuard::new(active_pid, child.id())?;
    let started = Instant::now();
    let outcome = loop {
        if cancelled.load(Ordering::SeqCst) {
            terminate_child(&mut child);
            let _ = child.wait();
            break Err("Proses dibatalkan.".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.success()),
            Ok(None) => {}
            Err(error) => {
                terminate_child(&mut child);
                let _ = child.wait();
                break Err(format!(
                    "Status runtime JavaScript tidak bisa dibaca: {error}"
                ));
            }
        }
        if started.elapsed() >= timeout {
            terminate_child(&mut child);
            let _ = child.wait();
            eprintln!("WhisperTube: probe runtime JavaScript melewati batas waktu; runtime dinonaktifkan.");
            break Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    outcome
}

pub fn run_with_timeout_captured(
    command: &mut Command,
    timeout: Duration,
    stderr_limit: usize,
) -> Result<(ExitStatus, String), String> {
    run_with_timeout_captured_inner(command, timeout, stderr_limit, None)
}

pub fn run_with_timeout_captured_cancelable(
    command: &mut Command,
    timeout: Duration,
    stderr_limit: usize,
    cancelled: &AtomicBool,
) -> Result<(ExitStatus, String), String> {
    run_with_timeout_captured_inner(command, timeout, stderr_limit, Some(cancelled))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

pub enum OutputEvent<'a> {
    Data(OutputStream, &'a [u8]),
    Tick,
}

// Every stream is polled in this loop, including after the leader has exited.
// No blocking reader thread may outlive cancellation or the caller's watchdog.
const PROCESS_TIMEOUT: &str = "Proses melewati batas waktu.";
const PROCESS_CLEANUP_FAILURE: &str = "Pembersihan proses belum terverifikasi:";

pub(crate) fn is_process_cleanup_failure(error: &str) -> bool {
    error.starts_with(PROCESS_CLEANUP_FAILURE)
}

pub(crate) fn is_process_timeout(error: &str) -> bool {
    error == PROCESS_TIMEOUT
        || error
            .strip_prefix(PROCESS_TIMEOUT)
            .is_some_and(|suffix| suffix.starts_with(" Detail: "))
}

pub fn run_piped(
    command: &mut Command,
    timeout: Option<Duration>,
    cancelled: Option<&AtomicBool>,
    on_spawn: impl FnOnce(u32) -> Result<(), String>,
    mut on_event: impl FnMut(OutputEvent<'_>) -> Result<(), String>,
) -> Result<ExitStatus, String> {
    let started = Instant::now();
    let check = || -> Result<(), String> {
        if cancelled.is_some_and(|token| token.load(Ordering::SeqCst)) {
            return Err("Proses dibatalkan.".into());
        }
        if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
            return Err(PROCESS_TIMEOUT.into());
        }
        Ok(())
    };
    check()?;
    hide_console(command);
    command.stdin(Stdio::null());
    #[cfg(unix)]
    let (mut stdout, mut stderr) = {
        use std::os::fd::OwnedFd;
        fn stream() -> std::io::Result<(PipeReader, Stdio)> {
            let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
            reader.set_nonblocking(true)?;
            Ok((reader, Stdio::from(OwnedFd::from(writer))))
        }
        let (stdout, out_writer) = stream().map_err(|e| format!("Stream stdout: {e}"))?;
        let (stderr, err_writer) = stream().map_err(|e| format!("Stream stderr: {e}"))?;
        command.stdout(out_writer).stderr(err_writer);
        (stdout, stderr)
    };
    #[cfg(windows)]
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child =
        ownership::spawn(command).map_err(|e| format!("Proses tidak bisa dimulai: {e}"))?;
    // Drop the Command's copies of Unix writers, otherwise EOF never arrives.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    on_spawn(child.id())?;
    #[cfg(windows)]
    let (mut stdout, mut stderr) = (
        PipeReader::Stdout(child.stdout.take().expect("piped stdout")),
        PipeReader::Stderr(child.stderr.take().expect("piped stderr")),
    );
    let outcome = (|| {
        let mut stdout_eof = false;
        let mut stderr_eof = false;
        let mut exit_status = None;
        let mut buffer = [0u8; 8 * 1024];
        loop {
            check()?;
            let mut received_output = false;
            for (stream, reader, eof) in [
                (OutputStream::Stdout, &mut stdout, &mut stdout_eof),
                (OutputStream::Stderr, &mut stderr, &mut stderr_eof),
            ] {
                if *eof {
                    continue;
                }
                // A flood must not starve the other stream or watchdog.
                for _ in 0..8 {
                    let count = match read_pipe(reader, &mut buffer) {
                        Ok(0) => {
                            *eof = true;
                            break;
                        }
                        Ok(count) => count,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(format!("Gagal membaca output process: {e}")),
                    };
                    received_output = true;
                    on_event(OutputEvent::Data(stream, &buffer[..count]))?;
                }
            }
            on_event(OutputEvent::Tick)?;
            check()?;
            // Observe leader exit even when descendants keep a pipe open.
            // OwnedChild cleans the remaining group/job before releasing its
            // ownership. Drain buffered output after that cleanup, without
            // using EOF as evidence that the leader itself has exited.
            if exit_status.is_none() {
                exit_status = child
                    .try_wait()
                    .map_err(|e| format!("Status proses tidak bisa dibaca: {e}"))?;
            }
            if stdout_eof && stderr_eof {
                if let Some(status) = exit_status {
                    if cancelled.is_some_and(|token| token.load(Ordering::SeqCst)) {
                        return Err("Proses dibatalkan.".into());
                    }
                    return Ok(status);
                }
            }
            // Small socket buffers on macOS may fill after every read batch.
            // Keep draining while output arrives, but still check both streams,
            // cancellation and the watchdog on every bounded iteration.
            if !received_output {
                #[cfg(unix)]
                wait_for_pipe_output([(&stdout, stdout_eof), (&stderr, stderr_eof)])
                    .map_err(|e| format!("Gagal menunggu output process: {e}"))?;
                #[cfg(windows)]
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    })();
    if let Err(error) = outcome.as_ref() {
        terminate_child(&mut child);
        if let Err(cleanup) = child.wait() {
            return Err(format!(
                "{PROCESS_CLEANUP_FAILURE} {cleanup}. Penyebab awal: {error}"
            ));
        }
    }
    outcome
}

fn run_with_timeout_captured_inner(
    command: &mut Command,
    timeout: Duration,
    stderr_limit: usize,
    cancelled: Option<&AtomicBool>,
) -> Result<(ExitStatus, String), String> {
    let mut captured = Vec::with_capacity(stderr_limit.min(64 * 1024));
    let mut truncated = false;
    let result = run_piped(
        command,
        Some(timeout),
        cancelled,
        |_| Ok(()),
        |event| {
            if let OutputEvent::Data(OutputStream::Stderr, bytes) = event {
                let retained = bytes.len().min(stderr_limit.saturating_sub(captured.len()));
                captured.extend_from_slice(&bytes[..retained]);
                truncated |= retained < bytes.len();
            }
            Ok(())
        },
    );
    let text = captured_text(captured, truncated);
    match result {
        Ok(status) => Ok((status, text)),
        Err(error) if error.contains("batas waktu") && !text.trim().is_empty() => {
            Err(format!("{error} Detail: {}", text.trim()))
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
type PipeReader = std::os::unix::net::UnixStream;

#[cfg(unix)]
fn wait_for_pipe_output(readers: [(&PipeReader, bool); 2]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut descriptors = readers.map(|(reader, eof)| libc::pollfd {
        fd: if eof { -1 } else { reader.as_raw_fd() },
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: poll borrows two live descriptors and writes only this array.
    // Waiting for readiness wakes as soon as a blocked child writes again;
    // the short deadline keeps cancellation and watchdog checks responsive.
    let ready = unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, 10) };
    if ready < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    if descriptors
        .iter()
        .any(|fd| fd.revents & libc::POLLNVAL != 0)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Descriptor output process tidak valid.",
        ));
    }
    Ok(())
}

#[cfg(windows)]
enum PipeReader {
    Stdout(std::process::ChildStdout),
    Stderr(std::process::ChildStderr),
}

#[cfg(unix)]
fn read_pipe(reader: &mut PipeReader, buffer: &mut [u8]) -> std::io::Result<usize> {
    reader.read(buffer)
}

#[cfg(windows)]
fn read_pipe(reader: &mut PipeReader, buffer: &mut [u8]) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut std::ffi::c_void,
            buffer: *mut std::ffi::c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            remaining: *mut u32,
        ) -> i32;
    }
    let handle = match reader {
        PipeReader::Stdout(reader) => reader.as_raw_handle(),
        PipeReader::Stderr(reader) => reader.as_raw_handle(),
    };
    let mut available = 0;
    // SAFETY: the reader owns the live handle; available is the only output.
    let success = unsafe {
        PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if success == 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(109) {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        return Err(std::io::ErrorKind::WouldBlock.into());
    }
    let count = buffer.len().min(available as usize);
    // The sole reader consumes no more than PeekNamedPipe reported available.
    match reader {
        PipeReader::Stdout(reader) => reader.read(&mut buffer[..count]),
        PipeReader::Stderr(reader) => reader.read(&mut buffer[..count]),
    }
}

// Incremental, bounded line decoding for progress output. A line without a
// newline cannot monopolize the watchdog or allocate an unbounded buffer.
#[derive(Default)]
pub struct OutputLines {
    bytes: Vec<u8>,
    truncated: bool,
}

impl OutputLines {
    pub fn push(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(String) -> Result<(), String>,
    ) -> Result<(), String> {
        const LIMIT: usize = 128 * 1024;
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            let retained = part.len().min(LIMIT.saturating_sub(self.bytes.len()));
            self.bytes.extend_from_slice(&part[..retained]);
            self.truncated |= retained < part.len();
            if part.last() == Some(&b'\n') {
                if let Some(line) = self.finish() {
                    emit(line)?;
                }
            }
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Option<String> {
        if self.bytes.is_empty() && !self.truncated {
            return None;
        }
        while matches!(self.bytes.last(), Some(b'\n' | b'\r')) {
            self.bytes.pop();
        }
        let mut line = String::from_utf8_lossy(&self.bytes).into_owned();
        self.bytes.clear();
        if std::mem::take(&mut self.truncated) {
            line.push_str("\n[output line dipotong karena terlalu panjang]");
        }
        Some(line)
    }
}

fn captured_text(captured: Vec<u8>, truncated: bool) -> String {
    let mut output = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        output.push_str("\n[stderr dipotong karena terlalu panjang]");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_classification_accepts_captured_stderr() {
        assert!(is_process_timeout(PROCESS_TIMEOUT));
        assert!(is_process_timeout(&format!(
            "{PROCESS_TIMEOUT} Detail: partial stderr"
        )));
        assert!(!is_process_timeout(&format!(
            "{PROCESS_CLEANUP_FAILURE} {PROCESS_TIMEOUT}"
        )));
    }
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[test]
    fn runtime_probe_child() {
        if std::env::var_os("WHISPERTUBE_RUNTIME_PROBE_CHILD").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn captured_probe_child() {
        let Some(role) = std::env::var_os("WHISPERTUBE_CAPTURE_CHILD") else {
            return;
        };
        match role.to_str().unwrap() {
            "writer" => std::io::stderr()
                .write_all(&vec![b'x'; 2 * 1024 * 1024])
                .unwrap(),
            "sleeper" => std::thread::sleep(Duration::from_secs(30)),
            "closed-streams" => {
                #[cfg(windows)]
                {
                    #[link(name = "kernel32")]
                    unsafe extern "system" {
                        fn GetStdHandle(kind: u32) -> *mut std::ffi::c_void;
                        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                    }
                    // This isolated fixture exits without returning to libtest.
                    unsafe {
                        CloseHandle(GetStdHandle(-11i32 as u32));
                        CloseHandle(GetStdHandle(-12i32 as u32));
                    }
                }
                #[cfg(unix)]
                {
                    unsafe extern "C" {
                        fn close(fd: i32) -> i32;
                    }
                    unsafe {
                        close(1);
                        close(2);
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
                std::process::exit(0);
            }
            "large-stdout" => std::io::stdout()
                .write_all(&vec![b'x'; 17 * 1024 * 1024])
                .unwrap(),
            "flood" => loop {
                std::io::stderr().write_all(&[b'x'; 8192]).unwrap();
            },
            "shutdown-parent" => {
                let file = std::path::PathBuf::from(
                    std::env::var_os("WHISPERTUBE_CAPTURE_PID_FILE").unwrap(),
                );
                let writer = file.clone();
                std::thread::spawn(move || {
                    let _ = run_piped(
                        &mut capture_child("sleeper"),
                        Some(Duration::from_secs(30)),
                        None,
                        |pid| {
                            publish_capture_pid(&writer, pid);
                            Ok(())
                        },
                        |_| Ok(()),
                    );
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while !file.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(file.exists());
                shutdown();
                assert!(run_with_timeout_captured(
                    &mut capture_child("sleeper"),
                    Duration::from_secs(5),
                    100
                )
                .unwrap_err()
                .contains("sedang ditutup"));
                // Bypass all Rust destructors: shutdown must have terminated the
                // registered helper already, without waiting for its worker.
                std::process::exit(0);
            }
            "shutdown-inflight" => {
                use std::sync::{mpsc, Barrier};
                let mut active = ownership::spawn(&mut capture_child("sleeper")).unwrap();
                let ready = Arc::new(Barrier::new(2));
                let release = Arc::new(Barrier::new(2));
                let worker_ready = ready.clone();
                let worker_release = release.clone();
                let pending = std::thread::spawn(move || {
                    let mut child = ownership::spawn_paused_for_test(
                        &mut capture_child("sleeper"),
                        &worker_ready,
                        &worker_release,
                    )
                    .unwrap();
                    assert!(!child.wait().unwrap().success());
                });
                ready.wait();

                let (cancelled_tx, cancelled_rx) = mpsc::channel();
                let cancellation = std::thread::spawn(move || {
                    active.terminate();
                    cancelled_tx
                        .send(active.wait().is_ok_and(|status| !status.success()))
                        .unwrap();
                });
                // A pending OS spawn must not own the registry mutex needed
                // to reap/cancel an unrelated already-owned child.
                let cancelled_while_pending = cancelled_rx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or(false);
                let (stopped_tx, stopped_rx) = mpsc::channel();
                let stopping = std::thread::spawn(move || {
                    shutdown();
                    stopped_tx.send(()).unwrap();
                });
                let deadline = Instant::now() + Duration::from_secs(2);
                while !ownership::admission_closed_for_test() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let admission_closed = ownership::admission_closed_for_test();
                let late_rejected = admission_closed
                    && ownership::spawn(&mut capture_child("sleeper"))
                        .err()
                        .is_some_and(|error| error.to_string().contains("sedang ditutup"));
                let stopped_before_registration =
                    stopped_rx.recv_timeout(Duration::from_millis(100)).is_ok();

                // Release before asserting so a failing test never strands
                // its deliberately paused worker or shutdown thread.
                release.wait();
                cancellation.join().unwrap();
                stopping.join().unwrap();
                pending.join().unwrap();
                assert!(
                    cancelled_while_pending,
                    "pending spawn blocked active child cleanup"
                );
                assert!(
                    admission_closed && late_rejected,
                    "shutdown did not close spawn admission"
                );
                assert!(
                    !stopped_before_registration,
                    "shutdown returned before pending spawn cleanup"
                );
                std::process::exit(0);
            }
            "parent" => {
                let mut command = capture_child("sleeper");
                command.stderr(Stdio::inherit()).stdout(Stdio::inherit());
                #[cfg(windows)]
                hide_console(&mut command);
                let child = command.spawn().unwrap();
                let pid_file = std::env::var_os("WHISPERTUBE_CAPTURE_PID_FILE").unwrap();
                publish_capture_pid(std::path::Path::new(&pid_file), child.id());
                // Intentionally leave stderr inherited after the parent exits;
                // the outer test owns cleanup of this synthetic descendant.
                drop(child);
                if std::env::var_os("WHISPERTUBE_CAPTURE_PARENT_LINGER").is_some() {
                    std::thread::sleep(Duration::from_secs(30));
                }
            }
            "redirected-parent" => {
                let mut command = capture_child("sleeper");
                #[cfg(windows)]
                hide_console(&mut command);
                command.stdout(Stdio::null()).stderr(Stdio::null());
                // Inherit the owned leader's Unix group / Windows job.
                let child = command.spawn().unwrap();
                let pid_file = std::env::var_os("WHISPERTUBE_CAPTURE_PID_FILE").unwrap();
                publish_capture_pid(std::path::Path::new(&pid_file), child.id());
                drop(child);
                if std::env::var_os("WHISPERTUBE_CAPTURE_PARENT_FAIL").is_some() {
                    std::process::exit(7);
                }
            }
            _ => panic!("unknown capture fixture"),
        }
    }

    fn publish_capture_pid(path: &std::path::Path, pid: u32) {
        // The fixture may exit while the publisher is paused. Expose the PID
        // file only after its contents have been written and the file closed.
        let staging = path.with_extension("tmp");
        std::fs::write(&staging, pid.to_string()).unwrap();
        std::fs::rename(staging, path).unwrap();
    }

    fn capture_child(role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::tests::captured_probe_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_CAPTURE_CHILD", role);
        command
    }

    #[test]
    fn leader_exit_cleans_descendants_even_when_they_do_not_hold_pipes() {
        for failed in [false, true] {
            let file = std::env::temp_dir()
                .join(format!("whispertube-descendant-{}", uuid::Uuid::new_v4()));
            let mut command = capture_child("redirected-parent");
            command.env("WHISPERTUBE_CAPTURE_PID_FILE", &file);
            if failed {
                command.env("WHISPERTUBE_CAPTURE_PARENT_FAIL", "1");
            }
            let (status, _) =
                run_with_timeout_captured(&mut command, Duration::from_secs(10), 1024).unwrap();
            let pid = std::fs::read_to_string(&file).unwrap().parse().unwrap();
            assert_process_exited(pid);
            // Late cancellation must not use a stale bare PID.
            terminate_registered(pid);
            assert_eq!(status.success(), !failed);
            std::fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn leader_exit_cleans_descendants_holding_inherited_pipes() {
        let file =
            std::env::temp_dir().join(format!("whispertube-inherited-{}", uuid::Uuid::new_v4()));
        let mut command = capture_child("parent");
        command.env("WHISPERTUBE_CAPTURE_PID_FILE", &file);
        let (status, _) =
            run_with_timeout_captured(&mut command, Duration::from_secs(10), 1024).unwrap();
        assert!(status.success());
        assert_process_exited(std::fs::read_to_string(&file).unwrap().parse().unwrap());
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn large_stderr_is_completely_drained_before_success() {
        let mut received = 0usize;
        let result = run_piped(
            &mut capture_child("writer"),
            Some(Duration::from_secs(10)),
            None,
            |_| Ok(()),
            |event| {
                if let OutputEvent::Data(OutputStream::Stderr, bytes) = event {
                    received += bytes.len();
                }
                Ok(())
            },
        );
        assert!(result.is_ok(), "drained {received} bytes: {result:?}");
        assert!(result.unwrap().success());
        assert_eq!(received, 2 * 1024 * 1024);
    }

    #[test]
    fn captured_output_drains_large_stderr_but_retains_only_the_limit() {
        let (status, output) =
            run_with_timeout_captured(&mut capture_child("writer"), Duration::from_secs(10), 1024)
                .unwrap();
        assert!(status.success());
        assert!(output.starts_with(&"x".repeat(1024)));
        assert!(output.contains("stderr dipotong"));
        assert!(output.len() < 1200);
    }

    #[test]
    fn captured_timeout_terminates_a_running_parent_and_its_descendants() {
        let pid_file =
            std::env::temp_dir().join(format!("whispertube-capture-{}", uuid::Uuid::new_v4()));
        let mut command = capture_child("parent");
        command
            .env("WHISPERTUBE_CAPTURE_PID_FILE", &pid_file)
            .env("WHISPERTUBE_CAPTURE_PARENT_LINGER", "1");
        let started = Instant::now();
        let result = run_with_timeout_captured(&mut command, Duration::from_millis(300), 1024);
        if pid_file.exists() {
            #[cfg(windows)]
            assert_process_exited(std::fs::read_to_string(&pid_file).unwrap().parse().unwrap());
            std::fs::remove_file(&pid_file).unwrap();
        }
        let unfinished = pid_file.with_extension("tmp");
        if unfinished.exists() {
            std::fs::remove_file(unfinished).unwrap();
        }
        assert!(result.unwrap_err().contains("batas waktu"));
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn captured_cancellation_does_not_wait_for_stderr_eof() {
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancelled.store(true, Ordering::SeqCst);
            });
            let error = run_with_timeout_captured_cancelable(
                &mut capture_child("sleeper"),
                Duration::from_secs(10),
                1024,
                &cancelled,
            )
            .unwrap_err();
            assert!(error.contains("dibatalkan"));
        });
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn closed_streams_do_not_imply_process_completion() {
        let started = Instant::now();
        let (status, _) = run_with_timeout_captured(
            &mut capture_child("closed-streams"),
            Duration::from_secs(5),
            1024,
        )
        .unwrap();
        assert!(status.success());
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn pending_spawn_does_not_block_cancellation_and_shutdown_waits_for_registration() {
        let (status, stderr) = run_with_timeout_captured(
            &mut capture_child("shutdown-inflight"),
            Duration::from_secs(20),
            8192,
        )
        .unwrap();
        assert!(status.success(), "{stderr}");
    }

    #[test]
    fn cancelled_before_spawn_never_starts_a_child() {
        let cancelled = AtomicBool::new(true);
        let error = run_piped(
            &mut capture_child("sleeper"),
            Some(Duration::from_secs(5)),
            Some(&cancelled),
            |_| panic!("cancelled command spawned"),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.contains("dibatalkan"));
    }

    #[test]
    fn callback_failure_reaps_child_and_tracker_unwinds_after_panic() {
        let tracker = Mutex::new(None);
        let mut guard = None;
        let result = run_piped(
            &mut capture_child("sleeper"),
            Some(Duration::from_secs(5)),
            None,
            |pid| {
                guard = Some(ActiveProcessGuard::new(&tracker, pid)?);
                Ok(())
            },
            |_| Err("callback failure".into()),
        );
        assert_eq!(result.unwrap_err(), "callback failure");
        #[cfg(windows)]
        assert_process_exited(tracker.lock().unwrap().unwrap());
        drop(guard);
        assert_eq!(*tracker.lock().unwrap(), None);
        let panic = std::panic::catch_unwind(|| {
            let _guard = ActiveProcessGuard::new(&tracker, 123).unwrap();
            panic!("synthetic observer failure");
        });
        assert!(panic.is_err());
        assert_eq!(*tracker.lock().unwrap(), None);
    }

    #[test]
    fn output_lines_preserve_split_utf8_crlf_and_bound_unterminated_floods() {
        let mut lines = OutputLines::default();
        let mut output = Vec::new();
        let bytes = "你好\r\n\nlast".as_bytes();
        for byte in bytes {
            lines
                .push(&[*byte], |line| {
                    output.push(line);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(output, ["你好", ""]);
        assert_eq!(lines.finish().as_deref(), Some("last"));
        assert!(lines.finish().is_none());
        lines
            .push(&vec![b'x'; 2 * 1024 * 1024], |_| {
                panic!("unterminated line emitted")
            })
            .unwrap();
        assert!(lines.bytes.len() <= 128 * 1024);
        let line = lines.finish().unwrap();
        assert!(line.starts_with(&"x".repeat(128 * 1024)));
        assert!(line.ends_with("[output line dipotong karena terlalu panjang]"));
    }

    #[test]
    fn output_flood_cannot_starve_cancellation_or_watchdog() {
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                cancelled.store(true, Ordering::SeqCst);
            });
            let error = run_with_timeout_captured_cancelable(
                &mut capture_child("flood"),
                Duration::from_secs(5),
                1024,
                &cancelled,
            )
            .unwrap_err();
            assert!(error.contains("dibatalkan"));
        });
        assert!(started.elapsed() < Duration::from_secs(8));
        let error = run_with_timeout_captured(
            &mut capture_child("flood"),
            Duration::from_millis(150),
            1024,
        )
        .unwrap_err();
        assert!(error.contains("batas waktu"));
    }

    #[test]
    fn cancellation_terminates_running_parent_with_inherited_pipes() {
        let pid_file =
            std::env::temp_dir().join(format!("whispertube-cancel-{}", uuid::Uuid::new_v4()));
        let cancelled = AtomicBool::new(false);
        let mut command = capture_child("parent");
        command
            .env("WHISPERTUBE_CAPTURE_PID_FILE", &pid_file)
            .env("WHISPERTUBE_CAPTURE_PARENT_LINGER", "1");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !pid_file.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_millis(150));
                cancelled.store(true, Ordering::SeqCst);
            });
            assert!(run_with_timeout_captured_cancelable(
                &mut command,
                Duration::from_secs(8),
                1024,
                &cancelled
            )
            .unwrap_err()
            .contains("dibatalkan"));
        });
        #[cfg(windows)]
        assert_process_exited(std::fs::read_to_string(&pid_file).unwrap().parse().unwrap());
        std::fs::remove_file(pid_file).unwrap();
    }

    #[cfg(windows)]
    fn assert_process_exited(pid: u32) {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
            fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
        }
        // SYNCHRONIZE only; never read or modify the test process's memory.
        let raw = unsafe { OpenProcess(0x00100000, 0, pid) };
        if raw.is_null() {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(87),
                "cannot determine helper exit"
            );
            return;
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 5000) },
            0,
            "helper remains running: {pid}"
        );
    }

    #[cfg(unix)]
    fn assert_process_exited(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            // An orphan zombie is already dead; only its new parent can reap it.
            if state.trim().is_empty() || state.trim_start().starts_with('Z') {
                return;
            }
            if Instant::now() >= deadline {
                // Clean only the synthetic helper on failure.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                panic!("helper remains running: {pid}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    #[test]
    fn shutdown_kills_untracked_helpers_before_parent_exits_and_rejects_late_spawn() {
        let file =
            std::env::temp_dir().join(format!("whispertube-shutdown-{}", uuid::Uuid::new_v4()));
        let mut command = capture_child("shutdown-parent");
        command
            .env("WHISPERTUBE_CAPTURE_PID_FILE", &file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut parent = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let status = loop {
            if let Some(status) = parent.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                terminate_process_tree(parent.id());
                panic!("shutdown fixture hung");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        assert_process_exited(std::fs::read_to_string(&file).unwrap().parse().unwrap());
        std::fs::remove_file(file).unwrap();
    }

    fn sleeping_child() -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::tests::runtime_probe_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_RUNTIME_PROBE_CHILD", "1");
        command
    }

    #[test]
    fn runtime_timeout_reaps_child_and_clears_tracker() {
        let tracker = Mutex::new(None);
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        assert!(!probe_optional_runtime(
            &mut sleeping_child(),
            Duration::from_millis(100),
            &tracker,
            &cancelled
        )
        .unwrap());
        assert_eq!(*tracker.lock().unwrap(), None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn unusable_optional_runtime_is_reported_as_unavailable() {
        let fixture = std::env::temp_dir().join(format!(
            "whispertube-runtime-probe-invalid-{}{}",
            uuid::Uuid::new_v4(),
            if cfg!(windows) { ".exe" } else { "" }
        ));
        std::fs::write(&fixture, b"not an executable runtime").unwrap();
        let tracker = Mutex::new(None);
        let cancelled = AtomicBool::new(false);
        let available = probe_optional_runtime(
            &mut Command::new(&fixture),
            Duration::from_secs(1),
            &tracker,
            &cancelled,
        )
        .unwrap();
        std::fs::remove_file(fixture).unwrap();
        assert!(!available);
        assert_eq!(*tracker.lock().unwrap(), None);
    }

    #[test]
    fn runtime_cancel_is_propagated_and_reaps_tracked_child() {
        let tracker = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while tracker.lock().unwrap().is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(tracker.lock().unwrap().is_some());
                cancelled.store(true, Ordering::SeqCst);
            });
            let error = probe_optional_runtime(
                &mut sleeping_child(),
                Duration::from_secs(10),
                &tracker,
                &cancelled,
            )
            .unwrap_err();
            assert!(error.contains("dibatalkan"));
        });
        assert_eq!(*tracker.lock().unwrap(), None);
    }
}
