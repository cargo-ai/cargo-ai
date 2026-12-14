//! Foreground lifetime across the CLI, application contract and emitted executable.
//! Re-enter this test binary as a portable fixture. No shell or provider required.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[path = "support/foreground_comparison.rs"]
mod foreground_comparison;
#[cfg(windows)]
#[path = "support/foreground_console.rs"]
mod foreground_console;
#[allow(dead_code)]
mod support;
#[cfg(windows)]
use foreground_console::{private_console, send_control};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{assert_success, output_text, Fixture};

const DELAY: Duration = Duration::from_millis(2100);
const CHILD_ARGS: &[&str] = &["--exact", "command_fixture", "--nocapture"];

#[test]
fn command_fixture() {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if foreground_comparison::fixture() {
        return;
    }
    let Ok(mode) = std::env::var("FOREGROUND_TEST_MODE") else {
        return;
    };
    if mode == "independent" {
        fs::write("independent-ready", b"ready").unwrap();
        let start = Instant::now();
        while !Path::new("release").exists() && start.elapsed() < Duration::from_secs(15) {
            thread::sleep(Duration::from_millis(5));
        }
        if Path::new("release").exists() {
            fs::write("independent-done", b"alive").unwrap();
        }
    } else if mode == "leaf" {
        #[cfg(windows)]
        if std::env::var_os("FOREGROUND_TEST_RESIST_INT").is_some() {
            foreground_console::ignore_interrupt();
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if std::env::var_os("FOREGROUND_TEST_RESIST_INT").is_some() {
            unsafe extern "C" {
                fn signal(sig: i32, handler: usize) -> usize;
            }
            // Only the leaf in the private terminal fixture ignores Ctrl+C.
            // The supervisor must still stop it after the direct child exits.
            assert_ne!(unsafe { signal(2, 1) }, usize::MAX);
        }
        fs::write("leaf", std::process::id().to_string()).unwrap();
        thread::sleep(DELAY);
        fs::write("late", b"unexpected").unwrap();
    } else if mode == "success" {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        fs::write("done", line.trim()).unwrap();
        println!("visible answer");
    } else {
        if mode == "breakaway" {
            launch_independent_job();
        }
        fs::write("started", std::process::id().to_string()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(CHILD_ARGS)
            .env("FOREGROUND_TEST_MODE", "leaf")
            .spawn()
            .unwrap();
        if mode == "wait" {
            let _ = child.wait().unwrap();
        } else {
            // Return while the descendant still holds stdout and stderr.
            fs::write("early", b"exiting").unwrap();
        }
    }
}

// This process explicitly leaves the foreground group or job. Keeping it
// alive after loss of the caller is as important as stopping the attached leaf.
fn launch_independent_job() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(CHILD_ARGS)
        .env("FOREGROUND_TEST_MODE", "independent")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x01000000;
        command.creation_flags(CREATE_BREAKAWAY_FROM_JOB);
    }
    let mut independent = command.spawn().unwrap();
    let start = Instant::now();
    while !Path::new("independent-ready").exists() {
        assert!(independent.try_wait().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(5));
    }
}

fn definition(capture: bool) -> Value {
    let mut step = json!({"kind":"exec","program":std::env::current_exe().unwrap(),
        "platform":std::env::consts::OS, "args":CHILD_ARGS});
    if capture {
        step["output_variable"] = json!("answer");
    }
    json!({"agent_definition_schema_version":"2026-10-08.r1",
        "agent_schema":{"type":"object","properties":{}},
        "actions":[{"name":"check","logic":{"==":[1,1]},"run":[step]}]})
}

fn cli(f: &Fixture, cwd: &Path) -> Command {
    let mut cmd = f.cargo_ai_command(cwd);
    cmd.env("CARGO_NET_OFFLINE", "true")
        .arg("--no-update-check");
    cmd
}

fn run(f: &Fixture, cwd: &Path, machine: bool, standalone: Option<&Path>, mode: &str) -> Command {
    let mut cmd = if let Some(exe) = standalone {
        f.command(exe, cwd)
    } else {
        let mut cmd = cli(f, cwd);
        cmd.args(["run", "--config", "definition.json"]);
        cmd
    };
    if machine {
        cmd.args(["--output-format", "json"]);
    }
    cmd.env("FOREGROUND_TEST_MODE", mode)
        .args([
            "--server",
            "ollama",
            "--model",
            "fixture",
            "--url",
            "http://127.0.0.1:1",
            "--render-mode",
            "append-only",
            "--max-runtime-in-sec",
            if matches!(mode, "wait" | "exit") {
                "1"
            } else {
                "10"
            },
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn wait_for_leaf(child: &mut std::process::Child, dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("early").exists() || !dir.join("leaf").exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "fixture failed to launch"
        );
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("descendant never started");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

// A pipe cannot reproduce job control. Put the runner in its own session
// with a controlling terminal. A background reader would stop on SIGTTIN.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn terminal_control(mut command: Command, interrupt: Option<&Path>) -> std::process::Output {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    #[cfg(target_os = "macos")]
    type Count = u32;
    #[cfg(target_os = "linux")]
    type Count = std::ffi::c_ulong;

    #[cfg_attr(target_os = "linux", link(name = "util"))]
    unsafe extern "C" {
        fn openpty(
            master: *mut i32,
            slave: *mut i32,
            name: *mut u8,
            term: *const u8,
            size: *const u8,
        ) -> i32;
        fn setsid() -> i32;
        fn close(fd: i32) -> i32;
        fn poll(fds: *mut PollFd, nfds: Count, timeout: i32) -> i32;
        fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
    }
    #[cfg(target_os = "macos")]
    const TIOCSCTTY: std::ffi::c_ulong = 0x2000_7461;
    #[cfg(target_os = "linux")]
    const TIOCSCTTY: std::ffi::c_ulong = 0x540e;
    let (mut master, mut slave) = (-1, -1);
    // No optional terminal settings. Each returned descriptor has one owner.
    let mut input = unsafe {
        assert_eq!(
            openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null()
            ),
            0
        );
        command.stdin(fs::File::from_raw_fd(slave));
        command.pre_exec(move || {
            if close(master) == -1 || setsid() == -1 || ioctl(0, TIOCSCTTY, 0i32) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
        fs::File::from_raw_fd(master)
    };
    if interrupt.is_some() {
        command.env("FOREGROUND_TEST_RESIST_INT", "1");
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    if let Some(dir) = interrupt {
        wait_for_leaf(&mut child, dir);
        input.write_all(&[3]).unwrap();
    } else {
        input.write_all(b"typed answer\n").unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    // Like a terminal emulator, drain echoed input. A session leader can
    // otherwise block closing the terminal while its peer waits for exit.
    let mut readable = PollFd {
        fd: input.as_raw_fd(),
        events: 1,
        revents: 0,
    };
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            drop(input);
            let _ = child.kill();
            let _ = child.wait();
            panic!("foreground terminal did not settle");
        }
        if unsafe { poll(&mut readable, 1, 10) } > 0 && readable.revents & 1 != 0 {
            let _ = input.read(&mut [0; 128]);
        }
    }
    child.wait_with_output().unwrap()
}

// Kill only the fixture runner by its still-owned handle. Its output cannot
// establish that the descendant stopped, so keep watching the external marker.
fn lose_parent(f: &Fixture, name: &str, machine: bool, standalone: Option<&Path>) -> PathBuf {
    let dir = f.root.join(format!("{name}-lost-parent"));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("definition.json"),
        serde_json::to_vec(&definition(true)).unwrap(),
    )
    .unwrap();
    // The machine interface deliberately disallows Windows job breakaway.
    let independent = !cfg!(windows) || !machine;
    let mode = if independent {
        "breakaway"
    } else {
        "lose-parent"
    };
    let mut child = run(f, &dir, machine, standalone, mode).spawn().unwrap();
    wait_for_leaf(&mut child, &dir);
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    if independent {
        thread::sleep(Duration::from_secs(1));
        fs::write(dir.join("release"), b"continue").unwrap();
        let start = Instant::now();
        while !dir.join("independent-done").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{name}: independent work was stopped"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    dir
}

#[test]
fn deadline_stops_foreground_and_inherited_pipes() {
    let f = Fixture::new("foreground");
    let app = hatch_fixture(&f);
    check_deadlines(&f, &app);
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires the pinned native reference binary"]
fn compare_native_foreground_cleanup() {
    let f = Fixture::new("foreground-comparison");
    let app = hatch_fixture(&f);
    foreground_comparison::compare(&f, &app);
}

fn hatch_fixture(f: &Fixture) -> PathBuf {
    let source = serde_json::to_vec(&definition(true)).unwrap();
    fs::write(f.root.join("definition.json"), source).unwrap();
    let output = cli(f, &f.root)
        .args(["hatch", "foreground_fixture", "--config", "definition.json"])
        .output()
        .unwrap();
    assert_success(&output, "build foreground fixture");
    f.root.join(format!(
        "foreground_fixture{}",
        std::env::consts::EXE_SUFFIX
    ))
}

fn check_deadlines(f: &Fixture, app: &Path) {
    let source = serde_json::to_vec(&definition(true)).unwrap();
    for (name, machine, standalone) in [
        ("human", false, None),
        ("machine", true, None),
        ("standalone", false, Some(app)),
    ] {
        let mut trials: Vec<PathBuf> = vec![];
        for batch in 0..5 {
            let mut children = vec![];
            for index in 0..4 {
                let dir = f.root.join(format!("{name}-{batch}-{index}"));
                fs::create_dir(&dir).unwrap();
                let mode = if index % 2 == 0 { "wait" } else { "exit" };
                fs::write(
                    dir.join("definition.json"),
                    serde_json::to_vec(&definition(index < 2)).unwrap(),
                )
                .unwrap();
                let child = run(f, &dir, machine, standalone, mode).spawn().unwrap();
                children.push((child, dir, mode));
            }
            for (mut child, dir, mode) in children {
                let start = Instant::now();
                while child.try_wait().unwrap().is_none() {
                    if start.elapsed() > Duration::from_secs(20) {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("foreground run did not settle: {dir:?}");
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                let output = child.wait_with_output().unwrap();
                let text = output_text(&output);
                assert!(
                    dir.join("started").exists() && dir.join("leaf").exists(),
                    "{dir:?} did not start: {text}"
                );
                assert_eq!(dir.join("early").exists(), mode == "exit");
                assert_eq!(output.status.code(), Some(1), "{text}");
                assert!(!text.contains("unconfirmed"), "{text}");
                if machine {
                    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert_eq!(response["error"]["code"], "runtime.timeout", "{text}");
                    assert!(output.stderr.is_empty());
                } else {
                    assert!(text.contains("exceeded max-runtime-in-sec"), "{text}");
                }
                trials.push(dir);
            }
        }
        let lost_parent = lose_parent(f, name, machine, standalone);
        let mut control = run(f, &f.root, machine, standalone, "success")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        control
            .stdin
            .take()
            .unwrap()
            .write_all(b"piped answer\n")
            .unwrap();
        assert_success(
            &control.wait_with_output().unwrap(),
            "normal foreground execution",
        );
        assert_eq!(
            fs::read_to_string(f.root.join("done")).unwrap(),
            "piped answer"
        );
        #[cfg(windows)]
        foreground_console::check_terminal(f, name, machine, standalone, &source);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::process::ExitStatusExt;
            if !machine {
                let terminal =
                    terminal_control(run(f, &f.root, machine, standalone, "success"), None);
                assert_success(&terminal, "foreground keyboard access");
                assert_eq!(
                    fs::read_to_string(f.root.join("done")).unwrap(),
                    "typed answer"
                );
            }
            let dir = f.root.join(format!("{name}-interrupt"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("definition.json"), &source).unwrap();
            let result =
                terminal_control(run(f, &dir, machine, standalone, "interrupt"), Some(&dir));
            let text = output_text(&result);
            if machine {
                assert_eq!(result.status.code(), Some(130), "{text}");
                let response: Value = serde_json::from_slice(&result.stdout).unwrap();
                assert_eq!(response["error"]["code"], "cli.canceled", "{text}");
                assert_eq!(
                    response["data"]["owned_child_cleanup"], "completed",
                    "{text}"
                );
            } else {
                assert_eq!(result.status.signal(), Some(2), "{text}");
            }
            thread::sleep(DELAY + Duration::from_millis(150));
            assert!(
                !dir.join("late").exists(),
                "{name}: descendant survived Ctrl+C"
            );
            eprintln!("{name}: terminal interrupt stopped the resistant descendant");
        }
        fs::remove_file(f.root.join("done")).unwrap();
        thread::sleep(DELAY + Duration::from_millis(150));
        assert!(
            !lost_parent.join("late").exists(),
            "{name}: descendant outlived the parent"
        );
        for dir in &trials {
            assert!(!dir.join("late").exists(), "late write in {dir:?}");
        }
        eprintln!(
            "{name}: {} deadlines and forced parent exit, no late writes, normal completion preserved",
            trials.len()
        );
    }
}
