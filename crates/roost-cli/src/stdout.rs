//! The one way `roostctl` writes its results to stdout; `println!` and
//! `print!` are refused in this crate by `clippy.toml`.
//!
//! Rust ignores SIGPIPE, so a `println!` into a reader that has already
//! gone panics with exit 101 (#733). Here a closed pipe only stops the
//! output: the verb still finishes its work and exits with its own status,
//! because `doctor` still owes its verdict and `session stop` its check
//! that the session went. Any other write failure also stops the output,
//! and [`finish`] turns it into the verb's failure.

use std::fmt;
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};

use crate::error::CliError;

/// `println!` for results: one line, written whole.
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::stdout::line(format_args!($($arg)*))
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Open,
    Closed,
    Failed(String),
}

/// Whether a writer still takes output. Once a write fails, every later
/// one is a no-op, so output never resumes partway through.
struct Latch(Mutex<State>);

impl Latch {
    const fn new() -> Self {
        Latch(Mutex::new(State::Open))
    }

    fn write(&self, out: &mut impl Write, bytes: &[u8]) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *state != State::Open {
            return;
        }
        match out.write_all(bytes).and_then(|()| out.flush()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => *state = State::Closed,
            Err(e) => *state = State::Failed(e.to_string()),
        }
    }

    fn failure(&self) -> Option<String> {
        match &*self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            State::Failed(message) => Some(message.clone()),
            State::Open | State::Closed => None,
        }
    }
}

static STDOUT: Latch = Latch::new();

pub fn write(bytes: &[u8]) {
    STDOUT.write(&mut io::stdout(), bytes);
}

pub fn line(args: fmt::Arguments<'_>) {
    let mut text = args.to_string();
    text.push('\n');
    write(text.as_bytes());
}

/// The verb's exit code, unless it succeeded and its output did not reach
/// stdout for a reason other than a reader that left.
pub fn finish(code: i32) -> Result<i32, CliError> {
    match STDOUT.failure() {
        Some(message) if code == 0 => Err(CliError::Failed(format!("write to stdout: {message}"))),
        _ => Ok(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes `accepts` writes, then fails every write with `kind`.
    struct Fails {
        accepts: usize,
        kind: io::ErrorKind,
        attempts: usize,
        written: Vec<u8>,
    }

    impl Fails {
        fn after(accepts: usize, kind: io::ErrorKind) -> Self {
            Fails {
                accepts,
                kind,
                attempts: 0,
                written: Vec::new(),
            }
        }
    }

    impl Write for Fails {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.attempts += 1;
            if self.attempts > self.accepts {
                return Err(self.kind.into());
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_stops_the_output_and_is_no_failure() {
        let latch = Latch::new();
        let mut out = Fails::after(1, io::ErrorKind::BrokenPipe);
        latch.write(&mut out, b"one\n");
        latch.write(&mut out, b"two\n");
        latch.write(&mut out, b"three\n");
        assert_eq!(out.written, b"one\n");
        assert_eq!(out.attempts, 2, "nothing is tried after the pipe closed");
        assert_eq!(latch.failure(), None);
    }

    #[test]
    fn any_other_write_error_stops_the_output_and_is_kept() {
        let latch = Latch::new();
        let mut out = Fails::after(0, io::ErrorKind::StorageFull);
        latch.write(&mut out, b"one\n");
        latch.write(&mut out, b"two\n");
        assert_eq!(out.attempts, 1);
        assert!(latch.failure().is_some());
    }

    #[test]
    fn an_open_writer_takes_everything() {
        let latch = Latch::new();
        let mut out = Fails::after(usize::MAX, io::ErrorKind::BrokenPipe);
        latch.write(&mut out, b"one\n");
        latch.write(&mut out, b"two\n");
        assert_eq!(out.written, b"one\ntwo\n");
        assert_eq!(latch.failure(), None);
    }
}
