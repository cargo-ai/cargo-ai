//! Foreground processes owned before activation by a non-inheritable Windows job.
//! A self-helper is inert until assignment. Before assignment its private pipe
//! and bounded startup deadline independently handle loss of the caller.
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

#[path = "foreground_windows_helper.rs"]
mod helper;
use helper::{ExtendedLimits, Handle};

const CLEANUP_LIMIT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(super) fn dispatch_helper() {
    helper::dispatch();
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
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn TerminateJobObject(job: *mut c_void, exit: u32) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// Owns only members of this foreground job. Explicit Windows breakaway launches
/// may leave it; detaching from the console alone does not remove job membership.
pub(super) struct Guard {
    handle: usize,
    settled: bool,
}

impl Guard {
    /// Request termination immediately without waiting for child reaping or job
    /// accounting. The caller must still await the child and verify terminate.
    pub(super) fn stop(&self) {
        let _ = self.request_stop();
    }

    fn request_stop(&self) -> io::Result<()> {
        if unsafe { TerminateJobObject(self.handle as *mut c_void, 1) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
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
        let stopped = self.request_stop();
        loop {
            if self.active_processes()? == 0 {
                self.settled = true;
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
        unsafe {
            CloseHandle(self.handle as *mut c_void);
        }
        if !self.settled {
            super::cleanup_unconfirmed();
        }
    }
}

fn unconfirmed(cause: io::Error, detail: impl std::fmt::Display) -> io::Error {
    super::cleanup_unconfirmed();
    io::Error::new(
        cause.kind(),
        format!("{cause}. Foreground cleanup unconfirmed ({detail})"),
    )
}

fn new_job() -> io::Result<Guard> {
    let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut guard = Guard {
        handle: handle as usize,
        settled: false,
    };
    let mut limits = ExtendedLimits::default();
    limits.basic.flags = helper::KILL_ON_CLOSE;
    #[cfg(cargo_ai_cli)]
    let allow_breakaway = !crate::commands::machine::selected();
    #[cfg(not(cargo_ai_cli))]
    let allow_breakaway = true;
    if allow_breakaway {
        limits.basic.flags |= helper::BREAKAWAY_OK;
    }
    if unsafe {
        SetInformationJobObject(
            handle,
            9,
            (&limits as *const ExtendedLimits).cast(),
            std::mem::size_of::<ExtendedLimits>() as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        // No process has been created, so this failure cannot leave work behind.
        guard.settled = true;
        return Err(error);
    }
    Ok(guard)
}

fn helper_command(expires: u64) -> io::Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    #[cfg(not(test))]
    command.arg(helper::FLAG).arg(expires.to_string());
    #[cfg(test)]
    {
        let _ = expires;
        command.env(helper::TEST_HOST_ENV, "helper");
        command.args([
            "--exact",
            "foreground_exec::platform::helper::tests::helper_process",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok(command)
}

async fn acknowledge(reader: &Handle) -> io::Result<()> {
    let mut bytes = [0; 8];
    let mut read = 0;
    while read < bytes.len() {
        let available = helper::available(reader.raw())? as usize;
        if available == 0 {
            tokio::time::sleep(POLL_INTERVAL).await;
            continue;
        }
        let end = bytes.len().min(read + available);
        read += helper::read_available(reader.raw(), &mut bytes[read..end])?;
    }
    helper::decode_reply(bytes)
}

async fn setup(
    child: &mut tokio::process::Child,
    guard: &Guard,
    command: &tokio::process::Command,
) -> io::Result<()> {
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("Foreground helper handle unavailable"))?;
    if unsafe { AssignProcessToJobObject(guard.handle as *mut c_void, process) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let (reader, writer) = helper::pipe()?;
    let job = std::mem::ManuallyDrop::new(Handle(guard.handle));
    let packet = helper::Packet {
        program: command.as_std().get_program().encode_wide().collect(),
        args: command
            .as_std()
            .get_args()
            .map(|arg| arg.encode_wide().collect())
            .collect(),
        cwd: command
            .as_std()
            .get_current_dir()
            .map(|path| path.as_os_str().encode_wide().collect()),
        env: command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.encode_wide().collect(),
                    value.map(|value| value.encode_wide().collect()),
                )
            })
            .collect(),
        input: helper::input_for(process)?,
        // Query access only; close in the helper BEFORE starting the command.
        job: job.duplicate_to(process, Some(4))?,
        reply: writer.duplicate_to(process, None)?,
    };
    drop(writer);
    let packet = serde_json::to_vec(&packet).map_err(io::Error::other)?;
    if packet.len() > helper::MAX_PACKET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Foreground command is too large",
        ));
    }
    let mut gate = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Foreground activation pipe unavailable"))?;
    gate.write_all(helper::MAGIC).await?;
    gate.write_all(&(packet.len() as u32).to_le_bytes()).await?;
    gate.write_all(&packet).await?;
    // Closing this sole writer also makes partial activation fail closed.
    drop(gate);
    acknowledge(&reader).await
}

async fn cleanup_startup(
    child: &mut tokio::process::Child,
    guard: &mut Guard,
    error: io::Error,
) -> io::Error {
    // Assignment may itself have failed. Explicitly stop the inert child as well
    // as every job member, then verify both before returning the original cause.
    let _ = child.start_kill();
    let job = guard.terminate();
    let reaped = matches!(
        tokio::time::timeout(CLEANUP_LIMIT, child.wait()).await,
        Ok(Ok(_))
    );
    if job.is_ok() && reaped {
        error
    } else {
        unconfirmed(
            error,
            format!("job cleanup: {job:?}; helper reaped: {reaped}"),
        )
    }
}

/// The internal foreground builders use program, ordinary args, cwd, environment
/// edits and inherited stdin. Raw command lines and other stdio/creation options
/// are not part of that builder contract. Rust still launches the real command,
/// including its platform-specific .cmd argument escaping.
pub(super) async fn spawn(
    command: &mut tokio::process::Command,
    deadline: tokio::time::Instant,
) -> io::Result<(tokio::process::Child, Guard)> {
    let startup_deadline =
        deadline.min(tokio::time::Instant::now() + Duration::from_millis(helper::STARTUP_MILLIS));
    let millis = startup_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_millis() as u64;
    let expires = helper::ticks().saturating_add(millis);
    let mut launcher = helper_command(expires)?;
    // Preserve the original parent environment and cwd in the helper. Rust's
    // Windows executable lookup distinguishes parent PATH from command PATH and
    // resolves the executable before applying the child's current_dir.
    let mut guard = new_job()?;
    let mut child = match launcher.spawn() {
        Ok(child) => child,
        Err(error) => {
            // Tokio may have created an inert helper before pipe registration
            // failed. Its EOF/deadline path cannot launch user code, but without
            // the handle we cannot attest its already completed exit.
            let _ = guard.terminate();
            return Err(unconfirmed(error, "helper handle unavailable"));
        }
    };
    let start = async {
        if super::canceled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        setup(&mut child, &guard, command).await
    };
    #[cfg(cargo_ai_cli)]
    let result = {
        let canceled = super::CANCEL.notified();
        tokio::pin!(canceled);
        canceled.as_mut().enable();
        tokio::select! {
            result = tokio::time::timeout_at(startup_deadline, start) => result.map_err(|_| io::Error::from(io::ErrorKind::TimedOut)).and_then(|result| result),
            _ = canceled => Err(io::ErrorKind::Interrupted.into()),
        }
    };
    #[cfg(not(cargo_ai_cli))]
    let result = tokio::time::timeout_at(startup_deadline, start)
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))
        .and_then(|result| result);
    if let Err(error) = result {
        return Err(cleanup_startup(&mut child, &mut guard, error).await);
    }
    Ok((child, guard))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
        fn SetErrorMode(mode: u32) -> u32;
    }

    struct TestProcess(std::process::Child);
    impl std::ops::Deref for TestProcess {
        type Target = std::process::Child;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl std::ops::DerefMut for TestProcess {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }
    impl Drop for TestProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct TestDirectory(std::path::PathBuf);
    impl TestDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("cargo-ai-foreground-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn owner_trigger() -> u8 {
        let input = std::io::stdin();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                Instant::now() < deadline,
                "owner trigger exceeded fixture deadline"
            );
            if helper::available(input.as_raw_handle()).unwrap() != 0 {
                let mut byte = [0];
                helper::read_available(input.as_raw_handle(), &mut byte).unwrap();
                return byte[0];
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn configured_job_and_control_pipes_are_non_inheritable() {
        let mut guard = new_job().unwrap();
        let (read, write) = helper::pipe().unwrap();
        for handle in [guard.handle, read.0, write.0] {
            let mut flags = 1;
            assert_ne!(
                unsafe { GetHandleInformation(handle as *mut c_void, &mut flags) },
                0
            );
            assert_eq!(flags & 1, 0);
        }
        assert_eq!(guard.active_processes().unwrap(), 0);
        guard.terminate().unwrap();
    }

    #[test]
    fn assignment_failure_reaps_the_inert_helper() {
        runtime().block_on(async {
            let mut child = helper_command(helper::ticks() + helper::STARTUP_MILLIS)
                .unwrap()
                .spawn()
                .unwrap();
            let mut guard = Guard {
                handle: 0,
                settled: true,
            };
            let command = tokio::process::Command::new("must-not-run");
            assert!(setup(&mut child, &guard, &command).await.is_err());
            child.start_kill().unwrap();
            tokio::time::timeout(CLEANUP_LIMIT, child.wait())
                .await
                .unwrap()
                .unwrap();
            // The invalid synthetic handle is never passed to cleanup as an
            // owned job. A real configured job is covered by the other tests.
            guard.settled = true;
        });
    }

    #[test]
    fn command_spawn_failure_preserves_error_and_empties_job() {
        runtime().block_on(async {
            let mut command =
                tokio::process::Command::new("cargo-ai-foreground-intentionally-absent-82e1.exe");
            let error = match spawn(
                &mut command,
                tokio::time::Instant::now() + Duration::from_secs(3),
            )
            .await
            {
                Ok(_) => panic!("unexpected command"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(!error.to_string().contains("unconfirmed"));
        });
    }

    #[test]
    fn activation_runs_only_after_assignment_and_propagates_exit_code() {
        runtime().block_on(async {
            let mut command = tokio::process::Command::new("cmd.exe");
            command.args(["/d", "/c", "exit", "37"]);
            let (mut child, mut guard) = spawn(
                &mut command,
                tokio::time::Instant::now() + Duration::from_secs(3),
            )
            .await
            .unwrap();
            let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.code(), Some(37));
            guard.terminate().unwrap();
            assert_eq!(guard.active_processes().unwrap(), 0);
        });
    }

    #[test]
    #[ignore = "isolated private owner host"]
    fn owner_process() {
        if !in_host("owner") {
            return;
        }
        // Avoid interactive fault dialogs in this intentionally crashing child.
        unsafe {
            SetErrorMode(3);
        }
        let rt = runtime();
        let _entered = rt.enter();
        let mut helper = helper_command(helper::ticks() + helper::STARTUP_MILLIS).unwrap();
        helper.stdout(Stdio::null()).stderr(Stdio::null());
        let child = helper.spawn().unwrap();
        std::println!("FOREGROUND_HELPER {}", child.id().unwrap());
        std::io::stdout().flush().unwrap();
        if owner_trigger() == b'a' {
            std::process::abort();
        }
        std::thread::sleep(Duration::from_secs(5));
        std::process::exit(125);
    }

    fn observe_owner_loss(abort: bool) {
        let mut owner = TestProcess(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "foreground_exec::platform::tests::owner_process",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(helper::TEST_HOST_ENV, "owner")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut output = std::io::BufReader::new(owner.stdout.take().unwrap());
        let helper_id = loop {
            let mut line = String::new();
            assert_ne!(
                output.read_line(&mut line).unwrap(),
                0,
                "owner ended before helper announcement"
            );
            if let Some((_, id)) = line.split_once("FOREGROUND_HELPER ") {
                break id.trim().parse::<u32>().unwrap();
            }
        };
        // Retain the actual process object before triggering owner loss: no PID
        // reuse assumption is used by this independent observer.
        let raw = unsafe { OpenProcess(0x0010_0000, 0, helper_id) };
        assert!(
            !raw.is_null(),
            "helper disappeared before the owner-loss trigger"
        );
        let helper = Handle(raw as usize);
        let start = Instant::now();
        if abort {
            owner.stdin.as_mut().unwrap().write_all(b"a").unwrap();
        } else {
            owner.kill().unwrap();
        }
        assert_eq!(
            unsafe { WaitForSingleObject(helper.raw(), 1000) },
            0,
            "inert helper survived owner loss"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!owner.wait().unwrap().success());
    }

    #[test]
    fn preactivation_owner_abort_has_no_lingering_helper() {
        observe_owner_loss(true);
    }

    #[test]
    fn preactivation_owner_forced_exit_has_no_lingering_helper() {
        observe_owner_loss(false);
    }

    #[test]
    fn dropping_pending_activation_terminates_assigned_helper() {
        runtime().block_on(async {
            let guard = new_job().unwrap();
            let child = helper_command(helper::ticks() + helper::STARTUP_MILLIS)
                .unwrap()
                .spawn()
                .unwrap();
            assert_ne!(
                unsafe {
                    AssignProcessToJobObject(
                        guard.handle as *mut c_void,
                        child.raw_handle().unwrap(),
                    )
                },
                0
            );
            let raw = unsafe { OpenProcess(0x0010_0000, 0, child.id().unwrap()) };
            assert!(!raw.is_null());
            let observed = Handle(raw as usize);
            let pending = async move {
                let _guard = guard;
                let _child = child;
                std::future::pending::<()>().await;
            };
            // Drop an owning future while activation is pending, as task
            // cancellation does; the observer keeps only a process wait handle.
            assert!(tokio::time::timeout(Duration::from_millis(10), pending)
                .await
                .is_err());
            assert_eq!(unsafe { WaitForSingleObject(observed.raw(), 1000) }, 0);
        });
    }
    const FIXTURE_ENV: &str = "CARGO_AI_TEST_FOREGROUND_FIXTURE";

    fn in_host(name: &str) -> bool {
        std::env::var_os(helper::TEST_HOST_ENV).as_deref() == Some(std::ffi::OsStr::new(name))
    }

    fn fixture() -> std::path::PathBuf {
        std::env::var_os(FIXTURE_ENV)
            .map(std::path::PathBuf::from)
            .expect("isolated fixture path")
    }

    fn test_host(name: &str, directory: &std::path::Path) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                name,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(helper::TEST_HOST_ENV, name)
            .env(FIXTURE_ENV, directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn delayed_write(name: &str) -> ! {
        let directory = fixture();
        std::fs::write(
            directory.join(format!("{name}.pid")),
            std::process::id().to_string(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !directory.join("trigger").exists() {
            assert!(Instant::now() < deadline, "fixture was never triggered");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(directory.join(format!("{name}.late")), b"survived").unwrap();
        std::thread::sleep(Duration::from_secs(5));
        std::process::exit(0);
    }

    #[test]
    #[ignore = "isolated private attached leaf"]
    fn leaf_process() {
        if !in_host("foreground_exec::platform::tests::leaf_process") {
            return;
        }
        delayed_write("leaf");
    }

    #[test]
    #[ignore = "isolated private unrelated control"]
    fn unrelated_process() {
        if !in_host("foreground_exec::platform::tests::unrelated_process") {
            return;
        }
        delayed_write("unrelated");
    }

    #[test]
    #[ignore = "isolated private foreground tree"]
    fn tree_process() {
        if !in_host("foreground_exec::platform::tests::tree_process") {
            return;
        }
        let _leaf = test_host("foreground_exec::platform::tests::leaf_process", &fixture())
            .spawn()
            .unwrap();
        delayed_write("tree");
    }

    #[test]
    #[ignore = "isolated private active owner host"]
    fn active_owner_process() {
        if !in_host("foreground_exec::platform::tests::active_owner_process") {
            return;
        }
        unsafe {
            SetErrorMode(3);
        }
        runtime().block_on(async {
            let directory = fixture();
            let command = test_host("foreground_exec::platform::tests::tree_process", &directory);
            let mut command = tokio::process::Command::from(command);
            let (child, _guard) = spawn(
                &mut command,
                tokio::time::Instant::now() + Duration::from_secs(10),
            )
            .await
            .unwrap();
            std::fs::write(
                directory.join("helper.pid"),
                child.id().unwrap().to_string(),
            )
            .unwrap();
            // The outer observer first retains every process handle and arms
            // delayed writes, then asks this owner to crash without destructors.
            assert_eq!(owner_trigger(), b'a');
            std::process::abort();
        });
    }

    fn observe_pid_file(directory: &std::path::Path, name: &str, deadline: Instant) -> Handle {
        let path = directory.join(format!("{name}.pid"));
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "missing {name} process announcement"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let raw = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        assert!(!raw.is_null(), "{name} exited before the crash trigger");
        let process = Handle(raw as usize);
        assert_eq!(unsafe { WaitForSingleObject(process.raw(), 0) }, 258);
        process
    }

    #[test]
    fn active_owner_abort_stops_tree_without_late_writes() {
        let directory = TestDirectory::new();
        let unrelated = TestProcess(
            test_host(
                "foreground_exec::platform::tests::unrelated_process",
                &directory.0,
            )
            .spawn()
            .unwrap(),
        );
        let mut owner_command = test_host(
            "foreground_exec::platform::tests::active_owner_process",
            &directory.0,
        );
        owner_command.stdin(Stdio::piped());
        let mut owner = TestProcess(owner_command.spawn().unwrap());
        let ready = Instant::now() + Duration::from_secs(10);
        let processes: Vec<_> = ["helper", "tree", "leaf"]
            .iter()
            .map(|name| observe_pid_file(&directory.0, name, ready))
            .collect();
        let independent = observe_pid_file(&directory.0, "unrelated", ready);
        std::fs::write(directory.0.join("trigger"), b"armed").unwrap();
        let start = Instant::now();
        owner.stdin.as_mut().unwrap().write_all(b"a").unwrap();
        let deadline = start + Duration::from_secs(1);
        for process in &processes {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32;
            assert_eq!(
                unsafe { WaitForSingleObject(process.raw(), remaining) },
                0,
                "owned process survived the one-second crash cleanup deadline"
            );
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!owner.wait().unwrap().success());
        std::thread::sleep(Duration::from_secs(2));
        assert!(!directory.0.join("tree.late").exists());
        assert!(!directory.0.join("leaf.late").exists());
        assert!(directory.0.join("unrelated.late").exists());
        assert_eq!(unsafe { WaitForSingleObject(independent.raw(), 0) }, 258);
        drop(unrelated);
    }
}
