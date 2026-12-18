// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Prepares message bodies for the reading pane's rich `TextView`.
//!
//! - HTML mail is passed through [`display_html`], which drops what a mail
//!   client never shows (`<head>`, `<title>`, `<style>`, comments, hidden
//!   preheaders), inlines `cid:` images from the message's own parts as
//!   `data:` URLs, and replaces remote images with their alt text (remote
//!   content is blocked, as in Thunderbird, so opening a message never
//!   phones home or loads tracking pixels). Remote images the user chose
//!   to load (see [`remote_image_urls`]) are fetched by the app and passed
//!   back in as `data:` URLs too, so the view itself never makes requests.
//! - Plain-text mail is converted by [`text_to_html`]: escaped, URLs
//!   auto-linked, `>` quote runs as blockquotes, line breaks kept.

use rustbird_mime::html::{attr, decode_entities, for_each_visible, tokenize, Token};
use std::collections::HashMap;

/// Inline image parts of a message: Content-ID (without `<>`) →
/// (content type, bytes).
pub type InlineImages = HashMap<String, (String, Vec<u8>)>;

/// Escape text for HTML element content / attribute values.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// The HTML part to render, Thunderbird-style: the sender's `text/html`
/// part when one is present and not blank, unless the user picked
/// "Plain Text". `None` means show the plain-text part — which is also
/// what a plain-text-only message always gets, in both modes.
pub fn select_html(html: Option<&str>, plain_text_only: bool) -> Option<&str> {
    if plain_text_only {
        return None;
    }
    html.filter(|h| !h.trim().is_empty())
}

/// Sanitize an HTML body for display. See the module docs.
pub fn display_html(html: &str, inline: &InlineImages) -> String {
    let tokens = tokenize(html);
    let mut visible: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    for_each_visible(&tokens, |tok| visible.push(tok.clone()));
    let layout = layout_tables(&visible);
    let mut out = String::with_capacity(html.len());
    // Open (non-void) elements, for the blockquote fix-up below.
    let mut open: Vec<&str> = Vec::new();
    // Depth at which an auto-inserted <p> is open inside a blockquote.
    let mut auto_p: Option<usize> = None;
    let mut i = 0;
    while i < visible.len() {
        let tok = &visible[i];
        // `<div><br></div>`-style spacer blocks: adjacent blocks already get
        // a paragraph gap, and the rich view renders these far too tall.
        if let Some(skip) = spacer_block_len(&visible[i..]) {
            i += skip;
            continue;
        }
        // A <br> alone between two blocks only adds a tall empty line.
        if matches!(tok, Token::Tag { name, closing: false, .. } if name == "br")
            && between_blocks(&visible, i)
        {
            i += 1;
            continue;
        }
        let is_block = matches!(tok, Token::Tag { name, .. } if is_block_tag(name));
        let is_inline_content = match tok {
            Token::Text(t) => !t.trim().is_empty(),
            Token::Tag { name, .. } => !is_block_tag(name),
            Token::Other(_) => false,
        };
        // Inline content directly inside <blockquote> gets a <p>: bare
        // text with <br>s there renders with huge gaps in the rich view.
        if is_block {
            if auto_p.is_some_and(|d| d == open.len()) {
                out.push_str("</p>");
                auto_p = None;
            }
        } else if is_inline_content && auto_p.is_none() && open.last() == Some(&"blockquote") {
            out.push_str("<p>");
            auto_p = Some(open.len());
        }
        match tok {
            Token::Text(t) => out.push_str(t),
            Token::Tag {
                name,
                closing: false,
                attrs,
                ..
            } if name == "img" => {
                out.push_str(&image_replacement(attrs, inline));
            }
            // Forms, embeds and frames are inert or unsafe in a reader.
            Token::Tag { name, .. }
                if matches!(
                    name.as_str(),
                    "iframe"
                        | "frame"
                        | "embed"
                        | "input"
                        | "button"
                        | "select"
                        | "option"
                        | "base"
                        | "meta"
                        | "link"
                        | "form"
                ) => {}
            // Layout-table scaffolding becomes plain blocks.
            Token::Tag { name, closing, .. } if layout[i] => match name.as_str() {
                "table" | "tr" | "td" | "th" | "caption" => {
                    out.push_str(if *closing { "</div>" } else { "<div>" })
                }
                _ => {} // tbody/thead/tfoot/colgroup/col
            },
            Token::Tag { raw, .. } => out.push_str(raw),
            Token::Other(_) => {}
        }
        if let Token::Tag {
            name,
            closing,
            self_closing,
            ..
        } = tok
        {
            if !*closing && !*self_closing && !rustbird_mime::html::is_void(name) {
                open.push(name.as_str());
            } else if *closing {
                if let Some(pos) = open.iter().rposition(|n| *n == name.as_str()) {
                    open.truncate(pos);
                }
            }
        }
        i += 1;
    }
    if auto_p.is_some() {
        out.push_str("</p>");
    }
    out
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "tbody"
            | "thead"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "caption"
            | "blockquote"
            | "pre"
            | "hr"
            | "center"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "nav"
            | "aside"
            | "main"
            | "figure"
            | "figcaption"
            | "address"
    )
}

/// Whether the nearest non-blank tokens on both sides of `i` are block tags.
fn between_blocks(toks: &[Token<'_>], i: usize) -> bool {
    let blank = |t: &Token<'_>| matches!(t, Token::Text(x) if x.trim().is_empty());
    let block =
        |t: Option<&Token<'_>>| matches!(t, Some(Token::Tag { name, .. }) if is_block_tag(name));
    block(toks[..i].iter().rev().find(|t| !blank(t)))
        && block(toks[i + 1..].iter().find(|t| !blank(t)))
}

/// If `toks` starts with `<div|p ...>` holding only `<br>`s / whitespace /
/// `&nbsp;` before its close tag, the number of tokens to skip.
fn spacer_block_len(toks: &[Token<'_>]) -> Option<usize> {
    let Some(Token::Tag {
        name,
        closing: false,
        ..
    }) = toks.first()
    else {
        return None;
    };
    if name != "div" && name != "p" {
        return None;
    }
    let mut saw_br = false;
    for (j, t) in toks.iter().enumerate().skip(1) {
        match t {
            Token::Text(x) if x.replace("&nbsp;", " ").trim().is_empty() => {}
            Token::Tag {
                name: n,
                closing: false,
                ..
            } if n == "br" => saw_br = true,
            Token::Tag {
                name: n,
                closing: true,
                ..
            } if n == name => return saw_br.then_some(j + 1),
            _ => return None,
        }
    }
    None
}

const TABLE_PARTS: [&str; 9] = [
    "table", "tbody", "thead", "tfoot", "tr", "td", "th", "caption", "colgroup",
];

/// For each token, whether it is part of a *layout* table: one whose cells
/// hold block content (headings, paragraphs, lists, nested tables...), the
/// way HTML newsletters position things. Such tables are unwrapped; tables
/// of plain cells (receipts, data) keep rendering as tables.
fn layout_tables(tokens: &[Token<'_>]) -> Vec<bool> {
    const BLOCKS: [&str; 18] = [
        "p",
        "div",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "ul",
        "ol",
        "li",
        "table",
        "blockquote",
        "pre",
        "hr",
        "center",
        "section",
        "img",
    ];
    let mut owner: Vec<Option<usize>> = vec![None; tokens.len()];
    let mut is_layout: Vec<bool> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        let Token::Tag {
            name,
            closing,
            attrs,
            ..
        } = tok
        else {
            continue;
        };
        let name = name.as_str();
        if name == "table" && !closing {
            if let Some(&parent) = stack.last() {
                is_layout[parent] = true;
            }
            let presentational =
                attr(attrs, "role").is_some_and(|r| r.eq_ignore_ascii_case("presentation"));
            is_layout.push(presentational);
            stack.push(is_layout.len() - 1);
            owner[i] = stack.last().copied();
            continue;
        }
        if TABLE_PARTS.contains(&name) || name == "col" {
            owner[i] = stack.last().copied();
            if name == "table" && *closing {
                stack.pop();
            }
            continue;
        }
        if !closing && BLOCKS.contains(&name) {
            if let Some(&t) = stack.last() {
                is_layout[t] = true;
            }
        }
    }
    owner
        .into_iter()
        .map(|o| o.is_some_and(|t| is_layout[t]))
        .collect()
}

/// Most remote images fetched for one message.
pub const MAX_REMOTE_IMAGES: usize = 100;

/// Pixel size from a `width`/`height` attribute (`"600"`, `"600px"`).
fn dim(attrs: &str, name: &str) -> Option<f32> {
    attr(attrs, name).and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
}

/// Tracking pixels and spacers (≤ 2 px in either dimension).
fn is_tracking_pixel(attrs: &str) -> bool {
    dim(attrs, "width").is_some_and(|w| w <= 2.0) || dim(attrs, "height").is_some_and(|h| h <= 2.0)
}

/// Absolute http(s) URL for a remote `src` (protocol-relative → https).
fn remote_url(src: &str) -> Option<String> {
    let lower = src.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Some(src.to_string())
    } else if src.starts_with("//") {
        Some(format!("https:{src}"))
    } else {
        None
    }
}

/// Remote images a message would load if allowed: visible `<img>`s with
/// http(s) sources, deduplicated, tracking pixels excluded (they are
/// invisible, so loading them would only tell the sender the mail was
/// read), capped at [`MAX_REMOTE_IMAGES`].
pub fn remote_image_urls(html: &str) -> Vec<String> {
    let tokens = tokenize(html);
    let mut out: Vec<String> = Vec::new();
    for_each_visible(&tokens, |tok| {
        if let Token::Tag {
            name,
            closing: false,
            attrs,
            ..
        } = tok
        {
            if name == "img" && !is_tracking_pixel(attrs) {
                if let Some(url) = attr(attrs, "src").and_then(|s| remote_url(s.trim())) {
                    if out.len() < MAX_REMOTE_IMAGES && !out.contains(&url) {
                        out.push(url);
                    }
                }
            }
        }
    });
    out
}

/// `images` holds resolved image bytes keyed by Content-ID (for `cid:`
/// sources) or by absolute URL (remote images the user chose to load).
fn image_replacement(attrs: &str, images: &InlineImages) -> String {
    let src = attr(attrs, "src").unwrap_or_default();
    let src = src.trim();
    let alt = attr(attrs, "alt")
        .map(|a| a.trim().to_string())
        .unwrap_or_default();
    if is_tracking_pixel(attrs) {
        return String::new();
    }
    let size_attrs = ["width", "height"]
        .iter()
        .filter_map(|n| dim(attrs, n).map(|v| format!(" {n}=\"{}\"", v.round() as i64)))
        .collect::<String>();
    let alt_attr = format!(" alt=\"{}\"", escape(&alt));
    let as_data_url = |ctype: &str, data: &[u8]| {
        let ctype = if ctype.starts_with("image/") {
            ctype
        } else {
            "image/png"
        };
        format!(
            "<img src=\"data:{};base64,{}\"{}{}>",
            ctype,
            rustbird_mime::b64_encode(data).replace(['\r', '\n'], ""),
            alt_attr,
            size_attrs
        )
    };
    if let Some(cid) = src
        .strip_prefix("cid:")
        .or_else(|| src.strip_prefix("CID:"))
    {
        let cid = decode_entities(cid);
        let cid = cid.trim_matches(['<', '>']);
        if let Some((ctype, data)) = images.get(cid) {
            return as_data_url(ctype, data);
        }
    } else if src.starts_with("data:image/") {
        return format!("<img src=\"{}\"{}{}>", escape(src), alt_attr, size_attrs);
    } else if let Some((ctype, data)) = remote_url(src).and_then(|u| images.get(&u)) {
        return as_data_url(ctype, data);
    }
    // Remote (blocked or failed) or missing: show the alt text, if any.
    if alt.is_empty() {
        String::new()
    } else {
        format!("[{}]", escape(&alt))
    }
}

/// Convert a plain-text body to HTML for the rich view.
pub fn text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    let mut para: Vec<String> = Vec::new();
    let flush = |para: &mut Vec<String>, out: &mut String| {
        if !para.is_empty() {
            out.push_str("<p>");
            out.push_str(&para.join("<br>"));
            out.push_str("</p>");
            para.clear();
        }
    };
    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with('>') {
            flush(&mut para, &mut out);
            // A run of quoted lines → one blockquote, one level stripped.
            let mut inner = String::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let l = lines[i].trim_start().strip_prefix('>').unwrap_or("");
                inner.push_str(l.strip_prefix(' ').unwrap_or(l));
                inner.push('\n');
                i += 1;
            }
            out.push_str("<blockquote>");
            out.push_str(&text_to_html(&inner));
            out.push_str("</blockquote>");
            continue;
        }
        if line.trim().is_empty() {
            flush(&mut para, &mut out);
        } else {
            para.push(line_to_html(line));
        }
        i += 1;
    }
    flush(&mut para, &mut out);
    out
}

/// Escape one line, keep leading indentation, auto-link URLs.
fn line_to_html(line: &str) -> String {
    let indent = line
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum::<usize>();
    let mut out = "&nbsp;".repeat(indent);
    let line = line.trim_start_matches([' ', '\t']);
    let mut last = 0;
    for (range, href) in find_urls(line) {
        out.push_str(&escape(&line[last..range.start]));
        let shown = &line[range.clone()];
        out.push_str(&format!(
            "<a href=\"{}\">{}</a>",
            escape(&href),
            escape(shown)
        ));
        last = range.end;
    }
    out.push_str(&escape(&line[last..]));
    out
}

/// URLs in plain text (`http://`, `https://`, `www.`, `mailto:`), with
/// trailing sentence punctuation and unbalanced closers stripped.
pub fn find_urls(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut pos = 0;
    while pos < text.len() {
        let found = ["https://", "http://", "www.", "mailto:"]
            .iter()
            .filter_map(|p| lower[pos..].find(p).map(|i| pos + i))
            .min();
        let Some(start) = found else { break };
        // Must start at a word boundary (not inside "awww.").
        if start > 0
            && text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric())
        {
            pos = start + 1;
            continue;
        }
        let tail = &text[start..];
        let mut end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`'))
            .unwrap_or(tail.len());
        while let Some(last) = tail[..end].chars().next_back() {
            let strip = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' => true,
                ')' => tail[..end].matches('(').count() < tail[..end].matches(')').count(),
                ']' => tail[..end].matches('[').count() < tail[..end].matches(']').count(),
                '}' => true,
                _ => false,
            };
            if !strip {
                break;
            }
            end -= last.len_utf8();
        }
        let shown = &tail[..end];
        let min_len = if shown.to_ascii_lowercase().starts_with("www.") {
            5
        } else {
            9
        };
        if shown.len() >= min_len {
            let href = if shown.to_ascii_lowercase().starts_with("www.") {
                format!("http://{shown}")
            } else {
                shown.to_string()
            };
            out.push((start..start + end, href));
        }
        pos = start + end.max(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_newsletter_markup() {
        let html = r#"<!DOCTYPE html><html><head><title>Weekly</title><style>p{}</style></head>
            <body><!--[if mso]><p>mso</p><![endif]--><div style="display:none">preheader</div>
            <a href="https://x.example/c?u=1&amp;v=2"><img src="https://cdn.example/logo.png" alt="Logo" width="120"></a>
            <img src="https://t.example/o.gif" width="1" height="1" alt="">
            <img src="cid:chart@x" alt="Chart"><img src="https://cdn.example/no-alt.png">
            <p>Hi</p><iframe src="https://evil.example"></iframe></body></html>"#;
        let mut inline = InlineImages::new();
        inline.insert("chart@x".into(), ("image/png".into(), vec![1, 2, 3]));
        let out = display_html(html, &inline);
        assert!(
            !out.contains("Weekly") && !out.contains("preheader") && !out.contains("mso"),
            "{out}"
        );
        assert!(
            out.contains(r#"<a href="https://x.example/c?u=1&amp;v=2">[Logo]</a>"#),
            "{out}"
        );
        assert!(
            !out.contains("t.example") && !out.contains("no-alt") && !out.contains("iframe"),
            "{out}"
        );
        assert!(
            out.contains(r#"<img src="data:image/png;base64,AQID" alt="Chart">"#),
            "{out}"
        );
        assert!(out.contains("<p>Hi</p>"), "{out}");
    }

    #[test]
    fn remote_images_listed_and_substituted_once_loaded() {
        let html = r#"<head><img src="https://x.example/head.png"></head>
            <img src="https://cdn.example/a.png" alt="A" width="600">
            <img src="//cdn.example/b.gif"><img src="https://cdn.example/a.png">
            <img src="https://t.example/open.gif" width="1" height="1">
            <img src="cid:c@x"><div style="display:none"><img src="https://x.example/hidden.png"></div>"#;
        assert_eq!(
            remote_image_urls(html),
            vec!["https://cdn.example/a.png", "https://cdn.example/b.gif"]
        );
        let mut images = InlineImages::new();
        images.insert(
            "https://cdn.example/a.png".into(),
            ("image/png".into(), vec![1, 2, 3]),
        );
        let out = display_html(html, &images);
        assert!(
            out.contains(r#"<img src="data:image/png;base64,AQID" alt="A" width="600">"#),
            "{out}"
        );
        assert!(!out.contains("b.gif") && !out.contains("open.gif"), "{out}");
    }

    #[test]
    fn unwraps_layout_tables_keeps_data_tables() {
        let html = "<table role=presentation><tr><td><h1>Hi</h1><p>x</p></td></tr></table>\
                    <table><tr><td>Item</td><td>$1</td></tr></table>\
                    <table><tr><td><table><tr><td>a</td></tr></table></td></tr></table>";
        let out = display_html(html, &InlineImages::new());
        assert!(
            out.starts_with("<div><div><div><h1>Hi</h1><p>x</p></div></div></div>"),
            "{out}"
        );
        assert!(
            out.contains("<table><tr><td>Item</td><td>$1</td></tr></table>"),
            "{out}"
        );
        // Outer table holds a nested table → layout; inner stays a table.
        assert!(
            out.ends_with("<div><div><div><table><tr><td>a</td></tr></table></div></div></div>"),
            "{out}"
        );
    }

    #[test]
    fn blockquote_inline_runs_get_paragraphs_and_spacers_drop() {
        let out = display_html(
            "<div>x</div><div><br></div><div>y</div><br><blockquote>a<br>b<p>c</p>d</blockquote>",
            &InlineImages::new(),
        );
        assert_eq!(
            out,
            "<div>x</div><div>y</div><blockquote><p>a<br>b</p><p>c</p><p>d</p></blockquote>"
        );
    }

    #[test]
    fn text_to_html_links_quotes_and_escapes() {
        let html = text_to_html("Hi <b>,\nsee https://x.example/a_(b) and (www.y.example).\n\n> quoted https://q.example\n> more\n\n  indented");
        assert!(html.contains("Hi &lt;b&gt;,<br>see <a href=\"https://x.example/a_(b)\">https://x.example/a_(b)</a> and (<a href=\"http://www.y.example\">www.y.example</a>)."), "{html}");
        assert!(html.contains("<blockquote><p>quoted <a href=\"https://q.example\">https://q.example</a><br>more</p></blockquote>"), "{html}");
        assert!(html.contains("<p>&nbsp;&nbsp;indented</p>"), "{html}");
    }

    #[test]
    fn url_detection_edges() {
        let urls: Vec<String> =
            find_urls("x https://a.example/p?q=1&r=2. awww.no http:// mailto:me@x.example,")
                .into_iter()
                .map(|(_, h)| h)
                .collect();
        assert_eq!(
            urls,
            vec!["https://a.example/p?q=1&r=2", "mailto:me@x.example"]
        );
    }

    #[test]
    fn html_selected_only_when_present_and_not_plain_mode() {
        // HTML part present → rendered (default mode).
        assert_eq!(select_html(Some("<p>hi</p>"), false), Some("<p>hi</p>"));
        // Plain-text override → plain part, even with an HTML part.
        assert_eq!(select_html(Some("<p>hi</p>"), true), None);
        // Plain-only message → stays plain in both modes.
        assert_eq!(select_html(None, false), None);
        assert_eq!(select_html(None, true), None);
        // A blank HTML part does not shadow a real plain part.
        assert_eq!(select_html(Some("  \n"), false), None);
    }
}
