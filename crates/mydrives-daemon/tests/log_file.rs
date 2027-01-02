//! The agent, started the way the system starts it at login, holds its log to
//! the limit. What the limits do is tested in `mydrives_core::logfile`; this is
//! about the agent really writing through it on each system.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Ends the agent also when the test fails.
struct Agent(Child);
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_agent_keeps_its_own_log_small() {
    let dir = std::env::temp_dir().join(format!("mydrives-agent-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[general]\nshow_tray = false\nautostart = false\n[update]\nenabled = false\n",
    )
    .unwrap();
    // A log that had outgrown the limit before there was one.
    let (log, older) = (dir.join("agent.log"), dir.join("agent.log.1"));
    let line = "2026-12-01T00:00:00Z  INFO from before\n";
    let before = line.repeat(mydrives_core::logfile::MAX_BYTES as usize / line.len() + 100);
    std::fs::write(&log, &before).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_mydrivesd"));
    command
        .args(["run", "--no-tray", "--no-automount"])
        .env("MYDRIVES_CONFIG_DIR", &dir)
        .env("HOME", &dir)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    as_at_login(&mut command, &dir, &log);
    let _agent = Agent(command.spawn().expect("start the agent"));

    let deadline = Instant::now() + Duration::from_secs(30);
    let text = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("agent started") {
            break text;
        }
        assert!(Instant::now() < deadline, "no log of its own after 30 s; it has {} bytes", text.len());
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(text.len() < 10_000, "the old contents are still there: {} bytes", text.len());
    assert!(!text.contains('\u{1b}'), "colour codes belong on a terminal: {text:?}");
    assert_eq!(std::fs::metadata(&older).expect("the old log is kept once").len(), before.len() as u64);

    drop(_agent);
    let _ = std::fs::remove_dir_all(&dir);
}

/// launchd opens the log for appending and makes it the agent's output.
#[cfg(unix)]
fn as_at_login(command: &mut Command, dir: &Path, log: &Path) {
    let out = std::fs::OpenOptions::new().append(true).open(log).unwrap();
    command
        .env("MYDRIVES_IPC", dir.join("s"))
        .stdout(out.try_clone().unwrap())
        .stderr(out);
}

/// No console and nobody reading the output, as after an update.
#[cfg(windows)]
fn as_at_login(command: &mut Command, _dir: &Path, _log: &Path) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    command
        .env("MYDRIVES_IPC", format!(r"\\.\pipe\mydrives-log-test-{}", std::process::id()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS);
}
