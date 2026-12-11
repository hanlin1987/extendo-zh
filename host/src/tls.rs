//! TLS for viewer connections.
//!
//! The PC has a long-lived self-signed certificate. The tablet pins its
//! fingerprint when it pairs, and both sides show a short code derived from
//! it, so a man in the middle shows up as a different code.
//!
//! rustls connections can't be cloned, but the session needs a reader thread
//! and several writer threads. [`split`] shares one connection behind a mutex
//! and only holds the lock while moving bytes, never while waiting on the
//! socket.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};
use sha2::{Digest, Sha256};

/// The PC's TLS identity.
pub struct Identity {
    pub config: Arc<ServerConfig>,
    /// SHA-256 of the certificate.
    pub fingerprint: [u8; 32],
}

impl Identity {
    /// Six digits shown on both screens while pairing.
    pub fn pairing_code(&self) -> String {
        pairing_code(&self.fingerprint)
    }
}

pub fn pairing_code(fingerprint: &[u8; 32]) -> String {
    let n = u32::from_be_bytes([
        fingerprint[0],
        fingerprint[1],
        fingerprint[2],
        fingerprint[3],
    ]);
    format!("{:06}", n % 1_000_000)
}

fn identity_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("extendo"))
}

/// Loads the identity from the config folder, creating it on first run.
pub fn load_identity() -> Result<Identity> {
    let dir = identity_dir().context("no config folder")?;
    let cert_path = dir.join("identity.der");
    let key_path = dir.join("identity.key");
    let (cert, key) = match (std::fs::read(&cert_path), std::fs::read(&key_path)) {
        (Ok(c), Ok(k)) => (c, k),
        _ => {
            let generated = rcgen::generate_simple_self_signed(vec!["extendo".to_string()])
                .context("cannot create the PC's certificate")?;
            let cert = generated.cert.der().to_vec();
            let key = generated.signing_key.serialize_der();
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&cert_path, &cert)?;
            write_private(&key_path, &key)?;
            log::info!("created this PC's connection key in {}", dir.display());
            (cert, key)
        }
    };
    let fingerprint: [u8; 32] = Sha256::digest(&cert).into();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
        )
        .context("invalid certificate")?;
    Ok(Identity {
        config: Arc::new(config),
        fingerprint,
    })
}

/// Writes the private key readable only by the current user.
fn write_private(path: &std::path::Path, data: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

struct Shared {
    conn: Mutex<ServerConnection>,
    /// Write half of the socket (a clone), used under the lock.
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

/// Runs the TLS handshake and returns the two halves.
pub fn accept(
    mut socket: TcpStream,
    config: Arc<ServerConfig>,
) -> io::Result<(TlsReader, TlsWriter)> {
    let mut conn = ServerConnection::new(config).map_err(io::Error::other)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut socket)?;
    }
    // Writers flush to the socket right away; don't cap buffered output.
    conn.set_buffer_limit(None);
    let shared = Arc::new(Shared {
        conn: Mutex::new(conn),
        socket: socket.try_clone()?,
    });
    Ok((
        TlsReader {
            shared: shared.clone(),
            socket,
            buf: vec![0u8; 64 * 1024],
            pending: Vec::new(),
            leftover: Vec::new(),
        },
        TlsWriter { shared },
    ))
}

/// 把 rustls 的待发密文全部交给 socket。**阻塞写，绝不重试**（v0.3.39）。
///
/// v0.3.36 曾在这里对 `SO_SNDTIMEO` 超时做"容忍 + 重试"，用来救"连上没多久
/// 就掉线"。那个改动本身是错的，代价比它修的问题更大：
///
/// Winsock 的 `send` 超时时只返回 `WSAETIMEDOUT`，**不报告已经拷进内核发送
/// 缓冲的字节数**（Linux 会返回已发送计数，Windows 不会）。rustls 因此认为
/// 整块密文还在自己手上，重试时把前面那一截又写了一遍。接收端看到的就是
/// 一条 TLS 记录里混进了重复字节，MAC 校验失败：
///
/// ```text
/// error:1e000065:Cipher functions:OPENSSL_internal:BAD_DECRYPT
/// error:1000008b:SSL routines:DECRYPTION_FAILED_OR_BAD_RECORD_MAC
/// ```
///
/// 客户端上的表现就是"本来好好的，突然弹一屏 BoringSSL 错误再断开"。
///
/// 现在的组合是：socket 恢复阻塞写（见 `server.rs`），一次 `write_tls` 要么
/// 整块交出去、要么返回真实错误，不存在"不知道发了多少"的中间态；真死链由
/// 会话看门狗关 socket 来终结，不靠写超时。
fn flush_tls(conn: &mut ServerConnection, mut socket: &TcpStream) -> io::Result<()> {
    while conn.wants_write() {
        match conn.write_tls(&mut socket) {
            // wants_write 为真却一个字节都写不出去：不在这里空转，交给上层
            // 结束会话。宁可断一次，也不能把不完整的记录当成发完了。
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "tls write made no progress",
                ))
            }
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl TlsReader {
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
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
    fn drain_decrypted(&mut self, conn: &mut ServerConnection) -> io::Result<()> {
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
    fn process_ciphertext(&mut self, conn: &mut ServerConnection) -> io::Result<()> {
        let data = std::mem::take(&mut self.leftover);
        let mut slice: &[u8] = &data;
        while !slice.is_empty() {
            let before = slice.len();
            match conn.read_tls(&mut slice) {
                Ok(0) => {
                    // rustls 收下了零字节：剩下的是半条记录，等下一次 socket
                    // 读补齐。以前这里继续 process_new_packets 再回圈，长度
                    // 不变就原地死循环（v0.3.39）。
                    if slice.len() == before {
                        break;
                    }
                }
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

impl TlsWriter {
    /// 设置真正用来写密文那个句柄的超时（v0.3.39）。
    ///
    /// `server.rs` 在握手结束后把它清成 None：推流阶段必须是阻塞写，否则
    /// 一次超时重试就会把密文写重。之所以要在这里开个口子，是因为写用的是
    /// `accept` 内部 `try_clone` 出来的句柄，把超时设在外面那个句柄上不一定
    /// 生效（Windows 的克隆句柄行为不值得赌）。
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.shared.socket.set_write_timeout(timeout)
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
