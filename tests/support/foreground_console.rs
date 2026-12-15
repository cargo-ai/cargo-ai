//! Console events must never be broadcast to the test runner's console.
use super::{assert_success, output_text, run, wait_for_leaf, Fixture, DELAY};
use std::fs::{self, OpenOptions};
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CREATE_NEW_CONSOLE: u32 = 0x10;
const DETACHED_PROCESS: u32 = 0x08;

#[repr(C)]
struct Key {
    event: u16,
    down: i32,
    repeat: u16,
    virtual_key: u16,
    scan: u16,
    character: u16,
    controls: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(pid: u32) -> i32;
    fn FreeConsole() -> i32;
    fn GetConsoleProcessList(list: *mut u32, size: u32) -> u32;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    fn SetConsoleCtrlHandler(callback: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn WriteConsoleInputW(
        handle: *mut std::ffi::c_void,
        events: *const Key,
        len: u32,
        written: *mut u32,
    ) -> i32;
}

pub(super) fn private_console(cmd: &mut Command) {
    // A test runner can inherit a disabled Ctrl+C flag from its launcher.
    // Give the private console the normal interactive starting state.
    assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
    cmd.creation_flags(CREATE_NEW_CONSOLE);
}

pub(super) fn ignore_interrupt() {
    assert_ne!(unsafe { SetConsoleCtrlHandler(None, 1) }, 0);
}

static RECEIVED: AtomicBool = AtomicBool::new(false);
const RECEIPT: &str = "private console received Ctrl+C";

extern "system" fn record_control(event: u32) -> i32 {
    if event == 0 {
        RECEIVED.store(true, Ordering::Release);
        return 1;
    }
    0
}

fn driver() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "foreground_console::console_driver",
        "--nocapture",
    ]);
    command
}

pub(super) fn send_control(child: &mut Child) {
    assert!(child.try_wait().unwrap().is_none());
    let output = driver()
        .creation_flags(DETACHED_PROCESS)
        .env("FIXTURE_CONSOLE_TARGET", child.id().to_string())
        .env("FIXTURE_CONSOLE_OBSERVER", std::process::id().to_string())
        .output()
        .unwrap();
    assert_success(&output, "send isolated Ctrl+C");
    assert!(
        output_text(&output).contains(RECEIPT),
        "missing Ctrl+C receipt"
    );
}

// Only re-enter in a dedicated subprocess. Leave the runner's handles,
// control handlers and terminal input buffer alone.
#[test]
fn console_driver() {
    if let Ok(target) = std::env::var("FIXTURE_CONSOLE_TARGET") {
        let target: u32 = target.parse().unwrap();
        let observer: u32 = std::env::var("FIXTURE_CONSOLE_OBSERVER")
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(
            unsafe { AttachConsole(target) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        // Attaching resets the handler table. Install the witness afterwards.
        assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
        assert_ne!(unsafe { SetConsoleCtrlHandler(Some(record_control), 1) }, 0);
        let mut list = [0u32; 64];
        let n = unsafe { GetConsoleProcessList(list.as_mut_ptr(), list.len() as u32) } as usize;
        assert!(n > 0 && n <= list.len());
        assert!(list[..n].contains(&target) && !list[..n].contains(&observer));
        assert_ne!(unsafe { GenerateConsoleCtrlEvent(0, 0) }, 0);
        // Generation is asynchronous. Keep the sender attached until Windows
        // dispatches the event. The observer separately checks the target.
        let deadline = Instant::now() + Duration::from_secs(1);
        while !RECEIVED.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "Ctrl+C was not delivered to the private console"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_ne!(unsafe { FreeConsole() }, 0);
        println!("{RECEIPT}");
    } else if let Some(binary) = std::env::var_os("FIXTURE_TERMINAL_PROGRAM") {
        let input = OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .unwrap();
        let keys: Vec<Key> = "typed answer\r"
            .encode_utf16()
            .map(|character| Key {
                event: 1,
                down: 1,
                repeat: 1,
                virtual_key: if character == 13 { 13 } else { 0 },
                scan: 0,
                character,
                controls: 0,
            })
            .collect();
        let mut n = 0;
        assert_ne!(
            unsafe {
                WriteConsoleInputW(
                    input.as_raw_handle(),
                    keys.as_ptr(),
                    keys.len() as u32,
                    &mut n,
                )
            },
            0
        );
        assert_eq!(n as usize, keys.len());
        let mut cmd = Command::new(binary);
        if std::env::var_os("FIXTURE_TERMINAL_CLI").is_some() {
            cmd.args(["--no-update-check", "run", "--config", "definition.json"]);
        }
        let out = cmd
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
                "10",
            ])
            .env("FOREGROUND_TEST_MODE", "success")
            .stdin(Stdio::from(input))
            .output()
            .unwrap();
        assert_success(&out, "read console input");
    }
}

pub(super) fn check_terminal(
    f: &Fixture,
    name: &str,
    machine: bool,
    standalone: Option<&Path>,
    source: &[u8],
) {
    let dir = f.root.join(format!("{name}-terminal"));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("definition.json"), source).unwrap();
    if !machine {
        let mut host = driver();
        private_console(&mut host);
        host.current_dir(&dir)
            .env("HOME", &f.fallback_home)
            .env("CARGO_AI_DISABLE_KEYCHAIN", "1")
            .env("CARGO_AI_HOME", &f.cargo_ai_home)
            .env(
                "FIXTURE_TERMINAL_PROGRAM",
                standalone.unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_cargo-ai"))),
            );
        if standalone.is_none() {
            host.env("FIXTURE_TERMINAL_CLI", "1");
        }
        assert_success(&host.output().unwrap(), "private keyboard input");
        assert_eq!(
            fs::read_to_string(dir.join("done")).unwrap(),
            "typed answer"
        );
    }
    let mut command = run(f, &dir, machine, standalone, "interrupt");
    private_console(&mut command);
    let mut child = command
        .env("FOREGROUND_TEST_RESIST_INT", "1")
        .spawn()
        .unwrap();
    wait_for_leaf(&mut child, &dir);
    send_control(&mut child);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "{}", output_text(&output));
    if machine {
        assert_eq!(output.status.code(), Some(130), "{}", output_text(&output));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["code"], "cli.canceled");
        assert_eq!(value["data"]["owned_child_cleanup"], "completed");
    }
    std::thread::sleep(DELAY + Duration::from_millis(150));
    assert!(
        !dir.join("late").exists(),
        "{name} left a descendant after Ctrl+C"
    );
}
