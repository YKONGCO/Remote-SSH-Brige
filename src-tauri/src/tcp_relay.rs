//! Shared bidirectional copy primitives used by user port forwards and by the
//! internal jump-server transport. The buffered pump handles non-blocking
//! reads, partial writes, backpressure and EOF on both directions.

use std::io::{self, Read, Write};

/// Maximum bytes held in one direction before the writer catches up.
pub const RELAY_BUFFER: usize = 32 * 1024;

pub(crate) fn is_retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[derive(Default)]
pub struct Pending {
    bytes: Vec<u8>,
    offset: usize,
    eof: bool,
}

impl Pending {
    /// Reads at most [`RELAY_BUFFER`] bytes from `from` and writes as much of
    /// the buffered data as `to` accepts. Returns the number of bytes written.
    pub fn pump(&mut self, from: &mut impl Read, to: &mut impl Write) -> io::Result<u64> {
        if self.offset == self.bytes.len() {
            self.bytes.clear();
            self.offset = 0;
            if !self.eof {
                let mut buffer = [0; RELAY_BUFFER];
                match from.read(&mut buffer) {
                    Ok(0) => self.eof = true,
                    Ok(n) => self.bytes.extend_from_slice(&buffer[..n]),
                    Err(error) if is_retryable(&error) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if self.offset < self.bytes.len() {
            match to.write(&self.bytes[self.offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.offset += n;
                    return Ok(n as u64);
                }
                Err(error) if is_retryable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(0)
    }

    pub fn done(&self) -> bool {
        self.eof && self.offset == self.bytes.len()
    }

    pub fn buffered(&self) -> usize {
        self.bytes.len() - self.offset
    }
}

/// One bidirectional relay between two streams (typically a TCP socket and an
/// SSH channel). Each direction is pumped independently so a blocked writer in
/// one direction cannot stall the other.
#[derive(Default)]
pub struct Relay {
    pub up: Pending,
    pub down: Pending,
}

impl Relay {
    pub fn pump<A: Read + Write, B: Read + Write>(
        &mut self,
        a: &mut A,
        b: &mut B,
    ) -> io::Result<(u64, u64)> {
        let sent = self.up.pump(a, b)?;
        let received = self.down.pump(b, a)?;
        Ok((sent, received))
    }

    pub fn up_done(&self) -> bool {
        self.up.done()
    }

    pub fn down_done(&self) -> bool {
        self.down.done()
    }

    pub fn done(&self) -> bool {
        self.up_done() && self.down_done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pump_preserves_partial_writes_and_half_close() {
        struct Slow(Vec<u8>);
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = bytes.len().min(3);
                self.0.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let data = vec![42; 100_000];
        let mut input = io::Cursor::new(data.clone());
        let mut output = Slow(Vec::new());
        let mut pending = Pending::default();
        while !pending.done() {
            pending.pump(&mut input, &mut output).unwrap();
            assert!(pending.buffered() <= RELAY_BUFFER);
        }
        assert_eq!(output.0, data);
    }

    #[test]
    fn retryable_classifies_nonblocking_io() {
        assert!(is_retryable(&io::Error::from(io::ErrorKind::WouldBlock)));
        assert!(is_retryable(&io::Error::from(io::ErrorKind::Interrupted)));
        assert!(!is_retryable(&io::Error::from(io::ErrorKind::BrokenPipe)));
    }
}
