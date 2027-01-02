//! The log file of the agent and of the settings window.
//!
//! Two limits, because a log is written for the day something goes wrong, and
//! that is the day it can go wrong itself. On 2027-01-02 a library read a dead
//! connection over and over and logged the same two lines each time: 2.6 GB in
//! two minutes. The size was only looked at when the agent started, and on
//! macOS not at all.
//!
//! * **Repeats** - the same line is written [`SAME_LINE`] times a minute, and
//!   after that counted. One line then says how often it came. [`ALL_LINES`]
//!   does the same for a flood of lines that all differ a little.
//! * **Size** - at [`MAX_BYTES`] the file becomes `<name>.1`, replacing the one
//!   before, and starts over. The two together are all the space a log gets.
//!
//! Only for log files: a terminal, or a file someone redirected the output to,
//! gets every line.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// Size of a log file, and of the previous one that is kept next to it.
pub const MAX_BYTES: u64 = 4 << 20;
/// How long repeats are counted before they are reported.
const WINDOW: Duration = Duration::from_secs(60);
/// How often the same line is written in a [`WINDOW`].
const SAME_LINE: u64 = 5;
/// How many lines are written in a [`WINDOW`] altogether. The busiest hours on
/// a real machine had two or three a minute.
const ALL_LINES: u64 = 2000;
/// How many different lines are remembered. One that does not fit is written
/// and falls under [`ALL_LINES`] only.
const TRACKED: usize = 512;

/// A log file that stays small. Clones write to the same file.
#[derive(Clone)]
pub struct LogFile(Arc<Mutex<Inner>>);

impl LogFile {
    /// Opens (or creates) the log at `path` and appends to it.
    pub fn open(path: &Path) -> io::Result<LogFile> {
        let log = LogFile(Arc::new(Mutex::new(Inner::open(path, MAX_BYTES)?)));
        // What was left out is reported even if nothing is logged afterwards,
        // and output that bypasses this type (a panic, a helper that inherited
        // the file from launchd) is held to the size as well.
        let weak = Arc::downgrade(&log.0);
        let _ = std::thread::Builder::new()
            .name("mydrives-log".into())
            .spawn(move || look_after(weak));
        Ok(log)
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        // A panic while logging must not end all logging.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn look_after(log: Weak<Mutex<Inner>>) {
    loop {
        std::thread::sleep(WINDOW);
        let Some(log) = log.upgrade() else { return };
        let mut inner = log.lock().unwrap_or_else(|e| e.into_inner());
        inner.tidy(Instant::now());
    }
}

/// `tracing_subscriber` hands over one whole event per call.
impl Write for LogFile {
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        self.inner().event(event, Instant::now());
        // Never an error: the program must not suffer from a full disk here,
        // and the subscriber would only complain on a stderr nobody sees.
        Ok(event.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Inner {
    path: PathBuf,
    file: File,
    max: u64,
    repeats: Repeats,
}

impl Inner {
    fn open(path: &Path, max: u64) -> io::Result<Inner> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Inner { path: path.to_path_buf(), file, max, repeats: Repeats::new() })
    }

    fn event(&mut self, event: &[u8], now: Instant) {
        if self.repeats.due(now) {
            self.tidy(now);
        }
        if self.repeats.admit(&String::from_utf8_lossy(event), now) {
            self.append(event);
        }
    }

    fn tidy(&mut self, now: Instant) {
        for line in self.repeats.report(now) {
            self.append(line.as_bytes());
        }
        self.keep_small(0);
    }

    fn append(&mut self, line: &[u8]) {
        if self.keep_small(line.len() as u64) {
            let _ = self.file.write_all(line);
        }
    }

    /// Makes room for `more` bytes. `false` if there is none to be had.
    ///
    /// The contents are copied and the file emptied, rather than renamed:
    /// launchd opened it too, and what it opened would go on as `<name>.1`.
    fn keep_small(&mut self, more: u64) -> bool {
        // Asked of the file, since this is not the only one writing to it.
        let size = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 || size + more <= self.max {
            return true;
        }
        let mut old = self.path.clone().into_os_string();
        old.push(".1");
        // A file from before there was a limit can be any size, and is not
        // worth its space.
        if size > self.max + self.max / 4 || std::fs::copy(&self.path, &old).is_err() {
            let _ = std::fs::remove_file(&old);
        }
        // Not through `self.file`: on Windows an append handle may not do this.
        OpenOptions::new()
            .write(true)
            .open(&self.path)
            .and_then(|f| f.set_len(0))
            .is_ok()
    }
}

/// Decides which lines are written, and counts the others.
struct Repeats {
    seen: HashMap<String, Count>,
    all: Count,
    next_report: Instant,
}

struct Count {
    since: Instant,
    written: u64,
    left_out: u64,
    /// Timestamp of the last line that was left out.
    last: String,
}

impl Count {
    fn new(since: Instant) -> Count {
        Count { since, written: 0, left_out: 0, last: String::new() }
    }

    fn admit(&mut self, limit: u64, time: &str) -> bool {
        if self.written < limit {
            self.written += 1;
            return true;
        }
        self.left_out += 1;
        self.last.clear();
        self.last.push_str(time);
        false
    }
}

impl Repeats {
    fn new() -> Repeats {
        let now = Instant::now();
        Repeats { seen: HashMap::new(), all: Count::new(now), next_report: now + WINDOW }
    }

    fn due(&self, now: Instant) -> bool {
        now >= self.next_report
    }

    /// Whether this event is to be written. It starts with its timestamp, which
    /// is the one thing that differs between repeats.
    fn admit(&mut self, event: &str, now: Instant) -> bool {
        let (time, text) = event.split_once(' ').unwrap_or(("", event));
        if let Some(count) = self.seen.get_mut(text) {
            if !count.admit(SAME_LINE, time) {
                return false;
            }
        } else if self.seen.len() < TRACKED {
            let mut count = Count::new(now);
            count.admit(SAME_LINE, time);
            self.seen.insert(text.to_string(), count);
        }
        self.all.admit(ALL_LINES, time)
    }

    /// Starts a new window, and says in words what was left out of the last.
    fn report(&mut self, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        for (text, count) in self.seen.drain().filter(|(_, c)| c.left_out > 0) {
            lines.push(format!(
                "{} 같은 로그 {}줄 생략({}초 동안): {}\n",
                count.last,
                count.left_out,
                (now - count.since).as_secs(),
                text.trim()
            ));
        }
        lines.sort();
        let all = std::mem::replace(&mut self.all, Count::new(now));
        if all.left_out > 0 {
            lines.push(format!(
                "{} 로그가 너무 많아 {}줄 생략({}초 동안)\n",
                all.last,
                all.left_out,
                (now - all.since).as_secs()
            ));
        }
        self.next_report = now + WINDOW;
        lines
    }
}

/// Whether this process' output already goes to the file at `path`, because
/// launchd opened it for us (see [`crate::autostart`]).
#[cfg(unix)]
pub fn stdout_is(path: &Path) -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    let out = io::stdout().as_fd().try_clone_to_owned().map(File::from).and_then(|f| f.metadata());
    match (out, std::fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.is_file() && a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mydrives-log-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }
    fn size(path: &Path) -> u64 {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    /// What happened on 2027-01-02: two lines by turns, as fast as they go.
    #[test]
    fn two_lines_repeated_forever_stay_a_handful() {
        let dir = scratch("storm");
        let path = dir.join("agent.log");
        let mut log = Inner::open(&path, MAX_BYTES).unwrap();
        let start = Instant::now();
        // Two minutes of it, 200,000 lines.
        for i in 0..100_000u32 {
            let now = start + Duration::from_micros(1200) * i;
            log.event(format!("2027-01-02T02:21:{i}Z ERROR Got IO error: reset\n").as_bytes(), now);
            log.event(format!("2027-01-02T02:21:{i}Z ERROR Error in worker loop\n").as_bytes(), now);
        }
        log.event(b"2027-01-02T02:24:00Z  INFO after the storm\n", start + WINDOW * 4);

        let text = read(&path);
        assert!(text.lines().count() < 40, "{} lines", text.lines().count());
        assert!(text.contains("after the storm"));
        // Nothing is lost silently: written and left out add up.
        let reported: u64 = text
            .lines()
            .filter_map(|l| l.split_once("같은 로그 ")?.1.split_once('줄')?.0.parse::<u64>().ok())
            .sum();
        let written = text.lines().filter(|l| l.contains("ERROR") && !l.contains("생략")).count() as u64;
        assert_eq!(reported + written, 200_000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Lines that differ every time are not repeats, and still cannot flood.
    #[test]
    fn a_flood_of_different_lines_is_cut_off_and_counted() {
        let dir = scratch("flood");
        let path = dir.join("agent.log");
        let mut log = Inner::open(&path, MAX_BYTES).unwrap();
        let start = Instant::now();
        for i in 0..50_000u32 {
            log.event(format!("2027-01-02T02:21:00Z ERROR attempt {i} failed\n").as_bytes(), start);
        }
        log.event(b"2027-01-02T02:22:01Z  INFO later\n", start + WINDOW * 2);

        let text = read(&path);
        assert_eq!(text.lines().count() as u64, ALL_LINES + 2);
        assert!(text.contains(&format!("로그가 너무 많아 {}줄 생략", 50_000 - ALL_LINES)));
        assert!(text.ends_with("INFO later\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// However long it runs, the two files never take more than twice the limit.
    #[test]
    fn the_file_and_its_predecessor_never_outgrow_the_limit() {
        let dir = scratch("size");
        let path = dir.join("agent.log");
        let max = 10_000;
        let mut log = Inner::open(&path, max).unwrap();
        let start = Instant::now();
        for i in 0..5_000u32 {
            // Slow enough that the other limits do not come into it.
            log.event(format!("2027-01-02T02:21:00Z  INFO line {i}\n").as_bytes(), start + Duration::from_secs(1) * i);
            assert!(size(&path) <= max, "{} bytes", size(&path));
            assert!(size(&dir.join("agent.log.1")) <= max);
        }
        assert!(read(&path).contains("line 4999"), "the newest line is there");
        assert!(read(&dir.join("agent.log.1")).contains("INFO line"), "and so is what came before");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The file is not ours alone, and may be huge from before.
    #[test]
    fn what_others_wrote_counts_too() {
        let dir = scratch("others");
        let path = dir.join("agent.log");
        std::fs::write(&path, vec![b'x'; 50_000]).unwrap();
        let mut log = Inner::open(&path, 10_000).unwrap();
        log.tidy(Instant::now());
        assert_eq!(size(&path), 0);
        assert!(!dir.join("agent.log.1").exists(), "five times the limit is not worth keeping");

        // The way launchd holds it: open for appending, before the file is
        // emptied. The next write has to land at the start.
        let mut other = OpenOptions::new().append(true).open(&path).unwrap();
        other.write_all(&[b'y'; 9_990]).unwrap();
        log.event(b"2027-01-02T02:21:00Z  INFO ours\n", Instant::now());
        other.write_all(b"theirs\n").unwrap();
        assert_eq!(read(&path), "2027-01-02T02:21:00Z  INFO ours\ntheirs\n");
        assert_eq!(size(&dir.join("agent.log.1")), 9_990);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The same through `tracing`, which has to hand over whole events for
    /// repeats to be recognised.
    #[test]
    fn a_storm_of_real_events_is_held_back() {
        let dir = scratch("tracing");
        let path = dir.join("agent.log");
        let file = LogFile::open(&path).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_target(false)
            .with_ansi(false)
            .with_writer(move || file.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..50_000 {
                tracing::error!("Got IO error: reset -- Mapping to IO error.");
                tracing::error!(attempt = 1, "Error in worker loop");
            }
            tracing::info!("something else");
        });
        let text = read(&path);
        // 11 lines, and 12 more for each further minute on a very slow machine.
        assert!(text.lines().count() < 60, "{} lines", text.lines().count());
        assert!(text.contains("something else"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An everyday log passes through word for word.
    #[test]
    fn ordinary_lines_are_untouched() {
        let dir = scratch("plain");
        let path = dir.join("agent.log");
        let mut log = LogFile::open(&path).unwrap();
        let lines = "2027-01-02T02:21:04Z  INFO agent started\n2027-01-02T02:21:05Z  INFO mounted\n";
        for line in lines.split_inclusive('\n') {
            log.write_all(line.as_bytes()).unwrap();
        }
        assert_eq!(read(&path), lines);
        drop(log);
        let _ = std::fs::remove_dir_all(dir);
    }
}
