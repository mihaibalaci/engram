//! Newline-delimited JSON over a Unix domain socket.
//!
//! Framing is one JSON value per line. That works because our payloads never contain a raw
//! newline — `serde_json::to_string` escapes them inside strings — and it makes the wire
//! readable with `nc -U`, which is worth more during development than a length-prefixed
//! format would be.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("socket io: {0}")]
    Io(#[from] std::io::Error),

    #[error("malformed message: {0}")]
    Malformed(#[from] serde_json::Error),

    /// The peer closed the connection. For a client this usually means the daemon exited.
    #[error("connection closed by peer")]
    Closed,
}

/// A framed, bidirectional connection.
///
/// `Debug` omits the streams: printing a socket handle tells you nothing, and these values end
/// up in test failures.
pub struct Connection {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").finish_non_exhaustive()
    }
}

impl Connection {
    pub fn connect(path: impl AsRef<Path>) -> Result<Self, TransportError> {
        let stream = UnixStream::connect(path.as_ref())?;
        Self::from_stream(stream)
    }

    pub fn from_stream(stream: UnixStream) -> Result<Self, TransportError> {
        // A generous read timeout rather than none: a cold scan of a large repository can take
        // a while, but a client should never hang forever on a wedged daemon.
        stream.set_read_timeout(Some(Duration::from_secs(300)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
        })
    }

    /// Replace the read timeout (300 s by default). A caller that must not wait that long,
    /// such as the supervisor closing a run after its child has already exited, sets a
    /// shorter one; a timed-out `recv` surfaces as [`TransportError::Io`].
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<(), TransportError> {
        self.reader.get_ref().set_read_timeout(Some(timeout))?;
        Ok(())
    }

    pub fn send<T: Serialize>(&mut self, value: &T) -> Result<(), TransportError> {
        let line = serde_json::to_string(value)?;
        debug_assert!(!line.contains('\n'), "framing assumes no raw newlines");
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        // Flushed per message: the peer is blocked waiting, so buffering looks like a hang.
        self.writer.flush()?;
        Ok(())
    }

    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<T, TransportError> {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line)?;
        if read == 0 {
            return Err(TransportError::Closed);
        }
        Ok(serde_json::from_str(line.trim_end())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[derive(Debug, Serialize, serde::Deserialize, PartialEq)]
    struct Msg {
        n: u32,
        text: String,
    }

    #[test]
    fn round_trips_messages_over_a_real_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = Connection::from_stream(stream).unwrap();
            for _ in 0..3 {
                let m: Msg = conn.recv().unwrap();
                conn.send(&Msg {
                    n: m.n * 2,
                    text: m.text,
                })
                .unwrap();
            }
        });

        let mut client = Connection::connect(&path).unwrap();
        for n in 1..4 {
            // Deliberately includes a newline and a quote: framing must survive both.
            client
                .send(&Msg {
                    n,
                    text: "line\nbreak \"quoted\"".into(),
                })
                .unwrap();
            let reply: Msg = client.recv().unwrap();
            assert_eq!(reply.n, n * 2);
            assert_eq!(reply.text, "line\nbreak \"quoted\"");
        }
        server.join().unwrap();
    }

    #[test]
    fn a_closed_peer_is_reported_as_closed_not_as_io_error() {
        // Deliberately single-threaded. An earlier version spawned a thread that accepted and
        // then dropped both the stream *and* the listener; when that thread won the race the
        // client's `connect` hit a socket path with nothing listening and failed with EINVAL
        // before the assertion was ever reached — failing roughly one run in forty. Connecting
        // before accepting is safe because the kernel holds the connection in the backlog, and
        // it removes the race rather than papering over it with a sleep.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let mut client = Connection::connect(&path).unwrap();
        let accepted = listener.accept().unwrap().0;
        drop(accepted);

        let err = client.recv::<Msg>().unwrap_err();
        assert!(
            matches!(err, TransportError::Closed),
            "a client needs to distinguish 'daemon exited' from a real io failure: {err}"
        );
    }

    #[test]
    fn connecting_to_a_missing_socket_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let err = Connection::connect(dir.path().join("nope.sock")).unwrap_err();
        assert!(matches!(err, TransportError::Io(_)));
    }

    #[test]
    fn a_shorter_read_timeout_turns_a_silent_peer_into_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Say nothing, and keep the connection open until the client has given up.
            std::thread::sleep(Duration::from_millis(600));
            drop(stream);
        });
        let mut conn = Connection::connect(&path).unwrap();
        conn.set_read_timeout(Duration::from_millis(100)).unwrap();
        let started = std::time::Instant::now();
        let err = conn.recv::<Msg>().unwrap_err();
        assert!(matches!(err, TransportError::Io(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_millis(500));
        server.join().unwrap();
    }
}
