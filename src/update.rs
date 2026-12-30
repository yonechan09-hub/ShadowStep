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
const RELEASE_BASE: &str = "https://github.com/yonechan09-hub/ShadowStep/releases";
/// The one extension asset the app downloads. Exact, never "any .xpi": a temporary asset with that suffix once took
/// its place and the button answered 404.
const XPI_NAME: &str = "shadowstep-firefox.xpi";
const UA: &str = "ShadowStep-updater";

/// The extension version this build ships, read from the manifest at compile time so it can never drift from the
/// folder the exe was built with.
const EXT_MANIFEST: &str = include_str!("../extension/firefox/manifest.json");

pub fn bundled_ext() -> String {
    serde_json::from_str::<serde_json::Value>(EXT_MANIFEST)
        .ok()
        .and_then(|v| v.get("version").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

/// The extension the newest release carries.
#[derive(Clone, Default)]
pub struct Ext {
    pub version: String,
    pub url: String,
    pub digest: String,
}

/// What one "Check for updates" press found, for the answer in the sidebar. An empty `*_new` means "nothing newer",
/// and a non-empty `err` means the release page could not be read at all.
#[derive(Clone, Default)]
pub struct Report {
    pub app_now: String,
    pub app_new: String,
    pub ext_now: String,
    pub ext_new: String,
    pub err: String,
}

#[derive(Clone, Default)]
pub struct Info {
    pub version: String,
    pub tag: String,
    pub setup_url: String,
    pub setup_digest: String,
    pub zip_url: String,
    pub zip_digest: String,
    pub xpi_url: String,
    pub xpi_digest: String,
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
    pub latest: Mutex<Option<Info>>, // the newest release as parsed, whatever its version
    pub ext: Mutex<Option<Ext>>,     // the extension that release carries
    pub ext_new: AtomicBool,         // the release carries a newer extension than this build does
    pub ext_busy: AtomicBool,        // the extension is being fetched
    pub ext_dismissed: AtomicBool,   // the extension notice was closed this run
    pub ext_note: Mutex<String>,     // where the downloaded extension went, for the line in Settings
    pub ext_started: Mutex<Option<std::time::Instant>>, // when the extension fetch began
    pub checking: AtomicBool,        // a manual "Check for updates" press is running
    pub report: Mutex<Report>,       // what that press found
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
            latest: Mutex::new(None),
            ext: Mutex::new(None),
            ext_new: AtomicBool::new(false),
            ext_busy: AtomicBool::new(false),
            ext_dismissed: AtomicBool::new(false),
            ext_note: Mutex::new(String::new()),
            ext_started: Mutex::new(None),
            checking: AtomicBool::new(false),
            report: Mutex::new(Report::default()),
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

pub fn set_show_window(dir: &Path, on: bool) -> Result<(), String> {
    set_bool(dir, "updwin", on)
}

pub fn set_enabled(dir: &Path, on: bool) -> Result<(), String> {
    set_bool(dir, "upd", on)
}

/// Write one switch into settings.json without touching anything else in the file. This goes through
/// the shared atomic writer (engine::update_settings_json), the same one the Settings window uses:
/// the old version here replaced a settings.json it could not parse with `{}` plus this one switch,
/// throwing every other setting away, and wrote the file in place where a crash could tear it. Now
/// an unparseable file is left exactly as it is and the failure is returned for the caller to show.
fn set_bool(dir: &Path, key: &str, on: bool) -> Result<(), String> {
    set_value(dir, key, serde_json::json!(on))
}

/// One string value in settings.json, without touching the rest of the file.
fn set_str(dir: &Path, key: &str, val: &str) {
    // these record what the extension check learned; a failure only means it is learned again next
    // time, so it is logged rather than shown — but the file is still never clobbered (see set_bool)
    if let Err(e) = set_value(dir, key, serde_json::json!(val)) {
        crate::dbg_log(&format!("update: could not save {key} in settings.json: {e}"));
    }
}

fn set_value(dir: &Path, key: &str, val: serde_json::Value) -> Result<(), String> {
    crate::engine::update_settings_json(&settings_file(dir), |root| {
        root.insert(key.to_string(), val);
    })
    .map_err(|e| e.to_string())
}

fn get_str(dir: &Path, key: &str) -> String {
    let t = std::fs::read_to_string(settings_file(dir)).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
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
        } else if name == XPI_NAME && i.xpi_url.is_empty() {
            // the one asset the app ever downloads. Matching the exact name and stopping at the first hit keeps a
            // stray .xpi on the release from taking its place, and the address is rebuilt from the canonical
            // latest/download path rather than trusting the one the API handed back
            i.xpi_url = format!("{}/latest/download/{}", RELEASE_BASE, XPI_NAME);
            i.xpi_digest = dig;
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
        .connect_timeout(Duration::from_secs(10))
        .user_agent(UA)
        .build()
        .ok()
}

/// One look at the release page. `force` is the Check for updates press: it ignores the stored ETag and the "never"
/// switch, because the press is the answer to that switch.
fn run(dir: &Path, st: &Arc<State>, force: bool) -> Report {
    let mut rep = Report { app_now: env!("CARGO_PKG_VERSION").to_string(), ext_now: known_ext_now(dir), ..Default::default() };
    let Some(cl) = client(20) else {
        rep.err = "no connection could be made".to_string();
        return rep;
    };
    let etag = st.etag.lock().map(|e| e.clone()).unwrap_or_default();
    let mut rq = cl.get(API).header("Accept", "application/vnd.github+json");
    if !force && !etag.is_empty() {
        rq = rq.header("If-None-Match", etag);
    }
    let resp = match rq.send() {
        Ok(r) => r,
        Err(e) => {
            rep.err = if e.is_timeout() { "the release page did not answer".to_string() } else { "the release page could not be reached".to_string() };
            return rep;
        }
    };
    if resp.status().as_u16() == 304 {
        // nothing changed, but the address the button uses is rebuilt from the canonical path every time, so a dead
        // one can never be held for the rest of the run
        if let Ok(mut g) = st.ext.lock() {
            if let Some(e) = g.as_mut() {
                e.url = format!("{}/latest/download/{}", RELEASE_BASE, XPI_NAME);
            }
        }
        return rep; // nothing changed since the last check
    }
    if !resp.status().is_success() {
        rep.err = "the release page did not answer properly".to_string();
        return rep;
    }
    if let Some(e) = resp.headers().get("etag").and_then(|v| v.to_str().ok()) {
        if let Ok(mut g) = st.etag.lock() {
            *g = e.to_string();
        }
    }
    let body = match resp.text() {
        Ok(t) => t,
        Err(_) => {
            rep.err = "the release page stopped halfway".to_string();
            return rep;
        }
    };
    let Some(info) = parse(&body) else {
        rep.err = "the newest release has no installer attached".to_string();
        return rep;
    };
    if ver(&info.version) > ver(env!("CARGO_PKG_VERSION")) {
        rep.app_new = info.version.clone();
    }
    // the extension is read from the xpi the release carries, never from the release number, which moves even when
    // the extension does not
    let (now, new) = learn_ext(dir, st, &info);
    rep.ext_now = now;
    rep.ext_new = new.unwrap_or_default();
    if let Ok(mut g) = st.latest.lock() {
        *g = Some(info);
    }
    rep
}

/// Learn the extension version from the xpi on the release. The file is fetched only when the asset itself changed,
/// so an app-only release costs one small JSON call and nothing else.
fn learn_ext(dir: &Path, st: &Arc<State>, info: &Info) -> (String, Option<String>) {
    let now = known_ext_now(dir);
    if info.xpi_url.is_empty() {
        return (now, None);
    }
    let digest = info.xpi_digest.clone();
    let seen = get_str(dir, "ext_digest");
    let cached = get_str(dir, "ext_ver");
    let version = if !digest.is_empty() && digest == seen && !cached.is_empty() {
        cached
    } else {
        match fetch(&info.xpi_url) {
            Ok(b) => match xpi_version(&b) {
                Some(v) => {
                    set_str(dir, "ext_digest", &digest);
                    set_str(dir, "ext_ver", &v);
                    v
                }
                None => cached,
            },
            Err(_) => cached,
        }
    };
    if let Ok(mut g) = st.ext.lock() {
        *g = Some(Ext { version: version.clone(), url: info.xpi_url.clone(), digest });
    }
    if !version.is_empty() && ver(&version) > ver(&now) {
        return (now, Some(version));
    }
    (now, None)
}

/// The extension version this install is at: the newer of what the exe ships and what the app itself fetched for him.
fn known_ext_now(dir: &Path) -> String {
    let b = bundled_ext();
    let got = get_str(dir, "ext_got");
    if !got.is_empty() && ver(&got) > ver(&b) {
        got
    } else {
        b
    }
}

fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let cl = client(40).ok_or_else(|| "no http client".to_string())?;
    let mut r = cl.get(url).send().map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("the release server answered HTTP {}", r.status()));
    }
    let mut out = Vec::new();
    r.read_to_end(&mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The version inside an xpi, read straight out of the zip's own manifest.json: the file is the only thing that
/// really knows, so no name and no release note can disagree with it.
fn xpi_version(z: &[u8]) -> Option<String> {
    let n = z.len();
    if n < 22 {
        return None;
    }
    let rd16 = |o: usize| -> Option<u16> { z.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])) };
    let rd32 = |o: usize| -> Option<u32> { z.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) };
    // the end-of-central-directory record, walking back from the end (its comment is at most 64 KB)
    let low = n.saturating_sub(66_000);
    let mut e = None;
    let mut i = n - 22;
    loop {
        if z[i] == 0x50 && z[i + 1] == 0x4b && z[i + 2] == 0x05 && z[i + 3] == 0x06 {
            e = Some(i);
            break;
        }
        if i == low {
            break;
        }
        i -= 1;
    }
    let e = e?;
    let count = rd16(e + 10)? as usize;
    let mut p = rd32(e + 16)? as usize;
    for _ in 0..count {
        if rd32(p)? != 0x0201_4b50 {
            return None;
        }
        let method = rd16(p + 10)?;
        let csize = rd32(p + 20)? as usize;
        let nlen = rd16(p + 28)? as usize;
        let xlen = rd16(p + 30)? as usize;
        let clen = rd16(p + 32)? as usize;
        let lho = rd32(p + 42)? as usize;
        let name = z.get(p + 46..p + 46 + nlen)?;
        if name == b"manifest.json" {
            // the data starts after the local header, whose own name and extra lengths can differ from the
            // central directory's
            let lnlen = rd16(lho + 26)? as usize;
            let lxlen = rd16(lho + 28)? as usize;
            let d0 = lho + 30 + lnlen + lxlen;
            let raw = z.get(d0..d0.checked_add(csize)?)?;
            let text = if method == 0 {
                raw.to_vec()
            } else if method == 8 {
                let mut out = Vec::new();
                flate2::read::DeflateDecoder::new(raw).read_to_end(&mut out).ok()?;
                out
            } else {
                return None;
            };
            let v: serde_json::Value = serde_json::from_slice(&text).ok()?;
            return v.get("version").and_then(|x| x.as_str()).map(|s| s.to_string());
        }
        p = p.checked_add(46 + nlen + xlen + clen)?;
    }
    None
}

fn apply(st: &Arc<State>, rep: Report) {
    if !rep.err.is_empty() {
        note(st, rep.err.clone());
    }
    if !rep.app_new.is_empty() {
        if let Some(i) = st.latest.lock().ok().and_then(|g| g.clone()) {
            note(st, format!("new version {} (this is {})", i.version, env!("CARGO_PKG_VERSION")));
            if let Ok(mut g) = st.info.lock() {
                *g = Some(i);
            }
        }
    }
    if !rep.ext_new.is_empty() {
        st.ext_new.store(true, Ordering::Relaxed);
        note(st, format!("the extension is {} (this build ships {})", rep.ext_new, rep.ext_now));
    }
    if let Ok(mut g) = st.report.lock() {
        *g = rep;
    }
}

pub fn check(dir: &Path, st: &Arc<State>) {
    if !enabled(dir) {
        return;
    }
    let rep = run(dir, st, false);
    apply(st, rep);
}

/// The Check for updates press: one fresh look at the app and the extension, and the answer for the sidebar.
pub fn check_now(dir: PathBuf, st: Arc<State>) {
    if st.checking.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        let rep = run(&dir, &st, true);
        apply(&st, rep);
        st.checking.store(false, Ordering::Relaxed);
    });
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

/// Where the extension is saved: the folder the app already downloads into, so it sits with everything else.
fn ext_folder(dir: &Path) -> PathBuf {
    let t = std::fs::read_to_string(settings_file(dir)).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or(serde_json::Value::Null);
    let d = v.get("dir").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if d.is_empty() {
        dir.to_path_buf()
    } else {
        PathBuf::from(d)
    }
}

fn open_file(p: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(p)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: no console flash behind the browser prompt
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}

/// Fetch the signed extension from the release and hand it to the browser. The answer is one plain sentence, because
/// both callers (the button and the setup screen) only have room for that.
pub fn get_ext_now(dir: &Path, st: &Arc<State>) -> Result<String, String> {
    let mut target = st.ext.lock().ok().and_then(|g| g.clone());
    if target.is_none() {
        // a press before any check has run: ask the release page first
        let _ = run(dir, st, true);
        target = st.ext.lock().ok().and_then(|g| g.clone());
    }
    let Some(t) = target else {
        return Err("the newest release does not carry the extension right now".to_string());
    };
    let folder = ext_folder(dir);
    // Firefox keeps the file it installed mapped, and Windows then refuses to write over that name at all
    // ("user-mapped section open"). So the name carries the version, and a name that is held is simply skipped: the
    // file that gets written is always a new one, and it is the one that is opened.
    let stem = if t.version.is_empty() {
        "shadowstep-firefox".to_string()
    } else {
        format!("shadowstep-firefox-{}", t.version)
    };
    let mut file = None;
    for n in 1..=9 {
        let name = if n == 1 { format!("{}.xpi", stem) } else { format!("{}-{}.xpi", stem, n) };
        let cand = folder.join(name);
        // File::create tells us at once whether this name can be written: a name Firefox still holds fails here, and
        // the next one is tried. A name that is free is reused, so repeated presses do not litter the folder.
        match std::fs::File::create(&cand) {
            Ok(_) => {
                file = Some(cand);
                break;
            }
            Err(_) => continue,
        }
    }
    let Some(file) = file else {
        return Err("Windows would not let the app save the file in that folder".to_string());
    };
    if let Err(e) = download(&t.url, &file, st) {
        let _ = std::fs::remove_file(&file); // do not leave an empty file behind under a name that looked free
        return Err(e);
    }
    match verify(&file, &t.digest) {
        Ok(true) => {}
        Ok(false) => {
            let _ = std::fs::remove_file(&file);
            return Err("the download did not match the published SHA-256, so it was deleted".to_string());
        }
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            return Err(format!("the download could not be checked: {}", e));
        }
    }
    if !t.version.is_empty() {
        // what he has now, so the notice does not keep asking for the same file
        set_str(dir, "ext_got", &t.version);
    }
    st.ext_new.store(false, Ordering::Relaxed);
    open_file(&file);
    Ok(format!("Saved {} and opened it. Firefox asks you to add it.", file.display()))
}

pub fn get_ext(dir: PathBuf, st: Arc<State>) {
    if st.ext_busy.swap(true, Ordering::Relaxed) {
        return;
    }
    if let Ok(mut g) = st.ext_started.lock() {
        *g = Some(std::time::Instant::now());
    }
    std::thread::spawn(move || {
        // whatever happens inside, the line ends up saying something: a panic is not allowed to leave the button
        // sitting on "Downloading..." with nothing behind it
        let msg = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| get_ext_now(&dir, &st))) {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => format!("The extension did not download: {}.", e),
            Err(_) => "The extension did not download: something went wrong inside the app. Press it again to retry."
                .to_string(),
        };
        if let Ok(mut g) = st.ext_note.lock() {
            *g = msg;
        }
        if let Ok(mut g) = st.ext_started.lock() {
            *g = None;
        }
        st.ext_busy.store(false, Ordering::Relaxed);
    });
}

/// A last guard for the UI: a fetch that has run longer than any honest download needs ends in a sentence instead of a
/// spinner, and the flag is cleared so the button works again.
pub fn ext_watchdog(st: &Arc<State>) -> Option<String> {
    if !st.ext_busy.load(Ordering::Relaxed) {
        return None;
    }
    let started = st.ext_started.lock().ok().and_then(|g| *g);
    let Some(t) = started else { return None };
    if t.elapsed() < Duration::from_secs(90) {
        return None;
    }
    if let Ok(mut g) = st.ext_started.lock() {
        *g = None;
    }
    st.ext_busy.store(false, Ordering::Relaxed);
    let line = "The extension did not download: it took too long. Press it again to retry.".to_string();
    if let Ok(mut g) = st.ext_note.lock() {
        *g = line.clone();
    }
    Some(line)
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
    let mut f = std::fs::File::create(to).map_err(|e| match e.kind() {
        // Windows says "os error 1224" here, which is not a sentence anyone should have to read
        std::io::ErrorKind::PermissionDenied => "Windows would not let the app write that file".to_string(),
        _ => "the file could not be written in that folder".to_string(),
    })?;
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
