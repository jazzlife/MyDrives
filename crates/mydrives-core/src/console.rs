//! Giving up a console window that nobody asked for (Windows).
//!
//! A console binary started from Explorer, the `Run` key or another GUI process
//! gets a console window of its own. For the agent and for the settings window
//! that window is pure noise: it sits on the desktop next to the real UI and
//! quits the program when closed. A console *inherited from a shell* is a
//! different matter - the user is watching it - so it is left alone.
//!
//! After that stdout no longer goes anywhere, so the log goes to a file. On macOS
//! there is no window to give up, but launchd sends the output to the same file.
//! Either way the file is written through [`LogFile`], which keeps it small.

use crate::logfile::LogFile;
use std::path::PathBuf;

/// The log file to write to, if nobody is watching this process' output.
#[cfg(windows)]
pub fn log_file(log_name: &str) -> Option<LogFile> {
    // kernel32 is already linked by std, so this needs no new dependency.
    extern "system" {
        fn GetConsoleProcessList(lpdwProcessList: *mut u32, dwProcessCount: u32) -> u32;
        fn FreeConsole() -> i32;
    }
    let mut pids = [0u32; 4];
    // 0 - no console at all (started detached, which is how the updater
    //     restarts the agent); 1 - a console made for us alone, by Explorer or
    //     the `Run` key; >1 - a shell is sharing it, so the user is watching.
    let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    if count > 1 {
        return None;
    }
    let file = LogFile::open(&log_path(log_name)).ok()?;
    if count == 1 {
        unsafe { FreeConsole() };
    }
    Some(file)
}

/// The log file to write to, if nobody is watching this process' output: then
/// launchd sends it to that file (see [`crate::autostart`]). Output that goes
/// anywhere else belongs to whoever sent it there.
#[cfg(not(windows))]
pub fn log_file(log_name: &str) -> Option<LogFile> {
    let path = log_path(log_name);
    if !crate::logfile::stdout_is(&path) {
        return None;
    }
    LogFile::open(&path).ok()
}

pub fn log_path(log_name: &str) -> PathBuf {
    crate::config::config_dir().join(log_name)
}
