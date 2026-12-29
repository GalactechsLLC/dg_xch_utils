//! Cancellation on Ctrl-C and on a request to terminate.
use std::sync::Once;
use std::sync::atomic::AtomicBool;

static CANCELLED: AtomicBool = AtomicBool::new(false);

/// The flag a plotting process checks between steps. The first call installs
/// handlers that set it on SIGINT, SIGTERM and SIGHUP, so the process leaves
/// through its error path and removes its partial files. A second Ctrl-C ends
/// the process at once. Other platforms keep their default behaviour.
pub fn flag() -> &'static AtomicBool {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(install);
    &CANCELLED
}

#[cfg(unix)]
fn install() {
    extern "C" fn handle(signal: libc::c_int) {
        // Only async-signal-safe calls may run here.
        if CANCELLED.swap(true, std::sync::atomic::Ordering::SeqCst) && signal == libc::SIGINT {
            // SAFETY: `_exit` is async-signal-safe and does not return.
            unsafe { libc::_exit(130) };
        }
    }
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler touches one atomic and may call `_exit`.
        unsafe {
            let handler = handle as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // Stay immune where the caller asked for it, as nohup does.
            if libc::signal(signal, handler) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

#[cfg(not(unix))]
fn install() {}

/// Set for a helper that must not outlive the process that started it.
pub const PARENT_PID: &str = "DGX_PARENT_PID";

/// In a process started with [PARENT_PID], request termination when its
/// parent exits, however that happens. Linux only. Processes this one
/// starts inherit the variable and follow this one in turn.
pub fn follow_parent() {
    #[cfg(target_os = "linux")]
    if std::env::var_os(PARENT_PID).is_some() {
        // SAFETY: sets an attribute of this process and has no other effect.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) };
    }
}

/// Ask a child process to stop as Ctrl-C would. Elsewhere, end it.
pub fn stop_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: signals a child this process started and has not reaped.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    #[cfg(not(unix))]
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn a_termination_request_sets_the_flag_and_stops_a_child() {
        let flag = super::flag();
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        super::stop_child(&mut child);
        assert!(!child.wait().unwrap().success());
        // SAFETY: raises a handled signal in this process.
        unsafe { libc::raise(libc::SIGTERM) };
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
        // A second request to terminate must not end the process.
        unsafe { libc::raise(libc::SIGTERM) };
        flag.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}
