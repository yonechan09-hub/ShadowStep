//! In-app update check and install.
//!
//! The repository is public, so the releases API needs no token: one small GET on startup and every few
//! hours, with an ETag so an unchanged answer costs nothing. The installer is verified against the SHA-256
//! digest GitHub itself publishes for the asset before anything is run.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

const API: &str = "https://api.github.com/repos/yonechan09-hub/ShadowStep/releases/latest";
const PAGE: &str = "https://github.com/yonechan09-hub/ShadowStep/releases";
const UA: &str = "ShadowStep-updater";

#[derive(Clone, Default)]
pub struct Info {
    pub version: String,
    pub tag: String,
    pub setup_url: String,
    pub setup_digest: String,
    pub zip_url: String,
    pub zip_digest: String,
    pub page: String,
    pub notes: String,      // the release body, a few plain lines for the bar
    pub notes_full: String, // the whole body, plain lines, for the What's new window
}

pub struct State {
    pub info: Mutex<Option<Info>>,
    pub busy: AtomicBool,
    pub dismissed: AtomicBool, // "Later": hidden until the next start
    pub etag: Mutex<String>,
    pub note: Mutex<String>, // last message, for the log and the popup
    pub win_shown: AtomicBool, // the What's new window has been opened this run
    pub progress: Mutex<(u64, u64)>, // bytes downloaded and the size the server announced, while the installer is fetched
    pub error: Mutex<String>,        // why the last attempt failed, empty when there is nothing to say
}

impl Default for State {
    fn default() -> Self {
        State {
            info: Mutex::new(None),
            busy: AtomicBool::new(false),
            dismissed: AtomicBool::new(false),
            etag: Mutex::new(String::new()),
            note: Mutex::new(String::new()),
            win_shown: AtomicBool::new(false),
            progress: Mutex::new((0, 0)),
            error: Mutex::new(String::new()),
        }
    }
}

fn note(st: &State, msg: impl Into<String>) {
    let msg = msg.into();
    crate::dbg_log(&format!("update: {}", msg));
    if let Ok(mut g) = st.note.lock() {
        *g = msg;
    }
}

fn settings_file(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

/// "Never" in the update bar writes this, so the app stops asking.
pub fn enabled(dir: &Path) -> bool {
    let t = std::fs::read_to_string(settings_file(dir)).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
    v.get("upd").and_then(|x| x.as_bool()).unwrap_or(true)
}

/// "Don't show this again" on the What's new window.
pub fn show_window(dir: &Path) -> bool {
    let t = std::fs::read_to_string(settings_file(dir)).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
    v.get("updwin").and_then(|x| x.as_bool()).unwrap_or(true)
}

pub fn set_show_window(dir: &Path, on: bool) {
    set_bool(dir, "updwin", on);
}

pub fn set_enabled(dir: &Path, on: bool) {
    set_bool(dir, "upd", on);
}

/// Write one switch into settings.json without touching anything else in the file.
fn set_bool(dir: &Path, key: &str, on: bool) {
    let p = settings_file(dir);
    let t = std::fs::read_to_string(&p).unwrap_or_default();
    let mut v: serde_json::Value = serde_json::from_str(&t).unwrap_or_else(|_| serde_json::json!({}));
    if !v.is_object() {
        v = serde_json::json!({});
    }
    v[key] = serde_json::json!(on);
    if let Ok(s) = serde_json::to_string_pretty(&v) {
        let _ = std::fs::write(&p, s);
    }
}

fn ver(s: &str) -> (u64, u64, u64) {
    let t = s.trim().trim_start_matches('v');
    let mut it = t.split(['.', '-', '+']);
    let a = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let b = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let c = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    (a, b, c)
}

/// The release body is markdown: turn it into short plain lines the bar can show.
fn strip_md(s: &str, max_lines: usize, max_chars: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    for raw in s.lines() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("```") || t.starts_with("<!--") || t.starts_with("Full Changelog") {
            continue;
        }
        let heading = t.starts_with('#');
        let mut l = t.trim_start_matches('#').trim().to_string();
        let bullet = l.starts_with("- ") || l.starts_with("* ");
        if bullet {
            l = l[2..].trim().to_string();
        }
        let l = l.replace("**", "").replace("__", "");
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        if heading {
            out.push(format!("{}:", l.trim_end_matches(':')));
        } else if bullet {
            out.push(format!("• {}", l));
        } else {
            out.push(l.to_string());
        }
    }
    // the window already says "What's new in vX": drop the body's own duplicate heading
    if out.first().map(|l| {
        let t = l.trim_end_matches(':').to_ascii_lowercase();
        t == "what's new" || t == "whats new" || t == "what’s new"
    }) == Some(true) {
        out.remove(0);
    }
    out.truncate(max_lines);
    let mut s = out.join("\n");
    if max_chars > 0 && s.chars().count() > max_chars {
        s = s.chars().take(max_chars).collect::<String>();
        if let Some(p) = s.rfind('\n') {
            s.truncate(p);
        }
        s.push('…');
    }
    s
}

fn parse(body: &str) -> Option<Info> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let tag = v.get("tag_name")?.as_str()?.to_string();
    let raw = v.get("body").and_then(|x| x.as_str()).unwrap_or("");
    let mut i = Info {
        version: tag.trim_start_matches('v').to_string(),
        tag,
        page: v.get("html_url").and_then(|x| x.as_str()).unwrap_or(PAGE).to_string(),
        notes: strip_md(raw, 6, 400),
        notes_full: strip_md(raw, usize::MAX, 0),
        ..Default::default()
    };
    for a in v.get("assets")?.as_array()? {
        let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let url = a.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let dig = a.get("digest").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if name.ends_with(".exe") {
            i.setup_url = url;
            i.setup_digest = dig;
        } else if name.ends_with(".zip") {
            i.zip_url = url;
            i.zip_digest = dig;
        }
    }
    if i.setup_url.is_empty() {
        return None;
    }
    Some(i)
}

fn client(secs: u64) -> Option<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(secs))
        .user_agent(UA)
        .build()
        .ok()
}

pub fn check(dir: &Path, st: &Arc<State>) {
    if !enabled(dir) {
        return;
    }
    let Some(cl) = client(20) else { return };
    let etag = st.etag.lock().map(|e| e.clone()).unwrap_or_default();
    let mut rq = cl.get(API).header("Accept", "application/vnd.github+json");
    if !etag.is_empty() {
        rq = rq.header("If-None-Match", etag);
    }
    let resp = match rq.send() {
        Ok(r) => r,
        Err(e) => return note(st, format!("check failed: {}", e)),
    };
    if resp.status().as_u16() == 304 {
        return; // nothing new since the last check
    }
    if !resp.status().is_success() {
        return note(st, format!("check: HTTP {}", resp.status()));
    }
    if let Some(e) = resp.headers().get("etag").and_then(|v| v.to_str().ok()) {
        if let Ok(mut g) = st.etag.lock() {
            *g = e.to_string();
        }
    }
    let body = match resp.text() {
        Ok(t) => t,
        Err(_) => return,
    };
    let Some(info) = parse(&body) else {
        return note(st, "the newest release has no installer attached".to_string());
    };
    if ver(&info.version) > ver(env!("CARGO_PKG_VERSION")) {
        note(st, format!("new version {} (this is {})", info.version, env!("CARGO_PKG_VERSION")));
        if let Ok(mut g) = st.info.lock() {
            *g = Some(info);
        }
    }
}

/// Check on startup, then every six hours.
pub fn spawn(dir: PathBuf, st: Arc<State>) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(15));
        loop {
            check(&dir, &st);
            for _ in 0..2160 {
                std::thread::sleep(Duration::from_secs(10)); // six hours, in small steps
            }
        }
    });
}

/// The installer download. It reports how far it has got, and it gives up rather than sitting there: the whole request
/// has a minute, which is many times what 8 MB needs, so a stalled connection ends as a failure the window can show.
fn download(url: &str, to: &Path, st: &State) -> Result<(), String> {
    let cl = client(60).ok_or_else(|| "no http client".to_string())?;
    let mut r = cl.get(url).send().map_err(|e| if e.is_timeout() { "the download timed out".to_string() } else { e.to_string() })?;
    if !r.status().is_success() {
        return Err(format!("the release server answered HTTP {}", r.status()));
    }
    let total = r.content_length().unwrap_or(0);
    if let Ok(mut g) = st.progress.lock() {
        *g = (0, total);
    }
    let mut f = std::fs::File::create(to).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 64 * 1024];
    let mut got: u64 = 0;
    loop {
        let n = match r.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                return Err(if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock {
                    "the download stopped and did not continue".to_string()
                } else {
                    e.to_string()
                })
            }
        };
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        got += n as u64;
        if let Ok(mut g) = st.progress.lock() {
            *g = (got, total);
        }
    }
    if total > 0 && got < total {
        return Err(format!("the download stopped after {:.1} MB of {:.1} MB", got as f64 / 1_048_576.0, total as f64 / 1_048_576.0));
    }
    Ok(())
}

fn verify(file: &Path, digest: &str) -> Result<bool, String> {
    let want = digest.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    if want.is_empty() {
        return Err("the release has no sha256 digest for this file".to_string());
    }
    let mut f = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()) == want)
}

/// Download the new build, verify it, and hand over to the installer.
/// Portable builds are not self-replaced (a running exe cannot overwrite itself): the new zip is downloaded
/// and its folder is opened, so the user unzips it wherever they keep ShadowStep.
pub fn install(dir: PathBuf, st: Arc<State>) {
    if st.busy.swap(true, Ordering::Relaxed) {
        return;
    }
    let info = st.info.lock().ok().and_then(|g| g.clone());
    let Some(info) = info else {
        st.busy.store(false, Ordering::Relaxed);
        return;
    };
    let portable = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("portable.txt").exists()))
        .unwrap_or(false);
    let tmp = std::env::temp_dir().join("ShadowStep-update");
    let _ = std::fs::create_dir_all(&tmp);
    let (url, digest, file) = if portable {
        (info.zip_url.clone(), info.zip_digest.clone(), tmp.join("ShadowStep-portable-win64.zip"))
    } else {
        (info.setup_url.clone(), info.setup_digest.clone(), tmp.join("ShadowStep-setup-win64.exe"))
    };
    note(&st, format!("downloading {}", info.version));
    if let Ok(mut g) = st.error.lock() {
        g.clear();
    }
    if let Ok(mut g) = st.progress.lock() {
        *g = (0, 0);
    }
    if let Err(e) = download(&url, &file, &st) {
        note(&st, format!("download failed: {}", e));
        if let Ok(mut g) = st.error.lock() {
            *g = format!("The update did not download: {}. Press Download now to try again.", e);
        }
        st.busy.store(false, Ordering::Relaxed);
        return;
    }
    match verify(&file, &digest) {
        Ok(true) => {}
        Ok(false) => {
            let _ = std::fs::remove_file(&file);
            note(&st, "the download did not match the published SHA-256, so it was deleted".to_string());
            st.busy.store(false, Ordering::Relaxed);
            return;
        }
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            note(&st, format!("could not verify the download: {}", e));
            st.busy.store(false, Ordering::Relaxed);
            return;
        }
    }
    if portable {
        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", file.display())).spawn();
        note(&st, "the new portable zip is downloaded and its folder is open".to_string());
        st.busy.store(false, Ordering::Relaxed);
        return;
    }
    match std::process::Command::new(&file).args(["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"]).spawn() {
        Ok(_) => {
            note(&st, "the installer is running".to_string());
            // the installer closes this copy and starts the new one; settings stay in %APPDATA%
            std::thread::sleep(Duration::from_millis(800));
            let _ = dir;
            std::process::exit(0);
        }
        Err(e) => {
            note(&st, format!("could not start the installer: {}", e));
            st.busy.store(false, Ordering::Relaxed);
        }
    }
}
