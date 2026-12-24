//! The log: written to stderr by env_logger, with the last lines also kept in memory for
//! `/diagnostics` (diagnostics.rs).

use log::{Level, Log, Metadata, Record};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How many lines are kept, and how much of each.
const LINES: usize = 200;
const MAX_LEN: usize = 2048;

/// A kept line. It's as it was logged, so it may name people and passwords: only
/// diagnostics.rs should read these, which takes that out.
#[derive(Clone)]
pub struct Line {
    /// Since the log started.
    pub at: Duration,
    pub level: Level,
    pub target: String,
    pub message: String,
}

struct Ring(Mutex<VecDeque<Line>>);

static RING: Ring = Ring(Mutex::new(VecDeque::new()));

impl Ring {
    fn push(&self, line: Line) {
        let mut lines = self.0.lock();
        let old = (lines.len() >= LINES).then(|| lines.pop_front());
        lines.push_back(line);
        drop(lines);
        drop(old); // freed without holding the lock
    }

    fn lines(&self) -> Vec<Line> {
        self.0.lock().iter().cloned().collect()
    }
}

struct Logger {
    stderr: env_logger::Logger,
    started: Instant,
    ring: &'static Ring,
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        self.stderr.enabled(m)
    }

    fn log(&self, r: &Record) {
        self.stderr.log(r);
        // Keep what stderr got (RUST_LOG applies to both), without the debugging noise.
        // Nor what strangers can write.
        let kept = r.level() <= Level::Info && r.target() != crate::access::REFUSED;
        if kept && self.stderr.matches(r) {
            self.ring.push(Line {
                at: self.started.elapsed(),
                level: r.level(),
                target: r.target().to_string(),
                message: shorten(r.args().to_string()),
            });
        }
    }

    fn flush(&self) {
        self.stderr.flush();
    }
}

/// Cuts a long message at a word, so that no half of a password or an address is left at
/// the end that redaction wouldn't know.
fn shorten(mut s: String) -> String {
    if s.len() > MAX_LEN {
        let mut end = MAX_LEN;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.truncate(s.rfind(char::is_whitespace).unwrap_or(0));
        s.push_str(" ...");
        s.shrink_to_fit();
    }
    s
}

/// Starts logging to stderr, `default_filter` and up unless RUST_LOG says otherwise. Does
/// nothing if the program that embeds voxl has a logger already.
pub fn init(default_filter: &str) {
    let stderr =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_filter))
            .build();
    let max = stderr.filter();
    let logger = Logger {
        stderr,
        started: Instant::now(),
        ring: &RING,
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(max);
    }
}

/// The last lines at info and above, oldest first.
pub fn lines() -> Vec<Line> {
    RING.lines()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_lines_at_info_and_above_only() {
        static RING: Ring = Ring(Mutex::new(VecDeque::new()));
        let logger = Logger {
            stderr: env_logger::Builder::new()
                .parse_filters("debug,quiet=off")
                .target(env_logger::Target::Pipe(Box::new(std::io::sink())))
                .build(),
            started: Instant::now(),
            ring: &RING,
        };
        let log = |level, target: &str, message: &str| {
            logger.log(
                &Record::builder()
                    .level(level)
                    .target(target)
                    .args(format_args!("{message}"))
                    .build(),
            )
        };
        for i in 0..LINES + 50 {
            log(Level::Info, "voxl", &format!("line {i}"));
            log(Level::Debug, "voxl", "debug");
            log(Level::Error, "quiet", "filtered out");
            log(Level::Warn, crate::access::REFUSED, "a stranger's words");
        }
        let lines = RING.lines();
        assert_eq!(lines.len(), LINES);
        assert_eq!(lines[0].message, "line 50");
        assert_eq!(lines[LINES - 1].message, format!("line {}", LINES + 49));
        // A long message is cut, at a word.
        log(Level::Warn, "voxl", &"wörd ".repeat(100_000));
        let last = RING.lines().pop().unwrap();
        assert!(last.message.len() <= MAX_LEN + 4 && last.message.ends_with("wörd ..."));
        log(Level::Warn, "voxl", &"x".repeat(100_000));
        assert_eq!(RING.lines().pop().unwrap().message, " ...");
        assert_eq!(RING.lines().len(), LINES);
    }

    const CHILD: &str = "VOXL_TEST_LOGGER";

    /// Run by the test below in a process of its own: a process has one logger.
    #[test]
    fn child() {
        let Ok(which) = std::env::var(CHILD) else {
            return;
        };
        if which == "ring" {
            init("info");
        } else {
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                .try_init()
                .unwrap();
        }
        log::error!("an error");
        log::warn!(target: "other", "two\nlines");
        log::info!("some {}", "information");
        log::debug!("debugging");
        log::trace!("tracing");
        eprintln!("max {}", log::max_level());
        if which == "ring" {
            assert!(lines().iter().all(|l| l.level <= Level::Info));
            assert_eq!(lines()[0].message, "an error");
        }
    }

    #[test]
    fn stderr_is_as_env_logger_alone_writes_it() {
        let run = |which: &str, filter: Option<&str>, style: &str| {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args(["--exact", "logring::tests::child", "--nocapture"])
                .env(CHILD, which)
                .env("RUST_LOG_STYLE", style)
                .env_remove("RUST_LOG");
            if let Some(f) = filter {
                c.env("RUST_LOG", f);
            }
            let out = c.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            // Only the time of day may differ: "2026-12-24T10:00:00Z" becomes "#".
            let text = String::from_utf8(out.stderr).unwrap();
            let mut plain = String::new();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("T").filter(|_| rest.contains("Z ")) {
                let end = i + 10;
                if i >= 10 && rest.as_bytes().get(end - 1) == Some(&b'Z') {
                    plain.push_str(&rest[..i - 10]);
                    plain.push('#');
                    rest = &rest[end..];
                } else {
                    plain.push_str(&rest[..=i]);
                    rest = &rest[i + 1..];
                }
            }
            plain + rest
        };
        for filter in [None, Some("debug,other=off"), Some("warn"), Some("trace")] {
            for style in ["auto", "always"] {
                let before = run("env_logger", filter, style);
                assert!(
                    before.contains("an error") && before.contains('#'),
                    "{before}"
                );
                assert_eq!(run("ring", filter, style), before);
            }
        }
    }
}
