//! Read a stream on one thread while another thread uses the data.

use std::io::{self, Read};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::thread;

/// The size of one buffer in bytes.
const BUFFER: usize = 256 * 1024;

/// The number of full buffers that can wait. Together they have 16 MiB.
const WAITING: usize = 64;

/// Run `consume` on another thread, with a reader that gives the bytes of
/// `input`. This thread reads `input`, so that the network does not wait
/// for the consumer and `input` does not have to be [`Send`].
///
/// An error of `input` comes out of the reader at the place where it
/// happened. If `consume` returns before the end of `input`, the rest stays
/// unread, up to the bytes that this thread read before.
pub(crate) fn read_ahead<T: Send>(
    input: &mut dyn Read,
    consume: impl FnOnce(Ahead) -> T + Send,
) -> T {
    thread::scope(|scope| {
        let (full, next) = sync_channel(WAITING);
        let (give_back, free) = channel();
        let consumer = scope.spawn(move || {
            consume(Ahead {
                next,
                give_back,
                buffer: Vec::new(),
                len: 0,
                pos: 0,
            })
        });
        send_all(input, &full, &free);
        drop(full);
        consumer.join().expect("the consumer does not panic")
    })
}

/// Send the bytes of `input` until its end, its first error, or until the
/// reader is gone.
fn send_all(input: &mut dyn Read, full: &SyncSender<Filled>, free: &Receiver<Vec<u8>>) {
    loop {
        let mut buffer = free.try_recv().unwrap_or_else(|_| vec![0; BUFFER]);
        let (len, end) = fill(input, &mut buffer);
        if len > 0 && full.send(Ok((buffer, len))).is_err() {
            return;
        }
        match end {
            None => {}
            Some(Ok(())) => return,
            Some(Err(e)) => {
                let _ = full.send(Err(e));
                return;
            }
        }
    }
}

/// Fill `buffer`. The result has the number of bytes, and the end or the
/// error of `input` if one of them came first. The parts of a download are
/// small, so one read for each buffer would leave most of it empty.
fn fill(input: &mut dyn Read, buffer: &mut [u8]) -> (usize, Option<io::Result<()>>) {
    let mut len = 0;
    while len < buffer.len() {
        match input.read(&mut buffer[len..]) {
            Ok(0) => return (len, Some(Ok(()))),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return (len, Some(Err(e))),
        }
    }
    (len, None)
}

/// A buffer and the number of its bytes that have data, or the error that
/// ended the input.
type Filled = io::Result<(Vec<u8>, usize)>;

/// The reader of [`read_ahead`].
#[derive(Debug)]
pub(crate) struct Ahead {
    next: Receiver<Filled>,
    give_back: Sender<Vec<u8>>,
    buffer: Vec<u8>,
    len: usize,
    pos: usize,
}

impl Read for Ahead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos == self.len {
            let Ok(filled) = self.next.recv() else {
                return Ok(0);
            };
            let (buffer, len) = filled?;
            let used = std::mem::replace(&mut self.buffer, buffer);
            if !used.is_empty() {
                let _ = self.give_back.send(used);
            }
            (self.len, self.pos) = (len, 0);
        }
        let n = buf.len().min(self.len - self.pos);
        buf[..n].copy_from_slice(&self.buffer[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::catch_unwind;

    /// Gives 3 bytes for each read, and then an error or the end.
    struct Pieces {
        left: usize,
        error: bool,
    }

    impl Read for Pieces {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.left == 0 {
                return if self.error {
                    Err(io::Error::other("cut"))
                } else {
                    Ok(0)
                };
            }
            let n = buf.len().min(3).min(self.left);
            buf[..n].fill(b'x');
            self.left -= n;
            Ok(n)
        }
    }

    #[test]
    fn all_bytes_arrive() {
        let mut input = Pieces {
            left: 10_000,
            error: false,
        };
        let out = read_ahead(&mut input, |mut ahead| {
            let mut out = Vec::new();
            ahead.read_to_end(&mut out).map(|_| out)
        });
        assert_eq!(out.unwrap(), vec![b'x'; 10_000]);
    }

    #[test]
    fn an_error_comes_after_the_bytes_before_it() {
        let mut input = Pieces {
            left: 10,
            error: true,
        };
        let (out, error) = read_ahead(&mut input, |mut ahead| {
            let mut out = Vec::new();
            let error = ahead.read_to_end(&mut out).unwrap_err();
            (out, error)
        });
        assert_eq!(out, vec![b'x'; 10]);
        assert_eq!(error.to_string(), "cut");
    }

    #[test]
    fn a_consumer_that_stops_ends_the_read() {
        let first = read_ahead(&mut io::repeat(7), |mut ahead| {
            let mut byte = [0];
            ahead.read_exact(&mut byte).map(|()| byte[0])
        });
        assert_eq!(first.unwrap(), 7);
    }

    /// A panic of the consumer or of the input ends the other thread.
    #[test]
    fn a_panic_ends_both_threads() {
        struct Panics;
        impl Read for Panics {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("a test panic")
            }
        }
        let consumer = catch_unwind(|| {
            read_ahead(&mut io::repeat(7), |_ahead| panic!("a test panic"));
        });
        assert!(consumer.is_err());
        let input = catch_unwind(|| {
            read_ahead(&mut Panics, |mut ahead| {
                io::copy(&mut ahead, &mut io::sink()).unwrap()
            })
        });
        assert!(input.is_err());
    }
}
