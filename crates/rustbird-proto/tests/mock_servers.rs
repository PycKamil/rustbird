// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Mock IMAP/POP3/SMTP servers exercising the real clients over TCP.

use rustbird_core::Flags;
use rustbird_proto::{ImapClient, Pop3Client, SmtpClient};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

fn spawn<F>(handler: F) -> (u16, thread::JoinHandle<()>)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handler(stream);
    });
    (port, handle)
}

fn serve(stream: TcpStream) -> (TcpStream, BufReader<TcpStream>) {
    let rd = stream.try_clone().unwrap();
    (stream, BufReader::new(rd))
}

// ------------------------------------------------------------------ IMAP

const IMAP_MSG: &[u8] = b"From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: Mock hello\r\n\r\nBody from mock IMAP\r\n";

fn imap_mock(stream: TcpStream, captured: Arc<Mutex<Vec<u8>>>) {
    let (mut w, mut r) = serve(stream);
    w.write_all(b"* OK IMAP4rev1 mock ready\r\n").unwrap();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let line = line.trim_end().to_string();
        let mut parts = line.splitn(2, ' ');
        let tag = parts.next().unwrap_or("a0001").to_string();
        let cmd = parts.next().unwrap_or("").to_string();
        let upper = cmd.to_ascii_uppercase();
        if upper.starts_with("LOGIN") {
            w.write_all(format!("{} OK LOGIN completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.starts_with("CAPABILITY") {
            w.write_all(b"* CAPABILITY IMAP4rev1 UIDPLUS CHILDREN\r\n")
                .unwrap();
            w.write_all(format!("{} OK Capability completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.starts_with("LIST") {
            w.write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren) \"/\" \"Archive\"\r\n").unwrap();
            w.write_all(format!("{} OK LIST completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.starts_with("SELECT") {
            w.write_all(b"* 2 EXISTS\r\n* 1 RECENT\r\n* OK [UIDVALIDITY 4242] UIDs valid\r\n* OK [PERMANENTFLAGS (\\Seen \\Flagged)] flags\r\n").unwrap();
            w.write_all(format!("{} OK [READ-WRITE] SELECT completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.contains("SEARCH") {
            w.write_all(b"* SEARCH 101 102\r\n").unwrap();
            w.write_all(format!("{} OK SEARCH completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.contains("FETCH") {
            // One message with literal body, one metadata-only shape back-to-back
            // is overkill; serve uid 101 with body, 102 newline-only body.
            w.write_all(format!("* 1 FETCH (UID 101 FLAGS (\\Seen \\Flagged $label2) INTERNALDATE \"17-Jul-1996 02:44:25 -0700\" RFC822.SIZE {} BODY.PEEK[] {{{}}}\r\n", IMAP_MSG.len(), IMAP_MSG.len()).as_bytes()).unwrap();
            w.write_all(IMAP_MSG).unwrap();
            w.write_all(b")\r\n").unwrap();
            w.write_all("* 2 FETCH (UID 102 FLAGS () INTERNALDATE \"01-Jan-1970 00:00:00 +0000\" RFC822.SIZE 5 BODY.PEEK[] {5}\r\nhello)\r\n".to_string().as_bytes()).unwrap();
            w.write_all(format!("{} OK FETCH completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.starts_with("APPEND") {
            // Parse trailing {n}
            let n: usize = {
                let open = cmd.rfind('{').unwrap();
                let close = cmd.rfind('}').unwrap();
                cmd[open + 1..close].parse().unwrap()
            };
            w.write_all(b"+ Ready for literal data\r\n").unwrap();
            let mut buf = vec![0u8; n];
            r.read_exact(&mut buf).unwrap();
            *captured.lock().unwrap() = buf;
            let mut crlf = [0u8; 2];
            r.read_exact(&mut crlf).unwrap();
            w.write_all(format!("{} OK [APPENDUID 4242 77] APPEND completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.starts_with("EXPUNGE") {
            w.write_all(format!("{} OK EXPUNGE completed\r\n", tag).as_bytes())
                .unwrap();
        } else if upper.starts_with("LOGOUT") {
            w.write_all(b"* BYE mock closing\r\n").unwrap();
            w.write_all(format!("{} OK LOGOUT completed\r\n", tag).as_bytes())
                .unwrap();
            break;
        } else if upper.starts_with("NOOP") {
            w.write_all(format!("{} OK NOOP completed\r\n", tag).as_bytes())
                .unwrap();
        } else {
            w.write_all(format!("{} BAD unknown command\r\n", tag).as_bytes())
                .unwrap();
        }
        w.flush().unwrap();
    }
}

#[test]
fn imap_round_trip() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap = captured.clone();
    let (port, server) = spawn(move |s| imap_mock(s, cap));
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    assert!(c.greeting.contains("OK"));
    c.login("alice", "secret").unwrap();
    let caps = c.capabilities().unwrap();
    assert!(caps.iter().any(|x| x == "UIDPLUS"), "{:?}", caps);
    let folders = c.list_folders().unwrap();
    assert_eq!(folders, vec!["INBOX".to_string(), "Archive".to_string()]);
    let info = c.select("INBOX").unwrap();
    assert_eq!(info.exists, 2);
    assert_eq!(info.uidvalidity, Some(4242));
    assert!(info.read_write);
    assert_eq!(
        info.permanent_flags,
        Some(vec!["\\Seen".to_string(), "\\Flagged".to_string()])
    );
    // No `\*`: the server keeps no new keywords.
    assert!(!info.allows_keyword("work"));
    assert_eq!(c.search_uids("ALL").unwrap(), vec![101, 102]);
    let fetched = c
        .fetch_uids(
            &[101, 102],
            "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])",
        )
        .unwrap();
    assert_eq!(fetched.len(), 2);
    assert_eq!(fetched[0].uid, Some(101));
    assert!(fetched[0].flags.contains(Flags::SEEN));
    assert!(fetched[0].flags.contains(Flags::FLAGGED));
    assert_eq!(fetched[0].keywords, vec!["$label2".to_string()]);
    assert!(fetched[1].keywords.is_empty());
    assert_eq!(fetched[0].internal_date, Some(837596665));
    assert_eq!(fetched[0].raw.as_deref(), Some(IMAP_MSG));
    assert_eq!(fetched[1].raw.as_deref(), Some(b"hello".as_slice()));
    let raw = b"From: me@example.com\r\nSubject: appended\r\n\r\nhello\r\n";
    assert_eq!(
        c.append("Sent", raw, Flags::SEEN).unwrap(),
        Some((4242, 77))
    );
    assert_eq!(captured.lock().unwrap().as_slice(), raw);
    c.expunge().unwrap();
    c.logout().unwrap();
    server.join().unwrap();
}

#[test]
fn imap_literal_with_crlf_and_binary() {
    // BODY literal containing CRLF pairs and NUL-ish bytes must survive.
    let payload: Vec<u8> = b"line1\r\n\x00\x01binary\r\nend".to_vec();
    let payload_srv = payload.clone();
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("LOGIN") {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            } else if line.contains("FETCH") {
                w.write_all(
                    format!("* 1 FETCH (UID 7 BODY.PEEK[] {{{}}}\r\n", payload_srv.len())
                        .as_bytes(),
                )
                .unwrap();
                w.write_all(&payload_srv).unwrap();
                w.write_all(b")\r\n").unwrap();
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
                break;
            } else {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login("u", "p").unwrap();
    let got = c.fetch_uids(&[7], "BODY.PEEK[]").unwrap();
    assert_eq!(got[0].raw.as_deref(), Some(payload.as_slice()));
    c.logout().unwrap();
    server.join().unwrap();
}

// ------------------------------------------------------------------ POP3

fn pop3_mock(stream: TcpStream, received: Arc<Mutex<Vec<String>>>) {
    let (mut w, mut r) = serve(stream);
    w.write_all(b"+OK mock POP3 ready\r\n").unwrap();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let line = line.trim().to_string();
        received.lock().unwrap().push(line.clone());
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("USER") || upper.starts_with("PASS") {
            w.write_all(b"+OK\r\n").unwrap();
        } else if upper.starts_with("UIDL") {
            w.write_all(b"+OK\r\n1 uid-alpha\r\n2 uid-beta\r\n.\r\n")
                .unwrap();
        } else if upper.starts_with("LIST") {
            w.write_all(b"+OK\r\n1 123\r\n2 198\r\n.\r\n").unwrap();
        } else if upper.starts_with("RETR 1") {
            w.write_all(
                b"+OK\r\nFrom: a@b\r\nSubject: hi\r\n\r\n..dot-stuffed line\r\nbody\r\n.\r\n",
            )
            .unwrap();
        } else if upper.starts_with("RETR") {
            w.write_all(b"+OK\r\nsecond\r\n.\r\n").unwrap();
        } else if upper.starts_with("TOP") {
            w.write_all(b"+OK\r\nFrom: a@b\r\n\r\n.\r\n").unwrap();
        } else if upper.starts_with("DELE") {
            w.write_all(b"+OK deleted\r\n").unwrap();
        } else if upper.starts_with("QUIT") {
            w.write_all(b"+OK bye\r\n").unwrap();
            break;
        } else {
            w.write_all(b"-ERR unknown\r\n").unwrap();
        }
        w.flush().unwrap();
    }
}

#[test]
fn pop3_round_trip() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let rec = received.clone();
    let (port, server) = spawn(move |s| pop3_mock(s, rec));
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = Pop3Client::new(Box::new(stream)).unwrap();
    c.login("alice", "secret").unwrap();
    assert_eq!(
        c.uidl().unwrap(),
        vec![(1, "uid-alpha".into()), (2, "uid-beta".into())]
    );
    assert_eq!(c.list().unwrap(), vec![(1, 123), (2, 198)]);
    let msg = c.retr(1).unwrap();
    let text = String::from_utf8_lossy(&msg);
    assert!(text.contains(".dot-stuffed line"), "unstuffed: {:?}", text);
    let top = c.top(1, 0).unwrap();
    assert!(String::from_utf8_lossy(&top).contains("From: a@b"));
    c.dele(2).unwrap();
    c.quit().unwrap();
    server.join().unwrap();
    let cmds = received.lock().unwrap();
    assert!(cmds.iter().any(|c| c == "USER alice"));
}

// ------------------------------------------------------------------ SMTP

fn smtp_mock(stream: TcpStream, data: Arc<Mutex<Vec<u8>>>, mail_from: Arc<Mutex<Vec<String>>>) {
    let (mut w, mut r) = serve(stream);
    w.write_all(b"220 mock ESMTP ready\r\n").unwrap();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let line = line.trim_end().to_string();
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("EHLO") {
            w.write_all(b"250-mock.example\r\n250 AUTH PLAIN LOGIN\r\n")
                .unwrap();
        } else if upper.starts_with("AUTH PLAIN") {
            w.write_all(b"235 Authentication successful\r\n").unwrap();
        } else if upper.starts_with("AUTH LOGIN") {
            w.write_all(b"334 VXNlcm5hbWU6\r\n").unwrap();
            let mut u = String::new();
            r.read_line(&mut u).unwrap();
            w.write_all(b"334 UGFzc3dvcmQ6\r\n").unwrap();
            let mut p = String::new();
            r.read_line(&mut p).unwrap();
            w.write_all(b"235 ok\r\n").unwrap();
        } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
            mail_from.lock().unwrap().push(line.clone());
            w.write_all(b"250 OK\r\n").unwrap();
        } else if upper.starts_with("DATA") {
            w.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .unwrap();
            let mut buf: Vec<u8> = Vec::new();
            loop {
                let mut l = String::new();
                let n = r.read_line(&mut l).unwrap();
                if n == 0 || l == ".\r\n" || l == ".\n" {
                    break;
                }
                buf.extend_from_slice(l.as_bytes());
            }
            *data.lock().unwrap() = buf;
            w.write_all(b"250 OK queued\r\n").unwrap();
        } else if upper.starts_with("RSET") {
            w.write_all(b"250 OK\r\n").unwrap();
        } else if upper.starts_with("QUIT") {
            w.write_all(b"221 Bye\r\n").unwrap();
            break;
        } else {
            w.write_all(b"502 unimplemented\r\n").unwrap();
        }
        w.flush().unwrap();
    }
}

#[test]
fn smtp_round_trip() {
    let data = Arc::new(Mutex::new(Vec::new()));
    let env = Arc::new(Mutex::new(Vec::new()));
    let (d2, e2) = (data.clone(), env.clone());
    let (port, server) = spawn(move |s| smtp_mock(s, d2, e2));
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = SmtpClient::new(Box::new(stream)).unwrap();
    let ext = c.ehlo("rustbird.local").unwrap();
    assert_eq!(ext.get("AUTH").map(|s| s.as_str()), Some("PLAIN LOGIN"));
    c.auth("alice", "secret").unwrap(); // PLAIN preferred
    c.mail_from("alice@example.com").unwrap();
    c.rcpt_to("bob@example.com").unwrap();
    let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: hi\r\n\r\n.hidden line\r\nbody\r\n";
    let id = c.data(raw).unwrap();
    assert!(id.contains("queued"));
    c.quit().unwrap();
    server.join().unwrap();
    let sent = String::from_utf8_lossy(&data.lock().unwrap()).into_owned();
    assert!(sent.contains("..hidden line"), "dot-stuffed: {:?}", sent);
    assert!(env
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("MAIL FROM:<alice@example.com>")));
}

#[test]
fn smtp_login_flow() {
    let data = Arc::new(Mutex::new(Vec::new()));
    let env = Arc::new(Mutex::new(Vec::new()));
    let (d2, e2) = (data.clone(), env.clone());
    let (port, server) = spawn(move |s| smtp_mock(s, d2, e2));
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = SmtpClient::new(Box::new(stream)).unwrap();
    c.ehlo("rustbird.local").unwrap();
    c.auth_login("bob", "hunter2").unwrap();
    c.quit().unwrap();
    server.join().unwrap();
}

// ------------------------------------------------------------ XOAUTH2

/// base64("user=me@gmail.com\x01auth=Bearer tok123\x01\x01")
const EXPECTED_XOAUTH2_B64: &str = "dXNlcj1tZUBnbWFpbC5jb20BYXV0aD1CZWFyZXIgdG9rMTIzAQE=";

#[test]
fn imap_xoauth2() {
    let seen = Arc::new(Mutex::new(String::new()));
    let seen2 = seen.clone();
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("AUTHENTICATE XOAUTH2") {
                *seen2.lock().unwrap() = line.trim().to_string();
                w.write_all(format!("{} OK AUTHENTICATE completed\r\n", tag).as_bytes())
                    .unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
                break;
            } else {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login_xoauth2("me@gmail.com", "tok123").unwrap();
    c.logout().unwrap();
    server.join().unwrap();
    assert!(
        seen.lock().unwrap().contains(EXPECTED_XOAUTH2_B64),
        "saw: {}",
        seen.lock().unwrap()
    );
}

#[test]
fn pop3_xoauth2_continuation() {
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"+OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let up = line.to_ascii_uppercase();
            if up.starts_with("AUTH XOAUTH2") {
                // Continuation style: ask again, then accept.
                w.write_all(b"+ \r\n").unwrap();
            } else if up.starts_with("QUIT") {
                w.write_all(b"+OK bye\r\n").unwrap();
                break;
            } else {
                w.write_all(b"+OK\r\n").unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = Pop3Client::new(Box::new(stream)).unwrap();
    c.auth_xoauth2("me@gmail.com", "tok123").unwrap();
    c.quit().unwrap();
    server.join().unwrap();
}

#[test]
fn smtp_xoauth2() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"220 mock\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let up = line.to_ascii_uppercase();
            seen2.lock().unwrap().push(line.trim().to_string());
            if up.starts_with("EHLO") {
                w.write_all(b"250-mock\r\n250 AUTH XOAUTH2 PLAIN\r\n")
                    .unwrap();
            } else if up.starts_with("AUTH XOAUTH2") {
                w.write_all(b"235 Authentication successful\r\n").unwrap();
            } else if up.starts_with("QUIT") {
                w.write_all(b"221 Bye\r\n").unwrap();
                break;
            } else {
                w.write_all(b"250 OK\r\n").unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = SmtpClient::new(Box::new(stream)).unwrap();
    c.ehlo("rustbird.local").unwrap();
    c.auth_xoauth2("me@gmail.com", "tok123").unwrap();
    c.quit().unwrap();
    server.join().unwrap();
    let lines = seen.lock().unwrap();
    assert!(
        lines.iter().any(|l| l.contains(EXPECTED_XOAUTH2_B64)),
        "{:?}",
        lines
    );
}

#[test]
fn xoauth2_rejected_smtp() {
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"220 mock\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let up = line.to_ascii_uppercase();
            if up.starts_with("EHLO") {
                w.write_all(b"250-mock\r\n250 AUTH XOAUTH2\r\n").unwrap();
            } else if up.starts_with("AUTH XOAUTH2") {
                w.write_all(b"535 5.7.8 Username and Password not accepted\r\n")
                    .unwrap();
            } else if up.starts_with("QUIT") {
                w.write_all(b"221 Bye\r\n").unwrap();
                break;
            } else {
                w.write_all(b"250 OK\r\n").unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = SmtpClient::new(Box::new(stream)).unwrap();
    c.ehlo("rustbird.local").unwrap();
    assert!(c.auth_xoauth2("me@gmail.com", "bad").is_err());
    let _ = c.quit();
    server.join().unwrap();
}

#[test]
fn imap_xoauth2_untagged_capability_before_ok() {
    // Gmail shape: "* CAPABILITY IMAP4rev1 ..." untagged line arrives
    // before the tagged OK. Must not be treated as a protocol error.
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2] Gmail ready\r\n")
            .unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("AUTHENTICATE XOAUTH2") {
                w.write_all(b"* CAPABILITY IMAP4rev1 AUTH=XOAUTH2 IDLE\r\n")
                    .unwrap();
                w.write_all(
                    format!("{} OK [READ-WRITE] AUTHENTICATE completed\r\n", tag).as_bytes(),
                )
                .unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
                break;
            } else {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login_xoauth2("me@gmail.com", "tok123").unwrap();
    assert!(
        c.capabilities.iter().any(|x| x.contains("AUTH=XOAUTH2")),
        "{:?}",
        c.capabilities
    );
    c.logout().unwrap();
    server.join().unwrap();
}

#[test]
fn imap_xoauth2_error_continuation_then_no() {
    // Gmail rejects bad tokens with: "+ <b64 error json>" then tagged NO.
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("AUTHENTICATE XOAUTH2") {
                w.write_all(b"+ eyJzdGF0dXMiOi...\r\n").unwrap();
                w.write_all(
                    format!("{} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n", tag).as_bytes(),
                )
                .unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
                break;
            } else {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    let err = c
        .login_xoauth2("me@gmail.com", "bad-token")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("AUTHENTICATIONFAILED") || err.contains("Invalid credentials"),
        "{}",
        err
    );
    let _ = c.logout();
    server.join().unwrap();
}

#[test]
fn imap_list_detailed_noselect_gmail_parent() {
    // Gmail lists "[Gmail]" with \Noselect: sync must be able to skip it
    // instead of SELECTing it into a NONEXISTENT error.
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("LIST") {
                w.write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasChildren \\Noselect) \"/\" \"[Gmail]\"\r\n* LIST (\\HasNoChildren) \"/\" \"[Gmail]/Sent Mail\"\r\n").unwrap();
                w.write_all(format!("{} OK LIST done\r\n", tag).as_bytes())
                    .unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
                break;
            } else {
                w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    let detailed = c.list_folders_detailed().unwrap();
    assert_eq!(detailed.len(), 3);
    assert_eq!(detailed[0].0, "INBOX");
    assert!(!detailed[0].1.to_ascii_lowercase().contains("noselect"));
    assert_eq!(detailed[1].0, "[Gmail]");
    assert!(
        detailed[1].1.contains("\\Noselect"),
        "flags={}",
        detailed[1].1
    );
    assert_eq!(detailed[2].0, "[Gmail]/Sent Mail");
    c.logout().unwrap();
    server.join().unwrap();
}

#[test]
fn imap_idle_receives_notifications() {
    let (port, server) = spawn(|stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK IMAP ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("LOGIN") {
                w.write_all(format!("{tag} OK LOGIN ok\r\n").as_bytes())
                    .unwrap();
            } else if line.contains(" IDLE") {
                w.write_all(b"+ idling\r\n").unwrap();
                w.flush().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(150));
                w.write_all(b"* 3 EXISTS\r\n* 1 RECENT\r\n").unwrap();
                let mut done = String::new();
                r.read_line(&mut done).unwrap();
                assert!(done.trim() == "DONE", "{done}");
                w.write_all(format!("{tag} OK IDLE done\r\n").as_bytes())
                    .unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                break;
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login("alice", "secret").unwrap();
    let start = std::time::Instant::now();
    let lines = c.idle(std::time::Duration::from_secs(10)).unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "idle returned promptly on notification"
    );
    assert!(lines.iter().any(|l| l.contains("3 EXISTS")), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("1 RECENT")), "{lines:?}");
    c.logout().unwrap();
    server.join().unwrap();
}

#[test]
fn imap_uid_store_modes() {
    let lines_seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let srv_lines = lines_seen.clone();
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let line = line.trim_end().to_string();
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains(" STORE ") || line.contains(" LOGOUT") {
                srv_lines.lock().unwrap().push(line.clone());
            }
            if line.contains("LOGOUT") {
                w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                break;
            }
            w.write_all(format!("{tag} OK STORE done\r\n").as_bytes())
                .unwrap();
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login("alice", "secret").unwrap();
    c.uid_store(
        &[101, 102],
        rustbird_proto::StoreMode::Add,
        Flags::SEEN | Flags::FLAGGED,
    )
    .unwrap();
    c.uid_store(&[101], rustbird_proto::StoreMode::Remove, Flags::SEEN)
        .unwrap();
    c.uid_store(&[103], rustbird_proto::StoreMode::Replace, Flags::default())
        .unwrap();
    // Empty UID set is a no-op: no command is sent.
    c.uid_store(&[], rustbird_proto::StoreMode::Add, Flags::SEEN)
        .unwrap();
    c.logout().unwrap();
    server.join().unwrap();
    let lines = lines_seen.lock().unwrap();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines[0].contains("UID STORE 101,102 +FLAGS.SILENT (\\Seen \\Flagged)"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains("UID STORE 101 -FLAGS.SILENT (\\Seen)"),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].contains("UID STORE 103 FLAGS.SILENT ()"),
        "{}",
        lines[2]
    );
}

#[test]
fn imap_copy_move_expunge_and_folder_ops() {
    let lines_seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let srv_lines = lines_seen.clone();
    let (port, server) = spawn(move |stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK ready\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let line = line.trim_end().to_string();
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            srv_lines.lock().unwrap().push(line.clone());
            if line.contains("LOGOUT") {
                w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                break;
            } else if line.contains("UID COPY") {
                w.write_all(format!("{tag} OK [COPYUID 555 4 9] COPY done\r\n").as_bytes())
                    .unwrap();
            } else if line.contains("UID MOVE") {
                w.write_all(format!("{tag} OK [COPYUID 555 4 10] MOVE done\r\n").as_bytes())
                    .unwrap();
            } else {
                w.write_all(format!("{tag} OK done\r\n").as_bytes())
                    .unwrap();
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login("alice", "secret").unwrap();
    assert_eq!(c.uid_copy(&[101], "Archive").unwrap(), Some((555, 9)));
    assert_eq!(
        c.uid_move(&[102], "[Gmail]/Trash").unwrap(),
        Some((555, 10))
    );
    c.uid_expunge(&[101]).unwrap();
    c.uid_expunge(&[]).unwrap();
    c.create_folder("Archive").unwrap();
    c.delete_folder("Old").unwrap();
    c.logout().unwrap();
    server.join().unwrap();
    let lines = lines_seen.lock().unwrap();
    assert!(
        lines.iter().any(|l| l.contains("UID COPY 101 \"Archive\"")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("UID MOVE 102 \"[Gmail]/Trash\"")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("UID EXPUNGE 101")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("CREATE \"Archive\"")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("DELETE \"Old\"")),
        "{lines:?}"
    );
    // Empty UID EXPUNGE sends nothing.
    assert_eq!(lines.iter().filter(|l| l.contains("EXPUNGE")).count(), 1);
}

#[test]
fn imap_condstore_and_qresync() {
    let (port, server) = spawn(|stream| {
        let (mut w, mut r) = serve(stream);
        w.write_all(b"* OK [CAPABILITY IMAP4rev1 CONDSTORE QRESYNC IDLE] ready\r\n")
            .unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
            if line.contains("LOGIN") {
                w.write_all(format!("{tag} OK LOGIN ok\r\n").as_bytes())
                    .unwrap();
            } else if line.contains("QRESYNC") {
                assert!(line.contains("4242 102 777"), "{line}");
                w.write_all(b"* 2 EXISTS\r\n* OK [UIDVALIDITY 4242] UIDs\r\n* OK [HIGHESTMODSEQ 800] 800\r\n* VANISHED (UID 103)\r\n* 1 FETCH (UID 101 FLAGS () MODSEQ (800))\r\n").unwrap();
                w.write_all(format!("{tag} OK [READ-WRITE] SELECT done\r\n").as_bytes())
                    .unwrap();
            } else if line.contains("CONDSTORE") {
                w.write_all(b"* 3 EXISTS\r\n* OK [UIDVALIDITY 4242] UIDs\r\n* OK [HIGHESTMODSEQ 777] 777\r\n").unwrap();
                w.write_all(format!("{tag} OK [READ-WRITE] SELECT done\r\n").as_bytes())
                    .unwrap();
            } else if line.contains("FETCH") && line.contains("MODSEQ") {
                w.write_all(b"* 1 FETCH (UID 101 FLAGS (\\Seen) MODSEQ (700))\r\n* 2 FETCH (UID 102 FLAGS () MODSEQ (701))\r\n").unwrap();
                w.write_all(format!("{tag} OK FETCH done\r\n").as_bytes())
                    .unwrap();
            } else if line.contains("LOGOUT") {
                w.write_all(format!("{tag} OK\r\n").as_bytes()).unwrap();
                break;
            }
            w.flush().unwrap();
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut c = ImapClient::new(Box::new(stream)).unwrap();
    c.login("alice", "secret").unwrap();
    let info = c.select_condstore("INBOX").unwrap();
    assert_eq!(info.highest_modseq, Some(777));
    assert_eq!(info.uidvalidity, Some(4242));
    let mods = c.fetch_modseqs(&[101, 102]).unwrap();
    assert_eq!(mods.len(), 2);
    assert_eq!(mods[0].0, 101);
    assert!(mods[0].1.contains(rustbird_core::Flags::SEEN));
    assert_eq!(mods[0].2, 700);
    assert_eq!(mods[1].2, 701);
    let (info, delta) = c.select_qresync("INBOX", 4242, 102, 777).unwrap();
    assert_eq!(info.highest_modseq, Some(800));
    assert_eq!(delta.vanished, vec![103]);
    assert_eq!(delta.changed.len(), 1);
    assert_eq!(delta.changed[0].uid, Some(101));
    assert_eq!(delta.changed[0].modseq, Some(800));
    assert!(!delta.changed[0].flags.contains(rustbird_core::Flags::SEEN));
    c.logout().unwrap();
    server.join().unwrap();
}
