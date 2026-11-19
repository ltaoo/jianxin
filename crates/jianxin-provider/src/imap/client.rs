use jianxin_config::TlsMode;
use jianxin_domain::{MailError, MailErrorCode, Result};
use imap::types::{Flag, NameAttribute};
use std::net::TcpStream;
use std::time::Duration;
use std::io::{Read, Write};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::collections::VecDeque;

use crate::auth::{xoauth2_payload, AuthProvider, AuthSecret};
use crate::imap::stream::{starttls, wrap_tls, MaybeTlsStream};

/// Where to reach an IMAP server.
#[derive(Debug, Clone)]
pub struct ImapEndpoint {
    pub host: String,
    pub port: u16,
    pub tls: TlsMode,
    pub timeout: Duration,
}

impl ImapEndpoint {
    pub fn new(host: &str, port: u16, tls: TlsMode, timeout: Duration) -> Self {
        Self {
            host: host.to_string(),
            port,
            tls,
            timeout,
        }
    }
}

/// A folder as reported by `LIST`, before domain mapping.
#[derive(Debug, Clone)]
pub struct RawFolder {
    pub name: String,
    /// Space-joined IMAP attributes, e.g. `\HasNoChildren \Sent`.
    pub attributes: String,
    pub delimiter: Option<String>,
}

/// A fetched message, still in its raw RFC 822 form.
#[derive(Debug, Clone)]
pub struct RawMessage {
    pub uid: u32,
    pub flags: Vec<String>,
    pub size: u64,
    pub received_at: Option<i64>,
    pub raw: Vec<u8>,
}

/// `SELECT` response values that matter for syncing.
#[derive(Debug, Clone, Copy, Default)]
pub struct MailboxStatus {
    pub uid_validity: Option<u32>,
    pub uid_next: Option<u32>,
    pub exists: u32,
    pub unseen: Option<u32>,
}

/// A live IMAP session.
///
/// One instance per operation — connections are cheap to open and this keeps
/// everything stateless (and therefore trivially shareable across threads).
/// Drop closes the socket without LOGOUT: after a failed command, a delayed
/// response would trip imap 2.4's tag assertion while waiting for LOGOUT.
pub struct ImapClient {
    session: imap::Session<IdentityStream>,
    capabilities: imap::types::ZeroCopy<imap::types::Capabilities>,
}

// imap-proto 0.10 cannot parse untagged ID responses. Discard only those
// informational lines during ID; the library still validates the tagged OK.
struct IdentityStream {
    inner: MaybeTlsStream,
    identifying: Arc<AtomicBool>,
    pending: VecDeque<u8>,
}

impl Read for IdentityStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() { return Ok(0); }
        if self.pending.is_empty() && !self.identifying.load(Ordering::Relaxed) {
            return self.inner.read(buf);
        }
        while self.pending.is_empty() {
            let mut line = Vec::new();
            let mut byte = [0];
            loop {
                if self.inner.read(&mut byte)? == 0 { break; }
                line.push(byte[0]);
                if byte[0] == b'\n' { break; }
                if line.len() > 65536 {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "IMAP ID response too long"));
                }
            }
            if line.is_empty() { return Ok(0); }
            if line.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"* ID ")) { continue; }
            self.pending.extend(line);
        }
        let count = buf.len().min(self.pending.len());
        for slot in &mut buf[..count] { *slot = self.pending.pop_front().unwrap(); }
        Ok(count)
    }
}

impl Write for IdentityStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.inner.write(buf) }
    fn flush(&mut self) -> std::io::Result<()> { self.inner.flush() }
}

/// XOAUTH2 SASL mechanism for `AUTHENTICATE`.
struct Xoauth2 {
    payload: String,
}

impl imap::Authenticator for Xoauth2 {
    type Response = String;

    fn process(&self, _challenge: &[u8]) -> String {
        self.payload.clone()
    }
}

impl ImapClient {
    pub fn connect(endpoint: &ImapEndpoint, auth: &dyn AuthProvider) -> Result<Self> {
        let addr = (endpoint.host.as_str(), endpoint.port);
        let tcp = TcpStream::connect(&addr).map_err(|e| {
            MailError::new(
                MailErrorCode::NetworkUnavailable,
                format!("cannot connect to {}:{}: {e}", endpoint.host, endpoint.port),
            )
        })?;
        tcp.set_read_timeout(Some(endpoint.timeout)).ok();
        tcp.set_write_timeout(Some(endpoint.timeout)).ok();

        let (stream, greeting_consumed) = match endpoint.tls {
            TlsMode::Tls => (wrap_tls(tcp, &endpoint.host)?, false),
            TlsMode::StartTls => (starttls(tcp, &endpoint.host)?, true),
            TlsMode::None => (MaybeTlsStream::Plain(tcp), false),
        };

        let identifying = Arc::new(AtomicBool::new(false));
        let mut client = imap::Client::new(IdentityStream {
            inner: stream, identifying: Arc::clone(&identifying), pending: VecDeque::new(),
        });
        if !greeting_consumed {
            client.read_greeting().map_err(imap_err)?;
        }

        let mut session = match auth.imap_secret()? {
            AuthSecret::Password(password) => client
                .login(auth.username(), password)
                .map_err(|(e, _)| imap_err(e)),
            AuthSecret::OAuth2(token) => {
                let authenticator = Xoauth2 {
                    payload: xoauth2_payload(auth.username(), &token),
                };
                client
                    .authenticate("XOAUTH2", &authenticator)
                    .map_err(|(e, _)| imap_err(e))
            }
        }?;

        // RFC 2971: NetEase requires client identification before SELECT.
        // Never send the extension to servers which do not advertise it.
        let capabilities = session.capabilities().map_err(imap_err)?;
        if capabilities.has_str("ID") {
            identifying.store(true, Ordering::Relaxed);
            let result = session.run_command_and_check_ok(concat!(
                "ID (\"name\" \"jianxin\" \"version\" \"",
                env!("CARGO_PKG_VERSION"),
                "\" \"vendor\" \"jianxin\")"
            ));
            identifying.store(false, Ordering::Relaxed);
            result.map_err(imap_err)?;
        }

        Ok(Self { session, capabilities })
    }

    // --- folders ----------------------------------------------------------

    pub fn list_folders(&mut self) -> Result<Vec<RawFolder>> {
        let names = self.session.list(None, Some("*")).map_err(imap_err)?;
        let mut folders = Vec::with_capacity(names.len());
        for name in names.iter() {
            let attributes = name
                .attributes()
                .iter()
                .map(attribute_name)
                .collect::<Vec<_>>()
                .join(" ");
            folders.push(RawFolder {
                name: name.name().to_string(),
                attributes,
                delimiter: name.delimiter().map(|d| d.to_string()),
            });
        }
        Ok(folders)
    }

    /// `SELECT` a folder and report its sync-relevant state.
    pub fn select(&mut self, folder: &str) -> Result<MailboxStatus> {
        let mailbox = self.session.select(folder).map_err(imap_err)?;
        Ok(MailboxStatus {
            uid_validity: mailbox.uid_validity,
            uid_next: mailbox.uid_next,
            exists: mailbox.exists,
            unseen: mailbox.unseen,
        })
    }

    // --- reading ----------------------------------------------------------

    /// Whether the server advertises the given capability atom, e.g.
    /// `THREAD=REFERENCES` (RFC 5256) or `X-GM-EXT-1` (Gmail extensions).
    /// Servers see an unknown atom as a missing one, so this is safe to call
    /// speculatively.
    pub fn has_capability(&self, name: &str) -> bool {
        // Reuse the post-login response; swallowing a failed command desynchronizes the session.
        self.capabilities.has_str(name)
    }

    /// `UID SEARCH <criteria>` as a sorted uid list.
    pub fn uid_search(&mut self, criteria: &str) -> Result<Vec<u32>> {
        let uids = self.session.uid_search(criteria).map_err(imap_err)?;
        let mut out: Vec<u32> = uids.into_iter().collect();
        out.sort_unstable();
        Ok(out)
    }

    /// Fetch full bodies for a uid set, e.g. `"1:50"` or `"7,9,12"`.
    ///
    /// `BODY.PEEK[]` is used instead of `RFC822` so that reading a message never
    /// flips `\Seen` as a side effect.
    pub fn fetch_messages(&mut self, uid_set: &str) -> Result<Vec<RawMessage>> {
        if uid_set.is_empty() {
            return Ok(Vec::new());
        }
        let fetch = self
            .session
            .uid_fetch(uid_set, "(FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[])")
            .map_err(imap_err)?;

        let mut out = Vec::new();
        for item in fetch.iter() {
            let uid = item.uid.unwrap_or(0);
            out.push(RawMessage {
                uid,
                flags: item.flags().iter().map(|f| f.to_string()).collect(),
                size: item.size.map(u64::from).unwrap_or(0),
                received_at: item.internal_date().map(|date| date.timestamp()),
                raw: item.body().unwrap_or(&[]).to_vec(),
            });
        }
        out.sort_by_key(|m| m.uid);
        Ok(out)
    }

    /// Flags only — cheap enough to run over an entire folder during sync.
    pub fn fetch_flags(&mut self, uid_set: &str) -> Result<Vec<(u32, Vec<String>)>> {
        if uid_set.is_empty() {
            return Ok(Vec::new());
        }
        let fetch = self.session.uid_fetch(uid_set, "FLAGS").map_err(imap_err)?;
        let mut out = Vec::new();
        for item in fetch.iter() {
            out.push((
                item.uid.unwrap_or(0),
                item.flags().iter().map(|f| f.to_string()).collect(),
            ));
        }
        out.sort_by_key(|(uid, _)| *uid);
        Ok(out)
    }

    // --- mutation ---------------------------------------------------------

    pub fn set_read(&mut self, uid: u32, read: bool) -> Result<()> {
        let flag = if read { "+FLAGS" } else { "-FLAGS" };
        self.session
            .uid_store(uid.to_string(), format!("{flag} (\\Seen)"))
            .map_err(imap_err)?;
        Ok(())
    }

    pub fn set_flagged(&mut self, uid: u32, flagged: bool) -> Result<()> {
        let flag = if flagged { "+FLAGS" } else { "-FLAGS" };
        self.session
            .uid_store(uid.to_string(), format!("{flag} (\\Flagged)"))
            .map_err(imap_err)?;
        Ok(())
    }

    /// Copy to another folder. Used by `move` (see `delete`) and by Drafts.
    pub fn copy(&mut self, uid: u32, destination: &str) -> Result<()> {
        self.session
            .uid_copy(uid.to_string(), destination)
            .map_err(imap_err)?;
        Ok(())
    }

    /// Mark `\Deleted` and expunge.
    pub fn delete(&mut self, uid: u32) -> Result<()> {
        self.session
            .uid_store(uid.to_string(), "+FLAGS (\\Deleted)")
            .map_err(imap_err)?;
        self.session.expunge().map_err(imap_err)?;
        Ok(())
    }

    /// Append a raw message — the IMAP route for creating drafts and for
    /// storing a sent copy when the server has no "append to Sent" via SMTP.
    pub fn append(&mut self, folder: &str, raw: &[u8], seen: bool) -> Result<()> {
        let mut flags: Vec<Flag> = vec![Flag::Draft];
        if seen {
            flags.push(Flag::Seen);
        }
        self.session
            .append_with_flags(folder, raw, &flags)
            .map_err(imap_err)?;
        Ok(())
    }

    pub fn close(&mut self) -> Result<()> {
        self.session.close().map_err(imap_err)
    }
}

fn attribute_name(attribute: &NameAttribute) -> String {
    match attribute {
        NameAttribute::NoInferiors => "\\Noinferiors".to_string(),
        NameAttribute::NoSelect => "\\Noselect".to_string(),
        NameAttribute::Marked => "\\Marked".to_string(),
        NameAttribute::Unmarked => "\\Unmarked".to_string(),
        NameAttribute::Custom(value) => value.to_string(),
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn verify_identity(advertise_id: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            stream.write_all(b"* OK test server\r\n").unwrap();
            let commands = if advertise_id { vec!["LOGIN", "CAPABILITY", "ID", "SELECT"] }
                else { vec!["LOGIN", "CAPABILITY", "SELECT"] };
            for expected in commands {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut fields = line.split_whitespace();
                let tag = fields.next().unwrap();
                assert_eq!(fields.next().unwrap(), expected);
                if expected == "CAPABILITY" {
                    write!(stream, "* CAPABILITY IMAP4rev1{}\r\n", if advertise_id { " ID" } else { "" }).unwrap();
                } else if expected == "ID" {
                    assert!(line.contains("\"name\" \"jianxin\""));
                    assert!(line.contains(env!("CARGO_PKG_VERSION")));
                    stream.write_all(b"* ID (\"name\" \"test server\")\r\n").unwrap();
                } else if expected == "SELECT" {
                    stream.write_all(b"* 1 EXISTS\r\n").unwrap();
                }
                write!(stream, "{tag} OK completed\r\n").unwrap();
            }
            let mut line = String::new();
            assert_eq!(reader.read_line(&mut line).unwrap(), 0);
        });
        let cfg = serde_json::from_value(serde_json::json!({
            "email": "test@example.com", "auth": {"type": "password", "password": "test"}
        })).unwrap();
        let auth = crate::auth::ConfigAuth::from_account(&cfg);
        let endpoint = ImapEndpoint::new("127.0.0.1", port, TlsMode::None, Duration::from_secs(5));
        let mut client = ImapClient::connect(&endpoint, &auth).unwrap();
        assert_eq!(client.has_capability("ID"), advertise_id);
        assert!(client.has_capability("IMAP4rev1"));
        assert!(!client.has_capability("X-GM-EXT-1"));
        assert_eq!(client.has_capability("ID"), advertise_id);
        assert_eq!(client.select("INBOX").unwrap().exists, 1);
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn identifies_when_supported() { verify_identity(true); }

    #[test]
    fn skips_identity_when_unsupported() { verify_identity(false); }

    fn verify_drop_after_failed_command(malformed: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (failed, failure) = std::sync::mpsc::channel();
        let (replied, reply) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            stream.write_all(b"* OK test server\r\n").unwrap();
            for expected in ["LOGIN", "CAPABILITY", "SELECT"] {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut fields = line.split_whitespace();
                let tag = fields.next().unwrap();
                assert_eq!(fields.next().unwrap(), expected);
                if expected == "SELECT" {
                    if malformed {
                        stream.write_all(b"* UNKNOWN response\r\n").unwrap();
                    }
                    failure.recv_timeout(Duration::from_secs(5)).unwrap();
                    write!(stream, "{tag} OK delayed response\r\n").unwrap();
                    replied.send(()).unwrap();
                } else {
                    if expected == "CAPABILITY" {
                        stream.write_all(b"* CAPABILITY IMAP4rev1\r\n").unwrap();
                    }
                    write!(stream, "{tag} OK completed\r\n").unwrap();
                }
            }
            let mut line = String::new();
            // Closing with unread response bytes can reset TCP instead of sending EOF.
            match reader.read_line(&mut line) {
                Ok(count) => assert_eq!(count, 0, "failed session must close without LOGOUT"),
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset),
            }
            assert!(line.is_empty());
        });
        let cfg = serde_json::from_value(serde_json::json!({
            "email": "test@example.com", "auth": {"type": "password", "password": "test"}
        })).unwrap();
        let auth = crate::auth::ConfigAuth::from_account(&cfg);
        let endpoint = ImapEndpoint::new("127.0.0.1", port, TlsMode::None, Duration::from_millis(200));
        let mut client = ImapClient::connect(&endpoint, &auth).unwrap();
        assert!(client.select("INBOX").is_err());
        failed.send(()).unwrap();
        reply.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn drop_after_timeout_does_not_read_the_previous_commands_response() {
        verify_drop_after_failed_command(false);
    }

    #[test]
    fn drop_after_parse_error_does_not_read_the_previous_commands_response() {
        verify_drop_after_failed_command(true);
    }
}

/// Translate an `imap` crate error into the unified error model.
///
/// The UI must never see `Error::No("…")`; a login rejection has to become
/// `AuthenticationFailed` and an unreachable host `NetworkUnavailable`.
pub fn imap_err(err: imap::Error) -> MailError {
    match &err {
        imap::Error::No(text) | imap::Error::Bad(text) => {
            let lower = text.to_ascii_lowercase();
            let code = if lower.contains("authentication")
                || lower.contains("authenticate")
                || lower.contains("invalid credentials")
                || lower.contains("login")
                || lower.contains("log in")
                || lower.contains("password")
                || lower.contains("too many")
            {
                MailErrorCode::AuthenticationFailed
            } else if lower.contains("permission") || lower.contains("denied") {
                MailErrorCode::PermissionDenied
            } else if lower.contains("not found") || lower.contains("doesn't exist") {
                MailErrorCode::FolderNotFound
            } else {
                MailErrorCode::ProviderUnavailable
            };
            MailError::new(code, text.clone())
        }
        imap::Error::Io(io) => MailError::new(
            if io.kind() == std::io::ErrorKind::TimedOut {
                MailErrorCode::Timeout
            } else {
                MailErrorCode::NetworkUnavailable
            },
            format!("imap i/o error: {io}"),
        ),
        imap::Error::ConnectionLost => MailError::new(
            MailErrorCode::NetworkUnavailable,
            "imap connection lost".to_string(),
        ),
        imap::Error::TlsHandshake(_) | imap::Error::Tls(_) => MailError::new(
            MailErrorCode::NetworkUnavailable,
            format!("imap tls error: {err}"),
        ),
        imap::Error::Parse(_) => MailError::new(
            MailErrorCode::ProviderUnavailable,
            format!("cannot parse imap response: {err}"),
        ),
        _ => MailError::new(MailErrorCode::Unknown, format!("imap error: {err}")),
    }
}
