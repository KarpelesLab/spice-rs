//! Transport: how the client opens one connection per channel.
//!
//! A SPICE session is one TCP (or TLS, or tunnelled) connection per
//! channel. The [`Connector`] opens them; the channel type lets a
//! transport choose per-channel options (Shells' transport compresses the
//! display channel, for instance). TLS is the embedder's job: wrap the
//! stream and return the halves.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::wire::consts::ChannelType;

/// An open channel transport, split in read and write halves so the
/// reader thread and writers do not contend.
///
/// The optional `closer` is called when the client shuts the channel down;
/// it must unblock a reader blocked in `read` (for TCP:
/// `shutdown(Both)`). Without one, a reader thread only exits when the
/// peer closes the connection.
pub struct ChannelStream {
    pub(crate) reader: Box<dyn Read + Send>,
    pub(crate) writer: Box<dyn Write + Send>,
    pub(crate) closer: Option<Box<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ChannelStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelStream")
            .field("closer", &self.closer.is_some())
            .finish_non_exhaustive()
    }
}

impl ChannelStream {
    /// A stream from separate halves, without a closer.
    pub fn new(reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send>) -> Self {
        ChannelStream {
            reader,
            writer,
            closer: None,
        }
    }

    /// Sets the function that aborts the transport (see the type docs).
    pub fn with_closer(mut self, closer: impl Fn() + Send + Sync + 'static) -> Self {
        self.closer = Some(Box::new(closer));
        self
    }

    /// Splits a TCP stream (`try_clone`), with `shutdown(Both)` as closer.
    /// Disables Nagle's algorithm: SPICE messages are latency sensitive.
    ///
    /// `shutdown` alone does not wake a `recv` already blocked on another
    /// handle of the socket on every platform (Windows keeps it blocked
    /// until the peer closes). The read half therefore polls with a short
    /// socket read timeout and gives up once the closer has run.
    pub fn from_tcp(stream: TcpStream) -> io::Result<Self> {
        let _ = stream.set_nodelay(true);
        let reader = stream.try_clone()?;
        reader.set_read_timeout(Some(TCP_READ_POLL))?;
        let closer = stream.try_clone()?;
        let closed = Arc::new(AtomicBool::new(false));
        let reader = PollingReader {
            inner: reader,
            closed: closed.clone(),
        };
        Ok(
            ChannelStream::new(Box::new(reader), Box::new(stream)).with_closer(move || {
                closed.store(true, Ordering::Release);
                let _ = closer.shutdown(Shutdown::Both);
            }),
        )
    }
}

/// Read-timeout poll interval of [`ChannelStream::from_tcp`] readers.
const TCP_READ_POLL: Duration = Duration::from_millis(100);

/// A TCP read half with a socket read timeout: timeouts are retried until
/// the channel's closer has run, then reported as `ConnectionAborted`.
struct PollingReader {
    inner: TcpStream,
    closed: Arc<AtomicBool>,
}

impl Read for PollingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            match self.inner.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                r => return r,
            }
        }
    }
}

/// Opens channel connections. Called once per channel, possibly from
/// several threads at once.
pub trait Connector: Send + Sync {
    /// Opens a connection for channel `channel` / `id`. The link handshake
    /// is done by the caller.
    fn connect(&self, channel: ChannelType, id: u8) -> io::Result<ChannelStream>;
}

impl<F> Connector for F
where
    F: Fn(ChannelType, u8) -> io::Result<ChannelStream> + Send + Sync,
{
    fn connect(&self, channel: ChannelType, id: u8) -> io::Result<ChannelStream> {
        self(channel, id)
    }
}

/// Plain TCP connector to `host:port`.
#[derive(Clone, Debug)]
pub struct TcpConnector {
    addr: String,
    timeout: Option<Duration>,
}

impl TcpConnector {
    /// Connects to `addr` (`"host:port"`, resolved on every connect).
    pub fn new(addr: impl Into<String>) -> Self {
        TcpConnector {
            addr: addr.into(),
            timeout: None,
        }
    }

    /// Sets a connect timeout (per resolved address).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl Connector for TcpConnector {
    fn connect(&self, _channel: ChannelType, _id: u8) -> io::Result<ChannelStream> {
        let stream = match self.timeout {
            None => TcpStream::connect(&self.addr)?,
            Some(t) => {
                let mut last = None;
                let mut found = None;
                for a in self.addr.to_socket_addrs()? {
                    match TcpStream::connect_timeout(&a, t) {
                        Ok(s) => {
                            found = Some(s);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
                match found {
                    Some(s) => s,
                    None => {
                        return Err(last.unwrap_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "address resolved to nothing")
                        }));
                    }
                }
            }
        };
        ChannelStream::from_tcp(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    /// Models Windows, where `shutdown` does not wake a blocked `recv`:
    /// only the closed flag is set (no shutdown) while the peer stays open
    /// and silent, and the read must still return promptly.
    #[test]
    fn polling_reader_exits_on_close_flag_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(TCP_READ_POLL)).unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        let mut reader = PollingReader {
            inner: client,
            closed: closed.clone(),
        };
        let t = std::thread::spawn(move || {
            let start = Instant::now();
            let r = reader.read(&mut [0u8; 16]);
            (r.map_err(|e| e.kind()), start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(250));
        closed.store(true, Ordering::Release);
        let (r, elapsed) = t.join().unwrap();
        assert_eq!(r, Err(io::ErrorKind::ConnectionAborted));
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    /// Data that arrives between poll timeouts is delivered intact.
    #[test]
    fn polling_reader_delivers_late_data() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream =
            ChannelStream::from_tcp(TcpStream::connect(listener.local_addr().unwrap()).unwrap())
                .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let mut reader = stream.reader;
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            reader.read_exact(&mut buf).map(|()| buf)
        });
        std::thread::sleep(Duration::from_millis(250));
        peer.write_all(b"he").unwrap();
        std::thread::sleep(Duration::from_millis(250));
        peer.write_all(b"llo").unwrap();
        assert_eq!(&t.join().unwrap().unwrap(), b"hello");
    }
}
