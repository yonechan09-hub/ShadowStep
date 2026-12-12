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
        // whether a size can be picked for a page: answered by the same function the download itself asks, so the
        // extension can never promise something the app will not do
        (Method::Post, "/pickable") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1 << 16).read_to_string(&mut body);
            let url = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v.get("url").and_then(|x| x.as_str()).map(|s| s.to_string())).unwrap_or_default();
            let pick = crate::engine::is_single_video_page(&url);
            let out = format!("{{\"ok\":true,\"pick\":{}}}", pick);
            respond(req, 200, &out, cors)
        }
        (Method::Post, "/add") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1 << 20).read_to_string(&mut body);
            match serde_json::from_str::<AddReq>(&body) {
                Ok(a) if a.url.starts_with("http://") || a.url.starts_with("https://") || a.url.starts_with("magnet:") => {
                    let r = mgr.add_ext(a.url, AddOpts { referer: a.referer, cookie: a.cookie, filename: a.filename, force_media: false, gallery: a.gallery, src_file: String::new(), vq: a.vq.filter(|q| *q <= 4), fmt: String::new(), src: String::new(), audio: String::new(), alt: String::new(), sniff: false });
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
                    let opts = AddOpts { referer: a.referer, cookie: a.cookie, filename: String::new(), force_media: !a.gallery, gallery: a.gallery, src_file: String::new(), vq: a.vq.filter(|q| *q <= 4), fmt: String::new(), src: a.src, audio: String::new(), alt: String::new(), sniff: false };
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
