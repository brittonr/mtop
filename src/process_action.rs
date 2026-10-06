use anyhow::{Result, bail, ensure};

/// Signals are local-only: the remote agent accepts snapshot requests, never commands.
/// Start time guards stale UI selections; Linux pidfds pin the selected process identity.
pub(crate) fn send_signal(pid: u32, start_time: u64, signal: i32) -> Result<()> {
    ensure!(pid > 0 && start_time > 0, "no live process selected");
    ensure!((1..=64).contains(&signal), "invalid signal");

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if raw < 0 {
            bail!(
                "opening pidfd for {pid}: {}",
                std::io::Error::last_os_error()
            );
        }
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as i32) };

        let mut system = System::new();
        let target = Pid::from_u32(pid);
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[target]),
            true,
            ProcessRefreshKind::nothing(),
        );
        let process = system.process(target);
        ensure!(
            process.is_some_and(|process| process.start_time() == start_time),
            "process {pid} changed or exited; select it again"
        );

        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if result < 0 {
            bail!(
                "signaling process {pid}: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("local process signals require Linux pidfds")
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    #[test]
    fn refuses_reused_identity_and_signals_exact_process() {
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .expect("spawn test process");
        let pid = child.id();
        let mut system = System::new();
        let target = Pid::from_u32(pid);
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[target]),
            true,
            ProcessRefreshKind::nothing(),
        );
        let start = system.process(target).expect("test process").start_time();
        let result = send_signal(pid, start + 1, libc::SIGTERM);
        assert!(result.is_err());
        assert!(child.try_wait().expect("check child").is_none());
        if let Err(error) = send_signal(pid, start, libc::SIGTERM) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("could not signal exact test process: {error}");
        }
        assert_eq!(
            child.wait().expect("reap child").signal(),
            Some(libc::SIGTERM)
        );
    }
}
