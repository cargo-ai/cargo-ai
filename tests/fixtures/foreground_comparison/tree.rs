#[test]
fn command_tree() {
    let mut child = std::process::Command::new(
        std::env::var_os("FOREGROUND_COMPARISON_EXE").expect("fixture executable"),
    )
    .args(["--exact", "command_fixture", "--nocapture"])
    .current_dir(std::env::var_os("FOREGROUND_COMPARISON_DIR").expect("fixture directory"))
    .env("FOREGROUND_COMPARISON_ROLE", "root")
    .spawn()
    .expect("start identical command tree");
    let _ = child.wait().expect("reap fixture root");
    // Keep the test owner alive when the command root exits with open pipes.
    std::thread::sleep(std::time::Duration::from_secs(5));
}
