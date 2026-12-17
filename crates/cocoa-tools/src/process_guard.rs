//! Process-lifetime cleanup for executables that opt in before admitting work.
//!
//! A guard leads each command group and waits for its owner's private pipe to
//! close. It kills its own group even if the owner was killed without cleanup.
//! Groups remain independent; this is neither confinement nor rollback.

use std::{
    io::{self, Read, Write},
    path::PathBuf,
    process::Stdio,
    sync::OnceLock,
    time::Duration,
};

use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getpgrp, getpid, kill_process_group, waitid,
};
use tokio::{io::AsyncReadExt, process::Child};

/// Private executable entry point, dispatched before configuration or runtime setup.
pub const ARGUMENT: &str = "--internal-process-guard";

static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Enable guards for subsequent command and MCP launches in this process.
/// The current executable must dispatch `ARGUMENT` to `run` before other setup.
/// Call once during startup, before admitting any sessions. Libraries otherwise
/// retain their ordinary in-process ownership contract.
///
/// # Errors
/// Report failure to locate the executable or repeated initialization.
pub fn enable() -> io::Result<()> {
    EXECUTABLE
        .set(std::env::current_exe()?)
        .map_err(|_| io::Error::other("process guards already enabled"))
}

/// Wait for owner loss, then kill this guard's own group, including itself.
/// Only a fresh group leader may enter. No payload, credentials or configuration
/// are read. The readiness byte precedes admission of any group members.
///
/// # Errors
/// Reject invocation outside a dedicated group or failure to signal that group.
pub fn run() -> io::Result<()> {
    let group = getpid();
    if getpgrp() != group {
        return Err(io::Error::other("process guard must lead its group"));
    }
    // Startup/pipe failure must also close the group, without printing data.
    let result = hold_lease();
    kill_process_group(group, Signal::KILL)?;
    result
}

/// An unreaped group leader plus its private, close-on-exec owner lease.
/// Retain it until the last destructive group signal, then call `reap`.
/// Dropping it closes the lease and lets Tokio reap the helper asynchronously.
pub struct ProcessGuard {
    child: Child,
    group: Pid,
}

impl ProcessGuard {
    /// Start one guard after reserving the command's existing capacity slot.
    /// Return `None` unless this executable opted in. Startup is bounded to two
    /// seconds and cancellation-safe; no work may join before readiness.
    ///
    /// # Errors
    /// Report spawn, startup or pipe failure. No command has been admitted yet.
    pub async fn start() -> io::Result<Option<Self>> {
        let Some(executable) = EXECUTABLE.get() else {
            return Ok(None);
        };
        let child = tokio::process::Command::new(executable)
            .arg(ARGUMENT)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("process guard has no ID"))?;
        let mut guard = Self { child, group };
        let mut ready = guard
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("process guard has no readiness pipe"))?;
        if tokio::time::timeout(Duration::from_secs(2), ready.read_u8()).await?? != 1 {
            return Err(io::Error::other("invalid process guard readiness"));
        }
        Ok(Some(guard))
    }

    /// Group reserved by the unreaped helper. Never use it after `reap`.
    #[must_use]
    pub fn group(&self) -> Pid {
        self.group
    }

    /// Check helper health without releasing its PID reservation.
    ///
    /// # Errors
    /// Report unavailable child status.
    pub fn exited(&self) -> io::Result<bool> {
        Ok(waitid(
            WaitId::Pid(self.group),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
        )?
        .is_some())
    }

    /// Reap after the owner's final group signal, under its cleanup deadline.
    ///
    /// # Errors
    /// Report unavailable child status.
    pub async fn reap(&mut self) -> io::Result<()> {
        self.child.wait().await?;
        Ok(())
    }
}

fn hold_lease() -> io::Result<()> {
    // An orphaned group containing a stopped member receives SIGHUP. Catch it
    // before readiness so it cannot kill the cleanup owner before the final KILL.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let _entered = runtime.enter();
    let _hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    let mut byte = [0];
    loop {
        match io::stdin().read(&mut byte) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.map(|_| ()),
        }
    }
}
