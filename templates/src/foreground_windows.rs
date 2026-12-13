//! Suspended foreground children owned by a non-inheritable Windows job.
//!
//! Assignment precedes the child's first instruction. Kill-on-close covers owner
//! loss after assignment, including descendants whose direct parent has exited.
//! Stable process spawning cannot atomically assign the job: owner loss between
//! CreateProcess and assignment can leave a suspended child. Tokio can also fail
//! to wrap its pipes before returning that child's handle. Neither gap can be
//! reported as complete cleanup, even when ordinary native trials pass.
use std::ffi::c_void;
use std::io;
use std::time::{Duration, Instant};

#[path = "owned_process_windows.rs"]
mod process;

const CLEANUP_LIMIT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0800;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    min_working: usize,
    max_working: usize,
    active: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process: usize,
    peak_job: usize,
}

#[repr(C)]
#[derive(Default)]
struct Accounting {
    user_time: i64,
    kernel_time: i64,
    period_user_time: i64,
    period_kernel_time: i64,
    page_faults: u32,
    total_processes: u32,
    active_processes: u32,
    terminated_processes: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetInformationJobObject(
        job: *mut c_void,
        class: u32,
        info: *const c_void,
        length: u32,
    ) -> i32;
    fn QueryInformationJobObject(
        job: *mut c_void,
        class: u32,
        info: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
}

/// Owns only members of this foreground job. Explicit Windows breakaway launches
/// may leave it; detaching from the console alone does not remove job membership.
pub(super) struct Guard {
    handle: usize,
}

impl Guard {
    /// Request termination immediately without waiting for child reaping or job
    /// accounting. The caller must still await the child and verify terminate.
    pub(super) fn stop(&self) {
        let _ = process::terminate(self.handle);
    }

    fn active_processes(&self) -> io::Result<u32> {
        let mut info = Accounting::default();
        if unsafe {
            QueryInformationJobObject(
                self.handle as *mut c_void,
                1,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<Accounting>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.active_processes)
    }

    /// Stop and verify all still-attached processes, even after normal child exit.
    /// An error means cleanup has not been confirmed. Keep the guard until the
    /// caller has handled that error; dropping it still closes the job handle.
    pub(super) fn terminate(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + CLEANUP_LIMIT;
        // Request termination before any fallible accounting query. A failed
        // request is harmless only if accounting confirms no members remain.
        let stopped = process::terminate(self.handle);
        loop {
            if self.active_processes()? == 0 {
                return Ok(());
            }
            stopped.as_ref().map_err(|error| {
                io::Error::new(error.kind(), format!("Foreground job stop failed: {error}"))
            })?;
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Foreground job still has active processes after cleanup deadline",
                ));
            }
            std::thread::sleep(
                POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Closing the sole, non-inheritable handle is also the owner-loss
        // failsafe. Drop cannot communicate a failed verification to its caller.
        self.stop();
        process::close(self.handle);
    }
}

fn stop_unassigned(child: &mut tokio::process::Child) -> io::Result<()> {
    child.start_kill()?;
    let handle = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("Suspended child handle unavailable for cleanup"))?;
    match unsafe { WaitForSingleObject(handle, CLEANUP_LIMIT.as_millis() as u32) } {
        WAIT_OBJECT_0 => match child.try_wait()? {
            Some(_) => Ok(()),
            None => Err(io::Error::other(
                "Suspended child exit could not be confirmed",
            )),
        },
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Suspended child cleanup exceeded its deadline",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}

fn unconfirmed(cause: io::Error, detail: impl std::fmt::Display) -> io::Error {
    super::cleanup_unconfirmed();
    io::Error::new(
        cause.kind(),
        format!("{cause}. Foreground cleanup unconfirmed ({detail})"),
    )
}

/// Start with inherited console and caller-selected streams, assigning ownership
/// before resuming user code. Every successful return requires explicit terminate
/// and child reaping by the caller on normal completion as well as cancellation.
pub(super) fn spawn(
    command: &mut tokio::process::Command,
    deadline: tokio::time::Instant,
) -> io::Result<(tokio::process::Child, Guard)> {
    command
        .kill_on_drop(true)
        .creation_flags(process::CREATE_SUSPENDED);
    // Pipe registration can fail after process creation. In that case Tokio
    // does not give us the process handle needed to verify its exit.
    let mut child = command
        .spawn()
        .map_err(|error| unconfirmed(error, "no process handle"))?;
    let handle = match process::attach(&child) {
        Ok(handle) => handle,
        Err(error) => {
            return match stop_unassigned(&mut child) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(unconfirmed(error, cleanup)),
            };
        }
    };
    let mut guard = Guard { handle };
    let mut limits = ExtendedLimits::default();
    limits.basic.flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    #[cfg(cargo_ai_cli)]
    let allow_breakaway = !crate::commands::machine::selected();
    #[cfg(not(cargo_ai_cli))]
    let allow_breakaway = true;
    if allow_breakaway {
        limits.basic.flags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    }
    let configured = unsafe {
        SetInformationJobObject(
            handle as *mut c_void,
            9,
            &limits as *const _ as *const c_void,
            std::mem::size_of::<ExtendedLimits>() as u32,
        )
    };
    let start = if super::canceled() {
        Err(io::ErrorKind::Interrupted.into())
    } else if tokio::time::Instant::now() >= deadline {
        Err(io::ErrorKind::TimedOut.into())
    } else if configured == 0 {
        Err(io::Error::last_os_error())
    } else {
        child
            .id()
            .ok_or_else(|| io::Error::other("Suspended child identity unavailable"))
            .and_then(process::resume)
    };
    if let Err(error) = start {
        return match guard.terminate() {
            Ok(()) => match child.try_wait() {
                Ok(Some(_)) => Err(error),
                result => Err(unconfirmed(
                    error,
                    format!("child reaping returned {result:?}"),
                )),
            },
            Err(cleanup) => Err(unconfirmed(error, cleanup)),
        };
    }
    Ok((child, guard))
}
