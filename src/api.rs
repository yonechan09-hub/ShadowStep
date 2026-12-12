//! Local API for the ShadowStep browser extension (127.0.0.1 only).
//! Accepted: requests with the secret token, and only from extension origins (or no Origin at all = not a web page).

use crate::engine::{AddOpts, Manager};
use serde::Deserialize;
use std::{io::Read, sync::Arc, thread};
use tiny_http::{Header, Method, Request, Response, Server};

pub const PORT: u16 = 6819;

#[derive(Deserialize)]
struct AddReq {
    url: String,
    #[serde(default)]
    referer: String,
    #[serde(default)]
    cookie: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    gallery: bool, // treat the link as an image gallery (gallery-dl)
    #[serde(default)]
    vq: Option<u8>, // video quality for this one download: 0 best, 1 = 1080p, 2 = 720p, 3 = 480p, 4 = audio only; missing = the saved setting
    #[serde(default)]
    src: String, // video: the media element's own address, tried as a plain download when the video tool cannot read the page
    #[serde(default)]
    fmt: String, // video: the format the person picked on the button, exactly as the probe named it for this video
}

// The format the extension picked, only as a yt-dlp selector is written: anything else is dropped instead of reaching
// the tool. The probe that produced it is this app's own, so a malformed one can only come from a broken extension.
fn clean_fmt(s: &str) -> String {
    if s.is_empty() || s.len() > 160 || !s.chars().all(|c| c.is_ascii_alphanumeric() || "+[]=:._-/".contains(c)) {
        return String::new();
    }
    s.to_string()
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[derive(Deserialize)]
struct SniffReq {
    url: String,
    #[serde(default)]
    audio: String, // the audio track the page played apart from the video, joined by ffmpeg
    #[serde(default)]
    alt: String, // the next freshest address for the same video: one retry when a signed one has expired
    #[serde(default)]
    referer: String,
    #[serde(default)]
    cookie: String,
}

fn hdr(name: &str, value: &str) -> Option<Header> {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).ok()
}

fn respond(req: Request, code: u16, body: &str, origin: Option<&str>) {
    let mut r = Response::from_string(body).with_status_code(code);
    if let Some(h) = hdr("Content-Type", "application/json") {
        r = r.with_header(h);
    }
    if let Some(o) = origin {
        for (k, v) in [
            ("Access-Control-Allow-Origin", o),
            ("Access-Control-Allow-Headers", "Content-Type, X-ShadowStep-Token"),
            ("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
            ("Vary", "Origin"),
        ] {
            if let Some(h) = hdr(k, v) {
                r = r.with_header(h);
            }
        }
    }
    let _ = req.respond(r);
}

fn header_value(req: &Request, name: &str) -> Option<String> {
    let name = name.to_string();
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(&name))
        .map(|h| h.value.as_str().to_string())
}

fn handle(mgr: &Arc<Manager>, token: &str, mut req: Request) {
    // block DNS-rebinding: the Host must be the loopback address we listen on
    let host_ok = matches!(
        header_value(&req, "Host").as_deref(),
        Some(h) if h == format!("127.0.0.1:{PORT}") || h == format!("localhost:{PORT}")
    );
    if !host_ok {
        return respond(req, 403, r#"{"ok":false,"error":"bad host"}"#, None);
    }
    let origin = header_value(&req, "Origin");
    let cors: Option<String> = match origin {
        None => None,
        Some(o) if o.starts_with("chrome-extension://") || o.starts_with("moz-extension://") => Some(o),
        Some(_) => return respond(req, 403, r#"{"ok":false,"error":"origin not allowed"}"#, None),
    };
    let cors = cors.as_deref();
    if *req.method() == Method::Options {
        return respond(req, 204, "", cors);
    }
    if header_value(&req, "X-ShadowStep-Token").as_deref() != Some(token) {
        return respond(req, 401, r#"{"ok":false,"error":"bad token"}"#, cors);
    }
    let path = req.url().split('?').next().unwrap_or("").to_string();
    let method = req.method().clone();
    match (method, path.as_str()) {
        (Method::Get, "/ping") => respond(req, 200, r#"{"ok":true,"app":"shadowstep"}"#, cors),
        // The sizes this video really offers, for the list on the button over it. The probe is the same one a download
        // runs, on this page, now: nothing is cached, so the list always belongs to the video it was asked about. It
        // takes seconds, so it answers from a thread of its own and the rest of the API keeps working while it waits.
        (Method::Post, "/pickable") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1 << 16).read_to_string(&mut body);
            let v = serde_json::from_str::<serde_json::Value>(&body).ok();
            let field = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(|x| x.as_str()).map(|s| s.to_string()).unwrap_or_default();
            let url = field("url");
            let cookie = field("cookie");
            let own_cors: Option<String> = cors.map(|c| c.to_string());
            let m = mgr.clone();
            thread::spawn(move || {
                let cors = own_cors.as_deref();
                if !crate::engine::is_single_video_page(&url) {
                    // a page that is not one video: the button sends the stream it was pressed on, so there is no
                    // list to offer here and saying otherwise would promise a size the app will not honour
                    return respond(req, 200, r#"{"ok":true,"pick":false,"sizes":[]}"#, cors);
                }
                // the probe needs the video tool, and on a machine that has never downloaded a video it is not there
                // yet: fetch it now and say so, so the pill can show that instead of pretending the video has no sizes
                if let Err(why) = m.ensure_tool() {
                    let body = if why.is_empty() {
                        r#"{"ok":true,"pick":false,"sizes":[],"audio":"","why":"tool"}"#.to_string()
                    } else {
                        format!("{{\"ok\":true,\"pick\":false,\"sizes\":[],\"audio\":\"\",\"why\":\"tool-failed\",\"detail\":{}}}", json_str(&why))
                    };
                    return respond(req, 200, &body, cors);
                }
                let (tx, rx) = std::sync::mpsc::channel();
                m.formats(url.clone(), url.clone(), cookie, move |r| {
                    let _ = tx.send(r);
                });
                // the probe stops itself at 20 s; this is only the backstop for a probe that never answers at all
                let (list, probe_err) = match rx.recv_timeout(std::time::Duration::from_secs(22)) {
                    Ok(Ok(l)) => (l, String::new()),
                    Ok(Err(e)) => (Vec::new(), e),
                    Err(_) => (Vec::new(), ("The site took too long to answer").to_string()),
                };
                if !probe_err.is_empty() {
                    // the app could not read the page: say that, with the reason, instead of an empty list that reads
                    // as a video with no sizes
                    let body = format!(
                        "{{\"ok\":true,\"pick\":false,\"sizes\":[],\"audio\":\"\",\"why\":\"probe\",\"detail\":{}}}",
                        json_str(&probe_err)
                    );
                    return respond(req, 200, &body, cors);
                }
                let mut sizes: Vec<String> = Vec::new();
                for c in list.iter().filter(|c| c.height > 0) {
                    sizes.push(format!("{{\"label\":{},\"fmt\":{}}}", json_str(&format!("{}p", c.height)), json_str(&c.id)));
                }
                // the sound on its own is not a size: it is named apart, so the list can put it after the heights
                let audio = list.iter().find(|c| c.height == 0 && !c.id.is_empty()).map(|c| c.id.clone()).unwrap_or_default();
                let out = format!(
                    "{{\"ok\":true,\"pick\":{},\"sizes\":[{}],\"audio\":{}}}",
                    !sizes.is_empty() || !audio.is_empty(),
                    sizes.join(","),
                    json_str(&audio)
                );
                respond(req, 200, &out, cors)
            });
        }
        (Method::Post, "/add") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1 << 20).read_to_string(&mut body);
            match serde_json::from_str::<AddReq>(&body) {
                Ok(a) if a.url.starts_with("http://") || a.url.starts_with("https://") || a.url.starts_with("magnet:") => {
                    let r = mgr.add_ext(a.url, AddOpts { referer: a.referer, cookie: a.cookie, filename: a.filename, force_media: false, gallery: a.gallery, src_file: String::new(), vq: a.vq.filter(|q| *q <= 4), fmt: clean_fmt(&a.fmt), src: String::new(), audio: String::new(), alt: String::new(), sniff: false });
                    let out = match r {
                        Some(id) => format!("{{\"ok\":true,\"id\":{}}}", id),
                        None => r#"{"ok":true,"queued":true}"#.to_string(),
                    };
                    respond(req, 200, &out, cors)
                }
                _ => respond(req, 400, r#"{"ok":false,"error":"bad request"}"#, cors),
            }
        }
        (Method::Post, "/handover") => {
            let mut body = String::new();
            let _ = req.as_reader().take(4096).read_to_string(&mut body);
            let theirs = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("build").and_then(|b| b.as_u64()))
                .unwrap_or(0);
            let mine: u64 = env!("SS_BUILD").parse().unwrap_or(0);
            if theirs > mine {
                mgr.request_quit(); // a newer ShadowStep is starting: close, it takes over
                respond(req, 200, r#"{"ok":true,"quit":true}"#, cors)
            } else {
                mgr.request_show();
                respond(req, 200, r#"{"ok":true}"#, cors)
            }
        }
        (Method::Post, "/show") => {
            mgr.request_show();
            respond(req, 200, r#"{"ok":true}"#, cors)
        }
        (Method::Post, "/media") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1 << 20).read_to_string(&mut body);
            match serde_json::from_str::<AddReq>(&body) {
                Ok(a) if a.url.starts_with("http://") || a.url.starts_with("https://") => {
                    // the cookies travel with this one request: they live in the item's memory only, are never
                    // written to disk, never shown and never logged, and are cleared once the attempt is over
                    let opts = AddOpts { referer: a.referer, cookie: a.cookie, filename: String::new(), force_media: !a.gallery, gallery: a.gallery, src_file: String::new(), vq: a.vq.filter(|q| *q <= 4), fmt: clean_fmt(&a.fmt), src: a.src, audio: String::new(), alt: String::new(), sniff: false };
                    // a video page the tool has to read opens the window, exactly as a typed link does: the quality row
                    // needs the site's real formats, and that is the only place they are shown
                    if !a.gallery {
                        mgr.ask_dialog(a.url, opts);
                        return respond(req, 200, r#"{"ok":true,"queued":true}"#, cors);
                    }
                    let r = mgr.add_ext(a.url, opts);
                    let out = match r {
                        Some(id) => format!("{{\"ok\":true,\"id\":{}}}", id),
                        None => r#"{"ok":true,"queued":true}"#.to_string(),
                    };
                    respond(req, 200, &out, cors)
                }
                _ => respond(req, 400, r#"{"ok":false,"error":"bad request"}"#, cors),
            }
        }
        (Method::Post, "/sniff") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1 << 20).read_to_string(&mut body);
            match serde_json::from_str::<SniffReq>(&body) {
                Ok(a) if a.url.starts_with("http://") || a.url.starts_with("https://") => {
                    // an address the page itself requested, so the cookies go with these requests only: they live in
                    // the item's memory, are never written to disk, never shown and never logged, and are dropped once
                    // the attempts are over
                    let r = mgr.add_ext(a.url, AddOpts { referer: a.referer, cookie: a.cookie, filename: String::new(), force_media: false, gallery: false, src_file: String::new(), vq: None, fmt: String::new(), src: String::new(), audio: a.audio, alt: a.alt, sniff: true });
                    let out = match r {
                        Some(id) => format!("{{\"ok\":true,\"id\":{}}}", id),
                        None => r#"{"ok":true,"queued":true}"#.to_string(),
                    };
                    respond(req, 200, &out, cors)
                }
                _ => respond(req, 400, r#"{"ok":false,"error":"bad request"}"#, cors),
            }
        }
        _ => respond(req, 404, r#"{"ok":false,"error":"not found"}"#, cors),
    }
}

pub fn start(mgr: Arc<Manager>, token: String) -> anyhow::Result<()> {
    let server = Server::http(("127.0.0.1", PORT)).map_err(|e| anyhow::anyhow!("{e}"))?;
    thread::spawn(move || {
        for req in server.incoming_requests() {
            handle(&mgr, &token, req);
        }
    });
    Ok(())
}
