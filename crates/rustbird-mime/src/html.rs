// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Minimal, forgiving HTML tokenizer shared by the plain-text fallback
//! (`to_text`) and the GUI's display sanitizer. It is not a DOM parser:
//! it splits markup into tags/text, skips comments and raw-text elements
//! (`script`, `style`), and offers helpers for attributes, entities and
//! "hidden" elements (preheaders, `display:none`).

/// One lexical piece of an HTML document. `raw` slices borrow the source.
#[derive(Debug, Clone, PartialEq)]
pub enum Token<'a> {
    /// Character data, entities still encoded.
    Text(&'a str),
    /// Start or end tag. `name` is lowercase; `attrs` is the raw attribute
    /// text (start tags only); `raw` is the full `<...>` source.
    Tag {
        name: String,
        closing: bool,
        self_closing: bool,
        attrs: &'a str,
        raw: &'a str,
    },
    /// `<!-- ... -->`, `<!DOCTYPE ...>`, `<?...?>`, CDATA: dropped content.
    Other(&'a str),
}

/// Void elements never have a closing tag.
pub fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Split `html` into tokens. Never fails; malformed markup becomes text.
pub fn tokenize(html: &str) -> Vec<Token<'_>> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut text_start = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &html[i..];
        // Comments / doctype / processing instructions.
        let other_end = if let Some(stripped) = rest.strip_prefix("<!--") {
            Some(
                stripped
                    .find("-->")
                    .map(|e| 4 + e + 3)
                    .unwrap_or(rest.len()),
            )
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            Some(rest.find('>').map(|e| e + 1).unwrap_or(rest.len()))
        } else {
            None
        };
        if let Some(len) = other_end {
            if text_start < i {
                out.push(Token::Text(&html[text_start..i]));
            }
            out.push(Token::Other(&html[i..i + len]));
            i += len;
            text_start = i;
            continue;
        }
        let closing = rest.as_bytes().get(1) == Some(&b'/');
        let name_start = if closing { 2 } else { 1 };
        let name_len = rest[name_start..]
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b':')
            .count();
        if name_len == 0 || !rest.as_bytes()[name_start].is_ascii_alphabetic() {
            // A literal '<' in text.
            i += 1;
            continue;
        }
        let Some(gt) = find_tag_end(&rest[name_start + name_len..]) else {
            // Unterminated tag: treat the remainder as text.
            break;
        };
        let tag_len = name_start + name_len + gt + 1;
        let name = rest[name_start..name_start + name_len].to_ascii_lowercase();
        let inner = &rest[name_start + name_len..tag_len - 1];
        let self_closing = inner.trim_end().ends_with('/');
        if text_start < i {
            out.push(Token::Text(&html[text_start..i]));
        }
        out.push(Token::Tag {
            name: name.clone(),
            closing,
            self_closing,
            attrs: if closing {
                ""
            } else {
                inner.trim_end_matches('/')
            },
            raw: &html[i..i + tag_len],
        });
        i += tag_len;
        text_start = i;
        // Raw-text elements: their content is never markup.
        if !closing && matches!(name.as_str(), "script" | "style" | "title" | "textarea") {
            let lower_rest = html[i..].to_ascii_lowercase();
            let close = format!("</{name}");
            let end = lower_rest.find(&close).unwrap_or(lower_rest.len());
            if end > 0 {
                out.push(Token::Text(&html[i..i + end]));
            }
            i += end;
            text_start = i;
        }
    }
    if text_start < bytes.len() {
        out.push(Token::Text(&html[text_start..]));
    }
    out
}

/// Index of the `>` closing a tag, skipping quoted attribute values.
fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

/// Value of attribute `name` (case-insensitive) in raw attribute text,
/// entity-decoded. Bare attributes (`hidden`) return `Some("")`.
pub fn attr(attrs: &str, name: &str) -> Option<String> {
    let b = attrs.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let ks = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        let key = &attrs[ks..i];
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = "";
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                i = vs;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = &attrs[vs..i.min(b.len())];
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = &attrs[vs..i];
            }
        }
        if key.eq_ignore_ascii_case(name) {
            return Some(decode_entities(value));
        }
        if ks == i {
            i += 1;
        }
    }
    None
}

/// Whether an element with these attributes is invisible in a mail client
/// (`hidden`, `display:none`, `visibility:hidden`, `mso-hide:all`, or a
/// zero max-height preheader).
fn is_hidden(attrs: &str) -> bool {
    if attr(attrs, "hidden").is_some() {
        return true;
    }
    let Some(style) = attr(attrs, "style") else {
        return false;
    };
    let style: String = style
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    style.contains("display:none")
        || style.contains("visibility:hidden")
        || style.contains("mso-hide:all")
        || (style.contains("max-height:0") && style.contains("overflow:hidden"))
}

/// Decode HTML character references (named, decimal, hex).
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '#'))
            .unwrap_or(after.len());
        let ent = &after[..end];
        let has_semi = after[end..].starts_with(';');
        let decoded: Option<String> = if let Some(num) = ent.strip_prefix('#') {
            let n = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                num.parse::<u32>().ok()
            };
            n.map(|n| match n {
                // Windows-1252 code points smuggled into numeric refs.
                0x80..=0x9F => crate::cp1252_char(n as u8),
                _ => char::from_u32(n).unwrap_or('\u{FFFD}'),
            })
            .map(String::from)
        } else {
            named_entity(ent).map(String::from)
        };
        match decoded {
            Some(d)
                if has_semi
                    || ent.starts_with('#')
                    || matches!(ent, "amp" | "lt" | "gt" | "quot" | "nbsp") =>
            {
                out.push_str(&d);
                rest = &after[end + usize::from(has_semi)..];
            }
            _ => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "zwnj" | "zwj" | "shy" | "lrm" | "rlm" | "ZeroWidthSpace" => "",
        "ndash" => "–",
        "mdash" => "—",
        "hellip" => "…",
        "bull" => "•",
        "middot" => "·",
        "lsquo" => "‘",
        "rsquo" => "’",
        "sbquo" => "‚",
        "ldquo" => "“",
        "rdquo" => "”",
        "bdquo" => "„",
        "laquo" => "«",
        "raquo" => "»",
        "lsaquo" => "‹",
        "rsaquo" => "›",
        "prime" => "′",
        "Prime" => "″",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "deg" => "°",
        "plusmn" => "±",
        "times" => "×",
        "divide" => "÷",
        "micro" => "µ",
        "para" => "¶",
        "sect" => "§",
        "dagger" => "†",
        "Dagger" => "‡",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "curren" => "¤",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "rArr" => "⇒",
        "lArr" => "⇐",
        "frac12" => "½",
        "frac14" => "¼",
        "frac34" => "¾",
        "sup1" => "¹",
        "sup2" => "²",
        "sup3" => "³",
        "iexcl" => "¡",
        "iquest" => "¿",
        "ordf" => "ª",
        "ordm" => "º",
        "not" => "¬",
        "macr" => "¯",
        "acute" => "´",
        "cedil" => "¸",
        "uml" => "¨",
        "brvbar" => "¦",
        "check" => "✓",
        "hearts" => "♥",
        "le" => "≤",
        "ge" => "≥",
        "ne" => "≠",
        "asymp" => "≈",
        "infin" => "∞",
        "minus" => "−",
        "Agrave" => "À",
        "Aacute" => "Á",
        "Acirc" => "Â",
        "Atilde" => "Ã",
        "Auml" => "Ä",
        "Aring" => "Å",
        "AElig" => "Æ",
        "Ccedil" => "Ç",
        "Egrave" => "È",
        "Eacute" => "É",
        "Ecirc" => "Ê",
        "Euml" => "Ë",
        "Igrave" => "Ì",
        "Iacute" => "Í",
        "Icirc" => "Î",
        "Iuml" => "Ï",
        "ETH" => "Ð",
        "Ntilde" => "Ñ",
        "Ograve" => "Ò",
        "Oacute" => "Ó",
        "Ocirc" => "Ô",
        "Otilde" => "Õ",
        "Ouml" => "Ö",
        "Oslash" => "Ø",
        "Ugrave" => "Ù",
        "Uacute" => "Ú",
        "Ucirc" => "Û",
        "Uuml" => "Ü",
        "Yacute" => "Ý",
        "THORN" => "Þ",
        "szlig" => "ß",
        "agrave" => "à",
        "aacute" => "á",
        "acirc" => "â",
        "atilde" => "ã",
        "auml" => "ä",
        "aring" => "å",
        "aelig" => "æ",
        "ccedil" => "ç",
        "egrave" => "è",
        "eacute" => "é",
        "ecirc" => "ê",
        "euml" => "ë",
        "igrave" => "ì",
        "iacute" => "í",
        "icirc" => "î",
        "iuml" => "ï",
        "eth" => "ð",
        "ntilde" => "ñ",
        "ograve" => "ò",
        "oacute" => "ó",
        "ocirc" => "ô",
        "otilde" => "õ",
        "ouml" => "ö",
        "oslash" => "ø",
        "ugrave" => "ù",
        "uacute" => "ú",
        "ucirc" => "û",
        "uuml" => "ü",
        "yacute" => "ý",
        "thorn" => "þ",
        "yuml" => "ÿ",
        "OElig" => "Œ",
        "oelig" => "œ",
        "Scaron" => "Š",
        "scaron" => "š",
        "Yuml" => "Ÿ",
        "fnof" => "ƒ",
        _ => return None,
    })
}

/// Elements whose whole subtree is never shown.
fn is_invisible_element(name: &str) -> bool {
    matches!(
        name,
        "head" | "title" | "style" | "script" | "template" | "noscript" | "object" | "svg" | "xml"
    )
}

/// Visit tokens, skipping invisible subtrees (`<head>`, `<style>`, hidden
/// preheaders...). `f` sees only visible tokens; comments are dropped.
pub fn for_each_visible<'a>(tokens: &[Token<'a>], mut f: impl FnMut(&Token<'a>)) {
    let mut skip: Option<(String, usize)> = None;
    for tok in tokens {
        if let Some((name, depth)) = skip.as_mut() {
            if let Token::Tag {
                name: n,
                closing,
                self_closing,
                ..
            } = tok
            {
                if n == name {
                    if *closing {
                        *depth -= 1;
                        if *depth == 0 {
                            skip = None;
                        }
                    } else if !*self_closing {
                        *depth += 1;
                    }
                }
            }
            continue;
        }
        match tok {
            Token::Other(_) => {}
            Token::Tag {
                name,
                closing: false,
                self_closing,
                attrs,
                ..
            } if !is_void(name)
                && !*self_closing
                && (is_invisible_element(name) || is_hidden(attrs)) =>
            {
                skip = Some((name.clone(), 1));
            }
            Token::Tag {
                name,
                closing: false,
                attrs,
                ..
            } if is_void(name) && is_hidden(attrs) => {}
            _ => f(tok),
        }
    }
}

/// Plain-text rendering of an HTML body: invisible content dropped,
/// whitespace collapsed as a browser would, block elements on their own
/// lines, list bullets, `>` for blockquotes, tab-separated table cells,
/// `<pre>` preserved, entities decoded.
pub(crate) fn to_text(html: &str) -> String {
    let tokens = tokenize(html);
    let mut out = String::with_capacity(html.len() / 2);
    let mut pre = 0usize;
    let mut quote = 0usize;
    let mut lists: Vec<Option<usize>> = Vec::new();
    let mut pending_space = false;
    let mut cell_in_row = 0usize;
    // Ensure the output ends with `n` newlines (block boundary).
    fn breaks(out: &mut String, n: usize) {
        let have = out.chars().rev().take_while(|&c| c == '\n').count();
        if out.is_empty() {
            return;
        }
        for _ in have..n {
            out.push('\n');
        }
    }
    fn line_start(out: &mut String, quote: usize) {
        if out.is_empty() || out.ends_with('\n') {
            for _ in 0..quote {
                out.push_str("> ");
            }
        }
    }
    for_each_visible(&tokens, |tok| match tok {
        Token::Text(t) => {
            let t = decode_entities(t);
            if pre > 0 {
                for (i, line) in t.split('\n').enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    if !line.is_empty() {
                        line_start(&mut out, quote);
                        out.push_str(line);
                    }
                }
                return;
            }
            for (i, word) in t
                .split(|c: char| c.is_ascii_whitespace() || c == '\u{a0}')
                .enumerate()
            {
                if i > 0 {
                    pending_space = true;
                }
                if word.is_empty() {
                    continue;
                }
                if pending_space && !out.is_empty() && !out.ends_with(['\n', ' ', '\t']) {
                    out.push(' ');
                }
                pending_space = false;
                line_start(&mut out, quote);
                out.push_str(word);
            }
        }
        Token::Tag {
            name,
            closing,
            attrs,
            ..
        } => {
            let closing = *closing;
            match name.as_str() {
                "br" => {
                    out.push('\n');
                    pending_space = false;
                }
                "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "nav"
                | "aside" | "address" | "figure" | "figcaption" | "form" | "fieldset" | "dl"
                | "dt" | "dd" | "center" => {
                    breaks(&mut out, if name == "p" { 2 } else { 1 });
                    pending_space = false;
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "table" | "hr" => {
                    breaks(&mut out, 2);
                    if name == "hr" && !closing {
                        out.push_str("────────");
                        breaks(&mut out, 2);
                    }
                    pending_space = false;
                }
                "tr" => {
                    breaks(&mut out, 1);
                    cell_in_row = 0;
                    pending_space = false;
                }
                "td" | "th" if !closing => {
                    if cell_in_row > 0 && !out.ends_with('\n') {
                        out.push('\t');
                    }
                    cell_in_row += 1;
                    pending_space = false;
                }
                "pre" => {
                    breaks(&mut out, 1);
                    pre = if closing {
                        pre.saturating_sub(1)
                    } else {
                        pre + 1
                    };
                    pending_space = false;
                }
                "blockquote" => {
                    breaks(&mut out, 1);
                    quote = if closing {
                        quote.saturating_sub(1)
                    } else {
                        quote + 1
                    };
                    pending_space = false;
                }
                "ul" | "ol" => {
                    breaks(&mut out, 1);
                    if closing {
                        lists.pop();
                    } else {
                        lists.push((name == "ol").then_some(0));
                    }
                    pending_space = false;
                }
                "li" if !closing => {
                    breaks(&mut out, 1);
                    line_start(&mut out, quote);
                    for _ in 1..lists.len() {
                        out.push_str("  ");
                    }
                    match lists.last_mut() {
                        Some(Some(n)) => {
                            *n += 1;
                            out.push_str(&format!("{n}. "));
                        }
                        _ => out.push_str("• "),
                    }
                    pending_space = false;
                }
                "li" => {
                    breaks(&mut out, 1);
                }
                "img" if !closing => {
                    // Meaningful alt text stands in for the picture.
                    if let Some(alt) = attr(attrs, "alt")
                        .map(|a| a.trim().to_string())
                        .filter(|a| !a.is_empty())
                    {
                        if pending_space && !out.ends_with(['\n', ' ']) && !out.is_empty() {
                            out.push(' ');
                        }
                        line_start(&mut out, quote);
                        out.push_str(&format!("[{alt}]"));
                        pending_space = false;
                    }
                }
                _ => {}
            }
        }
        Token::Other(_) => {}
    });
    // Trim trailing spaces per line; collapse runs of blank lines.
    let mut res = String::with_capacity(out.len());
    let mut blanks = 0;
    for line in out.lines() {
        let line = line.trim_end();
        let is_blank = line.trim_start_matches(['>', ' ']).is_empty();
        if is_blank {
            blanks += 1;
            if blanks > 1 || res.is_empty() {
                continue;
            }
        } else {
            blanks = 0;
        }
        res.push_str(line);
        res.push('\n');
    }
    res.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities() {
        assert_eq!(decode_entities("Fish &amp; Chips &lt;3"), "Fish & Chips <3");
        assert_eq!(
            decode_entities("here&rsquo;s &#8212; &#x2192; &euro;9 &copy;"),
            "here’s — → €9 ©"
        );
        assert_eq!(decode_entities("a&zwnj;b &#150;"), "ab –");
        assert_eq!(decode_entities("AT&T &unknown; x"), "AT&T &unknown; x");
        assert_eq!(decode_entities("?a=1&b=2"), "?a=1&b=2");
    }

    #[test]
    fn attrs_and_hidden() {
        let a = r#" href="https://x.example/?a=1&amp;b=2" class=btn data-x='y z' hidden"#;
        assert_eq!(
            attr(a, "href").as_deref(),
            Some("https://x.example/?a=1&b=2")
        );
        assert_eq!(attr(a, "class").as_deref(), Some("btn"));
        assert_eq!(attr(a, "data-x").as_deref(), Some("y z"));
        assert_eq!(attr(a, "hidden").as_deref(), Some(""));
        assert!(is_hidden(a));
        assert!(is_hidden(r#"style="display: none; max-height:0""#));
        assert!(!is_hidden(r#"style="display:block""#));
    }

    #[test]
    fn tokenizer_handles_comments_and_raw_text() {
        let t = tokenize(
            "<!--[if mso]><b>x</b><![endif]--><style>p>a{}</style><p title=\"a>b\">hi</p>",
        );
        let tags: Vec<_> = t
            .iter()
            .filter_map(|t| match t {
                Token::Tag { name, closing, .. } => Some((name.as_str(), *closing)),
                _ => None,
            })
            .collect();
        assert_eq!(
            tags,
            vec![("style", false), ("style", true), ("p", false), ("p", true)]
        );
    }

    #[test]
    fn text_rendering() {
        let html = r#"<html><head><title>T</title><style>.a{}</style></head><body>
            <div style="display:none">preheader</div>
            <h1>Hello &mdash; you</h1>
            <p>Read   the
               <a href="https://x.example">notes</a>.</p>
            <table><tr><td>Item</td><td>$1</td></tr><tr><td>Total</td><td>$2</td></tr></table>
            <ul><li>one</li><li>two</li></ul>
            <blockquote>quoted<br>line</blockquote>
            <pre>a  b
c</pre><img src="x.png" alt="Logo"><img src="t.gif" alt="">
            </body></html>"#;
        let text = to_text(html);
        assert!(!text.contains('T') || !text.starts_with('T'), "{text}");
        assert!(!text.contains("preheader"), "{text}");
        assert!(text.contains("Hello — you\n"), "{text}");
        assert!(text.contains("Read the notes."), "{text}");
        assert!(text.contains("Item\t$1\nTotal\t$2"), "{text}");
        assert!(text.contains("• one\n• two"), "{text}");
        assert!(text.contains("> quoted\n> line"), "{text}");
        assert!(text.contains("a  b\nc"), "{text}");
        assert!(text.contains("[Logo]"), "{text}");
        assert!(!text.contains("\n\n\n"), "{text}");
    }
}
