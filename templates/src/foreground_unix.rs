//! A short-lived, private process group keeps ownership even after the command
//! exits. Its leader watches a close-on-exec socket. Losing the caller (even to
//! SIGKILL) closes the socket and the leader stops its own group. No orphaned
//! supervisor looks up a possibly recycled group ID to send a destructive signal.
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

const INT: i32 = 2;
const KILL: i32 = 9;
const TERM: i32 = 15;
const TTOU: i32 = 22;
const IGNORE: usize = 1;
const NOHANG: i32 = 1;
const ESRCH: i32 = 3;
#[cfg(target_os = "linux")]
type PollCount = std::ffi::c_ulong;
#[cfg(not(target_os = "linux"))]
type PollCount = u32;

unsafe extern "C" {
    fn fork() -> i32;
    fn getpid() -> i32;
    fn getpgrp() -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn tcgetpgrp(fd: i32) -> i32;
    fn tcsetpgrp(fd: i32, group: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn poll(fds: *mut std::ffi::c_void, count: PollCount, milliseconds: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn getdtablesize() -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const std::ffi::c_void, len: usize) -> isize;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(code: i32) -> !;
}

// A terminal sends SIGINT to the new foreground group. Notify the original
// caller over its private socket. Never address another process by a cached PID.
// The signal handler runs only inside the supervisor and writes at most once.
static INTERRUPT_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
const INTERRUPTED: u8 = 2;

extern "C" fn interrupt(_: i32) {
    let fd = INTERRUPT_FD.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        unsafe { write(fd, std::ptr::from_ref(&INTERRUPTED).cast(), 1) };
    }
}

fn relay_interrupt() -> io::Result<()> {
    // Deliver to this process only so the installed CLI handler (or the
    // normal signal disposition) decides how to end the invocation.
    if unsafe { kill(getpid(), INT) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn terminal_events(mut socket: UnixStream) -> io::Result<()> {
    let mut event = [0];
    loop {
        match socket.read(&mut event) {
            Ok(0) => return Ok(()),
            Ok(_) if event[0] == INTERRUPTED => relay_interrupt()?,
            Ok(_) => return Err(io::Error::other("Foreground terminal restoration failed")),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        }
    }
}

// Ask the OS for the private child's frozen descriptor table from the
// parent. No filesystem or allocation calls in the fork child. On unavailable
// or truncated lists, close up to the system limit.
#[cfg(target_os = "macos")]
fn descriptor_limit(id: i32) -> i32 {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Descriptor {
        fd: i32,
        kind: u32,
    }
    unsafe extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut Descriptor, size: i32)
            -> i32;
    }
    const LIST_FDS: i32 = 1;
    let mut descriptors = [Descriptor::default(); 256];
    let size = std::mem::size_of_val(&descriptors) as i32;
    let count = unsafe { proc_pidinfo(id, LIST_FDS, 0, descriptors.as_mut_ptr(), size) };
    if count > 0 && count < size {
        return descriptors
            .iter()
            .map(|item| item.fd)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
    }
    unsafe { getdtablesize() }
}

#[cfg(not(target_os = "macos"))]
fn descriptor_limit(id: i32) -> i32 {
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir(format!("/proc/{id}/fd")) {
        let mut limit = 0;
        for entry in entries {
            let Ok(entry) = entry else {
                return unsafe { getdtablesize() };
            };
            if let Ok(n) = entry.file_name().to_string_lossy().parse::<i32>() {
                limit = limit.max(n.saturating_add(1));
            }
        }
        if limit > 0 {
            return limit;
        }
    }
    unsafe { getdtablesize() }
}

// After fork the caller may have other threads holding locks. Use only raw,
// async-signal-safe operations until _exit. Never unwind or run destructors.
unsafe fn supervise(fd: i32, parent: i32, terminal: i32) -> ! {
    unsafe {
        close(parent);
        let mut limit = 0i32;
        if read(fd, (&mut limit as *mut i32).cast(), 4) != 4 || limit <= fd {
            _exit(1);
        }
        if setpgid(0, 0) != 0 || getpgrp() != getpid() {
            _exit(1);
        }
        if terminal > 0 {
            INTERRUPT_FD.store(fd, Ordering::Relaxed);
        }
        if signal(TTOU, IGNORE) == usize::MAX
            || signal(TERM, IGNORE) == usize::MAX
            || signal(INT, interrupt as *const () as usize) == usize::MAX
        {
            _exit(1);
        }
        // In particular, never keep another supervisor's control socket or
        // another command's output pipes open across a concurrent invocation.
        let mut n = 1;
        while n < limit {
            if n != fd {
                close(n);
            }
            n += 1;
        }
        if terminal > 0 && (tcgetpgrp(0) != terminal || tcsetpgrp(0, getpid()) != 0) {
            _exit(1);
        }
        let mut byte = 1u8;
        if write(fd, std::ptr::from_ref(&byte).cast(), 1) == 1
            && read(fd, std::ptr::from_mut(&mut byte).cast(), 1) == 1
        {
            // Request termination before escalation. Parent loss bypasses
            // this grace period, and cannot leave a blocked reader.
            kill(0, TERM);
            poll(std::ptr::null_mut(), 0, 3);
        }
        if terminal > 0 && tcgetpgrp(0) == getpid() && tcsetpgrp(0, terminal) != 0 {
            let _ = write(fd, std::ptr::from_ref(&byte).cast(), 1);
        }
        // The group leader is still alive. This cannot target another run.
        kill(0, KILL);
        _exit(2);
    }
}

struct Group {
    id: i32,
    socket: UnixStream,
    terminal: i32,
    stopping: AtomicBool,
    relay: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Group {
    fn start(terminal: i32) -> io::Result<Self> {
        let (mut parent, watcher) = UnixStream::pair()?;
        parent.set_read_timeout(Some(Duration::from_secs(1)))?;
        let fd = watcher.as_raw_fd();
        let parent_fd = parent.as_raw_fd();
        if fd <= 0 {
            return Err(io::Error::other("Cannot isolate foreground supervisor"));
        }
        let id = unsafe { fork() };
        if id < 0 {
            return Err(io::Error::last_os_error());
        }
        if id == 0 {
            unsafe { supervise(fd, parent_fd, terminal) }
        }
        drop(watcher);
        let ready = parent
            .write_all(&descriptor_limit(id).to_ne_bytes())
            .and_then(|_| loop {
                let mut event = [0];
                parent.read_exact(&mut event)?;
                match event[0] {
                    1 => return Ok(()),
                    INTERRUPTED => relay_interrupt()?,
                    _ => return Err(io::Error::other("Unexpected supervisor event")),
                }
            });
        let mut group = Self {
            id,
            socket: parent,
            terminal,
            stopping: AtomicBool::new(false),
            relay: None,
        };
        let ready = ready.and_then(|()| {
            if terminal > 0 {
                let events = group.socket.try_clone()?;
                group.relay =
                    Some(std::thread::Builder::new().spawn(move || terminal_events(events))?);
            }
            Ok(())
        });
        if let Err(error) = ready {
            // The normal guard does not exist yet. Keep an unverified
            // supervisor exit visible even if the action continues.
            if let Err(cleanup) = group.finish() {
                super::cleanup_unconfirmed();
                return Err(io::Error::new(
                    error.kind(),
                    format!("Foreground setup failed ({error}). Cleanup unconfirmed ({cleanup})"),
                ));
            }
            return Err(error);
        }
        Ok(group)
    }

    fn stop(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Write);
    }

    fn finish(&mut self) -> io::Result<()> {
        self.stop();
        let result = self.verify_exit();
        if let Some(relay) = self.relay.take() {
            if result.is_err() {
                let _ = self.socket.shutdown(std::net::Shutdown::Read);
            }
            relay
                .join()
                .map_err(|_| io::Error::other("Foreground terminal relay failed"))??;
        }
        result
    }

    fn verify_exit(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut status = 0;
        let mut reaped = false;
        loop {
            if !reaped {
                let result = unsafe { waitpid(self.id, &mut status, NOHANG) };
                if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return Err(io::Error::last_os_error());
                }
                reaped = result == self.id;
            }
            if reaped
                && unsafe { kill(-self.id, 0) } < 0
                && io::Error::last_os_error().raw_os_error() == Some(ESRCH)
            {
                let terminal = if self.terminal > 0 {
                    unsafe { tcgetpgrp(0) }
                } else {
                    0
                };
                if status != KILL
                    || terminal < 0
                    || terminal == self.id
                    || (self.relay.is_none() && self.socket.read(&mut [0])? != 0)
                {
                    return Err(io::Error::other("Unexpected foreground supervisor exit"));
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("Foreground group did not settle"));
            }
            std::thread::sleep(Duration::from_micros(150));
        }
    }
}

#[cfg(test)]
#[test]
fn failed_handshake_preserves_cleanup_uncertainty() {
    // No real foreground group can match this ID. The supervisor must exit
    // before taking the terminal or starting an action.
    let error = Group::start(i32::MAX)
        .err()
        .expect("invalid terminal accepted");
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("Foreground setup failed ("),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("Cleanup unconfirmed ("), "{diagnostic}");
}

// A terminal has one foreground process group. Concurrent readers in the same
// invocation must share it, just as they share the invocation's deadline.
static ACTIVE: Mutex<Weak<Group>> = Mutex::new(Weak::new());

pub(super) struct Guard(Option<Arc<Group>>);

impl Guard {
    pub(super) fn stop(&self) {
        if let Some(group) = &self.0 {
            let _active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if !group.stopping.swap(true, Ordering::Relaxed) {
                let _ = (&group.socket).write(&[1]);
            }
        }
    }

    pub(super) fn terminate(&mut self) -> io::Result<()> {
        let Some(group) = self.0.take() else {
            return Ok(());
        };
        let _terminal = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        // Earlier lanes release their share after reaping their direct child.
        // The final lane always verifies the whole group before it returns.
        // The invocation joins every lane before it can report success.
        if let Ok(mut group) = Arc::try_unwrap(group) {
            group.finish()?;
        }
        Ok(())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.terminate().is_err() {
            super::cleanup_unconfirmed();
        }
    }
}

pub(super) fn spawn(
    command: &mut Command,
    deadline: tokio::time::Instant,
) -> io::Result<(Child, Guard)> {
    // Machine output limits are per command. A lane that exceeds its bound
    // must never stop a peer. Give each machine command its own group, even
    // if the caller supplied a terminal rather than a pipe.
    #[cfg(cargo_ai_cli)]
    let machine = crate::commands::machine::selected();
    #[cfg(not(cargo_ai_cli))]
    let machine = false;
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let group = if let Some(group) = active.upgrade() {
        if group.stopping.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        group
    } else {
        let current = unsafe { tcgetpgrp(0) };
        let terminal = if current > 0 && current == unsafe { getpgrp() } {
            current
        } else {
            0
        };
        let group = Arc::new(Group::start(terminal)?);
        if !machine {
            *active = Arc::downgrade(&group);
        }
        group
    };
    command.process_group(group.id).kill_on_drop(true);
    let guard = Guard(Some(group));
    let result = if super::canceled() {
        Err(io::ErrorKind::Interrupted.into())
    } else if tokio::time::Instant::now() >= deadline {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        command.spawn()
    };
    drop(active);
    Ok((result?, guard))
}
