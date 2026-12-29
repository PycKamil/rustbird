// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mailnews/imap/
// (nsIMAPProtocol), mailnews/protocols/pop3/ and mailnews/smtp/
// (MPL-2.0); see NOTICE.

//! rustbird-proto: IMAP4rev1, POP3 and SMTP clients.
//!
//! Thunderbird equivalents: `mailnews/imap/` (nsIMAPProtocol), `mailnews/
//! protocols/pop3/` and `mailnews/smtp/`. Clients are generic over any
//! `Read + Write` stream so tests drive them against in-process mock
//! servers; production wiring uses `TcpStream` or `native_tls::TlsStream`
//! (see [`connect`]). STARTTLS upgrades the plain connection after the
//! greeting (`connect_imap`/`connect_pop3`/`connect_smtp`); the upgrade
//! itself runs over rustls, implicit TLS keeps native-tls.

use rustbird_core::*;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Upper bound for opening a mail server TCP connection (per resolved address).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Default socket read/write timeout for mail protocol commands. Individual
/// operations (e.g. IMAP IDLE) override this while they run.
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(120);

pub mod caldav;
pub mod oauth;

use std::path::Path;

#[derive(Debug)]
pub enum ProtoError {
    Io(io::Error),
    Protocol(String),
    Auth(String),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Io(e) => write!(f, "io error: {}", e),
            ProtoError::Protocol(m) => write!(f, "protocol error: {}", m),
            ProtoError::Auth(m) => write!(f, "authentication failed: {}", m),
        }
    }
}
impl std::error::Error for ProtoError {}
impl From<io::Error> for ProtoError {
    fn from(e: io::Error) -> Self {
        ProtoError::Io(e)
    }
}
impl From<native_tls::Error> for ProtoError {
    fn from(e: native_tls::Error) -> Self {
        ProtoError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }
}
impl From<native_tls::HandshakeError<TcpStream>> for ProtoError {
    fn from(e: native_tls::HandshakeError<TcpStream>) -> Self {
        ProtoError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }
}

pub type ProtoResult<T> = Result<T, ProtoError>;

/// Any bidirectional byte stream (TcpStream, TlsStream, mock socket...).
pub trait Io: Read + Write + Send {
    /// Set the socket read timeout (used by IMAP IDLE waits).
    /// Default: no-op for in-memory streams.
    fn set_read_timeout(&self, _dur: Option<std::time::Duration>) -> io::Result<()> {
        Ok(())
    }
}
impl Io for TcpStream {
    fn set_read_timeout(&self, dur: Option<std::time::Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, dur)
    }
}
impl Io for native_tls::TlsStream<TcpStream> {
    fn set_read_timeout(&self, dur: Option<std::time::Duration>) -> io::Result<()> {
        self.get_ref().set_read_timeout(dur)
    }
}
impl Io for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    fn set_read_timeout(&self, dur: Option<std::time::Duration>) -> io::Result<()> {
        self.get_ref().set_read_timeout(dur)
    }
}
impl Io for io::Empty {}

/// Connect to `host:port` with a bounded connect timeout (trying each
/// resolved address) and bounded socket read/write timeouts so a stalled
/// server cannot block a background worker indefinitely.
pub(crate) fn connect_tcp(host: &str, port: u16) -> ProtoResult<TcpStream> {
    let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no addresses for {host}:{port}"),
        )
        .into());
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                stream.set_read_timeout(Some(DEFAULT_IO_TIMEOUT))?;
                stream.set_write_timeout(Some(DEFAULT_IO_TIMEOUT))?;
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| io::Error::other("connect failed"))
        .into())
}

/// Connect per server config: TLS (implicit) when security == Tls, plain
/// otherwise plain (not for starttls configs - use the `connect_*` helpers).
pub fn connect(cfg: &ServerConfig) -> ProtoResult<Box<dyn Io>> {
    let stream = connect_tcp(&cfg.host, cfg.port)?;
    if cfg.security == Security::Tls {
        let connector = native_tls::TlsConnector::new()?;
        let tls = connector.connect(&cfg.host, stream)?;
        Ok(Box::new(tls))
    } else {
        Ok(Box::new(stream))
    }
}

/// Wire protocol a connection is opened for (STARTTLS pre-handshake differs).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ProtoKind {
    Imap,
    Pop3,
    Smtp,
}

/// Process-wide aws-lc-rs provider (constructed once; the deprecated
/// process-default/`builder()` path is avoided entirely).
fn rustls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: std::sync::LazyLock<std::sync::Arc<rustls::crypto::CryptoProvider>> =
        std::sync::LazyLock::new(|| {
            std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider())
        });
    PROVIDER.clone()
}

fn rustls_config() -> ProtoResult<std::sync::Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    let config = rustls::ClientConfig::builder_with_provider(rustls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| ProtoError::Protocol(format!("TLS protocol versions: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(std::sync::Arc::new(config))
}

fn rustls_wrap(
    stream: TcpStream,
    host: &str,
    config: Option<std::sync::Arc<rustls::ClientConfig>>,
) -> ProtoResult<Box<dyn Io>> {
    let config = match config {
        Some(c) => c,
        None => rustls_config()?,
    };
    let server_name = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            rustls::pki_types::ServerName::IpAddress(rustls::pki_types::IpAddr::V4(v4.into()))
        }
        Ok(std::net::IpAddr::V6(v6)) => {
            rustls::pki_types::ServerName::IpAddress(rustls::pki_types::IpAddr::V6(v6.into()))
        }
        Err(_) => rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| ProtoError::Protocol(format!("bad server name {host}: {e}")))?,
    };
    let conn = rustls::ClientConnection::new(config, server_name)
        .map_err(|e| ProtoError::Protocol(format!("TLS client config: {e}")))?;
    // The handshake completes lazily on first read/write.
    Ok(Box::new(rustls::StreamOwned::new(conn, stream)))
}

fn hs_read_line<S: io::BufRead>(r: &mut S) -> ProtoResult<String> {
    let mut line = String::new();
    let n = r.read_line(&mut line)?;
    if n == 0 {
        return Err(ProtoError::Protocol(
            "connection closed during STARTTLS handshake".into(),
        ));
    }
    while line.ends_with(['\r', '\n']) {
        line.pop();
    }
    Ok(line)
}

fn hs_write<S: Write>(w: &mut S, line: &str) -> ProtoResult<()> {
    w.write_all(line.as_bytes())?;
    w.write_all(b"\r\n")?;
    w.flush()?;
    Ok(())
}

/// Buffered reader + cloned writer over the same socket for the
/// STARTTLS upgrade and TLS wrap afterwards (`BufReader` itself is not `Write`).
struct HsStream {
    reader: io::BufReader<TcpStream>,
    writer: TcpStream,
}

impl Read for HsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Write for HsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl io::BufRead for HsStream {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.reader.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        self.reader.consume(amt)
    }
}

/// STARTTLS upgrade for `kind`: consume the greeting, check that the
/// upgrade is advertised (IMAP CAPABILITY / SMTP EHLO; POP3 attempts
/// STLS directly), issue the upgrade command, read its OK. Returns the
/// greeting lines. `io` is buffered by the caller.
fn starttls_handshake<S: io::BufRead + Write>(
    io: &mut S,
    kind: ProtoKind,
) -> ProtoResult<Vec<String>> {
    match kind {
        ProtoKind::Imap => {
            let greeting = hs_read_line(io)?;
            if !(greeting.starts_with("* OK") || greeting.starts_with("* PREAUTH")) {
                return Err(ProtoError::Protocol(format!(
                    "bad IMAP greeting: {greeting:?}"
                )));
            }
            hs_write(io, "rst0 CAPABILITY")?;
            let mut caps = String::new();
            loop {
                let line = hs_read_line(io)?;
                if line.starts_with("rst0 ") {
                    if !line.starts_with("rst0 OK") {
                        return Err(ProtoError::Protocol(format!("CAPABILITY failed: {line}")));
                    }
                    break;
                }
                caps.push_str(&line);
                caps.push(' ');
            }
            if !caps.to_ascii_uppercase().contains("STARTTLS") {
                return Err(ProtoError::Protocol(
                    "server does not advertise STARTTLS".into(),
                ));
            }
            hs_write(io, "rst1 STARTTLS")?;
            loop {
                let line = hs_read_line(io)?;
                if line.starts_with("rst1 ") {
                    if !line.starts_with("rst1 OK") {
                        return Err(ProtoError::Protocol(format!("STARTTLS refused: {line}")));
                    }
                    break;
                }
            }
            Ok(vec![greeting])
        }
        ProtoKind::Pop3 => {
            let greeting = hs_read_line(io)?;
            if !greeting.starts_with('+') {
                return Err(ProtoError::Protocol(format!(
                    "bad POP3 greeting: {greeting:?}"
                )));
            }
            hs_write(io, "STLS")?;
            let resp = hs_read_line(io)?;
            if !resp.starts_with('+') {
                return Err(ProtoError::Protocol(format!("STARTTLS refused: {resp}")));
            }
            Ok(vec![greeting])
        }
        ProtoKind::Smtp => {
            let mut greeting = vec![hs_read_line(io)?];
            while greeting
                .last()
                .map(|l| l.len() > 3 && l.as_bytes().get(3) == Some(&b'-'))
                .unwrap_or(false)
            {
                greeting.push(hs_read_line(io)?);
            }
            hs_write(io, "EHLO rustbird.local")?;
            let mut exts = String::new();
            loop {
                let line = hs_read_line(io)?;
                let cont = line.len() > 3 && line.as_bytes().get(3) == Some(&b'-');
                exts.push_str(&line);
                exts.push(' ');
                if !cont {
                    if !line.starts_with("250") {
                        return Err(ProtoError::Protocol(format!("EHLO failed: {line}")));
                    }
                    break;
                }
            }
            if !exts.to_ascii_uppercase().contains("STARTTLS") {
                return Err(ProtoError::Protocol(
                    "server does not advertise STARTTLS".into(),
                ));
            }
            hs_write(io, "STARTTLS")?;
            let resp = hs_read_line(io)?;
            if !resp.starts_with("220") {
                return Err(ProtoError::Protocol(format!("STARTTLS refused: {resp}")));
            }
            Ok(greeting)
        }
    }
}

/// Stream plus STARTTLS greeting lines already consumed by the
/// pre-handshake (pass to the client's `new_with_greeting`); `None`
/// greeting for plain/implicit-TLS connections.
type ConnectedStream = (Box<dyn Io>, Option<Vec<String>>);

fn connect_stream(cfg: &ServerConfig, kind: ProtoKind) -> ProtoResult<ConnectedStream> {
    connect_stream_tls(cfg, kind, None)
}

fn connect_stream_tls(
    cfg: &ServerConfig,
    kind: ProtoKind,
    tls_config: Option<std::sync::Arc<rustls::ClientConfig>>,
) -> ProtoResult<ConnectedStream> {
    // connect_tcp bounds connect and handshake I/O timeouts and disables
    // Nagle (many small command/response round trips).
    let stream = connect_tcp(&cfg.host, cfg.port)?;
    match cfg.security {
        Security::Tls => {
            let connector = native_tls::TlsConnector::new()?;
            Ok((Box::new(connector.connect(&cfg.host, stream)?), None))
        }
        Security::Plain => Ok((Box::new(stream), None)),
        Security::StartTls => {
            let mut hs = HsStream {
                reader: io::BufReader::new(stream.try_clone()?),
                writer: stream,
            };
            let greeting = starttls_handshake(&mut hs, kind)?;
            // Non-blocking: only bytes already buffered count as pipelined.
            if !hs.reader.buffer().is_empty() {
                return Err(ProtoError::Protocol(
                    "unexpected pipelined data before STARTTLS".into(),
                ));
            }
            let tcp = hs.reader.into_inner();
            Ok((rustls_wrap(tcp, &cfg.host, tls_config)?, Some(greeting)))
        }
    }
}

/// Connect an IMAP client per `cfg` (implicit TLS, plain, or STARTTLS upgrade).
pub fn connect_imap(cfg: &ServerConfig) -> ProtoResult<ImapClient> {
    let (stream, greeting) = connect_stream(cfg, ProtoKind::Imap)?;
    ImapClient::new_with_greeting(stream, greeting.and_then(|g| g.into_iter().next()))
}

/// Connect a POP3 client per `cfg`.
pub fn connect_pop3(cfg: &ServerConfig) -> ProtoResult<Pop3Client> {
    let (stream, greeting) = connect_stream(cfg, ProtoKind::Pop3)?;
    Pop3Client::new_with_greeting(stream, greeting.and_then(|g| g.into_iter().next()))
}

/// Connect an SMTP client per `cfg` (greeting consumed; call `ehlo` next,
/// or `start_tls` was already applied when security is `starttls`).
pub fn connect_smtp(cfg: &ServerConfig) -> ProtoResult<SmtpClient> {
    let (stream, greeting) = connect_stream(cfg, ProtoKind::Smtp)?;
    SmtpClient::new_with_greeting(stream, greeting)
}

/// Authenticate an IMAP client: XOAUTH2 when `cfg.oauth` is set (token
/// from the profile store, refreshed as needed), else LOGIN+password.
pub fn authenticate_imap(
    c: &mut ImapClient,
    cfg: &ServerConfig,
    profile_dir: &Path,
) -> ProtoResult<()> {
    if cfg.oauth.is_some() {
        let tok = oauth::bearer_token(cfg, profile_dir)?;
        match c.login_xoauth2(&cfg.username, &tok) {
            Err(ProtoError::Auth(_)) => {
                // Cached access tokens can be revoked or rejected before
                // their recorded expiry; force a refresh-token exchange
                // and retry once with the fresh token.
                let tok = oauth::refresh_bearer_token(cfg, profile_dir)?;
                c.login_xoauth2(&cfg.username, &tok)
            }
            other => other,
        }
    } else {
        c.login(&cfg.username, &cfg.password().unwrap_or_default())
    }
}

/// POP3 counterpart of [`authenticate_imap`].
pub fn authenticate_pop3(
    c: &mut Pop3Client,
    cfg: &ServerConfig,
    profile_dir: &Path,
) -> ProtoResult<()> {
    if cfg.oauth.is_some() {
        let tok = oauth::bearer_token(cfg, profile_dir)?;
        match c.auth_xoauth2(&cfg.username, &tok) {
            Err(ProtoError::Auth(_)) => {
                let tok = oauth::refresh_bearer_token(cfg, profile_dir)?;
                c.auth_xoauth2(&cfg.username, &tok)
            }
            other => other,
        }
    } else {
        c.login(&cfg.username, &cfg.password().unwrap_or_default())
    }
}

/// SMTP counterpart (call after EHLO). XOAUTH2 when configured, else
/// the advertised PLAIN/LOGIN password mechanisms.
pub fn authenticate_smtp(
    c: &mut SmtpClient,
    cfg: &ServerConfig,
    profile_dir: &Path,
) -> ProtoResult<()> {
    if cfg.oauth.is_some() {
        let tok = oauth::bearer_token(cfg, profile_dir)?;
        match c.auth_xoauth2(&cfg.username, &tok) {
            Err(ProtoError::Auth(_)) => {
                let tok = oauth::refresh_bearer_token(cfg, profile_dir)?;
                c.auth_xoauth2(&cfg.username, &tok)
            }
            other => other,
        }
    } else {
        c.auth(&cfg.username, &cfg.password().unwrap_or_default())
    }
}

// ---------------------------------------------------------------- channel

struct Chan {
    reader: std::io::BufReader<Box<dyn Io>>,
}

impl Chan {
    fn new(io: Box<dyn Io>) -> Chan {
        Chan {
            reader: std::io::BufReader::with_capacity(32 * 1024, io),
        }
    }

    fn writer(&mut self) -> &mut Box<dyn Io> {
        self.reader.get_mut()
    }

    fn read_line(&mut self) -> ProtoResult<String> {
        use std::io::BufRead;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                if out.is_empty() {
                    return Err(ProtoError::Protocol("connection closed".into()));
                }
                break;
            }
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => {
                    out.extend_from_slice(&buf[..nl]);
                    self.reader.consume(nl + 1);
                    break;
                }
                None => {
                    let len = buf.len();
                    out.extend_from_slice(buf);
                    self.reader.consume(len);
                }
            }
        }
        if out.last() == Some(&b'\r') {
            out.pop();
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn read_exact(&mut self, n: usize) -> ProtoResult<Vec<u8>> {
        use std::io::BufRead;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                return Err(ProtoError::Protocol(
                    "connection closed during literal".into(),
                ));
            }
            let take = buf.len().min(n - out.len());
            out.extend_from_slice(&buf[..take]);
            self.reader.consume(take);
        }
        Ok(out)
    }

    fn write_all(&mut self, b: &[u8]) -> ProtoResult<()> {
        self.writer().write_all(b)?;
        self.writer().flush()?;
        Ok(())
    }
    fn write_line(&mut self, s: &str) -> ProtoResult<()> {
        let w = self.writer();
        w.write_all(s.as_bytes())?;
        w.write_all(b"\r\n")?;
        w.flush()?;
        Ok(())
    }

    fn set_read_timeout(&mut self, dur: Option<std::time::Duration>) -> ProtoResult<()> {
        self.reader.get_mut().set_read_timeout(dur)?;
        Ok(())
    }
}
/// Streaming view over one IMAP literal: pulls bytes from the channel
/// in caller-sized chunks so a large `BODY[]` never materializes.
struct LiteralReader<'a> {
    ch: &'a mut Chan,
    remaining: usize,
}

impl std::io::Read for LiteralReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::BufRead;
        if self.remaining == 0 {
            return Ok(0);
        }
        let buf = self.ch.reader.fill_buf()?;
        if buf.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed during literal",
            ));
        }
        let n = buf.len().min(out.len()).min(self.remaining);
        out[..n].copy_from_slice(&buf[..n]);
        self.ch.reader.consume(n);
        self.remaining -= n;
        Ok(n)
    }
}

/// Extract the mailbox name from the part of a LIST line after the flags:
/// ` "<delimiter>" <mailbox>`. Accepts a quoted or bare mailbox name.
fn parse_list_mailbox(rest: &str) -> Option<String> {
    let mut s = rest.trim_start();
    // Skip the hierarchy delimiter: quoted string, NIL, or bare atom.
    if s.starts_with('"') {
        let mut esc = false;
        let mut end = s.len();
        for (i, c) in s.char_indices().skip(1) {
            if esc {
                esc = false;
                continue;
            }
            if c == '\\' {
                esc = true;
                continue;
            }
            if c == '"' {
                end = i + 1;
                break;
            }
        }
        s = s[end..].trim_start();
    } else {
        s = s
            .split_once(char::is_whitespace)
            .map(|(_, r)| r.trim_start())
            .unwrap_or("");
    }
    if s.is_empty() {
        return None;
    }
    if let Some(stripped) = s.strip_prefix('"') {
        let mut name = String::new();
        let mut esc = false;
        for c in stripped.chars() {
            if esc {
                name.push(c);
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                break;
            } else {
                name.push(c);
            }
        }
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    } else {
        let name = s.split_whitespace().next().unwrap_or("");
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        }
    }
}

fn quote_imap(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Extract all quoted strings from a line (for LIST parsing).
#[allow(dead_code)]
fn quoted_strings(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '"' {
            let mut cur = String::new();
            i += 1;
            while i < bytes.len() {
                match bytes[i] {
                    '\\' if i + 1 < bytes.len() => {
                        cur.push(bytes[i + 1]);
                        i += 2;
                    }
                    '"' => {
                        i += 1;
                        break;
                    }
                    c => {
                        cur.push(c);
                        i += 1;
                    }
                }
            }
            out.push(cur);
        } else if bytes[i] == '{' {
            // skip literal marker — contents handled elsewhere
            while i < bytes.len() && bytes[i] != '}' {
                i += 1;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

fn b64_encode(data: &[u8]) -> String {
    // Local copy to avoid a proto→mime dependency for a 10-line use.
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for ch in data.chunks(3) {
        let b = [ch[0], *ch.get(1).unwrap_or(&0), *ch.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if ch.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if ch.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

// ---------------------------------------------------------------- IMAP

#[derive(Clone, Debug, Default)]
pub struct SelectInfo {
    pub exists: u32,
    pub recent: u32,
    pub uidvalidity: Option<u32>,
    pub read_write: bool,
    pub highest_modseq: Option<u64>,
    /// `PERMANENTFLAGS` response code, when sent.
    pub permanent_flags: Option<Vec<String>>,
}

impl SelectInfo {
    /// Whether the server will keep keyword `kw` on messages: it is
    /// listed in PERMANENTFLAGS, or `\*` allows new keywords. Servers
    /// that send no PERMANENTFLAGS are assumed to allow keywords.
    pub fn allows_keyword(&self, kw: &str) -> bool {
        match &self.permanent_flags {
            None => true,
            Some(list) => list
                .iter()
                .any(|f| f == "\\*" || f.eq_ignore_ascii_case(kw)),
        }
    }
}

/// How [`ImapClient::uid_store`] applies flags: add only the named
/// flags, remove only the named flags, or replace the full list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreMode {
    Add,
    Remove,
    Replace,
}

/// Result of a QRESYNC select: UIDs that vanished since the known
/// state, plus FETCH entries for messages changed since then.
#[derive(Clone, Debug, Default)]
pub struct QResyncDelta {
    pub vanished: Vec<u32>,
    pub changed: Vec<FetchedMessage>,
}

/// Format UIDs as an IMAP uid-set (`1,3,5` list form).
fn uid_set_str(uids: &[u32]) -> String {
    uids.iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Parse a UIDPLUS (RFC 4315) response code into (uidvalidity, new
/// uid): `[APPENDUID <uidvalidity> <uid>]`, or
/// `[COPYUID <uidvalidity> <source-uids> <destination-uids>]`, where the
/// new UID is the third field (the second is the message's old UID in
/// the source folder). Sets/ranges yield their first value.
fn parse_tagged_uid_pair(text: &str, keyword: &str) -> Option<(u32, u32)> {
    let start = text.find(keyword)? + keyword.len();
    let end = text[start..].find(']').map_or(text.len(), |e| start + e);
    let mut fields = text[start..end].split_whitespace();
    let first_num = |f: &str| -> Option<u32> { f.split([',', ':']).next()?.parse::<u32>().ok() };
    let uidvalidity = first_num(fields.next()?)?;
    if keyword == "COPYUID" {
        fields.next()?; // source UID set
    }
    let uid = first_num(fields.next()?)?;
    Some((uidvalidity, uid))
}

/// COPYUID from a COPY/MOVE response: the tagged line, or (RFC 6851
/// UID MOVE) an untagged `* OK [COPYUID …]` sent before it.
fn copyuid(resp: &ImapResponse) -> Option<(u32, u32)> {
    parse_tagged_uid_pair(&resp.tagged_text, "COPYUID").or_else(|| {
        resp.lines
            .iter()
            .find_map(|l| parse_tagged_uid_pair(l, "COPYUID"))
    })
}

/// Parse a UID set (`1,3,5:9`) from a VANISHED line. Range expansion
/// is capped so a hostile/buggy server cannot force huge allocations.
fn parse_uid_set(line: &str) -> Vec<u32> {
    let Some(start) = line.find("(UID") else {
        return Vec::new();
    };
    let Some(end) = line[start..].find(')') else {
        return Vec::new();
    };
    let inner = &line[start + 4..start + end];
    let mut out = Vec::new();
    for part in inner.split(',') {
        let part = part.trim();
        if let Some((a, b)) = part.split_once(':') {
            if let (Ok(a), Ok(b)) = (a.parse::<u32>(), b.parse::<u32>()) {
                if b >= a && b - a < 1_000_000 {
                    out.extend(a..=b);
                }
            }
        } else if let Ok(n) = part.parse::<u32>() {
            out.push(n);
        }
        if out.len() > 1_000_000 {
            break;
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct FetchedMessage {
    pub seq: u32,
    pub uid: Option<u32>,
    pub flags: Flags,
    /// Non-system flag keywords from FLAGS (e.g. `$label1`, `work`),
    /// as sent by the server.
    pub keywords: Vec<String>,
    pub internal_date: Option<i64>,
    pub size: Option<u64>,
    /// CONDSTORE modification sequence of this message, when fetched.
    pub modseq: Option<u64>,
    /// Raw RFC 5322 bytes when BODY[]/BODY.PEEK[] was requested.
    pub raw: Option<Vec<u8>>,
}

pub struct ImapResponse {
    pub lines: Vec<String>,
    pub literals: Vec<Vec<u8>>,
    pub tagged_status: Option<String>, // "OK" | "NO" | "BAD"
    pub tagged_text: String,
}

impl ImapResponse {
    pub(crate) fn untagged(&self, keyword: &str) -> Vec<&String> {
        self.lines
            .iter()
            .filter(|l| {
                let l = l.trim_start();
                l.starts_with("* ")
                    && l[2..]
                        .to_ascii_lowercase()
                        .starts_with(&keyword.to_ascii_lowercase())
                    || l.trim_start_matches("* ")
                        .to_ascii_lowercase()
                        .starts_with(&keyword.to_ascii_lowercase())
            })
            .collect()
    }
    pub fn check(&self) -> ProtoResult<()> {
        match self.tagged_status.as_deref() {
            Some("OK") => Ok(()),
            Some("NO") => Err(ProtoError::Protocol(format!(
                "IMAP NO: {}",
                self.tagged_text
            ))),
            Some("BAD") => Err(ProtoError::Protocol(format!(
                "IMAP BAD: {}",
                self.tagged_text
            ))),
            Some(other) => Err(ProtoError::Protocol(format!(
                "IMAP {}: {}",
                other, self.tagged_text
            ))),
            None => Err(ProtoError::Protocol("missing tagged response".into())),
        }
    }
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

pub struct ImapClient {
    ch: Chan,
    tag_seq: u32,
    pub greeting: String,
    pub capabilities: Vec<String>,
}

fn literal_len(line: &str) -> Option<usize> {
    let t = line.trim_end();
    let open = t.rfind('{')?;
    let close = t.rfind('}')?;
    if close != t.len() - 1 || close <= open {
        return None;
    }
    t[open + 1..close].parse().ok()
}

fn parse_internal_date(s: &str) -> Option<i64> {
    // "17-Jul-1996 02:44:25 -0700" (spaces may vary)
    let s = s.trim_matches('"');
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let (date_part, time_rest) = s.split_once(' ')?;
    let mut dp = date_part.split('-');
    let day: u32 = dp.next()?.parse().ok()?;
    let mon_s = dp.next()?.to_ascii_lowercase();
    let year: i64 = dp.next()?.parse().ok()?;
    let month = (months.iter().position(|m| *m == mon_s)? + 1) as u32;
    let mut toks = time_rest.split_whitespace();
    let time = toks.next()?;
    let mut tp = time.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next().unwrap_or("0").parse().unwrap_or(0);
    let zone = toks.next().unwrap_or("+0000");
    let sign: i64 = if zone.starts_with('-') { -1 } else { 1 };
    let zd: String = zone.chars().filter(|c| c.is_ascii_digit()).collect();
    let (zh, zm) = if zd.len() >= 4 {
        (zd[..2].parse::<i64>().ok()?, zd[2..4].parse::<i64>().ok()?)
    } else {
        (0, 0)
    };
    Some(
        days_from_civil(year, month, day) * 86400 + h * 3600 + mi * 60 + sec
            - sign * (zh * 3600 + zm * 60),
    )
}

impl ImapClient {
    pub fn new(stream: Box<dyn Io>) -> ProtoResult<ImapClient> {
        Self::new_with_greeting(stream, None)
    }

    /// Like [`ImapClient::new`] but with the greeting line already read
    /// (STARTTLS pre-handshake consumed it).
    pub(crate) fn new_with_greeting(
        stream: Box<dyn Io>,
        greeting: Option<String>,
    ) -> ProtoResult<ImapClient> {
        let mut ch = Chan::new(stream);
        let greeting = match greeting {
            Some(g) => g,
            None => ch.read_line()?,
        };
        let mut c = ImapClient {
            ch,
            tag_seq: 0,
            greeting,
            capabilities: Vec::new(),
        };
        // Greeting may carry CAPABILITY in brackets.
        if let Some(cap) = c.greeting_capabilities() {
            c.capabilities = cap;
        }
        Ok(c)
    }

    fn greeting_capabilities(&self) -> Option<Vec<String>> {
        let open = self.greeting.find('[')?;
        let close = self.greeting[open..].find(']')?;
        Some(
            self.greeting[open + 1..open + close]
                .split_whitespace()
                .map(|s| s.to_string())
                .collect(),
        )
    }

    fn next_tag(&mut self) -> String {
        self.tag_seq += 1;
        format!("a{:04}", self.tag_seq)
    }

    fn read_response(&mut self, tag: &str) -> ProtoResult<ImapResponse> {
        let mut resp = ImapResponse {
            lines: Vec::new(),
            literals: Vec::new(),
            tagged_status: None,
            tagged_text: String::new(),
        };
        loop {
            let line = self.ch.read_line()?;
            let trimmed = line.trim_end().to_string();
            if let Some(rest) = trimmed.strip_prefix(tag) {
                if rest.is_empty() || rest.starts_with(' ') {
                    let rest = rest.trim();
                    let mut parts = rest.splitn(2, ' ');
                    resp.tagged_status = Some(parts.next().unwrap_or("").to_ascii_uppercase());
                    resp.tagged_text = parts.next().unwrap_or("").to_string();
                    return Ok(resp);
                }
            }
            resp.lines.push(trimmed.clone());
            if let Some(n) = literal_len(&trimmed) {
                let bytes = self.ch.read_exact(n)?;
                resp.literals.push(bytes);
            }
        }
    }

    fn command(&mut self, cmd: &str) -> ProtoResult<ImapResponse> {
        let tag = self.next_tag();
        self.ch.write_line(&format!("{} {}", tag, cmd))?;
        self.read_response(&tag)
    }

    pub fn capabilities(&mut self) -> ProtoResult<Vec<String>> {
        // Always ask after authentication as well: the greeting's
        // `[CAPABILITY ...]` list predates login and some servers (notably
        // Outlook.com) only advertise IDLE/CONDSTORE in the authenticated
        // CAPABILITY response.
        let resp = self.command("CAPABILITY")?;
        resp.check()?;
        if let Some(line) = resp.untagged("CAPABILITY").first() {
            self.capabilities = line
                .trim_start_matches("* ")
                .trim_start_matches("CAPABILITY")
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
        }
        Ok(self.capabilities.clone())
    }

    pub fn login(&mut self, user: &str, pass: &str) -> ProtoResult<()> {
        let resp = self.command(&format!("LOGIN {} {}", quote_imap(user), quote_imap(pass)))?;
        if resp.tagged_status.as_deref() != Some("OK") {
            return Err(ProtoError::Auth(format!(
                "LOGIN rejected: {} {}",
                resp.tagged_status.clone().unwrap_or_default(),
                resp.tagged_text
            )));
        }
        for line in &resp.lines {
            if line.contains("[CAPABILITY") {
                if let Some(open) = line.find("[CAPABILITY") {
                    if let Some(close) = line[open..].find(']') {
                        self.capabilities = line[open + 11..open + close]
                            .split_whitespace()
                            .map(|s| s.to_string())
                            .collect();
                    }
                }
            }
        }
        Ok(())
    }

    /// AUTHENTICATE XOAUTH2 with a bearer token (Gmail/Google Workspace).
    ///
    /// Servers may interleave untagged responses (`* CAPABILITY …`,
    /// `* OK …`) and continuations before the tagged reply: a `+` before
    /// we resend gets the initial response once; a `+` after that is an
    /// error diagnostic (base64 JSON) after which the tagged NO follows —
    /// it must not trigger another resend.
    pub fn login_xoauth2(&mut self, user: &str, token: &str) -> ProtoResult<()> {
        let tag = self.next_tag();
        let sasl = oauth::xoauth2_sasl(user, token);
        let b64 = b64_encode(sasl.as_bytes());
        self.ch
            .write_line(&format!("{} AUTHENTICATE XOAUTH2 {}", tag, b64))?;
        let mut resent = false;
        for _ in 0..16 {
            let line = self.ch.read_line()?;
            if line.starts_with('+') {
                if !resent {
                    resent = true;
                    self.ch.write_line(&b64)?;
                }
                continue;
            }
            if line.starts_with("* CAPABILITY") {
                self.capabilities = line
                    .trim_start_matches("* CAPABILITY")
                    .split_whitespace()
                    .map(|s| s.to_string())
                    .collect();
                continue;
            }
            if line.starts_with("* ") {
                continue;
            }
            if let Some(rest) = line.strip_prefix(&tag) {
                let status = rest.split_whitespace().next().unwrap_or("");
                if status.eq_ignore_ascii_case("OK") {
                    return Ok(());
                }
                return Err(ProtoError::Auth(format!("XOAUTH2 rejected: {}", line)));
            }
            return Err(ProtoError::Protocol(format!(
                "unexpected response to AUTHENTICATE: {}",
                line
            )));
        }
        Err(ProtoError::Protocol(
            "too many responses to AUTHENTICATE XOAUTH2".into(),
        ))
    }

    /// LIST with mailbox flags, e.g. `(\HasNoChildren \Noselect)` for
    /// Gmail's non-selectable `[Gmail]` parent entry.
    pub fn list_folders_detailed(&mut self) -> ProtoResult<Vec<(String, String)>> {
        let resp = self.command("LIST \"\" \"*\"")?;
        resp.check()?;
        let mut out = Vec::new();
        for line in resp.untagged("LIST") {
            // Line shape: * LIST (<flags>) "<delim>" <mailbox>
            // The mailbox name may be quoted or a bare atom (mail.com
            // sends bare names, e.g. `* LIST (\HasChildren) "/" INBOX`).
            let flags = line
                .split_once('(')
                .and_then(|(_, rest)| rest.split_once(')'))
                .map(|(f, _)| f.to_string())
                .unwrap_or_default();
            let after_flags = match line.split_once(')') {
                Some((_, rest)) => rest,
                None => continue,
            };
            if let Some(name) = parse_list_mailbox(after_flags) {
                out.push((name, flags));
            }
        }
        Ok(out)
    }

    pub fn list_folders(&mut self) -> ProtoResult<Vec<String>> {
        Ok(self
            .list_folders_detailed()?
            .into_iter()
            .map(|(n, _)| n)
            .collect())
    }

    pub fn select(&mut self, folder: &str) -> ProtoResult<SelectInfo> {
        Ok(self.select_inner(folder, "")?.0)
    }

    /// SELECT with CONDSTORE: replies carry HIGHESTMODSEQ.
    pub fn select_condstore(&mut self, folder: &str) -> ProtoResult<SelectInfo> {
        Ok(self.select_inner(folder, " (CONDSTORE)")?.0)
    }

    /// SELECT with QRESYNC against a known (uidvalidity, max known UID,
    /// highestmodseq) state: returns vanished UIDs and changed FETCH
    /// entries since that state.
    pub fn select_qresync(
        &mut self,
        folder: &str,
        uidvalidity: u32,
        known_max_uid: u32,
        known_modseq: u64,
    ) -> ProtoResult<(SelectInfo, QResyncDelta)> {
        let params = format!(
            " (QRESYNC ({} {} {}))",
            uidvalidity, known_max_uid, known_modseq
        );
        let (info, resp) = self.select_inner(folder, &params)?;
        let mut delta = QResyncDelta::default();
        for line in &resp.lines {
            if line.contains(" VANISHED ") {
                delta.vanished.extend(parse_uid_set(line));
            }
            if let Some(fm) = Self::parse_fetch_meta(line) {
                if fm.modseq.is_some() || line.contains("FLAGS") {
                    delta.changed.push(fm);
                }
            }
        }
        Ok((info, delta))
    }

    fn select_inner(
        &mut self,
        folder: &str,
        params: &str,
    ) -> ProtoResult<(SelectInfo, ImapResponse)> {
        let resp = self.command(&format!("SELECT {}{}", quote_imap(folder), params))?;
        resp.check()?;
        let mut info = SelectInfo::default();
        for line in &resp.lines {
            let l = line.trim_start_matches("* ").trim();
            if let Some(n) = l.strip_suffix("EXISTS") {
                info.exists = n.trim().parse().unwrap_or(0);
            }
            if let Some(n) = l.strip_suffix("RECENT") {
                info.recent = n.trim().parse().unwrap_or(0);
            }
            if line.contains("UIDVALIDITY") {
                if let Some(open) = line.find("UIDVALIDITY") {
                    let rest = line[open..].trim_start_matches("UIDVALIDITY");
                    let num: String = rest
                        .chars()
                        .skip_while(|c| !c.is_ascii_digit())
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    info.uidvalidity = num.parse().ok();
                }
            }
            if let Some(open) = line.find("[PERMANENTFLAGS (") {
                let rest = &line[open + "[PERMANENTFLAGS (".len()..];
                if let Some(close) = rest.find(')') {
                    info.permanent_flags = Some(
                        rest[..close]
                            .split_whitespace()
                            .map(|f| f.to_string())
                            .collect(),
                    );
                }
            }
            if line.contains("HIGHESTMODSEQ") {
                if let Some(open) = line.find("HIGHESTMODSEQ") {
                    let rest = &line[open + "HIGHESTMODSEQ".len()..];
                    let num: String = rest
                        .chars()
                        .skip_while(|c| !c.is_ascii_digit())
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    info.highest_modseq = num.parse().ok();
                }
            }
        }
        info.read_write = resp.tagged_text.contains("READ-WRITE")
            || resp.lines.iter().any(|l| l.contains("[READ-WRITE]"));
        Ok((info, resp))
    }

    /// UID FETCH (FLAGS MODSEQ) for `uids`: per-message modseqs used by
    /// CONDSTORE flag-change detection.
    pub fn fetch_modseqs(&mut self, uids: &[u32]) -> ProtoResult<Vec<(u32, Flags, u64)>> {
        let fetched = self.fetch_uids(uids, "(UID FLAGS MODSEQ)")?;
        Ok(fetched
            .into_iter()
            .filter_map(|m| match (m.uid, m.modseq) {
                (Some(uid), Some(ms)) => Some((uid, m.flags, ms)),
                _ => None,
            })
            .collect())
    }

    /// UID STORE for `uids`: set message flags on the server. The
    /// `.SILENT` variants suppress untagged FETCH replies (callers
    /// already know the flags they sent). `Add`/`Remove` touch only
    /// the named flags, preserving any others (e.g. custom keywords);
    /// `Replace` sets the full flag list.
    pub fn uid_store(&mut self, uids: &[u32], mode: StoreMode, flags: Flags) -> ProtoResult<()> {
        if uids.is_empty() {
            return Ok(());
        }
        let op = match mode {
            StoreMode::Add => "+FLAGS.SILENT",
            StoreMode::Remove => "-FLAGS.SILENT",
            StoreMode::Replace => "FLAGS.SILENT",
        };
        let set = uids
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let flag_list = flags.to_imap().join(" ");
        self.command(&format!("UID STORE {} {} ({})", set, op, flag_list))?
            .check()
    }

    /// UID STORE of flag keywords (tags): `Add`/`Remove` touch only
    /// the named keywords. Invalid keywords are dropped; nothing is
    /// sent when none remain.
    pub fn uid_store_keywords(
        &mut self,
        uids: &[u32],
        mode: StoreMode,
        keywords: &[String],
    ) -> ProtoResult<()> {
        let kws: Vec<&str> = keywords
            .iter()
            .map(|k| k.as_str())
            .filter(|k| rustbird_core::tags::is_valid_keyword(k))
            .collect();
        if uids.is_empty() || kws.is_empty() {
            return Ok(());
        }
        let op = match mode {
            StoreMode::Add => "+FLAGS.SILENT",
            StoreMode::Remove => "-FLAGS.SILENT",
            StoreMode::Replace => "FLAGS.SILENT",
        };
        let set = uids
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        self.command(&format!("UID STORE {} {} ({})", set, op, kws.join(" ")))?
            .check()
    }

    /// IDLE for up to `timeout`: waits for untagged notifications
    /// (EXISTS/RECENT/VANISHED/FETCH...), then ends IDLE with DONE and
    /// returns the notification lines received (empty on timeout).
    pub fn idle(&mut self, timeout: std::time::Duration) -> ProtoResult<Vec<String>> {
        let tag = self.next_tag();
        self.ch.write_line(&format!("{tag} IDLE"))?;
        let cont = self.ch.read_line()?;
        if !cont.starts_with('+') {
            return Err(ProtoError::Protocol(format!("IDLE refused: {cont}")));
        }
        self.ch.set_read_timeout(Some(timeout))?;
        let mut lines: Vec<String> = Vec::new();
        let mut result: ProtoResult<()> = Ok(());
        let mut grace_applied = false;
        loop {
            match self.ch.read_line() {
                Ok(line) => {
                    if line.starts_with(&tag) {
                        break;
                    }
                    lines.push(line);
                    if !grace_applied {
                        // First notification: drain the rest of the batch
                        // briefly, then exit IDLE instead of waiting out
                        // the full timeout (callers re-IDLE after syncing).
                        grace_applied = true;
                        let grace = timeout.min(std::time::Duration::from_millis(250));
                        let _ = self.ch.set_read_timeout(Some(grace));
                    }
                }
                Err(ProtoError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        let _ = self.ch.set_read_timeout(Some(DEFAULT_IO_TIMEOUT));
        // Always try to end IDLE cleanly, even after a read error.
        let _ = self.ch.write_line("DONE");
        match result {
            Ok(()) => {
                let resp = self.read_response(&tag)?;
                resp.check()?;
                Ok(lines)
            }
            Err(e) => Err(e),
        }
    }

    /// UID SEARCH with a raw criteria string (e.g. "ALL", "UNSEEN", "FROM a").
    pub fn search_uids(&mut self, criteria: &str) -> ProtoResult<Vec<u32>> {
        let resp = self.command(&format!("UID SEARCH {}", criteria))?;
        resp.check()?;
        let mut out = Vec::new();
        for line in resp.untagged("SEARCH") {
            for tok in line.trim_start_matches("* SEARCH").split_whitespace() {
                if let Ok(n) = tok.parse::<u32>() {
                    out.push(n);
                }
            }
        }
        Ok(out)
    }

    fn parse_fetch_meta(line: &str) -> Option<FetchedMessage> {
        let t = line.trim_start().trim_start_matches("* ").trim();
        let (_before, body) = t.split_once("FETCH")?;
        let seq: u32 = t
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut fm = FetchedMessage {
            seq,
            ..Default::default()
        };
        if let Some(pos) = body.find("UID ") {
            let num: String = body[pos + 4..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            fm.uid = num.parse().ok();
        }
        if let Some(open) = body.find("FLAGS (") {
            if let Some(close) = body[open..].find(')') {
                let names: Vec<&str> = body[open + 7..open + close].split_whitespace().collect();
                fm.flags = Flags::from_imap(&names);
                fm.keywords = names
                    .iter()
                    .filter(|n| !n.starts_with('\\'))
                    .map(|n| n.to_string())
                    .collect();
            }
        }
        if let Some(pos) = body.find("INTERNALDATE ") {
            let rest2 = body[pos + 13..].trim_start();
            if let Some(q) = rest2.strip_prefix('"') {
                if let Some(end) = q.find('"') {
                    fm.internal_date = parse_internal_date(&q[..end]);
                }
            }
        }
        if let Some(pos) = body.find("RFC822.SIZE ") {
            let num: String = body[pos + 12..]
                .chars()
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            fm.size = num.parse().ok();
        }
        if let Some(pos) = body.find("MODSEQ (") {
            let rest = &body[pos + 8..];
            let num: String = rest
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            fm.modseq = num.parse().ok();
        }
        Some(fm)
    }

    fn parse_fetch_lines(&self, mut resp: ImapResponse) -> Vec<FetchedMessage> {
        let mut literals: std::collections::VecDeque<Vec<u8>> =
            std::mem::take(&mut resp.literals).into_iter().collect();
        let mut out: Vec<FetchedMessage> = Vec::new();
        for line in &resp.lines {
            let Some(mut fm) = Self::parse_fetch_meta(line) else {
                continue;
            };
            let t = line.trim_start().trim_start_matches("* ").trim();
            let body = t.split_once("FETCH").map(|r| r.1).unwrap_or("");
            if body.contains("BODY[]")
                || body.contains("BODY.PEEK[]")
                || body.contains("RFC822 ")
                || (body.contains("{") && !literals.is_empty())
                || (!literals.is_empty() && literal_len(line).is_some())
            {
                fm.raw = literals.pop_front();
            }
            out.push(fm);
        }
        // Multi-line FETCH where literal continuation lines were consumed as
        // separate lines without "FETCH": literals not yet assigned attach
        // to the last message that lacks raw data.
        for lit in literals {
            if let Some(m) = out.iter_mut().rev().find(|m| m.raw.is_none()) {
                m.raw = Some(lit);
            }
        }
        out
    }

    /// UID FETCH with explicit item list, e.g. "(UID FLAGS RFC822.SIZE)".
    pub fn fetch_uids(&mut self, uids: &[u32], items: &str) -> ProtoResult<Vec<FetchedMessage>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let set = uids
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let resp = self.command(&format!("UID FETCH {} {}", set, items))?;
        resp.check()?;
        Ok(self.parse_fetch_lines(resp))
    }

    /// UID FETCH streaming each literal to `on_literal` instead of
    /// collecting the whole response in memory. The callback receives
    /// the parsed FETCH metadata (raw is None) and a reader over exactly
    /// the literal bytes; unread remainder is drained before continuing.
    pub fn fetch_uids_each<F>(
        &mut self,
        uids: &[u32],
        items: &str,
        mut on_literal: F,
    ) -> ProtoResult<()>
    where
        F: FnMut(&FetchedMessage, &mut dyn std::io::Read) -> ProtoResult<()>,
    {
        if uids.is_empty() {
            return Ok(());
        }
        let set = uids
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let tag = self.next_tag();
        self.ch
            .write_line(&format!("{} UID FETCH {} {}", tag, set, items))?;
        let mut current: Option<FetchedMessage> = None;
        loop {
            let line = self.ch.read_line()?;
            if let Some(rest) = line.strip_prefix(&tag) {
                if rest.is_empty() || rest.starts_with(' ') {
                    let rest = rest.trim();
                    let status = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_uppercase();
                    if status == "OK" {
                        return Ok(());
                    }
                    return Err(ProtoError::Protocol(format!(
                        "IMAP {}: {}",
                        status,
                        rest.split_once(' ').map(|x| x.1).unwrap_or("")
                    )));
                }
            }
            if let Some(meta) = Self::parse_fetch_meta(&line) {
                current = Some(meta);
            }
            if let Some(n) = literal_len(&line) {
                let meta = current.clone().unwrap_or_default();
                let mut lr = LiteralReader {
                    ch: &mut self.ch,
                    remaining: n,
                };
                let res = on_literal(&meta, &mut lr);
                // Drain any bytes the callback did not consume.
                let mut sink = [0u8; 8192];
                while lr.remaining > 0 {
                    match std::io::Read::read(&mut lr, &mut sink) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) => return Err(ProtoError::Io(e)),
                    }
                }
                res?;
            }
        }
    }

    /// UID COPY `uids` to `folder`. Returns the destination
    /// (UIDVALIDITY, UID) pair from a UIDPLUS `COPYUID` response
    /// code when the server sends one (single-UID copies report
    /// the new UID directly).
    pub fn uid_copy(&mut self, uids: &[u32], folder: &str) -> ProtoResult<Option<(u32, u32)>> {
        let resp = self.command(&format!(
            "UID COPY {} {}",
            uid_set_str(uids),
            quote_imap(folder)
        ))?;
        resp.check()?;
        Ok(copyuid(&resp))
    }

    /// UID MOVE `uids` to `folder` (RFC 6851; requires the MOVE
    /// capability). Returns the COPYUID pair like [`Self::uid_copy`].
    pub fn uid_move(&mut self, uids: &[u32], folder: &str) -> ProtoResult<Option<(u32, u32)>> {
        let resp = self.command(&format!(
            "UID MOVE {} {}",
            uid_set_str(uids),
            quote_imap(folder)
        ))?;
        resp.check()?;
        Ok(copyuid(&resp))
    }

    /// UID EXPUNGE `uids` (RFC 4315 UIDPLUS): permanently remove
    /// only these UIDs, unlike plain EXPUNGE which removes every
    /// \Deleted message in the selected folder.
    pub fn uid_expunge(&mut self, uids: &[u32]) -> ProtoResult<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.command(&format!("UID EXPUNGE {}", uid_set_str(uids)))?
            .check()
    }

    /// CREATE a mailbox.
    pub fn create_folder(&mut self, folder: &str) -> ProtoResult<()> {
        self.command(&format!("CREATE {}", quote_imap(folder)))?
            .check()
    }

    /// DELETE a mailbox and all its messages.
    pub fn delete_folder(&mut self, folder: &str) -> ProtoResult<()> {
        self.command(&format!("DELETE {}", quote_imap(folder)))?
            .check()
    }

    /// APPEND `raw` to `folder`. Returns the (UIDVALIDITY, UID)
    /// pair from a UIDPLUS `APPENDUID` response code when sent.
    pub fn append(
        &mut self,
        folder: &str,
        raw: &[u8],
        flags: Flags,
    ) -> ProtoResult<Option<(u32, u32)>> {
        let tag = self.next_tag();
        let fl = flags.to_imap();
        let flag_part = if fl.is_empty() {
            String::new()
        } else {
            format!(" ({})", fl.join(" "))
        };
        self.ch.write_line(&format!(
            "{} APPEND {}{} {{{}}}",
            tag,
            quote_imap(folder),
            flag_part,
            raw.len()
        ))?;
        let cont = self.ch.read_line()?;
        if !cont.starts_with('+')
            && !cont.starts_with(&tag)
            && (cont.contains("NO") || cont.contains("BAD"))
        {
            return Err(ProtoError::Protocol(format!("APPEND rejected: {}", cont)));
        }
        if cont.starts_with(&tag) {
            // Server answered tagged immediately (literal not expected).
            let status = cont[tag.len()..].split_whitespace().next().unwrap_or("");
            if status.eq_ignore_ascii_case("OK") {
                return Ok(parse_tagged_uid_pair(&cont, "APPENDUID"));
            }
            return Err(ProtoError::Protocol(format!("APPEND failed: {}", cont)));
        }
        self.ch.write_all(raw)?;
        self.ch.write_all(b"\r\n")?;
        let resp = self.read_response(&tag)?;
        resp.check()?;
        Ok(parse_tagged_uid_pair(&resp.tagged_text, "APPENDUID"))
    }

    pub fn expunge(&mut self) -> ProtoResult<()> {
        self.command("EXPUNGE")?.check()
    }

    pub fn logout(&mut self) -> ProtoResult<()> {
        let tag = self.next_tag();
        let _ = self.ch.write_line(&format!("{} LOGOUT", tag));
        let _ = self.read_response(&tag);
        Ok(())
    }
}

/// Group UIDs into FETCH batches bounded by total bytes (per
/// `size_of`, e.g. RFC822.SIZE): a batch flushes before it would exceed
/// `max_bytes`, and a message larger than the cap forms a batch alone.
pub fn batches_by_bytes(
    uids: &[u32],
    size_of: impl Fn(u32) -> u64,
    max_bytes: u64,
) -> Vec<Vec<u32>> {
    let mut batches: Vec<Vec<u32>> = Vec::new();
    let mut cur: Vec<u32> = Vec::new();
    let mut cur_bytes: u64 = 0;
    for &u in uids {
        let sz = size_of(u);
        if !cur.is_empty() && cur_bytes.saturating_add(sz) > max_bytes {
            batches.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur.push(u);
        cur_bytes = cur_bytes.saturating_add(sz);
        if cur_bytes >= max_bytes {
            batches.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    batches
}

// ---------------------------------------------------------------- POP3

pub struct Pop3Client {
    ch: Chan,
    pub greeting: String,
}

fn pop_ok(line: &str) -> ProtoResult<()> {
    if line.starts_with("+OK") {
        Ok(())
    } else {
        Err(ProtoError::Protocol(format!("POP3 error: {}", line)))
    }
}

impl Pop3Client {
    pub fn new(stream: Box<dyn Io>) -> ProtoResult<Pop3Client> {
        Self::new_with_greeting(stream, None)
    }

    /// Like [`Pop3Client::new`] but with the greeting line already read.
    pub(crate) fn new_with_greeting(
        stream: Box<dyn Io>,
        greeting: Option<String>,
    ) -> ProtoResult<Pop3Client> {
        let mut ch = Chan::new(stream);
        let greeting = match greeting {
            Some(g) => g,
            None => ch.read_line()?,
        };
        if !greeting.starts_with('+') {
            return Err(ProtoError::Protocol(format!(
                "bad POP3 greeting: {}",
                greeting
            )));
        }
        Ok(Pop3Client { ch, greeting })
    }

    fn cmd(&mut self, c: &str) -> ProtoResult<String> {
        self.ch.write_line(c)?;
        let line = self.ch.read_line()?;
        pop_ok(&line)?;
        Ok(line)
    }

    fn multiline(&mut self) -> ProtoResult<Vec<String>> {
        let mut out = Vec::new();
        loop {
            let line = self.ch.read_line()?;
            if line == "." {
                break;
            }
            out.push(
                line.strip_prefix('.')
                    .map(|s| s.to_string())
                    .unwrap_or(line),
            );
        }
        Ok(out)
    }

    /// Multiline response appended directly into one byte buffer
    /// (dot-unstuffing per line) — no intermediate `Vec<String>`.
    fn multiline_bytes(&mut self) -> ProtoResult<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let line = self.ch.read_line()?;
            if line == "." {
                break;
            }
            let body = line.strip_prefix('.').unwrap_or(&line);
            out.extend_from_slice(body.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Ok(out)
    }

    pub fn login(&mut self, user: &str, pass: &str) -> ProtoResult<()> {
        self.cmd(&format!("USER {}", user)).map_err(|e| match e {
            ProtoError::Protocol(m) => ProtoError::Auth(m),
            other => other,
        })?;
        self.cmd(&format!("PASS {}", pass)).map_err(|e| match e {
            ProtoError::Protocol(m) => ProtoError::Auth(m),
            other => other,
        })?;
        Ok(())
    }

    /// AUTH XOAUTH2 with a bearer token (Gmail POP3).
    pub fn auth_xoauth2(&mut self, user: &str, token: &str) -> ProtoResult<()> {
        let b64 = b64_encode(oauth::xoauth2_sasl(user, token).as_bytes());
        self.ch.write_line(&format!("AUTH XOAUTH2 {}", b64))?;
        let line = self.ch.read_line()?;
        if line.starts_with('+') {
            self.ch.write_line(&b64)?;
            let line = self.ch.read_line()?;
            return pop_ok(&line).map_err(|e| match e {
                ProtoError::Protocol(m) => ProtoError::Auth(m),
                other => other,
            });
        }
        pop_ok(&line).map_err(|e| match e {
            ProtoError::Protocol(m) => ProtoError::Auth(m),
            other => other,
        })
    }

    pub fn list(&mut self) -> ProtoResult<Vec<(u32, u64)>> {
        self.cmd("LIST")?;
        let mut out = Vec::new();
        for line in self.multiline()? {
            let mut it = line.split_whitespace();
            if let (Some(id), Some(size)) = (it.next(), it.next()) {
                if let (Ok(id), Ok(size)) = (id.parse::<u32>(), size.parse::<u64>()) {
                    out.push((id, size));
                }
            }
        }
        Ok(out)
    }

    pub fn uidl(&mut self) -> ProtoResult<Vec<(u32, String)>> {
        self.cmd("UIDL")?;
        let mut out = Vec::new();
        for line in self.multiline()? {
            let mut it = line.split_whitespace();
            if let (Some(id), Some(uid)) = (it.next(), it.next()) {
                if let Ok(id) = id.parse::<u32>() {
                    out.push((id, uid.to_string()));
                }
            }
        }
        Ok(out)
    }

    pub fn retr(&mut self, msg: u32) -> ProtoResult<Vec<u8>> {
        self.cmd(&format!("RETR {}", msg))?;
        self.multiline_bytes()
    }

    pub fn top(&mut self, msg: u32, lines: u32) -> ProtoResult<Vec<u8>> {
        self.cmd(&format!("TOP {} {}", msg, lines))?;
        self.multiline_bytes()
    }

    pub fn dele(&mut self, msg: u32) -> ProtoResult<()> {
        self.cmd(&format!("DELE {}", msg))?;
        Ok(())
    }

    pub fn quit(&mut self) -> ProtoResult<()> {
        self.cmd("QUIT")?;
        Ok(())
    }
}

// ---------------------------------------------------------------- SMTP

#[derive(Clone, Debug)]
pub struct SmtpReply {
    pub code: u32,
    pub lines: Vec<String>,
}

impl SmtpReply {
    pub fn text(&self) -> String {
        self.lines.join(" ")
    }
    pub fn check(&self, expect: &[u32]) -> ProtoResult<()> {
        if expect.contains(&self.code) {
            Ok(())
        } else {
            Err(ProtoError::Protocol(format!(
                "SMTP {}: {}",
                self.code,
                self.text()
            )))
        }
    }
}

pub struct SmtpClient {
    ch: Chan,
    pub greeting: SmtpReply,
    pub extensions: HashMap<String, String>,
}

fn parse_smtp_reply_lines(lines: &[String]) -> ProtoResult<SmtpReply> {
    let first = lines
        .first()
        .ok_or_else(|| ProtoError::Protocol("empty SMTP greeting".into()))?;
    if first.len() < 3 || !first[..3].chars().all(|c| c.is_ascii_digit()) {
        return Err(ProtoError::Protocol(format!("bad SMTP reply: {first:?}")));
    }
    let code: u32 = first[..3].parse().unwrap();
    let lines = lines
        .iter()
        .map(|l| l[4.min(l.len())..].to_string())
        .collect();
    Ok(SmtpReply { code, lines })
}

impl SmtpClient {
    pub fn new(stream: Box<dyn Io>) -> ProtoResult<SmtpClient> {
        Self::new_with_greeting(stream, None)
    }

    /// Like [`SmtpClient::new`] but with the greeting lines already read
    /// (raw reply lines including the 220 code).
    pub(crate) fn new_with_greeting(
        stream: Box<dyn Io>,
        greeting_lines: Option<Vec<String>>,
    ) -> ProtoResult<SmtpClient> {
        let mut ch = Chan::new(stream);
        let mut c = SmtpClient {
            ch: Chan::new(Box::new(io::empty())),
            greeting: SmtpReply {
                code: 0,
                lines: vec![],
            },
            extensions: HashMap::new(),
        };
        std::mem::swap(&mut c.ch, &mut ch);
        let greeting = match greeting_lines {
            Some(lines) => parse_smtp_reply_lines(&lines)?,
            None => c.read_reply()?,
        };
        greeting.check(&[220])?;
        c.greeting = greeting;
        Ok(c)
    }

    fn read_reply(&mut self) -> ProtoResult<SmtpReply> {
        let mut lines = Vec::new();
        loop {
            let line = self.ch.read_line()?;
            if line.len() < 3 || !line[..3].chars().all(|c| c.is_ascii_digit()) {
                return Err(ProtoError::Protocol(format!("bad SMTP reply: {:?}", line)));
            }
            let code: u32 = line[..3].parse().unwrap();
            lines.push(line[4.min(line.len())..].to_string());
            if line.len() < 4 || line.as_bytes().get(3) == Some(&b' ') {
                return Ok(SmtpReply { code, lines });
            }
        }
    }

    fn cmd(&mut self, c: &str) -> ProtoResult<SmtpReply> {
        self.ch.write_line(c)?;
        self.read_reply()
    }

    pub fn ehlo(&mut self, domain: &str) -> ProtoResult<HashMap<String, String>> {
        let reply = self.cmd(&format!("EHLO {}", domain))?;
        reply.check(&[250])?;
        let mut ext = HashMap::new();
        for (i, line) in reply.lines.iter().enumerate() {
            if i == 0 {
                continue;
            } // server domain line
            let mut it = line.splitn(2, [' ', '=']);
            if let Some(k) = it.next() {
                let rest = line[k.len()..].trim_start_matches([' ', '=']).to_string();
                ext.insert(k.to_ascii_uppercase(), rest);
            }
        }
        self.extensions = ext.clone();
        Ok(ext)
    }

    pub(crate) fn auth_plain(&mut self, user: &str, pass: &str) -> ProtoResult<()> {
        let mut cred = Vec::with_capacity(user.len() + pass.len() + 2);
        cred.push(0);
        cred.extend_from_slice(user.as_bytes());
        cred.push(0);
        cred.extend_from_slice(pass.as_bytes());
        let reply = self.cmd(&format!("AUTH PLAIN {}", b64_encode(&cred)))?;
        if reply.code == 235 {
            Ok(())
        } else {
            Err(ProtoError::Auth(format!(
                "AUTH PLAIN {}: {}",
                reply.code,
                reply.text()
            )))
        }
    }

    pub fn auth_login(&mut self, user: &str, pass: &str) -> ProtoResult<()> {
        let r = self.cmd("AUTH LOGIN")?;
        if r.code != 334 {
            return Err(ProtoError::Auth(format!("AUTH LOGIN {}", r.text())));
        }
        let r = self.cmd(&b64_encode(user.as_bytes()))?;
        if r.code != 334 {
            return Err(ProtoError::Auth(format!("AUTH LOGIN user {}", r.text())));
        }
        let r = self.cmd(&b64_encode(pass.as_bytes()))?;
        if r.code == 235 {
            Ok(())
        } else {
            Err(ProtoError::Auth(format!("AUTH LOGIN pass {}", r.text())))
        }
    }

    /// AUTH XOAUTH2 with a bearer token (Gmail SMTP).
    pub fn auth_xoauth2(&mut self, user: &str, token: &str) -> ProtoResult<()> {
        let b64 = b64_encode(oauth::xoauth2_sasl(user, token).as_bytes());
        let r = self.cmd(&format!("AUTH XOAUTH2 {}", b64))?;
        if r.code == 235 {
            return Ok(());
        }
        if r.code == 334 {
            let r = self.cmd(&b64)?;
            if r.code == 235 {
                return Ok(());
            }
            return Err(ProtoError::Auth(format!(
                "AUTH XOAUTH2 {}: {}",
                r.code,
                r.text()
            )));
        }
        Err(ProtoError::Auth(format!(
            "AUTH XOAUTH2 {}: {}",
            r.code,
            r.text()
        )))
    }

    /// Pick PLAIN if advertised, else LOGIN.
    pub fn auth(&mut self, user: &str, pass: &str) -> ProtoResult<()> {
        let mechs = self
            .extensions
            .get("AUTH")
            .cloned()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if mechs.contains("PLAIN") {
            self.auth_plain(user, pass)
        } else if mechs.contains("LOGIN") {
            self.auth_login(user, pass)
        } else if mechs.is_empty() {
            // Server didn't advertise (or EHLO not called): try PLAIN.
            self.auth_plain(user, pass)
        } else {
            Err(ProtoError::Protocol(format!(
                "no supported AUTH mechanism among {:?}",
                mechs
            )))
        }
    }

    pub fn mail_from(&mut self, addr: &str) -> ProtoResult<()> {
        self.cmd(&format!("MAIL FROM:<{}>", addr))?.check(&[250])
    }
    pub fn rcpt_to(&mut self, addr: &str) -> ProtoResult<()> {
        self.cmd(&format!("RCPT TO:<{}>", addr))?.check(&[250, 251])
    }

    /// Send DATA with dot-stuffing; raw must be full RFC 5322 bytes.
    pub fn data(&mut self, raw: &[u8]) -> ProtoResult<String> {
        self.cmd("DATA")?.check(&[354])?;
        let text = String::from_utf8_lossy(raw);
        let mut payload = String::new();
        for line in text.lines() {
            if line.starts_with('.') {
                payload.push('.');
            }
            payload.push_str(line);
            payload.push_str("\r\n");
        }
        payload.push_str(".\r\n");
        self.ch.write_all(payload.as_bytes())?;
        let reply = self.read_reply()?;
        reply.check(&[250])?;
        Ok(reply.text())
    }

    pub fn quit(&mut self) -> ProtoResult<()> {
        let r = self.cmd("QUIT");
        match r {
            Ok(reply) => reply.check(&[221]),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uidplus_codes_take_the_new_uid() {
        // RFC 4315: COPYUID <uidvalidity> <source> <destination>.
        assert_eq!(
            parse_tagged_uid_pair("OK [COPYUID 2 830 10] (Success)", "COPYUID"),
            Some((2, 10))
        );
        assert_eq!(
            parse_tagged_uid_pair("OK [COPYUID 38505 304,319:320 3956:3958] Done", "COPYUID"),
            Some((38505, 3956))
        );
        assert_eq!(
            parse_tagged_uid_pair("OK [COPYUID 2 830] bad", "COPYUID"),
            None
        );
        assert_eq!(
            parse_tagged_uid_pair("OK [APPENDUID 38505 3955] APPEND completed", "APPENDUID"),
            Some((38505, 3955))
        );
        // RFC 6851 UID MOVE (Gmail): COPYUID on an untagged OK line.
        let resp = ImapResponse {
            lines: vec![
                "* OK [COPYUID 2 832 12] (Success)".into(),
                "* 5 EXPUNGE".into(),
            ],
            literals: vec![],
            tagged_status: Some("OK".into()),
            tagged_text: "OK Success".into(),
        };
        assert_eq!(copyuid(&resp), Some((2, 12)));
    }

    #[test]
    fn internal_dates() {
        assert_eq!(
            parse_internal_date("17-Jul-1996 02:44:25 -0700"),
            Some(837596665)
        );
        assert_eq!(
            parse_internal_date("\"01-Jan-1970 00:00:00 +0000\""),
            Some(0)
        );
    }

    #[test]
    fn batches_by_bytes_caps_and_isolates_large() {
        let sizes = [10u32, 1, 2, 3, 100, 4];
        let size_of = |u: u32| sizes[(u - 1) as usize] as u64;
        let b = batches_by_bytes(&[1, 2, 3, 4, 5, 6], size_of, 6);
        assert_eq!(b, vec![vec![1], vec![2, 3, 4], vec![5], vec![6]]);
        assert!(batches_by_bytes(&[], size_of, 6).is_empty());
    }

    #[test]
    fn imap_quoting() {
        assert_eq!(quote_imap("INBOX"), "\"INBOX\"");
        assert_eq!(
            quoted_strings("* LIST (\\HasNoChildren) \"/\" \"INBOX\""),
            vec!["/".to_string(), "INBOX".to_string()]
        );
    }

    // ------------------------------------------------------------ STARTTLS

    fn test_tls_configs() -> (
        std::sync::Arc<rustls::ServerConfig>,
        std::sync::Arc<rustls::ClientConfig>,
    ) {
        use rustls::pki_types::pem::PemObject as _;
        let provider = rustls_provider();
        let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der =
            rustls::pki_types::CertificateDer::from_pem_slice(certified.cert.pem().as_bytes())
                .unwrap();
        let key_der = rustls::pki_types::PrivateKeyDer::from_pem_slice(
            certified.key_pair.serialize_pem().as_bytes(),
        )
        .unwrap();
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (std::sync::Arc::new(server), std::sync::Arc::new(client))
    }

    fn starttls_cfg(port: u16) -> ServerConfig {
        ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::StartTls,
            username: "user".into(),
            password_env: None,
            password_keychain: None,
            oauth: None,
        }
    }

    fn tls_read_line<S: Read>(s: &mut S) -> String {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while s.read(&mut b).unwrap() > 0 {
            line.push(b[0]);
            if b[0] == b'\n' {
                break;
            }
        }
        String::from_utf8_lossy(&line).trim_end().to_string()
    }

    #[test]
    fn imap_starttls_upgrade_then_login() {
        use std::io::BufRead as _;
        let (server_cfg, client_cfg) = test_tls_configs();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = io::BufReader::new(stream);
            w.write_all(b"* OK IMAP ready\r\n").unwrap();
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert!(line.contains("CAPABILITY"), "{line}");
            w.write_all(b"* CAPABILITY IMAP4rev1 STARTTLS\r\nrst0 OK Capability completed\r\n")
                .unwrap();
            line.clear();
            r.read_line(&mut line).unwrap();
            assert!(line.contains("STARTTLS"), "{line}");
            w.write_all(b"rst1 OK Begin TLS\r\n").unwrap();
            w.flush().unwrap();
            let mut tls = rustls::StreamOwned::new(
                rustls::ServerConnection::new(server_cfg.clone()).unwrap(),
                r.into_inner(),
            );
            let login = tls_read_line(&mut tls);
            assert!(login.contains("LOGIN"), "post-TLS line: {login}");
            let tag = login
                .split_whitespace()
                .next()
                .unwrap_or("a0001")
                .to_string();
            tls.write_all(format!("{tag} OK LOGIN ok\r\n").as_bytes())
                .unwrap();
            let logout = tls_read_line(&mut tls);
            assert!(logout.contains("LOGOUT"), "{logout}");
            tls.write_all(b"* BYE closing\r\n").unwrap();
            tls.write_all(format!("{tag} OK LOGOUT ok\r\n").as_bytes())
                .unwrap();
            tls.flush().unwrap();
        });
        let (stream, greeting) =
            connect_stream_tls(&starttls_cfg(port), ProtoKind::Imap, Some(client_cfg)).unwrap();
        let mut c =
            ImapClient::new_with_greeting(stream, greeting.and_then(|g| g.into_iter().next()))
                .unwrap();
        assert!(c.greeting.contains("IMAP ready"));
        c.login("user", "pass").unwrap();
        c.logout().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn pop3_starttls_upgrade_then_login() {
        use std::io::BufRead as _;
        let (server_cfg, client_cfg) = test_tls_configs();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = io::BufReader::new(stream);
            w.write_all(b"+OK POP3 ready\r\n").unwrap();
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert!(line.contains("STLS"), "{line}");
            w.write_all(b"+OK Begin TLS\r\n").unwrap();
            w.flush().unwrap();
            let mut tls = rustls::StreamOwned::new(
                rustls::ServerConnection::new(server_cfg.clone()).unwrap(),
                r.into_inner(),
            );
            for expect in ["USER", "PASS"] {
                let got = tls_read_line(&mut tls);
                assert!(got.contains(expect), "{got}");
                tls.write_all(b"+OK\r\n").unwrap();
            }
            let quit = tls_read_line(&mut tls);
            assert!(quit.contains("QUIT"), "{quit}");
            tls.write_all(b"+OK bye\r\n").unwrap();
            tls.flush().unwrap();
        });
        let (stream, greeting) =
            connect_stream_tls(&starttls_cfg(port), ProtoKind::Pop3, Some(client_cfg)).unwrap();
        let mut c =
            Pop3Client::new_with_greeting(stream, greeting.and_then(|g| g.into_iter().next()))
                .unwrap();
        c.login("user", "pass").unwrap();
        c.quit().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn smtp_starttls_handshake_dialogue_and_refusal() {
        use std::io::BufRead as _;
        // Happy path: EHLO advertises STARTTLS, upgrade accepted.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = seen.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = io::BufReader::new(stream);
            w.write_all(b"220 mock ESMTP\r\n").unwrap();
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            seen_srv.lock().unwrap().push(line.trim().to_string());
            w.write_all(b"250-Hello\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n")
                .unwrap();
            line.clear();
            r.read_line(&mut line).unwrap();
            seen_srv.lock().unwrap().push(line.trim().to_string());
            w.write_all(b"220 Ready to start TLS\r\n").unwrap();
        });
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut hs = HsStream {
            reader: io::BufReader::new(tcp.try_clone().unwrap()),
            writer: tcp,
        };
        let greeting = starttls_handshake(&mut hs, ProtoKind::Smtp).unwrap();
        assert_eq!(greeting, vec!["220 mock ESMTP"]);
        server.join().unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("EHLO"), "{seen:?}");
        assert_eq!(seen[1], "STARTTLS");
        drop(seen);

        // Refusal path: EHLO without STARTTLS must error, not downgrade.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = io::BufReader::new(stream);
            w.write_all(b"220 mock ESMTP\r\n").unwrap();
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            w.write_all(b"250 mock\r\n").unwrap();
            let _ = r.read_line(&mut line);
        });
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut hs = HsStream {
            reader: io::BufReader::new(tcp.try_clone().unwrap()),
            writer: tcp,
        };
        let err = starttls_handshake(&mut hs, ProtoKind::Smtp).unwrap_err();
        assert!(err.to_string().contains("does not advertise"), "{err}");
        drop(hs);
        server.join().unwrap();
    }
}
