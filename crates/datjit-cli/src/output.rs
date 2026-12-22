//! Standard-stream plumbing shared by all subcommands.

use std::io::{self, ErrorKind, StdoutLock, Write};

use datjit::WarningSink;

/// Locked stdout that turns a closed pipe (`datjit ... | head`) into a silent sink, so the
/// command finishes normally instead of panicking or reporting an error.
pub fn stdout() -> QuietPipe<StdoutLock<'static>> {
    QuietPipe::new(io::stdout().lock())
}

/// Print one `warning: ...` line to stderr, ignoring a closed stderr.
pub fn warn(message: &str) {
    let _ = writeln!(io::stderr(), "warning: {message}");
}

/// [`WarningSink`] writing to stderr.
pub struct StderrWarningSink;

impl WarningSink for StderrWarningSink {
    fn warn(&self, warning: &str) {
        warn(warning);
    }
}

pub struct QuietPipe<W> {
    inner: W,
    closed: bool,
}

impl<W: Write> QuietPipe<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            closed: false,
        }
    }

    fn absorb<T>(&mut self, result: io::Result<T>, when_closed: T) -> io::Result<T> {
        match result {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(when_closed)
            }
            other => other,
        }
    }
}

impl<W: Write> Write for QuietPipe<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.closed {
            return Ok(buf.len());
        }
        let result = self.inner.write(buf);
        self.absorb(result, buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let result = self.inner.flush();
        self.absorb(result, ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing(ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(self.0.into())
        }
    }

    #[test]
    fn only_closed_pipes_are_absorbed() {
        let mut closed = QuietPipe::new(Failing(ErrorKind::BrokenPipe));
        assert!(closed.write_all(b"x").is_ok());
        assert!(closed.flush().is_ok());
        let mut full = QuietPipe::new(Failing(ErrorKind::StorageFull));
        assert!(full.write_all(b"x").is_err());
    }
}
