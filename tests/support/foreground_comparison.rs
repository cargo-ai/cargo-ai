//! Bounded native comparisons using an observer outside the runner's group/job.
//! No provider, account, installed service, or persistent application state is used.

use super::{definition, run, Fixture, CHILD_ARGS};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);
const CLEANUP: Duration = Duration::from_secs(1);
const MARKER: Duration = Duration::from_millis(2500);
const WATCH: Duration = Duration::from_millis(2800);
const ROLES: [&str; 3] = ["root", "middle", "leaf"];

#[cfg(unix)]
static SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(unix)]
static MARKER_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn note_signal(signal: i32) {
    unsafe extern "C" {
        fn write(fd: i32, buf: *const std::ffi::c_void, len: usize) -> isize;
    }
    // Record delivery before returning to a sleeping fixture. Escalation
    // can otherwise kill it before the next iteration can create a file.
    let fd = MARKER_FD.swap(-1, std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        unsafe { write(fd, b"1".as_ptr().cast(), 1) };
    }
    SIGNAL.store(signal, std::sync::atomic::Ordering::SeqCst);
}

/// Dispatch before the ordinary command fixture. Each descendant has a bounded
/// lifetime even when a tested runner fails to clean up.
pub(super) fn fixture() -> bool {
    let Ok(role) = std::env::var("FOREGROUND_COMPARISON_ROLE") else {
        return false;
    };
    if role == "control" {
        fs::write("control-ready", b"ready").unwrap();
        let started = Instant::now();
        while !Path::new("control-stop").exists() && started.elapsed() < Duration::from_secs(600) {
            thread::sleep(POLL);
        }
        return true;
    }
    #[cfg(unix)]
    unsafe {
        use std::os::fd::IntoRawFd;
        unsafe extern "C" {
            fn signal(number: i32, handler: usize) -> usize;
            fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
        }
        // Neither an intentional runner crash nor its fixture may create cores.
        #[cfg(target_os = "linux")]
        const CORE: i32 = 4;
        #[cfg(target_os = "macos")]
        const CORE: i32 = 4;
        assert_eq!(setrlimit(CORE, &[0, 0]), 0);
        // Keep this private descriptor valid until fixture process exit.
        let marker = fs::File::create_new(format!("{role}.signal")).unwrap();
        MARKER_FD.store(marker.into_raw_fd(), std::sync::atomic::Ordering::Relaxed);
        for number in [2, 15] {
            let handler = if role == "leaf"
                && number == 2
                && std::env::var_os("FOREGROUND_COMPARISON_RESIST").is_some()
            {
                1
            } else {
                note_signal as *const () as usize
            };
            assert_ne!(signal(number, handler), usize::MAX);
        }
    }
    fs::write(format!("{role}.pid"), std::process::id().to_string()).unwrap();
    let started = Instant::now();
    let next = match role.as_str() {
        "root" => Some("middle"),
        "middle" => Some("leaf"),
        "leaf" => None,
        _ => panic!("unknown comparison role"),
    };
    let mut child = next.map(|next| {
        Command::new(std::env::current_exe().unwrap())
            .args(CHILD_ARGS)
            .env("FOREGROUND_COMPARISON_ROLE", next)
            .spawn()
            .unwrap()
    });
    if role == "leaf" {
        fs::write("ready", b"ready").unwrap();
    }
    loop {
        #[cfg(unix)]
        if SIGNAL.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            break;
        }
        if role == "root"
            && std::env::var_os("FOREGROUND_COMPARISON_EXIT_ROOT").is_some()
            && Path::new("observed").exists()
            && started.elapsed() >= Duration::from_millis(150)
        {
            fs::write("early", b"exiting").unwrap();
            break;
        }
        if role == "leaf" && started.elapsed() >= MARKER {
            fs::write("late", b"unexpected").unwrap();
            break;
        }
        if let Some(child) = child.as_mut() {
            if child.try_wait().unwrap().is_some() {
                break;
            }
        }
        if started.elapsed() >= Duration::from_secs(4) {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    Deadline,
    Interrupt,
    #[cfg(unix)]
    Terminate,
    Force,
    #[cfg(unix)]
    Crash,
}

struct Observation {
    elapsed: Option<Duration>,
    clean: bool,
    late: bool,
    status: std::process::ExitStatus,
    root_reaped: bool,
}

struct Reference {
    executable: PathBuf,
    workspace: PathBuf,
}

impl Reference {
    fn prepare(root: &Path) -> Self {
        let executable = PathBuf::from(
            std::env::var_os("CARGO_AI_TEST_NEXTEST")
                .expect("set CARGO_AI_TEST_NEXTEST to pinned cargo-nextest 0.9.152"),
        );
        assert!(executable.is_absolute());
        let version = Command::new(&executable).arg("--version").output().unwrap();
        assert!(version.status.success());
        let version = String::from_utf8_lossy(&version.stdout);
        assert!(version.starts_with("cargo-nextest 0.9.152"), "{version}");
        let workspace = root.join("reference");
        fs::create_dir_all(workspace.join(".config")).unwrap();
        for (name, bytes) in [
            (
                "Cargo.toml",
                include_str!("../fixtures/foreground_comparison/Cargo.toml.in"),
            ),
            (
                "tree.rs",
                include_str!("../fixtures/foreground_comparison/tree.rs"),
            ),
        ] {
            fs::write(workspace.join(name), bytes).unwrap();
        }
        fs::write(workspace.join(".config/nextest.toml"),
            "[profile.default]\nslow-timeout = { period = '1s', terminate-after = 1, grace-period = '100ms' }\n[profile.signals]\nslow-timeout = { period = '10s', terminate-after = 1 }\n").unwrap();
        // Resolve and compile the dependency-free wrapper before timing starts.
        let output = Command::new(&executable)
            .args(["nextest", "list", "--offline", "--manifest-path"])
            .arg(workspace.join("Cargo.toml"))
            .current_dir(&workspace)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!("reference={version} os={} arch={} unix_time={} poll_ms=5 absolute_ms=1000 marker_ms=2500 watch_ms=2800 controls=5 noise=max(25ms,range)", std::env::consts::OS, std::env::consts::ARCH, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
        Self {
            executable,
            workspace,
        }
    }

    fn command(&self, directory: &Path, trigger: Trigger) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .args(["nextest", "run", "--offline", "--manifest-path"])
            .arg(self.workspace.join("Cargo.toml"))
            .args([
                "--profile",
                if trigger == Trigger::Deadline {
                    "default"
                } else {
                    "signals"
                },
            ])
            .current_dir(&self.workspace)
            .env_remove("CARGO_TARGET_DIR")
            .env("FOREGROUND_COMPARISON_DIR", directory)
            .env(
                "FOREGROUND_COMPARISON_EXE",
                std::env::current_exe().unwrap(),
            );
        command
    }
}

#[cfg(unix)]
fn isolate(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn setsid() -> i32;
        fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
    }
    unsafe {
        command.pre_exec(|| {
            if setsid() == -1 || setrlimit(4, &[0, 0]) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
fn isolate(command: &mut Command) {
    super::private_console(command);
}

fn send(child: &mut Child, trigger: Trigger) {
    match trigger {
        Trigger::Deadline => unreachable!(),
        Trigger::Force => child.kill().unwrap(),
        #[cfg(windows)]
        Trigger::Interrupt => super::send_control(child),
        #[cfg(unix)]
        Trigger::Interrupt | Trigger::Terminate | Trigger::Crash => {
            unsafe extern "C" {
                fn kill(pid: i32, signal: i32) -> i32;
            }
            let number = match trigger {
                Trigger::Interrupt => 2,
                Trigger::Terminate => 15,
                Trigger::Crash => 6,
                _ => unreachable!(),
            };
            // Child still owns this unreaped PID, which cannot be reused.
            assert!(child.try_wait().unwrap().is_none());
            assert_eq!(unsafe { kill(child.id() as i32, number) }, 0);
        }
    }
}

fn observe(mut command: Command, directory: &Path, trigger: Trigger) -> Observation {
    command
        .env("FOREGROUND_COMPARISON_ROLE", "root")
        .stdin(Stdio::null())
        .stdout(fs::File::create(directory.join("stdout")).unwrap())
        .stderr(fs::File::create(directory.join("stderr")).unwrap());
    // File-backed capture avoids an observer-induced pipe capacity deadlock.
    // Cargo's command capture and Nextest's test capture still own their pipes.
    isolate(&mut command);
    let launch = Instant::now();
    let mut child = command.spawn().unwrap();
    let ready_limit = launch + Duration::from_secs(10);
    while !directory.join("ready").exists() {
        if child.try_wait().unwrap().is_some() || Instant::now() >= ready_limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "comparison fixture failed to start: {}",
                fs::read_to_string(directory.join("stderr")).unwrap()
            );
        }
        thread::sleep(POLL);
    }
    let ready = Instant::now();
    let identities: Vec<_> = ROLES
        .iter()
        .map(|role| {
            let pid = fs::read_to_string(directory.join(format!("{role}.pid")))
                .unwrap()
                .parse()
                .unwrap();
            Process::open(pid)
        })
        .collect();
    // Register all three identities before permitting a fast root to exit.
    fs::write(directory.join("observed"), b"observed").unwrap();
    let mut trigger_time = None;
    let mut cutoff = launch + Duration::from_secs(2);
    if trigger != Trigger::Deadline {
        // Match the reference and candidate tree age, including exited roots.
        thread::sleep(Duration::from_millis(250));
        trigger_time = Some(Instant::now());
        cutoff = trigger_time.unwrap() + CLEANUP;
        send(&mut child, trigger);
    }
    let mut last_exit = None;
    let mut clean_at_cutoff = None;
    let mut runner_status = None;
    while Instant::now() < ready + WATCH || runner_status.is_none() {
        let now = Instant::now();
        if trigger == Trigger::Deadline
            && trigger_time.is_none()
            && ROLES.iter().any(|role| {
                fs::metadata(directory.join(format!("{role}.signal")))
                    .is_ok_and(|marker| marker.len() > 0)
            })
        {
            trigger_time = Some(now);
            cutoff = now + CLEANUP;
        }
        if runner_status.is_none() {
            runner_status = child.try_wait().unwrap();
        }
        let live = identities.iter().any(Process::live);
        let root_reaped = !identities[0].present();
        if !live && root_reaped && runner_status.is_some() && last_exit.is_none() {
            last_exit = Some(now);
        }
        if now >= cutoff && clean_at_cutoff.is_none() {
            clean_at_cutoff = Some(!live && root_reaped && runner_status.is_some());
        }
        if now > ready + Duration::from_secs(12) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("runner did not settle: {directory:?}");
        }
        thread::sleep(POLL);
    }
    let status = runner_status.unwrap();
    Observation {
        elapsed: trigger_time
            .zip(last_exit)
            .map(|(start, end)| end.saturating_duration_since(start)),
        clean: clean_at_cutoff.unwrap_or_else(|| identities.iter().all(|p| !p.live())),
        late: directory.join("late").exists(),
        status,
        root_reaped: !identities[0].present(),
    }
}

fn report(label: &str, trigger: Trigger, result: &Observation) {
    eprintln!(
        "comparison {label} {trigger:?}: last_exit_ms={:?} clean_at_1s={} late={} root_reaped={} runner_exit={}",
        result.elapsed.map(|v| v.as_secs_f64() * 1000.0),
        result.clean,
        result.late,
        result.root_reaped,
        result.status
    );
}

const HOSTED_MAC_LIMIT: Duration = Duration::from_millis(100);

fn hosted_mac(os: &str, actions: Option<&str>, environment: Option<&str>) -> bool {
    os == "macos" && actions == Some("true") && environment == Some("github-hosted")
}

fn check_time(
    label: &str,
    elapsed: Option<Duration>,
    reference: Option<Duration>,
    hosted: bool,
    failures: &mut Vec<String>,
) {
    // Hosted Mac observations have an absolute ceiling, even for owner loss
    // and the resistant leaf. Keep the matched reference differences visible.
    let limit = if hosted {
        if let (Some(time), Some(bound)) = (elapsed, reference) {
            eprintln!(
                "{label}: stop {time:?}, reference bound {bound:?}, within={}",
                time <= bound
            );
        }
        HOSTED_MAC_LIMIT
    } else if let Some(bound) = reference {
        bound
    } else {
        return;
    };
    if elapsed.is_none_or(|time| time > limit) {
        failures.push(format!(
            "{label}: expected a stop within {limit:?}, observed {elapsed:?}"
        ));
    }
}

#[test]
fn hosted_limit_is_scoped_and_requires_complete_observations() {
    let github = Some("github-hosted");
    assert!(hosted_mac("macos", Some("true"), github));
    assert!(!hosted_mac("macos", None, github));
    assert!(!hosted_mac("macos", Some("true"), None));
    assert!(!hosted_mac("macos", Some("true"), Some("self-hosted")));
    for os in ["linux", "windows"] {
        assert!(!hosted_mac(os, Some("true"), github));
    }
    let accepted = |elapsed, reference, hosted| {
        let mut failures = vec![];
        check_time("fixture", elapsed, reference, hosted, &mut failures);
        failures.is_empty()
    };
    let bound = Some(Duration::from_millis(25));
    let at_limit = Some(Duration::from_millis(100));
    assert!(accepted(at_limit, bound, true));
    assert!(!accepted(at_limit, bound, false));
    assert!(accepted(bound, bound, false));
    for reference in [None, bound, Some(Duration::from_millis(150))] {
        assert!(!accepted(None, reference, true));
        assert!(!accepted(
            Some(Duration::from_micros(100_001)),
            reference,
            true
        ));
    }
}

/// Run after building the fresh standalone executable. Controls precede every
/// candidate measurement; a reference failure never waives absolute cleanup.
pub(super) fn compare(f: &Fixture, standalone: &Path) {
    let hosted = hosted_mac(
        std::env::consts::OS,
        std::env::var("GITHUB_ACTIONS").ok().as_deref(),
        std::env::var("RUNNER_ENVIRONMENT").ok().as_deref(),
    );
    if hosted {
        eprintln!("GitHub-hosted macOS: all stops must be within {HOSTED_MAC_LIMIT:?}. Matched bounds are reported separately.");
    }
    let reference = Reference::prepare(&f.root);
    let mut control = Control::start(&f.root);
    let triggers = vec![
        Trigger::Deadline,
        Trigger::Interrupt,
        #[cfg(unix)]
        Trigger::Terminate,
    ];
    let mut limits = Vec::new();
    let mut failures = Vec::new();
    for &trigger in &triggers {
        for exited in [false, true] {
            let mut samples = Vec::new();
            for index in 0..5 {
                let dir = f.root.join(format!("control-{trigger:?}-{exited}-{index}"));
                fs::create_dir(&dir).unwrap();
                let mut command = reference.command(&dir, trigger);
                if exited {
                    command.env("FOREGROUND_COMPARISON_EXIT_ROOT", "1");
                }
                let result = observe(command, &dir, trigger);
                control.assert_running();
                report(
                    if exited { "control-exited" } else { "control" },
                    trigger,
                    &result,
                );
                if exited {
                    assert!(dir.join("early").exists(), "missing exited-root control");
                }
                if result.clean && !result.late {
                    if let Some(elapsed) = result.elapsed {
                        samples.push(elapsed);
                    }
                }
            }
            samples.sort();
            let limit = if samples.len() == 5 {
                Some(samples[2] + (samples[4] - samples[0]).max(Duration::from_millis(25)))
            } else {
                eprintln!("GAP {trigger:?} exit={exited}: fewer than five clean, timed reference observations");
                if hosted {
                    failures.push(format!(
                        "{trigger:?} exit={exited}: incomplete reference timings"
                    ));
                }
                None
            };
            eprintln!(
                "FROZEN {trigger:?} exit={exited} limit_ms={:?} measured_controls={}/5",
                limit.map(|v| v.as_secs_f64() * 1000.0),
                samples.len()
            );
            limits.push((trigger, exited, limit));
        }
    }
    eprintln!("All limits frozen before candidate trials. Deadline timing begins at first observed fixture signal. Polling resolution is 5 ms. Windows deadlines without a signal marker have absolute cleanup evidence only.");
    let mut candidates = triggers.clone();
    candidates.push(Trigger::Force);
    #[cfg(unix)]
    candidates.push(Trigger::Crash);
    for (name, machine, app) in [
        ("human", false, None),
        ("machine", true, None),
        ("standalone", false, Some(standalone)),
    ] {
        for trigger in &candidates {
            for exited_root in [false, true] {
                let label = format!("{name}-{trigger:?}-exit-{exited_root}");
                let dir = f.root.join(&label);
                fs::create_dir(&dir).unwrap();
                fs::write(
                    dir.join("definition.json"),
                    serde_json::to_vec(&definition(true)).unwrap(),
                )
                .unwrap();
                let mut command = run(
                    f,
                    &dir,
                    machine,
                    app,
                    if *trigger == Trigger::Deadline {
                        "wait"
                    } else {
                        "comparison"
                    },
                );
                if exited_root {
                    command.env("FOREGROUND_COMPARISON_EXIT_ROOT", "1");
                }
                let result = observe(command, &dir, *trigger);
                control.assert_running();
                report(&label, *trigger, &result);
                if exited_root && !dir.join("early").exists() {
                    failures.push(format!("{label}: exited-root workload was not exercised"));
                }
                if !result.clean || result.late {
                    failures.push(format!("{label}: absolute cleanup failed"));
                }
                let reference = limits
                    .iter()
                    .find(|(t, exited, _)| t == trigger && *exited == exited_root)
                    .and_then(|(_, _, limit)| *limit);
                check_time(&label, result.elapsed, reference, hosted, &mut failures);
            }
        }
        #[cfg(unix)]
        {
            let dir = f.root.join(format!("{name}-reserved"));
            fs::create_dir(&dir).unwrap();
            fs::write(
                dir.join("definition.json"),
                serde_json::to_vec(&definition(true)).unwrap(),
            )
            .unwrap();
            let mut command = run(f, &dir, machine, app, "comparison");
            command
                .env("FOREGROUND_COMPARISON_EXIT_ROOT", "1")
                .env("FOREGROUND_COMPARISON_RESIST", "1");
            let result = observe(command, &dir, Trigger::Interrupt);
            control.assert_running();
            let label = format!("{name}-reserved-absolute-only");
            report(&label, Trigger::Interrupt, &result);
            check_time(&label, result.elapsed, None, hosted, &mut failures);
            if !result.clean || result.late {
                failures.push(format!("{name}: reserved cleanup failed"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

struct Control {
    child: Child,
    directory: PathBuf,
}

impl Control {
    fn start(directory: &Path) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(CHILD_ARGS)
            .current_dir(directory)
            .env("FOREGROUND_COMPARISON_ROLE", "control")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut control = Self {
            child,
            directory: directory.to_owned(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.join("control-ready").exists() {
            control.assert_running();
            assert!(Instant::now() < deadline, "unrelated control did not start");
            thread::sleep(POLL);
        }
        control
    }
    fn assert_running(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "unrelated control was stopped"
        );
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = fs::write(self.directory.join("control-stop"), b"stop");
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(target_os = "linux")]
struct Process {
    pid: u32,
    birth: String,
}

#[cfg(target_os = "linux")]
impl Process {
    fn state(pid: u32) -> Option<(String, bool)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        Some((
            fields.get(19)?.to_string(),
            !matches!(*fields.first()?, "Z" | "X"),
        ))
    }
    fn open(pid: u32) -> Self {
        Self {
            pid,
            birth: Self::state(pid).expect("live registered fixture").0,
        }
    }
    fn live(&self) -> bool {
        Self::state(self.pid).is_some_and(|(birth, live)| birth == self.birth && live)
    }
    fn present(&self) -> bool {
        Self::state(self.pid).is_some_and(|(birth, _)| birth == self.birth)
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct BsdInfo {
    flags: u32,
    status: u32,
    xstatus: u32,
    pid: u32,
    ppid: u32,
    uid: u32,
    gid: u32,
    ruid: u32,
    rgid: u32,
    svuid: u32,
    svgid: u32,
    reserved: u32,
    comm: [u8; 16],
    name: [u8; 32],
    nfiles: u32,
    pgid: u32,
    pjobc: u32,
    tdev: u32,
    tpgid: u32,
    nice: i32,
    start_sec: u64,
    start_usec: u64,
}

#[cfg(target_os = "macos")]
struct Process {
    pid: u32,
    birth: (u64, u64),
}

#[cfg(target_os = "macos")]
impl Process {
    fn state(pid: u32) -> Option<BsdInfo> {
        unsafe extern "C" {
            fn proc_pidinfo(
                pid: i32,
                flavor: i32,
                arg: u64,
                buffer: *mut BsdInfo,
                size: i32,
            ) -> i32;
        }
        let mut info = BsdInfo::default();
        let size = std::mem::size_of::<BsdInfo>() as i32;
        (unsafe { proc_pidinfo(pid as i32, 3, 0, &mut info, size) } == size).then_some(info)
    }
    fn open(pid: u32) -> Self {
        let info = Self::state(pid).expect("live registered fixture");
        Self {
            pid,
            birth: (info.start_sec, info.start_usec),
        }
    }
    fn live(&self) -> bool {
        Self::state(self.pid)
            .is_some_and(|info| (info.start_sec, info.start_usec) == self.birth && info.status != 5)
    }
    fn present(&self) -> bool {
        Self::state(self.pid).is_some_and(|info| (info.start_sec, info.start_usec) == self.birth)
    }
}

#[cfg(windows)]
struct Process(*mut std::ffi::c_void);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
impl Process {
    fn open(pid: u32) -> Self {
        let handle = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        assert!(
            !handle.is_null(),
            "open registered fixture: {}",
            std::io::Error::last_os_error()
        );
        Self(handle)
    }
    fn live(&self) -> bool {
        match unsafe { WaitForSingleObject(self.0, 0) } {
            0 => false,
            258 => true,
            value => panic!("process observation failed: {value}"),
        }
    }
    fn present(&self) -> bool {
        self.live()
    }
}

#[cfg(windows)]
impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
