// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's mail tab (XUL mail tab)
// (MPL-2.0); see NOTICE.

//! Terminal UI: three panes (folders / messages / reading), keyboard driven.
//!
//! Thunderbird equivalent: the mail tab (folder pane + message pane +
//! message display pane). Keys: j/k/arrows move, Tab switches pane,
//! Space toggles read, f flag, d delete (→Trash), a archive, / search,
//! Esc clears search, q quits.

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use rustbird_core::*;
use rustbird_store::Store;
use std::io::{self, Write};

struct App {
    folders: Vec<String>,
    folder_idx: usize,
    metas: Vec<MessageMeta>,
    msg_idx: usize,
    focus: usize, // 0 folders, 1 messages
    search_input: Option<String>,
    query: SearchQuery,
    status: String,
    unread_counts: Vec<usize>,
    cache_body: Option<(String, String)>, // (id, plain text)
}

impl App {
    fn new(store: &Store, initial_folder: Option<&str>) -> App {
        let folders = store.list_folders().unwrap_or_default();
        let folder_idx = initial_folder
            .and_then(|f| folders.iter().position(|x| x.eq_ignore_ascii_case(f)))
            .unwrap_or(0);
        let mut a = App {
            folders,
            folder_idx,
            metas: Vec::new(),
            msg_idx: 0,
            focus: 1,
            search_input: None,
            query: SearchQuery::default(),
            status: String::new(),
            unread_counts: Vec::new(),
            cache_body: None,
        };
        a.reload(store);
        a
    }

    fn reload(&mut self, store: &Store) {
        if self.folders.is_empty() {
            return;
        }
        self.unread_counts = self
            .folders
            .iter()
            .map(|f| store.folder_stats(f).map(|s| s.1).unwrap_or(0))
            .collect();
        let folder = self.folders[self.folder_idx].clone();
        let mut metas = if self.query.is_empty() {
            store.list_messages(&folder).unwrap_or_default()
        } else {
            store
                .search_folder(&folder, &self.query)
                .unwrap_or_default()
        };
        metas.sort_by_key(|m| std::cmp::Reverse(m.effective_date()));
        self.metas = metas;
        if self.msg_idx >= self.metas.len() {
            self.msg_idx = self.metas.len().saturating_sub(1);
        }
        self.cache_body = None;
    }

    fn current_folder(&self) -> Option<&str> {
        self.folders.get(self.folder_idx).map(|s| s.as_str())
    }

    fn current_meta(&self) -> Option<&MessageMeta> {
        self.metas.get(self.msg_idx)
    }

    fn body(&mut self, store: &Store) -> String {
        let Some(meta) = self.current_meta().cloned() else {
            return String::new();
        };
        if let Some((id, text)) = &self.cache_body {
            if *id == meta.id {
                return text.clone();
            }
        }
        let text = match store.read_message(&meta.folder, &meta.id) {
            Ok(m) => {
                let mut s = String::new();
                s.push_str(&format!(
                    "From: {}\nTo: {}\nDate: {}\nSubject: {}\n\n",
                    m.from
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    m.to.iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    m.date.map(rustbird_mime::format_date).unwrap_or_default(),
                    m.subject
                ));
                s.push_str(&m.text_body);
                if !m.attachments.is_empty() {
                    s.push_str("\n\n-- Attachments --\n");
                    for a in &m.attachments {
                        s.push_str(&format!(
                            "  {} ({}, {} bytes)\n",
                            a.filename.as_deref().unwrap_or("(unnamed)"),
                            a.content_type,
                            a.size()
                        ));
                    }
                }
                // Opening marks seen (Thunderbird message pane behaviour).
                if m.flags.is_unread() && store.toggle_flags(&m.folder, &m.id, Flags::SEEN).is_ok()
                {
                    if let Some(pos) = self.folders.iter().position(|f| f == &m.folder) {
                        if let Some(c) = self.unread_counts.get_mut(pos) {
                            *c = c.saturating_sub(1);
                        }
                    }
                }
                s
            }
            Err(e) => format!("error reading message: {}", e),
        };
        self.cache_body = Some((meta.id.clone(), text.clone()));
        text
    }

    fn move_down(&mut self, store: &Store) {
        if self.focus == 0 {
            if self.folder_idx + 1 < self.folders.len() {
                self.folder_idx += 1;
                self.msg_idx = 0;
                self.reload(store);
            }
        } else if self.msg_idx + 1 < self.metas.len() {
            self.msg_idx += 1;
        }
    }
    fn move_up(&mut self) {
        if self.focus == 0 {
            self.folder_idx = self.folder_idx.saturating_sub(1);
        } else {
            self.msg_idx = self.msg_idx.saturating_sub(1);
        }
    }

    fn act(&mut self, store: &Store, what: &str) {
        let Some(meta) = self.current_meta().cloned() else {
            return;
        };
        match what {
            "seen" => {
                let _ = store.toggle_flags(&meta.folder, &meta.id, Flags::SEEN);
            }
            "flag" => {
                let _ = store.toggle_flags(&meta.folder, &meta.id, Flags::FLAGGED);
            }
            "delete" => {
                let _ = store.delete_message(&meta.folder, &meta.id);
                self.status = format!("moved {} to Trash", short_id(&meta.id));
            }
            "archive"
                if (store.folder_exists(FOLDER_ARCHIVE)
                    || store.create_folder(FOLDER_ARCHIVE).is_ok()) =>
            {
                let _ = store.move_message(&meta.folder, &meta.id, FOLDER_ARCHIVE);
                self.status = format!("archived {}", short_id(&meta.id));
            }
            _ => {}
        }
        self.reload(store);
    }
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

fn truncate(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i >= max {
            break;
        }
        out.push(c);
    }
    out
}

fn pad(s: &str, width: usize) -> String {
    let t = truncate(s, width);
    let n = t.chars().count();
    if n < width {
        format!("{}{}", t, " ".repeat(width - n))
    } else {
        t
    }
}

fn date_label(ts: Option<i64>) -> String {
    match ts {
        Some(t) => {
            let days = t.div_euclid(86400);
            let (y, m, d) = civil_from_days(days);
            format!("{:04}-{:02}-{:02}", y, m, d)
        }
        None => "????-??-??".into(),
    }
}

fn render(app: &mut App, store: &Store) -> String {
    let (w0, h0) = terminal::size().unwrap_or((80, 24));
    let (w, h) = (
        if w0 == 0 { 80 } else { w0 } as usize,
        if h0 == 0 { 24 } else { h0 } as usize,
    );
    let folder_w = (w / 5).clamp(12, 28);
    let msg_w = (w / 3).max(20);
    let body_w = w.saturating_sub(folder_w + msg_w + 4).max(5);
    let list_h = h.saturating_sub(3).max(1);
    let mut out = String::from("\x1b[H\x1b[2J");

    // Header
    let title = format!("Bloodbird  {}  ", app.current_folder().unwrap_or("-"));
    out.push_str(&format!(
        "\x1b[1m\x1b[7m{}{}\x1b[0m\r\n",
        pad(&title, w),
        ""
    ));
    // Folder pane header / message pane header / body header on one row
    let fh = if app.focus == 0 {
        ">[Folders]"
    } else {
        " [Folders]"
    };
    let mh = if app.focus == 1 {
        ">[Messages]"
    } else {
        " [Messages]"
    };
    out.push_str(&format!(
        "{} | {} | [Message]\r\n",
        pad(fh, folder_w),
        pad(mh, msg_w)
    ));

    let body = app.body(store);
    let body_lines: Vec<String> = wrap(&body, body_w);
    for row in 0..list_h {
        // folders
        let ftext = app
            .folders
            .get(row)
            .map(|f| {
                let unread = app.unread_counts.get(row).copied().unwrap_or(0);
                let label = if row == app.folder_idx {
                    format!("> {}", f)
                } else {
                    format!("  {}", f)
                };
                let label = format!("{} ({})", label, unread);
                if row == app.folder_idx {
                    format!("\x1b[7m{}\x1b[0m", pad(&label, folder_w))
                } else {
                    pad(&label, folder_w)
                }
            })
            .unwrap_or_else(|| pad("", folder_w));
        // messages
        let mtext = app
            .metas
            .get(row)
            .map(|m| {
                let marker = if m.flags.contains(Flags::FLAGGED) {
                    "!"
                } else if !m.attachments_marker() {
                    " "
                } else {
                    "@"
                };
                let flag = if m.is_unread() { "*" } else { marker };
                let label = format!(
                    "{} {} {} {}",
                    flag,
                    date_label(m.date.or(m.internal_date)),
                    truncate(m.sender_label(), 14),
                    truncate(&m.subject, 20)
                );
                if row == app.msg_idx && app.focus == 1 {
                    format!("\x1b[7m{}\x1b[0m", pad(&label, msg_w))
                } else {
                    pad(&label, msg_w)
                }
            })
            .unwrap_or_else(|| pad("", msg_w));
        let btext = pad(
            body_lines.get(row).map(|s| s.as_str()).unwrap_or(""),
            body_w,
        );
        out.push_str(&format!("{} | {} | {}\r\n", ftext, mtext, btext));
    }

    // Status line
    let status = if let Some(input) = &app.search_input {
        format!("/{}▌  (Enter=search, Esc=cancel)", input)
    } else if !app.status.is_empty() {
        app.status.clone()
    } else {
        "j/k move · Tab pane · Space read · f flag · d delete · a archive · / search · q quit"
            .to_string()
    };
    out.push_str(&format!("\x1b[7m{}\x1b[0m", pad(&status, w)));
    out
}

trait AttachMarker {
    fn attachments_marker(&self) -> bool;
}
impl AttachMarker for MessageMeta {
    fn attachments_marker(&self) -> bool {
        self.has_attachments
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        for word in para.split_whitespace() {
            if line.chars().count() + word.chars().count() + 1 > width && !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            // hard-split overlong words
            let mut rest = word;
            while rest.chars().count() > width {
                let take: String = rest.chars().take(width).collect();
                out.push(take);
                let skip = rest
                    .char_indices()
                    .nth(width)
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                rest = &rest[skip..];
            }
            line.push_str(rest);
        }
        out.push(line);
    }
    out
}

pub fn run(store: &Store, initial_folder: Option<&str>) -> io::Result<()> {
    let mut stdout = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen, cursor::Hide)?;
    let mut app = App::new(store, initial_folder);
    let result = (|| -> io::Result<()> {
        loop {
            let frame = render(&mut app, store);
            stdout.write_all(frame.as_bytes())?;
            stdout.flush()?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if let Some(input) = app.search_input.as_mut() {
                match key.code {
                    KeyCode::Esc => {
                        app.search_input = None;
                    }
                    KeyCode::Enter => {
                        let q = input.clone();
                        app.query = SearchQuery::parse(&q);
                        app.search_input = None;
                        app.msg_idx = 0;
                        app.reload(store);
                    }
                    KeyCode::Backspace => {
                        input.pop();
                    }
                    KeyCode::Char(c) => {
                        input.push(c);
                    }
                    _ => {}
                }
                continue;
            }
            match key.code {
                KeyCode::Char('q') => break,
                KeyCode::Char('j') | KeyCode::Down => app.move_down(store),
                KeyCode::Char('k') | KeyCode::Up => {
                    let was = app.focus;
                    app.move_up();
                    if was == 0 {
                        app.msg_idx = 0;
                        app.reload(store);
                    }
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    app.focus = 1 - app.focus;
                }
                KeyCode::Char(' ') => app.act(store, "seen"),
                KeyCode::Char('f') => app.act(store, "flag"),
                KeyCode::Char('d') => app.act(store, "delete"),
                KeyCode::Char('a') => app.act(store, "archive"),
                KeyCode::Char('/') => {
                    app.search_input = Some(String::new());
                }
                KeyCode::Esc => {
                    app.query = SearchQuery::default();
                    app.reload(store);
                }
                KeyCode::Enter => {
                    app.focus = 1;
                }
                _ => {}
            }
        }
        Ok(())
    })();
    let _ = execute!(stdout, cursor::Show, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    result
}
