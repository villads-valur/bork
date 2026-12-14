use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static SIGNAL_RECEIVED: AtomicBool = AtomicBool::new(false);

/// Held for the lifetime of the process; dropping it releases the flock.
static LOCK_FILE: Mutex<Option<File>> = Mutex::new(None);

pub fn signal_received() -> bool {
    SIGNAL_RECEIVED.load(Ordering::Relaxed)
}

/// SIGINT is already captured by crossterm in raw mode.
pub fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            signal_handler as *const () as libc::sighandler_t,
        );
    }
}

/// Longer than any clean shutdown: the watchdog's grace plus the 10s a quit
/// waits for a backup in flight.
const KERNEL_KILL_AFTER_SECS: libc::c_uint = 30;

extern "C" fn signal_handler(_sig: libc::c_int) {
    SIGNAL_RECEIVED.store(true, Ordering::Relaxed);
    // Fallback if neither the event loop nor the watchdog gets the process
    // out: a second signal, or the alarm, terminates it in the kernel.
    // SAFETY: `signal` and `alarm` are async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::signal(libc::SIGHUP, libc::SIG_DFL);
        libc::alarm(KERNEL_KILL_AFTER_SECS);
    }
}

/// The event loop checks the signal flag every 50ms tick, so a miss this
/// long means it's stuck.
const SIGNAL_GRACE: Duration = Duration::from_secs(2);
const WATCHDOG_POLL: Duration = Duration::from_millis(250);

/// Run `on_stuck` if a signal arrives and the event loop never sets
/// `shutdown`. When the terminal goes away (tmux session killed, window
/// closed), crossterm's `event::poll` spins forever on the hung-up tty and
/// never returns to the loop.
pub fn spawn_signal_watchdog(shutdown: Arc<AtomicBool>, on_stuck: impl FnOnce() + Send + 'static) {
    thread::spawn(move || {
        let shutdown_started = || shutdown.load(Ordering::Relaxed);
        if loop_ignores_signal(
            signal_received,
            shutdown_started,
            SIGNAL_GRACE,
            WATCHDOG_POLL,
        ) {
            on_stuck();
        }
    });
}

/// Blocks until the loop shuts down (false) or leaves a signal unanswered
/// for `grace` (true).
fn loop_ignores_signal(
    signalled: impl Fn() -> bool,
    shutdown_started: impl Fn() -> bool,
    grace: Duration,
    poll: Duration,
) -> bool {
    let mut deadline: Option<Instant> = None;
    loop {
        if shutdown_started() {
            return false;
        }
        if deadline.is_none() && signalled() {
            deadline = Some(Instant::now() + grace);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return true;
        }
        thread::sleep(poll);
    }
}

fn lock_path(lock_dir: &Path) -> PathBuf {
    lock_dir.join("bork.pid")
}

/// Acquire an exclusive file lock (flock) on the PID file.
///
/// Unlike the previous check-then-write approach, flock is atomic and
/// race-free. The OS releases the lock automatically when the process exits
/// (including crashes and battery death), so stale locks are impossible.
pub fn acquire_lock(project_root: &Path) -> anyhow::Result<()> {
    let path = lock_path(project_root);
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;

    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)?;

    let fd = file.as_raw_fd();
    let ret = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };

    if ret != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            let existing_pid = read_pid_from_file(&mut file).unwrap_or(0);
            anyhow::bail!("Another bork instance is already running (PID {existing_pid}).");
        }
        return Err(err.into());
    }

    // We hold the lock. Write our PID (truncate first in case old content was longer).
    file.set_len(0)?;
    file.seek(std::io::SeekFrom::Start(0))?;
    writeln!(file, "{}", std::process::id())?;
    file.sync_all()?;

    // Keep the File alive so the flock is held for the process lifetime.
    if let Ok(mut guard) = LOCK_FILE.lock() {
        *guard = Some(file);
    }

    Ok(())
}

/// Release the lock by dropping the held file descriptor.
///
/// The PID file is intentionally left in place: unlinking it would race with
/// another instance that already opened and flocked the same inode, allowing
/// a third instance to create a fresh file and lock it concurrently. The
/// flock release alone is sufficient.
pub fn release_lock(_project_root: &Path) {
    if let Ok(mut guard) = LOCK_FILE.lock() {
        // Drop the File, which closes the fd and releases the flock.
        *guard = None;
    }
}

fn read_pid_from_file(file: &mut File) -> Option<u32> {
    file.seek(std::io::SeekFrom::Start(0)).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    buf.trim().parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRACE: Duration = Duration::from_millis(40);
    const POLL: Duration = Duration::from_millis(5);

    #[test]
    fn loop_that_ignores_a_signal_is_reported_stuck() {
        assert!(loop_ignores_signal(|| true, || false, GRACE, POLL));
    }

    #[test]
    fn loop_that_shuts_down_after_a_signal_is_not_stuck() {
        let signalled_at = Instant::now();
        let shutting_down = || signalled_at.elapsed() >= Duration::from_millis(10);
        assert!(!loop_ignores_signal(|| true, shutting_down, GRACE, POLL));
    }

    #[test]
    fn normal_quit_without_a_signal_is_not_stuck() {
        assert!(!loop_ignores_signal(|| false, || true, GRACE, POLL));
    }
}
