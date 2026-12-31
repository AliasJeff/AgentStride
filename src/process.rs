//! Process trees and orderly stops.
//!
//! An agent starts tools, and the tools start builds. Stopping the agent has
//! to stop all of it, or an attempt that was given up goes on writing to the
//! repository next to the one that replaced it.

use std::process::{Child, Command};

/// Make the command the root of a tree that [`kill_tree`] can take down.
pub fn own_tree(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    command
}

/// Kill a child started through [`own_tree`] with everything it started, and
/// reap it.
pub fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    signal_tree(child, libc::SIGKILL);
    #[cfg(windows)]
    {
        use std::process::Stdio;
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Ask a tree to stop by itself. False where there is no way to ask.
pub fn ask_to_stop(child: &Child) -> bool {
    #[cfg(unix)]
    {
        signal_tree(child, libc::SIGTERM);
        true
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        false
    }
}

#[cfg(unix)]
fn signal_tree(child: &Child, signal: libc::c_int) {
    // SAFETY: `kill` only takes numbers, and the group is the child's own:
    // the child has not been reaped, so its id still names it.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), signal);
    }
}

#[cfg(unix)]
mod stop {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn request(_signal: libc::c_int) {
        REQUESTED.store(true, Ordering::SeqCst);
    }

    /// From here on SIGINT and SIGTERM are requests, answered by whoever
    /// looks at [`requested`].
    pub fn listen() {
        let handler = request as *const () as libc::sighandler_t;
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGINT, handler);
            libc::signal(libc::SIGTERM, handler);
        }
    }

    pub fn requested() -> bool {
        REQUESTED.load(Ordering::SeqCst)
    }
}

/// Windows ends every process of a console on Ctrl-C, so there is nothing to
/// listen for.
#[cfg(not(unix))]
mod stop {
    pub fn listen() {}

    pub fn requested() -> bool {
        false
    }
}

pub use stop::{listen as listen_for_stop, requested as stop_requested};
