// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fetches a message's remote images after the user clicks
//! "Load remote images". Blocking; run it off the UI thread.
//!
//! Requests carry no cookies, no Referer and a generic User-Agent. Only
//! image responses are kept (by Content-Type or, for servers that send
//! `application/octet-stream`, by magic bytes), with per-image and
//! per-message size caps so a hostile message cannot exhaust memory.

use crate::html_view::InlineImages;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Largest single image kept.
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Largest total kept for one message.
const MAX_TOTAL_BYTES: usize = 48 * 1024 * 1024;
/// Parallel downloads.
const WORKERS: usize = 6;

pub struct FetchResult {
    /// Absolute URL → (content type, bytes).
    pub images: InlineImages,
    /// URLs that failed, timed out, were too large or were not images.
    pub failed: usize,
}

/// Download `urls` (absolute http(s)) with a few workers.
pub fn fetch_all(urls: Vec<String>) -> FetchResult {
    let client = match reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (compatible; Rustbird)")
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(5))
        .referer(false)
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            return FetchResult {
                images: InlineImages::new(),
                failed: urls.len(),
            }
        }
    };
    let queue = Arc::new(Mutex::new(urls));
    let result = Arc::new(Mutex::new(FetchResult {
        images: InlineImages::new(),
        failed: 0,
    }));
    let total = Arc::new(Mutex::new(0usize));
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            let (queue, result, total, client) =
                (queue.clone(), result.clone(), total.clone(), client.clone());
            scope.spawn(move || {
                while let Some(url) = queue.lock().ok().and_then(|mut q| q.pop()) {
                    let fetched = fetch_one(&client, &url).filter(|(_, data)| {
                        let mut t = total.lock().unwrap_or_else(|e| e.into_inner());
                        if *t + data.len() > MAX_TOTAL_BYTES {
                            return false;
                        }
                        *t += data.len();
                        true
                    });
                    let mut r = result.lock().unwrap_or_else(|e| e.into_inner());
                    match fetched {
                        Some(img) => {
                            r.images.insert(url, img);
                        }
                        None => r.failed += 1,
                    }
                }
            });
        }
    });
    Arc::try_unwrap(result)
        .ok()
        .and_then(|m| m.into_inner().ok())
        .unwrap_or(FetchResult {
            images: InlineImages::new(),
            failed: 0,
        })
}

fn fetch_one(client: &reqwest::blocking::Client, url: &str) -> Option<(String, Vec<u8>)> {
    let resp = client.get(url).header("Accept", "image/*").send().ok()?;
    if !resp.status().is_success() || resp.content_length().is_some_and(|n| n > MAX_IMAGE_BYTES) {
        return None;
    }
    let declared = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let mut data = Vec::new();
    resp.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut data).ok()?;
    if data.is_empty() || data.len() as u64 > MAX_IMAGE_BYTES {
        return None;
    }
    let ctype = sniff_image(&data)
        .map(str::to_string)
        .or_else(|| declared.starts_with("image/").then_some(declared))?;
    Some((ctype, data))
}

/// Image type from magic bytes.
pub fn sniff_image(data: &[u8]) -> Option<&'static str> {
    let starts = |m: &[u8]| data.starts_with(m);
    if starts(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if starts(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        Some("image/gif")
    } else if data.len() > 12 && starts(b"RIFF") && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else if starts(b"BM") {
        Some("image/bmp")
    } else {
        let head = String::from_utf8_lossy(&data[..data.len().min(512)]).to_ascii_lowercase();
        (head.contains("<svg")).then_some("image/svg+xml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_common_formats() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_image(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(
            sniff_image(b"<?xml version=\"1.0\"?><svg xmlns=\"\">"),
            Some("image/svg+xml")
        );
        assert_eq!(sniff_image(b"<html>not an image</html>"), None);
    }

    #[test]
    fn fetches_from_local_server_and_rejects_non_images() {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut s = stream.unwrap();
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let (ctype, body): (&str, &[u8]) = if req.starts_with("GET /a.png") {
                    // Wrong declared type: sniffing wins.
                    ("application/octet-stream", b"\x89PNG\r\n\x1a\nxx")
                } else {
                    ("text/html", b"<html>login page</html>")
                };
                assert!(!req.to_ascii_lowercase().contains("referer"));
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(body);
            }
        });
        let a = format!("http://127.0.0.1:{port}/a.png");
        let b = format!("http://127.0.0.1:{port}/b.png");
        let r = fetch_all(vec![a.clone(), b]);
        assert_eq!(r.failed, 1);
        assert_eq!(
            r.images.get(&a).map(|(t, d)| (t.as_str(), d.len())),
            Some(("image/png", 10))
        );
    }
}
