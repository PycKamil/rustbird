// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! End-to-end: drive the real `rustbird` binary against mock SMTP/IMAP
//! servers. init → account → compose(draft+send) → list/read/search/flags
//! → mbox export/import → IMAP sync (idempotent) → address book.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

fn temp_profile(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rustbird-e2e-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn run(profile: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustbird"))
        .arg("--profile")
        .arg(profile)
        .args(args)
        .env("RUSTBIRD_TEST_PW", "hunter2")
        .output()
        .unwrap()
}

fn run_ok(profile: &PathBuf, args: &[&str]) -> String {
    let out = run(profile, args);
    assert!(
        out.status.success(),
        "args {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Like `serve_one` but keeps accepting sequential connections
/// (thread is detached: it never joins, it dies with the process).
fn serve_many<F>(handler: F) -> (u16, thread::JoinHandle<()>)
where
    F: Fn(TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            handler(stream);
        }
    });
    (port, handle)
}

fn serve_one<F>(handler: F) -> (u16, thread::JoinHandle<()>)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        // Accept with a few retries so setup order doesn't matter.
        listener.set_nonblocking(false).unwrap();
        let (stream, _) = listener.accept().unwrap();
        handler(stream);
    });
    (port, handle)
}

const IMAP_MSG: &[u8] = b"From: Carol <carol@example.com>\r\nTo: me@example.com\r\nSubject: Synced from IMAP\r\nDate: Fri, 21 Nov 1997 09:55:06 -0600\r\n\r\nHello via sync\r\n";

fn imap_mock(stream: TcpStream) {
    let rd = stream.try_clone().unwrap();
    let mut w = stream;
    let mut r = BufReader::new(rd);
    w.write_all(b"* OK mock ready\r\n").unwrap();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
        let up = line.to_ascii_uppercase();
        if up.contains("LOGIN") {
            w.write_all(format!("{} OK LOGIN\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("CAPABILITY") {
            w.write_all(format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("LIST") {
            w.write_all(
                format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{} OK\r\n", tag).as_bytes(),
            )
            .unwrap();
        } else if up.contains("SELECT") {
            w.write_all(format!("* 1 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 99] ok\r\n{} OK [READ-WRITE]\r\n", tag).as_bytes()).unwrap();
        } else if up.contains("SEARCH") {
            w.write_all(format!("* SEARCH 555\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("FETCH") {
            w.write_all(
                format!(
                    "* 1 FETCH (UID 555 FLAGS (\\Seen) BODY.PEEK[] {{{}}}\r\n",
                    IMAP_MSG.len()
                )
                .as_bytes(),
            )
            .unwrap();
            w.write_all(IMAP_MSG).unwrap();
            w.write_all(format!(")\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("LOGOUT") {
            w.write_all(format!("* BYE\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
            break;
        } else {
            w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
        }
        w.flush().unwrap();
    }
}

fn smtp_capture_mock() -> (u16, Arc<Mutex<Vec<u8>>>, thread::JoinHandle<()>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap = captured.clone();
    let (port, handle) = serve_one(move |stream| {
        let rd = stream.try_clone().unwrap();
        let mut w = stream;
        let mut r = BufReader::new(rd);
        w.write_all(b"220 mock smtp\r\n").unwrap();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let up = line.trim().to_ascii_uppercase();
            if up.starts_with("EHLO") {
                w.write_all(b"250-mock\r\n250 AUTH PLAIN LOGIN\r\n")
                    .unwrap();
            } else if up.starts_with("AUTH") {
                w.write_all(b"235 ok\r\n").unwrap();
            } else if up.starts_with("MAIL") || up.starts_with("RCPT") {
                w.write_all(b"250 OK\r\n").unwrap();
            } else if up.starts_with("DATA") {
                w.write_all(b"354 go\r\n").unwrap();
                let mut buf = Vec::new();
                loop {
                    let mut l = String::new();
                    let n = r.read_line(&mut l).unwrap();
                    if n == 0 || l == ".\r\n" {
                        break;
                    }
                    buf.extend_from_slice(l.as_bytes());
                }
                *cap.lock().unwrap() = buf;
                w.write_all(b"250 queued\r\n").unwrap();
            } else if up.starts_with("QUIT") {
                w.write_all(b"221 bye\r\n").unwrap();
                break;
            } else {
                w.write_all(b"250 OK\r\n").unwrap();
            }
            w.flush().unwrap();
        }
    });
    // Two sends happen in this test (compose send); handler serves one
    // connection per serve_one call, so callers must not expect reuse.
    (port, captured, handle)
}

#[test]
fn full_cli_journey() {
    let prof = temp_profile("journey");
    let prof2 = temp_profile("journey2");

    // One mock server socket can only be reused if it loops accepts;
    // instead spin a fresh listener per network op and re-add account.
    run_ok(&prof, &["init"]);
    assert!(prof.join("Mail/Inbox.parquet").is_file());

    let (smtp_port, captured, smtp_server) = smtp_capture_mock();
    // Multi-accept: this journey opens several IMAP connections to
    // the same listener (draft APPEND, send APPEND, sync run #1).
    let (imap_port, _imap_server) = serve_many(imap_mock);

    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "me@example.com",
            "--name",
            "Me Myself",
            "--smtp",
            &format!("127.0.0.1:{}", smtp_port),
            "--smtp-user",
            "me",
            "--smtp-security",
            "plain",
            "--imap",
            &format!("127.0.0.1:{}", imap_port),
            "--imap-user",
            "me",
            "--imap-security",
            "plain",
            "--password-env",
            "RUSTBIRD_TEST_PW",
        ],
    );
    // Password must never land in accounts.json (which is encrypted at rest).
    let accounts_bytes =
        rustbird_core::secure::read_profile_bytes(&prof, &prof.join("accounts.json")).unwrap();
    let accounts = String::from_utf8(accounts_bytes).unwrap();
    assert!(!accounts.contains("hunter2"));
    assert!(accounts.contains("RUSTBIRD_TEST_PW"));
    let raw_accounts = std::fs::read(prof.join("accounts.json")).unwrap();
    assert!(!raw_accounts.windows(7).any(|w| w == b"hunter2"));

    // Draft compose + list
    let out = run_ok(
        &prof,
        &[
            "compose",
            "--to",
            "alice@example.com",
            "--subject",
            "Draft hello",
            "--body",
            "draft body text",
            "--draft",
        ],
    );
    assert!(out.contains("Drafts"), "{}", out);
    let drafts = run_ok(&prof, &["--json", "mail", "list", "--folder", "Drafts"]);
    assert!(drafts.contains("Draft hello"), "{}", drafts);

    // Send compose (captured by mock SMTP), stored in Sent.
    let attach = prof.join("note.txt");
    std::fs::write(&attach, b"attachment-bytes").unwrap();
    let out = run_ok(
        &prof,
        &[
            "compose",
            "--to",
            "alice@example.com",
            "--subject",
            "Sent hello",
            "--body",
            "sent body here",
            "--attach",
            attach.to_str().unwrap(),
        ],
    );
    assert!(out.contains("sent"), "{}", out);
    smtp_server.join().unwrap();
    let smtp_data = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();
    assert!(
        smtp_data.contains("Subject: Sent hello"),
        "smtp capture: {}",
        smtp_data
    );
    assert!(smtp_data.contains("alice@example.com"));

    // List / search / read / flags on the Sent message.
    let sent_list = run_ok(&prof, &["--json", "mail", "list", "--folder", "Sent"]);
    let v: serde_json::Value = serde_json::from_str(&sent_list).unwrap();
    let sent_id = v[0]["id"].as_str().unwrap().to_string();
    let hits = run_ok(&prof, &["mail", "search", "subject:sent", "hello"]);
    assert!(hits.contains("Sent hello"), "{}", hits);
    let body = run_ok(&prof, &["mail", "read", &sent_id, "--folder", "Sent"]);
    assert!(body.contains("sent body here"), "{}", body);
    assert!(body.contains("note.txt"), "{}", body);

    run_ok(
        &prof,
        &["mail", "flags", &sent_id, "--folder", "Sent", "--flagged"],
    );
    let after = run_ok(&prof, &["--json", "mail", "list", "--folder", "Sent"]);
    assert!(after.contains("\"flags\""), "{}", after);
    let v2: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert_eq!(
        v2[0]["flags"].as_u64().unwrap() & 4,
        4,
        "FLAGGED bit: {}",
        after
    );

    // Move to Archive, then search-all finds it.
    run_ok(
        &prof,
        &[
            "mail", "move", &sent_id, "--folder", "Sent", "--to", "Archive",
        ],
    );
    let hits = run_ok(&prof, &["mail", "search", "has:attachment"]);
    assert!(hits.contains("Sent hello"), "{}", hits);

    // mbox export from Archive, import into a fresh profile.
    let mbox_path = prof.join("archive.mbox");
    run_ok(
        &prof,
        &[
            "export-mbox",
            "--folder",
            "Archive",
            "--out",
            mbox_path.to_str().unwrap(),
        ],
    );
    run_ok(&prof2, &["init"]);
    run_ok(
        &prof2,
        &[
            "import-mbox",
            mbox_path.to_str().unwrap(),
            "--folder",
            "Inbox",
        ],
    );
    let imported = run_ok(&prof2, &["--json", "mail", "list", "--folder", "Inbox"]);
    assert!(imported.contains("Sent hello"), "imported: {}", imported);

    // IMAP sync (run 1 against the first mock listener).
    let out = run_ok(&prof, &["sync", "--imap"]);
    assert!(out.contains("1 new"), "sync1: {}", out);
    // (_imap_server detached: serve_many loop never ends)
    let inbox = run_ok(&prof, &["--json", "mail", "list", "--folder", "Inbox"]);
    assert!(inbox.contains("Synced from IMAP"), "{}", inbox);

    // Sync again (fresh listener, account re-pointed): no duplicates.
    let (imap_port2, imap_server2) = serve_one(imap_mock);
    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "me@example.com",
            "--name",
            "Me Myself",
            "--id",
            "me",
            "--imap",
            &format!("127.0.0.1:{}", imap_port2),
            "--imap-user",
            "me",
            "--imap-security",
            "plain",
            "--password-env",
            "RUSTBIRD_TEST_PW",
        ],
    );
    let out = run_ok(&prof, &["sync", "--imap"]);
    assert!(out.contains("0 new"), "sync2: {}", out);
    imap_server2.join().unwrap();
    let inbox2 = run_ok(&prof, &["--json", "mail", "list", "--folder", "Inbox"]);
    let v3: serde_json::Value = serde_json::from_str(&inbox2).unwrap();
    assert_eq!(v3.as_array().unwrap().len(), 1);

    // Address book round-trip.
    run_ok(
        &prof,
        &[
            "addressbook",
            "add",
            "--name",
            "Alice A",
            "--email",
            "alice@example.com",
            "--phone",
            "+1 555",
        ],
    );
    let vcf = prof.join("book.vcf");
    run_ok(&prof, &["addressbook", "export", vcf.to_str().unwrap()]);
    assert!(std::fs::read_to_string(&vcf)
        .unwrap()
        .contains("BEGIN:VCARD"));
    run_ok(&prof2, &["addressbook", "import", vcf.to_str().unwrap()]);
    let book = run_ok(&prof2, &["addressbook", "search", "alice"]);
    assert!(book.contains("alice@example.com"), "{}", book);

    // Folder CRUD + delete-to-trash.
    run_ok(&prof, &["folder", "create", "Receipts"]);
    let folders = run_ok(&prof, &["folder", "list"]);
    assert!(folders.contains("Receipts"), "{}", folders);

    let _ = std::fs::remove_dir_all(&prof);
    let _ = std::fs::remove_dir_all(&prof2);
}

const IMAP_MSG_ARCHIVE: &[u8] = b"From: Dave <dave@example.com>\r\nTo: me@example.com\r\nSubject: Archived not inbox\r\n\r\nhello archive\r\n";

fn imap_mock_two_folders(stream: TcpStream) {
    let rd = stream.try_clone().unwrap();
    let mut w = stream;
    let mut r = BufReader::new(rd);
    let mut selected_all_mail = false;
    w.write_all(b"* OK mock ready\r\n").unwrap();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
        let up = line.to_ascii_uppercase();
        if up.contains("LOGIN") {
            w.write_all(format!("{} OK LOGIN\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("CAPABILITY") {
            w.write_all(format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("LIST") {
            w.write_all(format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren) \"/\" \"[Gmail]/All Mail\"\r\n{} OK\r\n", tag).as_bytes()).unwrap();
        } else if up.contains("SELECT") {
            selected_all_mail = up.contains("ALL MAIL");
            w.write_all(format!("* 1 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 99] ok\r\n{} OK [READ-WRITE]\r\n", tag).as_bytes()).unwrap();
        } else if up.contains("SEARCH") {
            w.write_all(format!("* SEARCH 7\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("FETCH") {
            let msg = if selected_all_mail {
                IMAP_MSG_ARCHIVE
            } else {
                IMAP_MSG
            };
            w.write_all(
                format!(
                    "* 1 FETCH (UID 7 FLAGS (\\Seen) BODY.PEEK[] {{{}}}\r\n",
                    msg.len()
                )
                .as_bytes(),
            )
            .unwrap();
            w.write_all(msg).unwrap();
            w.write_all(format!(")\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
        } else if up.contains("LOGOUT") {
            w.write_all(format!("* BYE\r\n{} OK\r\n", tag).as_bytes())
                .unwrap();
            break;
        } else {
            w.write_all(format!("{} OK\r\n", tag).as_bytes()).unwrap();
        }
        w.flush().unwrap();
    }
}

#[test]
fn imap_sync_folder_exclusion() {
    let prof = temp_profile("exclude");
    run_ok(&prof, &["init"]);
    let (port, server) = serve_one(imap_mock_two_folders);
    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "me@example.com",
            "--name",
            "Me",
            "--imap",
            &format!("127.0.0.1:{}", port),
            "--imap-user",
            "me",
            "--imap-security",
            "plain",
            "--password-env",
            "RUSTBIRD_TEST_PW",
            "--exclude-folder",
            "[Gmail]/All Mail",
        ],
    );
    let out = run_ok(&prof, &["sync", "--imap"]);
    assert!(out.contains("1 new"), "only INBOX should sync: {}", out);
    server.join().unwrap();
    let folders = run_ok(&prof, &["folder", "list"]);
    assert!(folders.contains("Inbox"), "{}", folders);
    assert!(
        !folders.contains("All Mail"),
        "excluded folder must not be created: {}",
        folders
    );
    let inbox = run_ok(&prof, &["--json", "mail", "list", "--folder", "Inbox"]);
    assert!(inbox.contains("Synced from IMAP"), "{}", inbox);
    assert!(!inbox.contains("Archived not inbox"), "{}", inbox);
    let _ = std::fs::remove_dir_all(&prof);
}

#[test]
fn relogin_does_not_duplicate_mail() {
    // Relogin = re-running `account add` for the same email. It must
    // not duplicate mail via either relogin hazard: (1) a freshly
    // derived account id orphaning sync/<id>-imap.json (full
    // re-download into the same Maildir), (2) POP3 being configured
    // alongside IMAP and downloading the same mailbox a second time.
    let prof = temp_profile("relogin");
    run_ok(&prof, &["init"]);
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        p
    };
    let (port1, server1) = serve_one(imap_mock);
    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "me@example.com",
            "--name",
            "Me",
            "--id",
            "custom",
            "--imap",
            &format!("127.0.0.1:{}", port1),
            "--imap-user",
            "me",
            "--imap-security",
            "plain",
            "--pop3",
            &format!("127.0.0.1:{}", dead_port),
            "--pop3-user",
            "me",
            "--pop3-security",
            "plain",
            "--password-env",
            "RUSTBIRD_TEST_PW",
        ],
    );
    // Default sync with both protocols configured: IMAP only — the
    // dead POP3 port proves POP3 is never contacted.
    let out = run_ok(&prof, &["sync"]);
    assert!(out.contains("1 new"), "sync1: {}", out);
    server1.join().unwrap();

    // Relogin: same email, no --id (derived id would be "me"), new port.
    let (port2, server2) = serve_one(imap_mock);
    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "me@example.com",
            "--name",
            "Me",
            "--imap",
            &format!("127.0.0.1:{}", port2),
            "--imap-user",
            "me",
            "--imap-security",
            "plain",
            "--pop3",
            &format!("127.0.0.1:{}", dead_port),
            "--pop3-user",
            "me",
            "--pop3-security",
            "plain",
            "--password-env",
            "RUSTBIRD_TEST_PW",
        ],
    );
    let out = run_ok(&prof, &["sync"]);
    assert!(
        out.contains("0 new"),
        "sync after relogin must not re-download: {}",
        out
    );
    server2.join().unwrap();

    let accounts_bytes =
        rustbird_core::secure::read_profile_bytes(&prof, &prof.join("accounts.json")).unwrap();
    let accounts: serde_json::Value = serde_json::from_slice(&accounts_bytes).unwrap();
    let list = accounts["accounts"].as_array().unwrap();
    assert_eq!(
        list.len(),
        1,
        "relogin must update, not duplicate, the account: {}",
        accounts
    );
    assert_eq!(
        list[0]["id"], "custom",
        "account id (sync-map key) must survive relogin"
    );

    let inbox = run_ok(&prof, &["--json", "mail", "list", "--folder", "Inbox"]);
    let v: serde_json::Value = serde_json::from_str(&inbox).unwrap();
    assert_eq!(
        v.as_array().unwrap().len(),
        1,
        "Inbox must hold exactly one copy: {}",
        inbox
    );
    let _ = std::fs::remove_dir_all(&prof);
}

#[test]
fn filters_apply_at_sync_and_on_demand() {
    let prof = temp_profile("filters");
    run_ok(&prof, &["init"]);
    let (port, _server) = serve_many(imap_mock);
    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "me@example.com",
            "--name",
            "Me",
            "--id",
            "me",
            "--imap",
            &format!("127.0.0.1:{}", port),
            "--imap-user",
            "me",
            "--imap-security",
            "plain",
            "--password-env",
            "RUSTBIRD_TEST_PW",
        ],
    );
    // Bad input is a usage error, nothing saved.
    let bad = run(
        &prof,
        &[
            "filter",
            "add",
            "--name",
            "x",
            "--if",
            "from frobs y",
            "--then",
            "flag",
        ],
    );
    assert_eq!(bad.status.code(), Some(2));
    let bad = run(
        &prof,
        &[
            "filter",
            "add",
            "--name",
            "x",
            "--if",
            "all",
            "--then",
            "flag",
            "--account",
            "nope",
        ],
    );
    assert!(!bad.status.success());
    // Scoped to another account: never applies to "me".
    run_ok(
        &prof,
        &[
            "account",
            "add",
            "--email",
            "w@example.com",
            "--name",
            "W",
            "--id",
            "work",
            "--smtp",
            "127.0.0.1:1",
        ],
    );
    run_ok(
        &prof,
        &[
            "filter",
            "add",
            "--name",
            "Work only",
            "--if",
            "all",
            "--then",
            "delete",
            "--account",
            "work",
        ],
    );
    run_ok(
        &prof,
        &[
            "filter",
            "add",
            "--name",
            "Carol",
            "--if",
            "from contains carol@",
            "--if",
            "subject begins-with synced",
            "--then",
            "flag",
            "--then",
            "move-to People/Carol",
        ],
    );
    let list = run_ok(&prof, &["filter", "list"]);
    assert!(
        list.contains("2. Carol") && list.contains("move-to People/Carol"),
        "{}",
        list
    );

    let out = run_ok(&prof, &["sync", "--imap", "--account", "me"]);
    assert!(out.contains("1 new messages (1 filtered)"), "{}", out);
    let inbox = run_ok(&prof, &["--json", "mail", "list", "--folder", "Inbox"]);
    assert!(!inbox.contains("Synced from IMAP"), "{}", inbox);
    let moved = run_ok(
        &prof,
        &["--json", "mail", "list", "--folder", "People/Carol"],
    );
    let v: serde_json::Value = serde_json::from_str(&moved).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1, "{}", moved);
    // Server flags (\Seen) are kept; the filter added \Flagged.
    let flags = v[0]["flags"].as_u64().unwrap();
    assert_eq!(flags & 0b101, 0b101, "{}", moved);

    // On-demand run over a folder: dry run first, then real.
    run_ok(
        &prof,
        &[
            "filter",
            "add",
            "--name",
            "Archive Carol",
            "--if",
            "from is carol@example.com",
            "--then",
            "move-to Archive",
        ],
    );
    run_ok(&prof, &["filter", "disable", "Carol"]);
    let dry = run_ok(
        &prof,
        &["filter", "run", "--folder", "People/Carol", "--dry-run"],
    );
    assert!(
        dry.contains("would filter 1") && dry.contains("-> Archive"),
        "{}",
        dry
    );
    assert!(run_ok(&prof, &["--json", "mail", "list", "--folder", "Archive"]).trim() == "[]");
    run_ok(&prof, &["filter", "run", "--folder", "People/Carol"]);
    let arch = run_ok(&prof, &["--json", "mail", "list", "--folder", "Archive"]);
    assert!(arch.contains("Synced from IMAP"), "{}", arch);

    // Thunderbird import.
    let dat = prof.join("msgFilterRules.dat");
    std::fs::write(
        &dat,
        "version=\"9\"\nlogging=\"no\"\nname=\"TB rule\"\nenabled=\"yes\"\ntype=\"17\"\naction=\"Mark read\"\naction=\"Forward\"\nactionValue=\"x@y.z\"\ncondition=\"AND (subject,contains,invoice)\"\n",
    )
    .unwrap();
    let out = run(
        &prof,
        &["filter", "import", dat.to_str().unwrap(), "--account", "me"],
    );
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Forward"));
    let json = run_ok(&prof, &["--json", "filter", "list"]);
    assert!(
        json.contains("\"TB rule\"") && json.contains("mark_read"),
        "{}",
        json
    );
    run_ok(&prof, &["filter", "delete", "TB rule"]);
    run_ok(&prof, &["filter", "up", "Archive Carol"]);
    let list = run_ok(&prof, &["filter", "list"]);
    assert!(list.contains("2. Archive Carol"), "{}", list);
    let _ = std::fs::remove_dir_all(&prof);
}
