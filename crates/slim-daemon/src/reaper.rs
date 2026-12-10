use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::manager::LeaseManager;

/// Check whether an OS process with `pid` is still alive (`kill(pid, 0)`).
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: Signal 0 performs only existence/permission checking and delivers no signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    // EPERM means the process exists under another UID; ESRCH means it does not exist.
    err.raw_os_error() == Some(libc::EPERM)
}

/// Spawn the background auto-reaper task that periodically sweeps orphaned (dead `owner_pid`) and
/// expired (`idle_ttl` / `max_lease_ttl`) emulator leases.
pub fn spawn_reaper(
    manager: Arc<LeaseManager>,
    interval: Duration,
    mut shutdown: oneshot::Receiver<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    debug!("auto-reaper shutting down");
                    break;
                }
                _ = ticker.tick() => {
                    let reaped = manager.reap_expired().await;
                    if !reaped.is_empty() {
                        info!(count = reaped.len(), leases = ?reaped, "auto-reaped orphaned/expired leases");
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_pid_is_alive_and_dead_pid_is_not() {
        assert!(is_pid_alive(std::process::id()));
        // Spawn a short-lived process, wait for it to exit, then confirm `is_pid_alive` is false.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        assert!(!is_pid_alive(dead_pid));
    }
}
