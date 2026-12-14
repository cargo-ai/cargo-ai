//! Private, inert Windows launcher. No application startup runs in this process.
//!
//! An anonymous stdin pipe carries activation only after job assignment. Until
//! then EOF, malformed input, or a bounded deadline ends the helper without work.
//! No named IPC object, environment flag, shell command, or PID lookup is trusted.
use std::ffi::{c_void, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::process::{Command, Stdio};
use std::time::Duration;

#[cfg(test)]
pub(super) const TEST_HOST_ENV: &str = "CARGO_AI_TEST_FOREGROUND_HOST";

pub(super) const FLAG: &str = "--cargo-ai-internal-foreground-v1";
pub(super) const MAGIC: &[u8; 8] = b"CAIFG001";
pub(super) const MAX_PACKET: usize = 1024 * 1024;
pub(super) const STARTUP_MILLIS: u64 = 500;
pub(super) const KILL_ON_CLOSE: u32 = 0x2000;
pub(super) const BREAKAWAY_OK: u32 = 0x0800;
const HANDLE_FLAG_INHERIT: u32 = 1;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    pub(super) program: Vec<u16>,
    pub(super) args: Vec<Vec<u16>>,
    pub(super) cwd: Option<Vec<u16>>,
    pub(super) env: Vec<(Vec<u16>, Option<Vec<u16>>)>,
    pub(super) input: Input,
    pub(super) job: usize,
    pub(super) reply: usize,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) enum Input {
    Null,
    Console,
    Handle(usize),
}

#[repr(C)]
#[derive(Default)]
pub(super) struct BasicLimits {
    process_time: i64,
    job_time: i64,
    pub(super) flags: u32,
    min_working: usize,
    max_working: usize,
    active: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct ExtendedLimits {
    pub(super) basic: BasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process: usize,
    peak_job: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: RawHandle) -> i32;
    fn CreatePipe(
        read: *mut RawHandle,
        write: *mut RawHandle,
        security: *const c_void,
        size: u32,
    ) -> i32;
    fn DuplicateHandle(
        source_process: RawHandle,
        source: RawHandle,
        target_process: RawHandle,
        target: *mut RawHandle,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    fn GetCurrentProcess() -> RawHandle;
    fn GetStdHandle(which: u32) -> RawHandle;
    fn GetConsoleMode(handle: RawHandle, mode: *mut u32) -> i32;
    fn GetFileType(handle: RawHandle) -> u32;
    fn GetTickCount64() -> u64;
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    fn PeekNamedPipe(
        pipe: RawHandle,
        buffer: *mut c_void,
        size: u32,
        read: *mut u32,
        available: *mut u32,
        left: *mut u32,
    ) -> i32;
    fn ReadFile(
        handle: RawHandle,
        buffer: *mut c_void,
        size: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn WriteFile(
        handle: RawHandle,
        buffer: *const c_void,
        size: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn IsProcessInJob(process: RawHandle, job: RawHandle, result: *mut i32) -> i32;
    fn QueryInformationJobObject(
        job: RawHandle,
        class: u32,
        info: *mut c_void,
        size: u32,
        returned: *mut u32,
    ) -> i32;
}

pub(super) struct Handle(pub(super) usize);
impl Handle {
    pub(super) fn raw(&self) -> RawHandle {
        self.0 as RawHandle
    }

    pub(super) fn duplicate_to(&self, target: RawHandle, access: Option<u32>) -> io::Result<usize> {
        let mut duplicate = std::ptr::null_mut();
        if unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.raw(),
                target,
                &mut duplicate,
                access.unwrap_or(0),
                0,
                if access.is_none() { 2 } else { 0 },
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(duplicate as usize)
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.raw());
        }
    }
}

pub(super) fn ticks() -> u64 {
    unsafe { GetTickCount64() }
}

pub(super) fn pipe() -> io::Result<(Handle, Handle)> {
    let mut read = std::ptr::null_mut();
    let mut write = std::ptr::null_mut();
    // Null security attributes make BOTH ends non-inheritable. Only the reply
    // writer is explicitly duplicated into the already assigned helper.
    if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((Handle(read as usize), Handle(write as usize)))
}

pub(super) fn input_for(child: RawHandle) -> io::Result<Input> {
    let input = unsafe { GetStdHandle((-10i32) as u32) };
    if input.is_null() || input == (-1isize) as RawHandle {
        return Ok(Input::Null);
    }
    let mut mode = 0;
    if unsafe { GetConsoleMode(input, &mut mode) } != 0 {
        // Console handles cannot be duplicated across processes. The helper is
        // attached to this same console and opens its existing input buffer.
        return Ok(Input::Console);
    }
    let input = std::mem::ManuallyDrop::new(Handle(input as usize));
    input.duplicate_to(child, None).map(Input::Handle)
}

pub(super) fn available(handle: RawHandle) -> io::Result<u32> {
    let mut count = 0;
    if unsafe {
        PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut count,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(count)
}

pub(super) fn read_available(handle: RawHandle, bytes: &mut [u8]) -> io::Result<usize> {
    let mut count = 0;
    if unsafe {
        ReadFile(
            handle,
            bytes.as_mut_ptr().cast(),
            bytes.len() as u32,
            &mut count,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if count == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(count as usize)
}

fn read_until(handle: RawHandle, mut bytes: &mut [u8], expires: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        if ticks() >= expires {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let count = available(handle)? as usize;
        if count == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let end = count.min(bytes.len());
        let read = read_available(handle, &mut bytes[..end])?;
        bytes = &mut bytes[read..];
    }
    Ok(())
}

fn receive(handle: RawHandle, expires: u64) -> io::Result<Packet> {
    if unsafe { GetFileType(handle) } != 3 {
        return Err(io::Error::other("Foreground activation requires a pipe"));
    }
    let mut header = [0u8; 12];
    read_until(handle, &mut header, expires)?;
    let length = u32::from_le_bytes(header[8..].try_into().unwrap()) as usize;
    if &header[..8] != MAGIC || length == 0 || length > MAX_PACKET {
        return Err(io::Error::other("Invalid foreground activation"));
    }
    let mut bytes = vec![0; length];
    read_until(handle, &mut bytes, expires)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn owned(handle: usize) -> io::Result<Handle> {
    if handle == 0 || handle == usize::MAX {
        return Err(io::Error::other("Invalid foreground handle"));
    }
    let handle = Handle(handle);
    if unsafe { SetHandleInformation(handle.raw(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

fn verify_job(job: &Handle) -> io::Result<()> {
    let mut member = 0;
    let mut limits = ExtendedLimits::default();
    if unsafe { IsProcessInJob(GetCurrentProcess(), job.raw(), &mut member) } == 0
        || member == 0
        || unsafe {
            QueryInformationJobObject(
                job.raw(),
                9,
                (&mut limits as *mut ExtendedLimits).cast(),
                std::mem::size_of::<ExtendedLimits>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        || limits.basic.flags & KILL_ON_CLOSE == 0
    {
        return Err(io::Error::other(
            "Foreground helper is not owned by its configured job",
        ));
    }
    Ok(())
}

fn input_stdio(input: Input) -> io::Result<Stdio> {
    match input {
        Input::Null => Ok(Stdio::null()),
        Input::Console => {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(3)
                .open("CONIN$")
                .map(Stdio::from)
        }
        Input::Handle(value) => {
            let handle = owned(value)?;
            let file = unsafe { std::fs::File::from_raw_handle(handle.raw()) };
            std::mem::forget(handle);
            Ok(Stdio::from(file))
        }
    }
}

pub(super) fn reply_bytes(result: &io::Result<std::process::Child>) -> [u8; 8] {
    let (code, kind): (i32, u32) = match result {
        Ok(_) => (0, 0),
        Err(error) => (
            error.raw_os_error().unwrap_or(0),
            match error.kind() {
                io::ErrorKind::InvalidInput => 1,
                io::ErrorKind::NotFound => 2,
                io::ErrorKind::PermissionDenied => 3,
                io::ErrorKind::TimedOut => 5,
                io::ErrorKind::Interrupted => 6,
                _ => 4,
            },
        ),
    };
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&code.to_le_bytes());
    bytes[4..].copy_from_slice(&kind.to_le_bytes());
    bytes
}

pub(super) fn decode_reply(bytes: [u8; 8]) -> io::Result<()> {
    let code = i32::from_le_bytes(bytes[..4].try_into().unwrap());
    let kind = u32::from_le_bytes(bytes[4..].try_into().unwrap());
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    match kind {
        0 => Ok(()),
        1 => Err(io::ErrorKind::InvalidInput.into()),
        2 => Err(io::ErrorKind::NotFound.into()),
        3 => Err(io::ErrorKind::PermissionDenied.into()),
        5 => Err(io::ErrorKind::TimedOut.into()),
        6 => Err(io::ErrorKind::Interrupted.into()),
        _ => Err(io::Error::other("Foreground command startup failed")),
    }
}

fn run(expires: u64) -> io::Result<i32> {
    let gate = unsafe { GetStdHandle((-10i32) as u32) };
    if unsafe { SetHandleInformation(gate, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let packet = receive(gate, expires.min(ticks().saturating_add(STARTUP_MILLIS)))?;
    let job = owned(packet.job)?;
    verify_job(&job)?;
    let reply = owned(packet.reply)?;
    // Never let the helper retain the job: closing the parent's sole remaining
    // handle must kill this process, even between this point and actual spawn.
    drop(job);
    let mut result = (|| {
        if ticks() >= expires {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut command = Command::new(OsString::from_wide(&packet.program));
        command.args(packet.args.iter().map(|arg| OsString::from_wide(arg)));
        if let Some(cwd) = packet.cwd {
            command.current_dir(OsString::from_wide(&cwd));
        }
        for (key, value) in packet.env {
            let key = OsString::from_wide(&key);
            match value {
                Some(value) => {
                    command.env(key, OsString::from_wide(&value));
                }
                None => {
                    command.env_remove(key);
                }
            }
        }
        command.stdin(input_stdio(packet.input)?);
        command.spawn()
    })();
    let bytes = reply_bytes(&result);
    let mut written = 0;
    if unsafe {
        WriteFile(
            reply.raw(),
            bytes.as_ptr().cast(),
            bytes.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    } == 0
        || written != bytes.len() as u32
    {
        if let Ok(child) = result.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        return Err(io::Error::other(
            "Foreground startup acknowledgement failed",
        ));
    }
    drop(reply);
    let mut child = result?;
    // Windows exit codes are unsigned DWORDs; casting preserves all 32 bits.
    Ok(child.wait()?.code().unwrap_or(1))
}

/// Called before argument parsing, runtime initialization, or application state.
/// The reserved argument alone never authorizes work: activation requires a
/// valid private pipe and membership in the supplied kill-on-close job.
pub(crate) fn dispatch() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(FLAG)) {
        return;
    }
    let expires = args
        .next()
        .and_then(|value| value.to_str()?.parse::<u64>().ok());
    let code = match (expires, args.next()) {
        (Some(expires), None) => run(expires).unwrap_or(125),
        _ => 125,
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "isolated private launcher host"]
    fn helper_process() {
        if std::env::var_os(TEST_HOST_ENV).as_deref() != Some(std::ffi::OsStr::new("helper")) {
            return;
        }
        std::process::exit(run(ticks() + STARTUP_MILLIS).unwrap_or(125));
    }

    #[test]
    fn owner_loss_before_activation_is_eof() {
        let (read, write) = pipe().unwrap();
        drop(write);
        assert!(receive(read.raw(), ticks() + 100).is_err());
    }

    #[test]
    fn incomplete_activation_and_retained_writer_are_bounded() {
        let (read, _write) = pipe().unwrap();
        assert_eq!(
            receive(read.raw(), ticks() + 10).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn malformed_activation_never_becomes_a_command() {
        let (read, write) = pipe().unwrap();
        let header = *b"NOTACMD!\x01\x00\x00\x00";
        let mut written = 0;
        assert_ne!(
            unsafe {
                WriteFile(
                    write.raw(),
                    header.as_ptr().cast(),
                    header.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            },
            0
        );
        assert!(receive(read.raw(), ticks() + 100).is_err());
    }

    #[test]
    fn reply_preserves_native_spawn_errors_and_invalid_arguments() {
        for error in [
            io::Error::from_raw_os_error(2),
            io::Error::from_raw_os_error(5),
            io::Error::from(io::ErrorKind::InvalidInput),
        ] {
            let expected = (error.kind(), error.raw_os_error());
            let actual = decode_reply(reply_bytes(&Err(error))).unwrap_err();
            assert_eq!((actual.kind(), actual.raw_os_error()), expected);
        }
    }

    #[test]
    fn packet_preserves_windows_os_strings() {
        let packet = Packet {
            program: vec![b'x' as u16, 0xd800],
            args: vec![vec![], vec![34, 32, 92, 0xdc00]],
            cwd: Some(vec![b'.' as u16]),
            env: vec![(vec![b'X' as u16], Some(vec![0xd800]))],
            input: Input::Null,
            job: 12,
            reply: 16,
        };
        let roundtrip: Packet =
            serde_json::from_slice(&serde_json::to_vec(&packet).unwrap()).unwrap();
        assert_eq!(roundtrip.program, packet.program);
        assert_eq!(roundtrip.args, packet.args);
        assert_eq!(roundtrip.cwd, packet.cwd);
        assert_eq!(roundtrip.env, packet.env);
    }
}
