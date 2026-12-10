//! Client TLS: one `ClientConnection` shared between a reader and writer
//! thread, following the same pattern as the host's `tls.rs`.
//!
//! The reader never lets rustls's 64 KiB received-plaintext buffer fill up:
//! decrypted data is drained into `pending` as it arrives and served to the
//! caller afterwards, so large video frames can't kill the connection with
//! "received plaintext buffer full".

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::ClientConnection;

use crate::tls::new_client_config;

struct Shared {
    conn: Mutex<ClientConnection>,
    socket: TcpStream,
}

/// Plaintext reader for one TLS connection.
pub struct TlsReader {
    shared: Arc<Shared>,
    socket: TcpStream,
    buf: Vec<u8>,
    /// Decrypted plaintext waiting to be served to the caller.
    pending: Vec<u8>,
    /// Ciphertext read from the socket but not yet fed to rustls.
    leftover: Vec<u8>,
}

/// Plaintext writer; clone it freely.
#[derive(Clone)]
pub struct TlsWriter {
    shared: Arc<Shared>,
}

/// Completes the TLS handshake and splits the connection. Also returns the
/// SHA-256 fingerprint of the certificate the host presented.
pub fn connect(stream: TcpStream, host: &str) -> io::Result<(TlsReader, TlsWriter, [u8; 32])> {
    let (config, seen) = new_client_config().map_err(io::Error::other)?;
    let (reader, writer) = complete_handshake(stream, host, config)?;
    let fingerprint = seen.0.lock().unwrap().unwrap_or([0u8; 32]);
    Ok((reader, writer, fingerprint))
}

pub fn complete_handshake(
    mut stream: TcpStream,
    host: &str,
    config: Arc<rustls::ClientConfig>,
) -> io::Result<(TlsReader, TlsWriter)> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let server = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad host name: {e}")))?;
    let conn = ClientConnection::new(config, server).map_err(io::Error::other)?;
    let mut conn = conn;
    while conn.is_handshaking() {
        conn.complete_io(&mut stream)?;
    }
    conn.set_buffer_limit(None);
    let shared = Arc::new(Shared {
        conn: Mutex::new(conn),
        socket: stream.try_clone()?,
    });
    Ok((
        TlsReader {
            shared: shared.clone(),
            socket: stream,
            buf: vec![0u8; 64 * 1024],
            pending: Vec::new(),
            leftover: Vec::new(),
        },
        TlsWriter { shared },
    ))
}

fn flush_tls(conn: &mut ClientConnection, mut socket: &TcpStream) -> io::Result<()> {
    while conn.wants_write() {
        conn.write_tls(&mut socket)?;
    }
    Ok(())
}

impl TlsReader {
    /// Only used before the streaming loop starts.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
    }

    /// A clone of the underlying socket, for shutdowns from elsewhere.
    pub fn socket_clone(&self) -> io::Result<TcpStream> {
        self.socket.try_clone()
    }

    /// Serves buffered plaintext into `out`; returns how many bytes moved.
    fn serve_pending(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.pending.len());
        out[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        n
    }

    /// Moves everything rustls has already decrypted into `pending`, so the
    /// received-plaintext buffer can't overflow while we keep reading TLS.
    fn drain_decrypted(&mut self, conn: &mut ClientConnection) -> io::Result<()> {
        let mut scratch = [0u8; 32 * 1024];
        loop {
            match conn.reader().read(&mut scratch) {
                Ok(0) => return Ok(()),
                Ok(n) => self.pending.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// Feeds all leftover ciphertext to rustls, draining decrypted plaintext
    /// whenever it would exceed the buffer limit.
    fn process_ciphertext(&mut self, conn: &mut ClientConnection) -> io::Result<()> {
        let data = std::mem::take(&mut self.leftover);
        let mut slice: &[u8] = &data;
        while !slice.is_empty() {
            match conn.read_tls(&mut slice) {
                Ok(_) => {}
                Err(e)
                    if e.kind() == io::ErrorKind::Other
                        && e.to_string().contains("plaintext buffer full") =>
                {
                    // Backpressure, not an error: drain and retry.
                    self.drain_decrypted(conn)?;
                    continue;
                }
                Err(e) => return Err(e),
            }
            conn.process_new_packets().map_err(io::Error::other)?;
            self.drain_decrypted(conn)?;
        }
        // Bytes rustls couldn't consume yet stay around for next time.
        self.leftover = slice.to_vec();
        flush_tls(conn, &self.shared.socket)
    }
}

impl Read for TlsReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            // 1. Plaintext we decrypted earlier?
            let n = self.serve_pending(out);
            if n > 0 {
                return Ok(n);
            }
            // 2. Plaintext already available inside rustls.
            {
                let mut conn = self.shared.conn.lock().unwrap();
                match conn.reader().read(out) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            // 3. Ciphertext from an earlier socket read that isn't done yet.
            if !self.leftover.is_empty() {
                let shared = self.shared.clone();
                let mut conn = shared.conn.lock().unwrap();
                self.process_ciphertext(&mut conn)?;
                continue;
            }
            // 4. Wait for network data.
            let n = self.socket.read(&mut self.buf)?;
            if n == 0 {
                // EOF: finish any half-processed ciphertext first.
                if !self.leftover.is_empty() {
                    let shared = self.shared.clone();
                    let mut conn = shared.conn.lock().unwrap();
                    self.process_ciphertext(&mut conn)?;
                    drop(conn);
                    let n = self.serve_pending(out);
                    if n > 0 {
                        return Ok(n);
                    }
                }
                return Ok(0);
            }
            self.leftover.extend_from_slice(&self.buf[..n]);
            let shared = self.shared.clone();
            let mut conn = shared.conn.lock().unwrap();
            self.process_ciphertext(&mut conn)?;
        }
    }
}

impl Write for TlsWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut conn = self.shared.conn.lock().unwrap();
        conn.writer().write_all(data)?;
        flush_tls(&mut conn, &self.shared.socket)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut conn = self.shared.conn.lock().unwrap();
        flush_tls(&mut conn, &self.shared.socket)
    }
}
