#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod engine;
mod update;

use engine::*;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
    time::{Duration, Instant},
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

slint::include_modules!();

/// "128.1 MB/s" split into the number and the unit, so the unit can be drawn smaller next to it.
fn speed_parts(n: f64) -> (String, String) {
    let s = fmt_size(n);
    match s.rsplit_once(' ') {
        Some((a, b)) => (a.to_string(), format!("{}/s", b)),
        None => (s, "/s".to_string()),
    }
}

/// The server a transfer comes from, shown under its name: "releases.ubuntu.com".
/// Magnet links and local files have no server, so they show nothing.
fn host_of(url: &str) -> String {
    let rest = match url.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") => rest,
        _ => return String::new(),
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match host.rsplit_once('@') {
        Some((_, h)) => h,
        None => host,
    };
    let host = host.split(':').next().unwrap_or("");
    let host = host.strip_prefix("www.").unwrap_or(host);
    host.to_string()
}

fn fmt_size(n: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{:.0} B", v)
    } else {
        format!("{:.1} {}", v, units[i])
    }
}

/// The name shown for a queue.
fn qname(_id: i64, name: &str) -> String {
    name.to_string()
}

fn fmt_eta(s: f64) -> String {
    let s = s as u64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{}s", s)
    }
}

/// Time left as HH:MM:SS (for the cards).
fn fmt_clock(s: f64) -> String {
    let s = s as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

fn make_icon() -> Icon {
    // the tray / taskbar icon is the app logo (assets/tray.rgba = assets/logo, 32x32 RGBA, drawn from the same geometry)
    Icon::from_rgba(include_bytes!("../assets/tray.rgba").to_vec(), 32, 32).expect("tray icon")
}

#[cfg(windows)]
fn hidden(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
}
#[cfg(not(windows))]
fn hidden(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd
}

fn open_file(p: &Path) {
    let _ = hidden(std::process::Command::new("cmd").args(["/C", "start", ""]).arg(p)).spawn();
}

/// A folder (a finished torrent) is opened itself, a file is shown selected inside its folder, and a path that is
/// gone falls back to its folder. The /select argument is quoted by hand on purpose: Rust would put the quotes
/// around the whole "/select,C:\\path with spaces" and Explorer then ignores it and opens Documents instead.
fn open_folder(p: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let fix = |x: &Path| x.to_string_lossy().replace('/', "\\");
        let mut c = std::process::Command::new("explorer");
        if p.is_dir() {
            c.raw_arg(format!("\"{}\"", fix(p)));
        } else if p.exists() {
            c.raw_arg(format!("/select,\"{}\"", fix(p)));
        } else if let Some(par) = p.parent() {
            c.raw_arg(format!("\"{}\"", fix(par)));
        } else {
            return;
        }
        let _ = c.spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = p;
    }
}


// ---------------------------------------------------------------------------
// Settings (settings.json in %APPDATA%\ShadowStep)
// ---------------------------------------------------------------------------
struct Settings {
    dir: Option<PathBuf>,
    tmp_dir: Option<PathBuf>,
    proxy: String,
    conns: i32,
    limit_kb: i32,
    finish: i32,
    ask: bool,
    sort: bool,
    clip: bool,
    startup: bool,
    hd: bool,
    sound: bool,
    magnet: bool,
    popup: bool,
    vq: i32,
    accent: i32,
    theme: i32,
    bt_peers: i32,
    done_win: bool,
    toast: bool,
    bt_ask: bool,
    sched_start: String,
    sched_stop: String,
    // the download table's column widths, as "name,status,speed,size,peers,eta"
    cols: String,
}

fn load_settings(dir: &Path) -> Settings {
    let v: serde_json::Value = std::fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::Value::Null);
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
    // the folder was never changed: sorting new downloads into type folders is on by default then
    let folder_untouched = v.get("dir").and_then(|x| x.as_str()).map(|x| x.trim().is_empty()).unwrap_or(true);
    let n = |k: &str, d: i64| v.get(k).and_then(|x| x.as_i64()).unwrap_or(d);
    Settings {
        dir: v.get("dir").and_then(|x| x.as_str()).filter(|x| !x.trim().is_empty()).map(PathBuf::from),
        tmp_dir: v.get("tmp_dir").and_then(|x| x.as_str()).filter(|x| !x.trim().is_empty()).map(PathBuf::from),
        proxy: v.get("proxy").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        conns: n("conns", 16).clamp(1, 24) as i32,
        // KB/s, decimal (1 MB/s = 1000 KB/s). Older files only have limit_mb: read it the same way
        limit_kb: v
            .get("limit_kb")
            .and_then(|x| x.as_i64())
            .unwrap_or_else(|| n("limit_mb", 0).saturating_mul(1000))
            .clamp(0, 1_000_000) as i32,
        finish: n("finish", 0).clamp(0, 3) as i32,
        ask: v.get("ask").and_then(|x| x.as_bool()).unwrap_or(true),
        sort: v.get("sort").and_then(|x| x.as_bool()).unwrap_or(folder_untouched),
        clip: b("clip"),
        startup: v.get("startup").and_then(|x| x.as_bool()).unwrap_or(true),
        hd: b("hd"),
        sound: v.get("sound").and_then(|x| x.as_bool()).unwrap_or(true),
        magnet: b("magnet"),
        popup: v.get("popup").and_then(|x| x.as_bool()).unwrap_or(true),
        vq: n("vq", 0).clamp(0, 4) as i32,
        accent: n("accent", 0).clamp(0, 5) as i32,
        theme: n("theme", 1).clamp(1, 2) as i32,
        bt_peers: n("bt_peers", 150).clamp(10, 500) as i32,
        done_win: v.get("done_win").and_then(|x| x.as_bool()).unwrap_or(true),
        toast: v.get("toast").and_then(|x| x.as_bool()).unwrap_or(true),
        bt_ask: v.get("bt_ask").and_then(|x| x.as_bool()).unwrap_or(true),
        sched_start: v.get("sched_start").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        sched_stop: v.get("sched_stop").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        cols: v.get("cols").and_then(|x| x.as_str()).unwrap_or("").to_string(),
    }
}

fn push_settings(u: &MainWindow, s: &Settings, default_dir: &Path, tmp_default: &Path) {
    u.set_folder_text(default_dir.to_string_lossy().to_string().into());
    u.set_temp_text(s.tmp_dir.clone().unwrap_or_else(|| tmp_default.to_path_buf()).to_string_lossy().to_string().into());
    u.set_proxy_text(s.proxy.clone().into());
    u.set_conns(s.conns);
    u.set_limit_kb(s.limit_kb);
    u.set_limit_on(s.limit_kb > 0);
    u.set_finish(s.finish);
    u.set_opt_ask(s.ask);
    u.set_opt_sort(s.sort);
    u.set_opt_clip(s.clip);
    u.set_opt_startup(s.startup);
    u.set_opt_hd(s.hd);
    u.set_opt_sound(s.sound);
    u.set_opt_magnet(s.magnet);
    u.set_opt_popup(s.popup);
    u.set_opt_vq(s.vq);
    u.set_accent_kind(s.accent);
    u.set_accent_saved(s.accent);
    u.set_theme_pref(s.theme);
    u.set_dark_mode(s.theme == 2);
    u.set_bt_peers(s.bt_peers);
    u.set_opt_donewin(s.done_win);
    u.set_opt_toast(s.toast);
    u.set_opt_btask(s.bt_ask);
    u.set_sched_start(s.sched_start.clone().into());
    u.set_sched_stop(s.sched_stop.clone().into());
    apply_cols(u, &s.cols);
}

/// The column widths of the download table. Stored as "name,status,speed,size,peers,eta" in
/// logical pixels; anything missing or out of range falls back to the default for that column.
fn apply_cols(u: &MainWindow, spec: &str) {
    // the last value is the Completed column: it was added after the others, so an older six-value
    // spec still means exactly what it meant and the new column keeps its default
    let mut w = [170.0f32, 200.0, 150.0, 142.0, 143.0, 150.0, 132.0];
    for (i, part) in spec.split(',').take(7).enumerate() {
        if let Ok(v) = part.trim().parse::<f32>() {
            if (110.0..=900.0).contains(&v) {
                w[i] = v;
            }
        }
    }
    u.set_cw_name(w[0]);
    u.set_cw_status(w[1]);
    u.set_cw_speed(w[2]);
    u.set_cw_size(w[3]);
    u.set_cw_peers(w[4]);
    u.set_cw_eta(w[5]);
    u.set_cw_done(w[6]);
}

fn cols_spec(u: &MainWindow) -> String {
    format!(
        "{},{},{},{},{},{},{}",
        u.get_cw_name().round() as i32,
        u.get_cw_status().round() as i32,
        u.get_cw_speed().round() as i32,
        u.get_cw_size().round() as i32,
        u.get_cw_peers().round() as i32,
        u.get_cw_eta().round() as i32,
        u.get_cw_done().round() as i32
    )
}

/// A drag writes the column widths and nothing else: the Settings window may be open with fields
/// the user has not saved yet, and those must not be committed by dragging a divider. The write is
/// the shared atomic one (engine::update_settings_json): it keeps every other key, never leaves a
/// torn file, and refuses to touch a settings.json it cannot parse instead of replacing it with
/// only the column widths.
fn save_cols(dir: &Path, u: &MainWindow) {
    let cols = cols_spec(u);
    if let Err(e) = update_settings_json(&dir.join("settings.json"), |j| {
        j.insert("cols".to_string(), serde_json::Value::String(cols));
    }) {
        u.set_toast(format!("Could not save the column widths: {}", e).into());
    }
}

fn apply_settings(m: &Arc<Manager>, u: &MainWindow) {
    let f = u.get_folder_text().trim().to_string();
    if !f.is_empty() {
        let p = PathBuf::from(&f);
        if std::fs::create_dir_all(&p).is_ok() {
            m.set_dir(p);
        }
    }
    let t = u.get_temp_text().trim().to_string();
    if !t.is_empty() && !m.set_tmp_dir(PathBuf::from(&t)) {
        u.set_toast(("That temp folder can not be used").to_string().into());
    }
    m.set_connections(u.get_conns().max(1) as usize);
    m.set_limit_kb(u.get_limit_kb().max(0) as u64);
    m.set_sort(u.get_opt_sort());
    m.set_ask(u.get_opt_ask());
    m.set_hd(u.get_opt_hd());
    m.set_popup(u.get_opt_popup());
    m.set_vquality(u.get_opt_vq().clamp(0, 4) as u8);
    m.set_bt_peers(u.get_bt_peers().max(1) as usize);
    m.set_bt_ask(u.get_opt_btask());
    m.set_schedule(parse_hhmm(u.get_sched_start().as_str()), parse_hhmm(u.get_sched_stop().as_str()));
}

/// The type a download belongs to: 1 HTTP/file, 2 torrent, 3 video, 4 image gallery.
/// The sidebar counters and the type filters both call this, so they cannot disagree.
fn ttype_of(torrent: bool, gallery: bool, media: bool) -> i32 {
    if torrent {
        2
    } else if gallery {
        4
    } else if media {
        3
    } else {
        1
    }
}

/// True when the settings reached the disk. A failure is shown, and the caller must not mark the
/// window's choices as saved: they only live in this run until the file accepts them.
fn save_settings(dir: &Path, u: &MainWindow) -> bool {
    let j = serde_json::json!({
        "dir": u.get_folder_text().to_string(),
        "tmp_dir": u.get_temp_text().trim().to_string(),
        "proxy": u.get_proxy_text().to_string(),
        "conns": u.get_conns(),
        "limit_kb": u.get_limit_kb(),
        "limit_mb": u.get_limit_kb() / 1000, // older builds read this one
        "finish": u.get_finish(),
        "ask": u.get_opt_ask(),
        "sort": u.get_opt_sort(),
        "clip": u.get_opt_clip(),
        "startup": u.get_opt_startup(),
        "hd": u.get_opt_hd(),
        "sound": u.get_opt_sound(),
        "magnet": u.get_opt_magnet(),
        "popup": u.get_opt_popup(),
        "vq": u.get_opt_vq(),
        "lang": "en",
        "accent": u.get_accent_kind(),
        "theme": u.get_theme_pref(),
        "bt_peers": u.get_bt_peers(),
        "done_win": u.get_opt_donewin(),
        "toast": u.get_opt_toast(),
        "bt_ask": u.get_opt_btask(),
        "sched_start": u.get_sched_start().trim().to_string(),
        "sched_stop": u.get_sched_stop().trim().to_string(),
        "cols": cols_spec(u),
    });
    // Merged into whatever is already in the file and written atomically (see save_cols): keys this
    // window does not own — the update-check switches the update bar writes, anything a newer build
    // added — keep their values, and a file that does not parse is left alone and reported, never
    // replaced by only what this window knows.
    let serde_json::Value::Object(new) = j else { return false };
    match update_settings_json(&dir.join("settings.json"), |root| {
        for (k, v) in new {
            root.insert(k, v);
        }
    }) {
        Ok(()) => true,
        Err(e) => {
            u.set_toast(format!("Could not save settings: {}", e).into());
            false
        }
    }
}

fn set_startup(on: bool) {
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    if on {
        if let Ok(exe) = std::env::current_exe() {
            let _ = hidden(
                std::process::Command::new("reg")
                    .args(["add", RUN_KEY, "/v", "ShadowStep", "/t", "REG_SZ", "/d"])
                    .arg(format!("\"{}\" --tray", exe.display()))
                    .arg("/f"),
            )
            .spawn();
        }
    } else {
        let _ = hidden(std::process::Command::new("reg").args(["delete", RUN_KEY, "/v", "ShadowStep", "/f"])).spawn();
    }
}

/// Register / remove ShadowStep as the program that opens magnet: links (current user only).
fn set_magnet_handler(on: bool) {
    const KEY: &str = r"HKCU\Software\Classes\magnet";
    if on {
        if let Ok(exe) = std::env::current_exe() {
            let _ = hidden(std::process::Command::new("reg").args(["add", KEY, "/ve", "/d", "URL:Magnet Protocol", "/f"])).spawn();
            let _ = hidden(std::process::Command::new("reg").args(["add", KEY, "/v", "URL Protocol", "/d", "", "/f"])).spawn();
            let _ = hidden(
                std::process::Command::new("reg")
                    .args(["add", r"HKCU\Software\Classes\magnet\shell\open\command", "/ve", "/d"])
                    .arg(format!("\"{}\" \"%1\"", exe.display()))
                    .arg("/f"),
            )
            .spawn();
        }
    } else {
        let _ = hidden(std::process::Command::new("reg").args(["delete", KEY, "/f"])).spawn();
    }
}

/// A soft system sound (used when a download finishes).
fn play_done_sound() {
    let _ = hidden(std::process::Command::new("powershell").args([
        "-NoProfile",
        "-WindowStyle",
        "Hidden",
        "-Command",
        "[System.Media.SystemSounds]::Asterisk.Play(); Start-Sleep -Milliseconds 900",
    ]))
    .spawn();
}

/// Show the window, restore it if it is minimized, and force a repaint.
fn bring_front(u: &MainWindow) {
    u.window().set_minimized(false);
    let _ = u.show();
    u.set_repaint(!u.get_repaint());
    u.window().request_redraw();
    #[cfg(windows)]
    {
        winfocus::foreground();
        // the native window can take a moment to appear after show()
        slint::Timer::single_shot(Duration::from_millis(250), || winfocus::foreground());
    }
}

/// Windows doesn't let a background program take the focus; this is the usual workaround.
#[cfg(windows)]
mod winfocus {
    use std::ffi::c_void;
    type Hwnd = *mut c_void;

    #[link(name = "user32")]
    extern "system" {
        pub(crate) fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
        pub(crate) fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
        fn GetWindowTextW(h: Hwnd, buf: *mut u16, max: i32) -> i32;
        pub(crate) fn IsWindowVisible(h: Hwnd) -> i32;
        fn SetForegroundWindow(h: Hwnd) -> i32;
        fn BringWindowToTop(h: Hwnd) -> i32;
        fn ShowWindow(h: Hwnd, cmd: i32) -> i32;
        fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    }

    extern "system" fn find_cb(h: Hwnd, lparam: isize) -> i32 {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            if pid == std::process::id() && IsWindowVisible(h) != 0 {
                let mut buf = [0u16; 64];
                let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
                let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                if title == "ShadowStep" {
                    *(lparam as *mut Hwnd) = h;
                    return 0; // found, stop
                }
            }
        }
        1
    }

    pub fn foreground() {
        unsafe {
            let mut found: Hwnd = std::ptr::null_mut();
            EnumWindows(find_cb, &mut found as *mut Hwnd as isize);
            if !found.is_null() {
                keybd_event(0x12, 0, 0, 0); // a tap on Alt makes Windows allow the focus change
                keybd_event(0x12, 0, 2, 0);
                ShowWindow(found, 9); // restore if minimized
                BringWindowToTop(found);
                SetForegroundWindow(found);
            }
        }
    }
}

/// A window that was minimized, covered or resized can come back blank (the software renderer only redraws what it thinks
/// changed). Changing the `repaint` property makes the whole window dirty, so it is drawn completely again.
macro_rules! redraw_hook {
    ($w:expr) => {{
        use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
        let weak = $w.as_weak();
        $w.window().on_winit_window_event(move |_, ev| {
            if matches!(
                ev,
                winit::event::WindowEvent::Focused(true) | winit::event::WindowEvent::Occluded(false) | winit::event::WindowEvent::Resized(_)
            ) {
                if let Some(x) = weak.upgrade() {
                    x.set_repaint(!x.get_repaint());
                }
            }
            EventResult::Propagate
        });
    }};
}

/// "When all downloads finish": 1 exit, 2 sleep, 3 shutdown.
fn run_finish(action: i32) {
    match action {
        1 => {
            let _ = slint::quit_event_loop();
        }
        2 => {
            let _ = hidden(std::process::Command::new("rundll32.exe").args(["powrprof.dll,SetSuspendState", "0,1,0"])).spawn();
        }
        3 => {
            let _ = hidden(std::process::Command::new("shutdown").args(["/s", "/t", "30"])).spawn();
        }
        _ => {}
    }
}

/// A second ShadowStep.exe: tell the running one to show itself. True if one answered.
fn post_local(token: &str, path: &str, body: &str) -> Option<String> {
    use std::io::{Read, Write};
    let addr: std::net::SocketAddr = "127.0.0.1:6819".parse().unwrap();
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(600)) else { return None };
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:6819\r\nX-ShadowStep-Token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        token,
        body.len(),
        body
    );
    if s.write_all(req.as_bytes()).is_err() {
        return None;
    }
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    if buf.contains("\"ok\":true") {
        Some(buf)
    } else {
        None
    }
}

/// All http(s) links in a pasted text (any separator), without duplicates.
fn extract_urls(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split_whitespace()
        .filter(|t| t.starts_with("http://") || t.starts_with("https://") || t.starts_with("magnet:"))
        .map(|t| t.trim_matches(|c: char| c == '"' || c == '\'' || c == ',' || c == '<' || c == '>').to_string())
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/// The page a Grab links batch may carry as its referer: the page of the last successful scan, and only when every
/// link in the batch was one that scan found. Anything else gives nothing, so a page from an earlier scan never
/// attaches itself to links pasted later.
fn scan_referer(scan: &Option<(String, Vec<String>)>, links: &[String]) -> Option<String> {
    let (page, found) = scan.as_ref()?;
    let web = page.starts_with("http://") || page.starts_with("https://");
    if !web || links.is_empty() || !links.iter().all(|l| found.contains(l)) {
        return None;
    }
    Some(page.clone())
}

fn load_token(dir: &Path) -> String {
    let p = dir.join("token.txt");
    if let Ok(t) = std::fs::read_to_string(&p) {
        let t = t.trim().to_string();
        if t.len() >= 16 {
            return t;
        }
    }
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    let t: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    let _ = std::fs::write(&p, &t);
    t
}

fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    let mut cmd = std::process::Command::new("clip");
    cmd.stdin(std::process::Stdio::piped());
    if let Ok(mut c) = hidden(&mut cmd).spawn() {
        if let Some(mut si) = c.stdin.take() {
            let _ = si.write_all(text.as_bytes());
        }
        let _ = c.wait();
    }
}

/// Names of the queues in the sidebar panel and in the right-click menu, and where new downloads go.
fn refresh_queues(u: &MainWindow, m: &Arc<Manager>, sel: i64) {
    let qs = m.queues();
    let rows: Vec<QueueRow> = qs
        .iter()
        .map(|q| QueueRow { id: q.id as i32, name: qname(q.id, &q.name).into(), parallel: q.parallel as i32 })
        .collect();
    u.set_queues(ModelRc::new(VecModel::from(rows)));
    m.set_cur_queue(if sel == 0 { 1 } else { sel });
}

fn sha256_file(p: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 << 10]; // 256 KB is enough to keep the disk busy; 1 MB was 768 KB of peak for nothing
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

/// Every magnet / http(s) link in a piece of text. Scans for the scheme anywhere in the text, so a Windows
/// shortcut ("URL=magnet:?xt=..."), an HTML shortcut (href="magnet:...") and a plain list of links all work.
fn links_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let next = ["magnet:", "http://", "https://"].iter().filter_map(|p| rest.find(p)).min();
        let Some(off) = next else { break };
        let at = i + off;
        let tail = &text[at..];
        let end = tail
            .char_indices()
            .find(|(_, c)| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}' | '\\'))
            .map(|(k, _)| k)
            .unwrap_or(tail.len());
        let link = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']).to_string();
        if link.len() > 8 && !out.iter().any(|x| x == &link) {
            out.push(link);
        }
        i = at + end.max(1);
    }
    out
}

/// The text of a dropped file. A browser shortcut can be UTF-16, a text file can be UTF-8, and an old file can
/// be Latin-1: all three are read instead of failing and silently adding nothing.
fn dropped_text(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.trim_start_matches('\u{feff}').to_string();
    }
    let nul = bytes.iter().filter(|b| **b == 0).count();
    if nul * 3 > bytes.len() {
        let mut s = String::new();
        for c in bytes.chunks_exact(2) {
            let u = u16::from_le_bytes([c[0], c[1]]);
            s.push(char::from_u32(u as u32).unwrap_or('\u{fffd}'));
        }
        return s;
    }
    bytes.iter().map(|b| *b as char).collect()
}

/// A file dropped on the window: a .torrent, a link file (.url), or a text file with links.
fn handle_dropped(
    u: &MainWindow,
    m: &Arc<Manager>,
    q: &Rc<RefCell<VecDeque<(String, AddOpts)>>>,
    path: &Path,
) {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let shown = path.to_string_lossy().to_string();
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            dbg_log(&format!("drop: cannot read {}: {}", shown, e));
            u.set_toast(format!("{}: {}", ("Could not read the file").to_string(), e).into());
            return;
        }
    };
    dbg_log(&format!("drop: {} ({} bytes, ext '{}')", shown, bytes.len(), ext));
    // a .torrent file, by its extension or by its own first bytes (a browser temp file may have no extension)
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(400)]).to_string();
    if ext == "torrent" || (bytes.first() == Some(&b'd') && (head.contains(":info") || head.contains("announce"))) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file.torrent".to_string());
        let msg = match m.add_torrent_file(bytes, &name, Some(path)) {
            Ok(Some(_)) => ("Torrent added").to_string(),
            Ok(None) => ("Reading the torrent files...").to_string(),
            Err(e) => format!("{}: {}", ("Could not add the torrent").to_string(), e),
        };
        dbg_log(&format!("drop: torrent path taken ({})", msg));
        u.set_toast(msg.into());
        return;
    }
    let text = dropped_text(&bytes);
    let links = links_in(&text);
    dbg_log(&format!("drop: {} link(s) in the file", links.len()));
    if links.is_empty() {
        u.set_toast(("No links found in that file").to_string().into());
    } else if links.len() == 1 {
        let link = links[0].clone();
        dbg_log(&format!("drop: adding {}", &link[..link.len().min(80)]));
        if u.get_opt_ask() {
            q.borrow_mut().push_back((link, AddOpts::default()));
        } else {
            match m.add_checked(link.clone(), None, true, AddOpts::default()) {
                Ok(created) => {
                    // a torrent asks for its files first; if no chooser came up, add it directly so a drop never vanishes
                    if created.is_none() && !m.bt_previews().iter().any(|p| p.url == link) {
                        dbg_log("drop: no torrent preview was created, adding directly");
                        if let Err(e) = m.add(link.clone(), None, true, AddOpts::default()) {
                            u.set_toast(format!("Could not save the download: {}", e).into());
                            return;
                        }
                    }
                    u.set_toast(("Link added").to_string().into());
                }
                Err(e) => u.set_toast(format!("Could not save the download: {}", e).into()),
            }
        }
    } else {
        dbg_log(&format!("drop: {} links, opening the list", links.len()));
        u.set_grab_status(format!("{} {}", links.len(), ("links found in the file. Press Queue all to start them").to_string()).into());
        u.set_grab_text(links.join("\n").into());
        u.set_grab_open(true);
    }
}

type Wins = Rc<RefCell<HashMap<i64, ProgressWindow>>>;
type Cur = Rc<RefCell<Option<(String, AddOpts)>>>;

/// A Grab links batch waiting in the "new download" window: the links with the names found for them, and the
/// folder the last batch went to (this session only, never written to settings).
#[derive(Default)]
struct GrabBatch {
    items: Vec<(String, String)>,
    last_dir: String,
    referer: Option<String>, // the page this batch was scanned from, if it came from a scan
}
// Arc<Mutex<..>> rather than Rc<RefCell<..>>: the batch is filled from the event loop callback that runs when
// the naming pass finishes, and that closure has to be Send
type Batch = Arc<Mutex<GrabBatch>>;

/// The yt-dlp selectors behind a quality list the window or the row menu is showing, position for position with
/// the labels in the Slint model.
type FmtIds = Arc<Mutex<Vec<String>>>; // Arc<Mutex<..>>: the list is filled from the event loop callback

/// Show the "new download" window for one link (file name and size are checked in the background).
fn show_confirm(u: &MainWindow, m: &Arc<Manager>, url: String, opts: AddOpts, more: usize, cur: &Cur, size0: &Rc<RefCell<String>>) {
    let torrent = is_torrent(&url);
    let gallery = !torrent && (opts.gallery || is_gallery_site(&url));
    let media = !torrent && !gallery && (opts.force_media || is_media_site(&url));
    // a video or audio file of its own: the window still says so and still carries the Quality row, because he asked
    // for it on every video, but there is one file at that address and the row says that instead of pretending
    let locked = media || torrent || gallery;
    u.set_dlg_url(url.clone().into());
    let first_name = if torrent { torrent_name(&url) } else if gallery { gallery_folder(&url) } else if media { String::new() } else { name_from_url(&url) };
    u.set_dlg_name(first_name.into());
    u.set_dlg_media(locked);
    let label = if torrent { ("Torrent").to_string() } else if gallery { ("Gallery").to_string() } else if media { ("Video").to_string() } else { ("File name").to_string() };
    u.set_dlg_label(label.into());
    let first_size = if torrent {
        ("Torrent (the size shows once it connects)").to_string()
    } else if gallery {
        ("Image gallery (all the pictures)").to_string()
    } else if media {
        // a size picked on the button over the video: the window says so instead of naming a rung of the old ladder
        if opts.vq == Some(4) {
            ("Audio only").to_string()
        } else if !opts.fmt.is_empty() {
            ("Video, the size you picked").to_string()
        } else {
        match opts.vq {
            Some(1) => ("Video, up to 1080p").to_string(),
            Some(2) => ("Video, up to 720p").to_string(),
            Some(3) => ("Video, up to 480p").to_string(),
            Some(4) => ("Audio only").to_string(),
            _ => ("Video, best quality available").to_string(),
        }
        }
    } else {
        ("Checking...").to_string()
    };
    *size0.borrow_mut() = first_size.clone();
    u.set_dlg_size(first_size.into());
    u.set_dlg_folder(u.get_folder_text());
    u.set_dlg_more(more as i32);
    // quality: the choice is there for every video from the first moment, before the site is asked and even when it
    // never answers. The saved setting stays first, so nothing changes for someone who never opens the list; a site
    // that can be read replaces this ladder with its own formats a moment later.
    // A control is either real or absent. The ladder is offered where the video tool can honour a resolution: a site
    // page, or an address that came with a page to probe. A bare direct address is one rendition and a sniffed stream
    // is the file the page played, so neither gets a dropdown that cannot change anything.
    // no quality control lives in this window: the choice that acts is the one the extension sent, or the saved
    // setting when it sent none
    u.set_dlg_open(true);
    bring_front(&u);
    if !locked {
        let w = u.as_weak();
        let target = url.clone();
        m.peek(url.clone(), opts.referer.clone(), opts.cookie.clone(), move |res| {
            let _ = w.upgrade_in_event_loop(move |u| {
                if u.get_dlg_url().as_str() == target.as_str() {
                    match res {
                        Ok((name, size)) => {
                            u.set_dlg_name(name.into());
                            let txt = if size > 0 { fmt_size(size as f64) } else { ("Unknown").to_string() };
                            u.set_dlg_size(txt.into());
                        }
                        Err(e) => u.set_dlg_size(format!("{}: {}", ("Could not check the link").to_string(), e).into()),
                    }
                }
            });
        });
    }
    *cur.borrow_mut() = Some((url, opts));
}

/// Open the "new download" window once for a whole Grab links batch: the count instead of a file name, and the
/// folder the batch should go to. The links are held until the user answers.
fn show_batch_confirm(u: &MainWindow, items: Vec<(String, String)>, folder: String, last: String, batch: &Batch, referer: Option<String>) {
    let n = items.len();
    u.set_dlg_batch(true);
    u.set_dlg_url("".into());
    u.set_dlg_name("".into());
    u.set_dlg_label("".into());
    u.set_dlg_media(false);
    u.set_dlg_more(0);
    u.set_dlg_sched_on(false);
    u.set_dlg_sched("".into());
    u.set_dlg_size(format!("{} {}", n, if n == 1 { ("file").to_string() } else { ("files").to_string() }).into());
    u.set_dlg_folder(if last.is_empty() { folder } else { last }.into());
    u.set_dlg_open(true);
    {
        let mut b = batch.lock().unwrap();
        b.items = items;
        b.referer = referer;
    }
    bring_front(u);
}

/// Start (or save for later) the download shown in the "new download" window, then close it.
fn finish_dlg(m: &Arc<Manager>, w: &slint::Weak<MainWindow>, cur: &Cur, batch: &Batch, start: bool) {
    let Some(u) = w.upgrade() else { return };
    // a Grab links batch: the window was opened once for the whole thing, so the folder is the only question
    if u.get_dlg_batch() {
        let (items, referer) = {
            let mut b = batch.lock().unwrap();
            (std::mem::take(&mut b.items), b.referer.take())
        };
        let f = u.get_dlg_folder().trim().to_string();
        let dir = if f.is_empty() || f == u.get_folder_text().trim() {
            None
        } else {
            let p = PathBuf::from(&f);
            if std::fs::create_dir_all(&p).is_ok() { Some(p) } else { None }
        };
        if let Some(d) = &dir {
            batch.lock().unwrap().last_dir = d.to_string_lossy().to_string();
        }
        u.set_dlg_batch(false);
        u.set_dlg_open(false);
        if !items.is_empty() {
            m.add_named(items, dir, start, referer);
        }
        return;
    }
    // "Schedule download" in this window: the time typed there decides when it starts, so it is added paused
    let sched_min = if u.get_dlg_sched_on() { engine::parse_hhmm(u.get_dlg_sched().as_str()) } else { -1 };
    // the switch is on, so a time is required: empty or unreadable refuses the download instead of
    // silently starting it now (parse_hhmm gives -1 for both)
    let sched_bad = u.get_dlg_sched_on() && sched_min < 0;
    if sched_bad {
        u.set_toast(("Write the time as HH:MM, for example 21:30").to_string().into());
        return;
    }
    // the sidebar's Add URL / Torrent button opens this window with nothing queued, so the typed
    // address has to be the one that is added; the omni bar queues an entry and takes this branch
    let pending = cur.borrow_mut().take();
    let (url, mut opts) = match pending {
        Some(p) => p,
        None => {
            let t = u.get_dlg_url().trim().to_string();
            if !(t.starts_with("http://") || t.starts_with("https://") || t.starts_with("magnet:")) {
                u.set_toast(("Paste a link or a magnet address first").to_string().into());
                return;
            }
            (t, AddOpts::default())
        }
    };
    {
        let name = u.get_dlg_name().trim().to_string();
        if !name.is_empty() && !is_media_site(&url) && !is_gallery_site(&url) && !opts.gallery && !opts.force_media && !is_torrent(&url) {
            opts.filename = name;
        }
        let f = u.get_dlg_folder().trim().to_string();
        let dir = if f.is_empty() || f == u.get_folder_text().trim() {
            None
        } else {
            let p = PathBuf::from(&f);
            if std::fs::create_dir_all(&p).is_ok() { Some(p) } else { None }
        };
        match m.add_checked(url, dir, start && sched_min < 0, opts) {
            Ok(Some(it)) => {
                if sched_min >= 0 {
                    m.set_item_schedule(&it, engine::epoch_at(sched_min), 0);
                }
            }
            Ok(None) => {} // a torrent: its file window decides what is added
            Err(e) => {
                // nothing was saved: say so and keep the window open with the link still in it
                u.set_toast(format!("Could not save the download: {}", e).into());
                return;
            }
        }
    }
    u.set_dlg_sched_on(false);
    u.set_dlg_sched("".into());
    u.set_dlg_open(false);
}

/// A failure reason short enough for the Status cell: one line, no request wrapper, and never empty.
fn why_short(raw: &str) -> String {
    let mut t = raw.trim().to_string();
    // reqwest wraps everything in "error sending request for url (…): the part that matters", and the wrapper is noise
    if let Some(rest) = t.strip_prefix("error sending request for url (") {
        if let Some(i) = rest.find("): ") {
            t = rest[i + 3..].trim().to_string();
        }
    }
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        return "no reason was recorded".to_string();
    }
    // the status cell is about twenty characters wide, so the common network failures get a word that fits instead of
    // being cut off; the full text stays in the progress window
    let low = t.to_ascii_lowercase();
    let has = |n: &str| low.contains(n);
    if has("dns error") || has("lookup address") || has("name or service not known") || has("failed to lookup") {
        return "no DNS".to_string();
    }
    if has("connection refused") {
        return "refused".to_string();
    }
    if has("timed out") || has("timeout") {
        return "timed out".to_string();
    }
    if has("certificate") || has("tls") || has("ssl") {
        return "bad cert".to_string();
    }
    if has("connection reset") || has("broken pipe") || has("unexpected eof") {
        return "dropped".to_string();
    }
    let mut out: String = t.chars().take(60).collect();
    if t.chars().count() > 60 {
        out.push('\u{2026}');
    }
    out
}

/// Where a state sits when the list is sorted by Status: what is moving, then what is waiting, then what stopped,
/// and what is finished last. Rows in the same state keep the order the list already had.
fn state_rank(kind: i32) -> i32 {
    match kind {
        0 => 0, // downloading
        5 => 1, // finding peers
        6 => 2, // finishing
        7 => 3, // stalled
        4 => 4, // queued
        1 => 5, // paused
        3 => 6, // failed
        2 => 7, // completed
        _ => 8,
    }
}

fn fill_progress(w: &ProgressWindow, it: &Arc<Item>, spd: f64) {
    let st = it.status();
    let size = it.size.load(Relaxed) as f64;
    let done = it.done.load(Relaxed) as f64;
    let pct = if size > 0.0 { (done / size).min(1.0) } else if st == COMPLETED { 1.0 } else { 0.0 };
    // the same state numbers the table rows use
    let (state, kind) = match st {
        QUEUED => (it.retry_text().unwrap_or_else(|| ("Queued").to_string()), 4),
        DOWNLOADING => if it.torrent && it.gathering.load(Relaxed) { (("Finding peers").to_string(), 5) } else if it.torrent && it.stalled.load(Relaxed) { (("Stalled").to_string(), 7) } else { (("Downloading").to_string(), 0) },
        PAUSED => (("Paused").to_string(), 1),
        ASSEMBLING => (("Finishing").to_string(), 6),
        COMPLETED => (("Completed").to_string(), 2),
        _ => (("Failed").to_string(), 3),
    };
    let pct_txt = format!("{}%", (pct * 100.0) as u32);
    w.set_win_title(format!("{}  {}", pct_txt, it.name()).into());
    w.set_name(it.name().into());
    w.set_url(it.link().into());
    w.set_pct(pct as f32);
    w.set_pct_text(pct_txt.into());
    let note = it.note();
    let state_txt = if st == FAILED {
        format!("{}: {}", state, it.error())
    } else if !note.is_empty() {
        format!("{}: {}", state, note)
    } else if st == COMPLETED && it.page_media.load(Relaxed) == 2 {
        // the link was a page with no video on it: the page itself was saved, and this must not read as a plain
        // success, or the user would wonder where the video went
        format!("{}: no video on that page, the page itself was saved", state)
    } else {
        state.clone()
    };
    w.set_state(state_txt.into());
    w.set_is_torrent(it.torrent);
    if it.torrent {
        let (sd, pr) = if st == DOWNLOADING { (it.seeds.load(Relaxed), it.peers.load(Relaxed)) } else { (0, 0) };
        let upt = it.uploaded.load(Relaxed) as f64;
        let ratio = if done > 0.0 { upt / done } else { 0.0 };
        // two labelled rows, so a label never contradicts its value (no arrow glyph: the embedded
        // fonts have none, it would render as a blank gap)
        w.set_seeds_text(format!("{}S / {}P", sd, pr).into());
        w.set_up_text(format!("{}  ·  {} {:.2}", fmt_size(upt), ("ratio").to_string(), ratio).into());
    }
    let size_txt = if size > 0.0 { fmt_size(size) } else { ("Unknown").to_string() };
    w.set_size_text(size_txt.into());
    w.set_done_text(format!("{}  ({}%)", fmt_size(done), (pct * 100.0) as u32).into());
    w.set_speed_text(if st == DOWNLOADING { format!("{}/s", fmt_size(spd)) } else { "—".to_string() }.into());
    let left = if st == DOWNLOADING && spd > 1.0 && size > done { fmt_eta((size - done) / spd) } else { "—".to_string() };
    w.set_left_text(left.into());
    w.set_save_to(it.path().to_string_lossy().to_string().into());
    let action = match st {
        DOWNLOADING | QUEUED => "Pause",
        COMPLETED => "Open",
        ASSEMBLING => "Assembling",
        _ => "Resume",
    };
    w.set_action(action.into());
    w.set_assembling(st == ASSEMBLING);
    w.set_kind(kind);
}

/// A speed cap in KB/s as words: "Global" (0), "350 KB/s", "2 MB/s", "1.5 MB/s".
fn limit_label(kb: u64) -> String {
    if kb == 0 {
        return ("Global").to_string();
    }
    // decimal, like every other speed limit: 1 MB/s = 1000 KB/s, so the label,
    // the preset pills, the editor and the engine can never disagree
    if kb % 1000 == 0 {
        format!("{} MB/s", kb / 1000)
    } else if kb < 1000 {
        format!("{} KB/s", kb)
    } else {
        format!("{:.1} MB/s", kb as f64 / 1000.0)
    }
}

/// What the limit dialog asked for: the typed number wins over the picked preset. 0 = use the global limit.
fn resolve_limit_kb(num: &str, mb: bool, pill_kb: u64) -> u64 {
    let v: f64 = num.trim().replace(',', ".").parse().unwrap_or(0.0);
    if v > 0.0 {
        let kb = if mb { v * 1000.0 } else { v };
        (kb.round() as u64).clamp(1, 1_000_000)
    } else {
        pill_kb.min(1_000_000)
    }
}

/// The per-download schedule as words: "starts 21:30", "stops 23:00", both, or empty.
fn sched_text(it: &Item) -> String {
    let mut parts: Vec<String> = Vec::new();
    let st = *it.start_at.lock().unwrap();
    if st > 0 {
        parts.push(format!("{} {}", ("starts").to_string(), engine::clock_text(st)));
    }
    let sp = *it.stop_at.lock().unwrap();
    if sp > 0 {
        parts.push(format!("{} {}", ("stops").to_string(), engine::clock_text(sp)));
    }
    parts.join("  ·  ")
}

/// Open (or bring forward) the separate progress window of one download.
fn open_progress(m: &Arc<Manager>, wins: &Wins, did: i64, accent: i32, dark: bool) {
    if let Some(w) = wins.borrow().get(&did) {
        w.set_dark_mode(dark);
        let _ = w.show();
        return;
    }
    let Some(it) = m.get(did) else { return };
    let Ok(w) = ProgressWindow::new() else { return };
    w.set_accent_kind(accent);
    w.set_dark_mode(dark);
    {
        let m = m.clone();
        w.on_toggle(move || {
            if let Some(it) = m.get(did) {
                match it.status() {
                    DOWNLOADING | QUEUED => m.pause(&it),
                    COMPLETED => open_file(&it.path()),
                    ASSEMBLING => {}
                    _ => m.start(&it),
                }
            }
        });
    }
    {
        let m = m.clone();
        w.on_open_folder(move || {
            if let Some(it) = m.get(did) {
                if it.status() == COMPLETED {
                    open_folder(&it.path());
                } else {
                    let _ = std::process::Command::new("explorer").arg(&it.dir).spawn();
                }
            }
        });
    }
    {
        let m = m.clone();
        let ww = w.as_weak();
        w.on_cancel(move || {
            m.remove(did);
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    {
        let ww = w.as_weak();
        w.on_hide_window(move || {
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    {
        let m = m.clone();
        let ww = w.as_weak();
        w.on_limit_open(move || {
            if let Some(it) = m.get(did) {
                if let Some(u) = ww.upgrade() {
                    u.set_lim_current(limit_label(it.limit_kb.load(Relaxed)).into());
                    u.set_lim_kb(it.limit_kb.load(Relaxed) as i32);
                    u.set_lim_num("".into());
                    u.set_lim_open(true);
                }
            }
        });
    }
    {
        let m = m.clone();
        let ww = w.as_weak();
        w.on_limit_save(move |num, mb, kb| {
            if let Some(it) = m.get(did) {
                let k = resolve_limit_kb(num.as_str(), mb, kb.max(0) as u64);
                m.set_item_limit(&it, k);
                if let Some(u) = ww.upgrade() {
                    u.set_lim_current(limit_label(k).into());
                }
            }
        });
    }
    fill_progress(&w, &it, 0.0);
    redraw_hook!(w);
    let _ = w.show();
    wins.borrow_mut().insert(did, w);
}

/// What's new: its own window, opened once when an update is waiting. The X closes it for good; the button at the bottom
/// starts the same install the bar's Update button starts.
/// How to install the extension. Firefox gets a signed file from the release; Chrome has nothing to install, and the
/// window says so instead of pointing at a folder that no longer exists.
fn open_help(ctx: &Ctx) -> Option<InstallHelpWindow> {
    let w = InstallHelpWindow::new().ok()?;
    w.set_accent_kind(ctx.accent.get());
    w.set_dark_mode(ctx.dark.get());
    // the Chrome build ships next to the program (the installer and the portable zip both carry extension\chrome)
    let chrome = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("extension").join("chrome")))
        .filter(|p| p.is_dir())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    w.set_chrome_path(chrome.clone().into());
    {
        let ww = w.as_weak();
        w.on_close_window(move || {
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    {
        let ww = w.as_weak();
        let p = std::path::PathBuf::from(chrome.clone());
        w.on_open_chrome_folder(move || {
            let line = if p.is_dir() {
                open_folder(&p);
                "Opened the folder.".to_string()
            } else {
                "This install has no extension folder next to the program.".to_string()
            };
            if let Some(w) = ww.upgrade() {
                w.set_chrome_line(line.into());
            }
        });
    }
    {
        let ww = w.as_weak();
        w.on_copy_chrome_url(move || {
            copy_to_clipboard("chrome://extensions");
            if let Some(w) = ww.upgrade() {
                w.set_copy_line("Copied".into());
            }
        });
    }
    {
        let ww = w.as_weak();
        let d = ctx.appdata.clone();
        let st = ctx.upd.clone();
        w.on_get_extension(move || {
            if let Some(w) = ww.upgrade() {
                w.set_busy(true);
                w.set_ext_line("Downloading the extension...".into());
            }
            let (d, st) = (d.clone(), st.clone());
            std::thread::spawn(move || update::get_ext(d, st));
        });
    }
    Some(w)
}

fn open_notes(info: &update::Info, accent: i32, dark: bool, appdata: &Path, st: &Arc<update::State>) -> Option<UpdateNotesWindow> {
    let w = UpdateNotesWindow::new().ok()?;
    w.set_accent_kind(accent);
    w.set_dark_mode(dark);
    w.set_headline(format!("What's new in {}", info.version).into());
    w.set_notes(info.notes_full.clone().into());
    {
        let ww = w.as_weak();
        w.on_close_window(move || {
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    {
        let ww = w.as_weak();
        let d = appdata.to_path_buf();
        let st = st.clone();
        w.on_install(move || {
            // the label only: the flag belongs to install(), which sets it as its first act. Setting it here made
            // install() see "already running" and return at once, so nothing downloaded and the button said
            // Downloading... for the rest of the run. That was the hang he kept seeing.
            if let Some(w) = ww.upgrade() {
                w.set_busy(true);
            }
            let (d, s) = (d.clone(), st.clone());
            std::thread::spawn(move || update::install(d, s));
        });
    }
    {
        // Both windows are driven from the app's own timer instead (see the poll loop): a Timer made here is a
        // temporary, and a dropped Slint timer stops, so nothing it was asked to do ever ran. That is why a window
        // could sit on "Downloading..." for the rest of the run with no progress and no reason.
    }
    w.show().ok()?;
    Some(w)
}




/// The small "Download complete" window (like IDM): Open file / Open folder location / Close.
fn open_done(it: &Arc<Item>, more: usize, accent: i32, dark: bool) -> Option<DoneWindow> {
    let w = DoneWindow::new().ok()?;
    w.set_accent_kind(accent);
    w.set_dark_mode(dark);
    w.set_name(it.name().into());
    // a saved page is not a finished video: the window says which of the two happened
    w.set_headline(if it.page_media.load(Relaxed) == 2 { "Page saved" } else { "Download complete" }.into());
    let sz = it.size.load(Relaxed) as f64;
    let size_txt = if sz > 0.0 { fmt_size(sz) } else { ("Unknown").to_string() };
    w.set_size_text(size_txt.into());
    let path = it.path();
    w.set_save_to(path.to_string_lossy().to_string().into());
    w.set_more(more as i32);
    {
        let p = path.clone();
        let ww = w.as_weak();
        w.on_open_file(move || {
            open_file(&p);
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    {
        let p = path.clone();
        let ww = w.as_weak();
        w.on_open_folder(move || {
            open_folder(&p);
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    {
        let ww = w.as_weak();
        w.on_close_window(move || {
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    redraw_hook!(w);
    let _ = w.show();
    Some(w)
}

/// Torrent with several files: this window opens BEFORE the torrent is added to the list. "Start download" adds it with
/// exactly the ticked files; closing the window adds nothing.
fn open_bt_preview(m: &Arc<Manager>, pv: &Arc<BtPreview>, accent: i32, dark: bool) -> Option<TorrentFilesWindow> {
    let w = TorrentFilesWindow::new().ok()?;
    w.set_accent_kind(accent);
    w.set_dark_mode(dark);
    w.set_name(pv.name.lock().unwrap().clone().into());
    let files = pv.files.lock().unwrap().clone();
    let total: u64 = files.iter().map(|f| f.size).sum();
    w.set_summary(format!("{} {}  ·  {}", files.len(), ("files").to_string(), fmt_size(total as f64)).into());
    let rows: Vec<FileRow> = files
        .iter()
        .map(|f| {
            let rel = f.path.replace('\\', "/");
            let shown = match rel.split_once('/') {
                Some((_, rest)) if !rest.is_empty() => rest.to_string(), // the torrent's own folder name is not repeated on every row
                _ => rel,
            };
            FileRow { idx: f.idx as i32, name: shown.into(), size: fmt_size(f.size as f64).into(), sel: true }
        })
        .collect();
    let model = Rc::new(VecModel::from(rows));
    w.set_files(ModelRc::from(model.clone()));
    dbg_log(&format!("chooser opened pv={} files={} name={}", pv.id, files.len(), pv.name.lock().unwrap().clone()));
    {
        let md = model.clone();
        w.on_toggle_file(move |idx| {
            // the row is normally at idx - 1 (padding files in hybrid torrents shift it: then search)
            let at = (idx - 1) as usize;
            let pos = match md.row_data(at) {
                Some(r) if r.idx == idx => Some(at),
                _ => (0..md.row_count()).find(|&i| md.row_data(i).map(|r| r.idx == idx).unwrap_or(false)),
            };
            if let Some(i) = pos {
                if let Some(mut r) = md.row_data(i) {
                    r.sel = !r.sel;
                    md.set_row_data(i, r);
                }
            }
        });
    }
    for (all, set) in [(true, true), (false, false)] {
        let md = model.clone();
        // one change for the whole list (not one per row)
        let f = move || {
            let mut v: Vec<FileRow> = md.iter().collect();
            for r in v.iter_mut() {
                r.sel = set;
            }
            md.set_vec(v);
        };
        if all {
            w.on_select_all(f);
        } else {
            w.on_select_none(f);
        }
    }
    w.set_folder(m.default_dir().to_string_lossy().to_string().into());
    {
        let ww = w.as_weak();
        w.on_change_folder(move || {
            if let Some(w) = ww.upgrade() {
                let start = PathBuf::from(w.get_folder().to_string());
                let mut d = rfd::FileDialog::new();
                if start.is_dir() {
                    d = d.set_directory(&start);
                }
                if let Some(p) = d.pick_folder() {
                    w.set_folder(p.to_string_lossy().to_string().into());
                }
            }
        });
    }
    {
        let m = m.clone();
        let md = model.clone();
        let id = pv.id;
        let ww = w.as_weak();
        w.on_begin(move || {
            let sel: Vec<u32> = (0..md.row_count()).filter_map(|i| md.row_data(i)).filter(|r| r.sel).map(|r| r.idx as u32).collect();
            if sel.is_empty() {
                return; // at least one file must stay ticked
            }
            let chosen = ww.upgrade().map(|w| w.get_folder().trim().to_string()).unwrap_or_default();
            let dir = if chosen.is_empty() || chosen == m.default_dir().to_string_lossy().to_string() {
                None
            } else {
                let p = PathBuf::from(&chosen);
                if std::fs::create_dir_all(&p).is_ok() { Some(p) } else { None }
            };
            dbg_log(&format!("chooser Start pressed pv={} selected={} of {}", id, sel.len(), md.row_count()));
            m.bt_preview_finish(id, Some(sel), dir);
            if let Some(w) = ww.upgrade() {
                let _ = w.hide();
            }
        });
    }
    redraw_hook!(w);
    let _ = w.show();
    Some(w)
}

struct MenuIds {
    show: MenuId,
    pause: MenuId,
    resume: MenuId,
    copy: MenuId,
    about: MenuId,
    quit: MenuId,
    items: HashMap<MenuId, i64>,
}

/// Tray menu: running downloads on top, then Show / Pause all / Resume all / Copy token / Exit.
fn rebuild_menu(tray: &TrayIcon, entries: &[(i64, String)]) -> anyhow::Result<MenuIds> {
    let menu = Menu::new();
    let mut items = HashMap::new();
    for (id, text) in entries {
        let mi = MenuItem::new(text, true, None);
        menu.append(&mi)?;
        items.insert(mi.id().clone(), *id);
    }
    if !entries.is_empty() {
        menu.append(&PredefinedMenuItem::separator())?;
    }
    let show = MenuItem::new(("Show ShadowStep").to_string(), true, None);
    let pause = MenuItem::new(("Pause all").to_string(), true, None);
    let resume = MenuItem::new(("Resume all").to_string(), true, None);
    let copy = MenuItem::new(("Copy browser-extension token").to_string(), true, None);
    let about = MenuItem::new(("About ShadowStep").to_string(), true, None);
    let quit = MenuItem::new(("Exit").to_string(), true, None);
    menu.append(&show)?;
    menu.append(&pause)?;
    menu.append(&resume)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&copy)?;
    menu.append(&about)?;
    menu.append(&quit)?;
    let ids = MenuIds { show: show.id().clone(), pause: pause.id().clone(), resume: resume.id().clone(), copy: copy.id().clone(), about: about.id().clone(), quit: quit.id().clone(), items };
    tray.set_menu(Some(Box::new(menu)));
    Ok(ids)
}

#[derive(Clone)]
struct Ctx {
    accent: Rc<Cell<i32>>,
    dark: Rc<Cell<bool>>, // light or dark, shared by every window the app opens
    mgr: Arc<Manager>,
    appdata: PathBuf,
    home: PathBuf,
    filter: Rc<Cell<i32>>,
    confirm_q: Rc<RefCell<VecDeque<(String, AddOpts)>>>,
    cur: Cur,
    batch: Batch, // a Grab links batch waiting in the same window
    // which column the list is sorted by and which way, -1 until a header is clicked; shared by the header
    // callback and the refresh timer, which rebuilds the rows every half second
    sort: Arc<Mutex<(i32, bool)>>,
    // the page the last successful Scan page came from, with the links that scan found: a batch is given it as its
    // referer only when every link in it was one of those
    grab_scan: Arc<Mutex<Option<(String, Vec<String>)>>>,
    dlg_size0: Rc<RefCell<String>>, // what the Size row said when the window opened, so From Settings can put it back
    cm_fmts: FmtIds,  // the same for the row menu
    wins: Wins,
    qsel: Rc<Cell<i64>>,
    search: Rc<RefCell<String>>,
    clip_on: Rc<Cell<bool>>,
    sound_on: Rc<Cell<bool>>,
    finish_on: Rc<Cell<i32>>,
    done_on: Rc<Cell<bool>>,
    toast_on: Rc<Cell<bool>>,
    upd: Arc<update::State>, // in-app update: the newest release found on GitHub, if any
    notes: NotesSlot,        // the What's new window, when it is open
    help: HelpSlot,          // the How to install window, when it is open
}

/// The What's new window: one at a time, opened by the Update button and closed by its own X.
type NotesSlot = Rc<RefCell<Option<UpdateNotesWindow>>>;

/// How to install the extension: one at a time, the same way.
type HelpSlot = Rc<RefCell<Option<InstallHelpWindow>>>;

type UiSlot = Rc<RefCell<Option<(MainWindow, Rc<VecModel<Row>>)>>>;

/// Ids of the downloads whose check box is ticked.
fn selected_ids(md: &VecModel<Row>) -> Vec<i64> {
    (0..md.row_count()).filter_map(|i| md.row_data(i)).filter(|r| r.sel).map(|r| r.id as i64).collect()
}

/// The rows a bulk action applies to: the ticked ones, or the row that was clicked when nothing is
/// ticked, so Pause / Resume / Progress / Remove work without a check box.
fn bulk_ids(md: &VecModel<Row>, clicked: i32) -> Vec<i64> {
    let ticked = selected_ids(md);
    if !ticked.is_empty() {
        return ticked;
    }
    if clicked != 0 {
        return vec![clicked as i64];
    }
    Vec::new()
}

fn sel_count_refresh(w: &slint::Weak<MainWindow>, md: &VecModel<Row>) {
    let n = selected_ids(md).len();
    if let Some(u) = w.upgrade() {
        u.set_sel_count(n as i32);
    }
}

/// Build a brand new main window and wire it up. The window is thrown away completely when it is closed
/// (nothing of the interface stays in memory while ShadowStep sits in the tray).
#[allow(unused_variables)]
fn create_window(ctx: &Ctx) -> anyhow::Result<(MainWindow, Rc<VecModel<Row>>)> {
    let mgr = ctx.mgr.clone();
    let appdata = ctx.appdata.clone();
    let filter = ctx.filter.clone();
    let accent_cell = ctx.accent.clone();
    let accent_save = accent_cell.clone();
    let dark_cell = ctx.dark.clone();
    let confirm_q = ctx.confirm_q.clone();
    let cur = ctx.cur.clone();
    let batch = ctx.batch.clone();
    let grab_scan = ctx.grab_scan.clone();
    let sort = ctx.sort.clone();
    let cm_fmts = ctx.cm_fmts.clone();
    let wins = ctx.wins.clone();
    let qsel = ctx.qsel.clone();
    let search = ctx.search.clone();
    let settings = load_settings(&appdata);
    let default_dir = settings.dir.clone().unwrap_or_else(|| ctx.home.join("Downloads").join("ShadowStep"));

    let ui = MainWindow::new()?;
    let model: Rc<VecModel<Row>> = Rc::new(VecModel::default());
    ui.set_rows(ModelRc::from(model.clone()));
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    push_settings(&ui, &settings, &default_dir, &appdata.join("tmp"));
    ui.set_filter(filter.get());
    ui.window().on_close_requested(|| slint::CloseRequestResponse::HideWindow); // X: the timer frees the window
    search.borrow_mut().clear();
    {
        let s = search.clone();
        ui.on_search(move |t: SharedString| *s.borrow_mut() = t.trim().to_lowercase());
    }
    refresh_queues(&ui, &mgr, qsel.get());
    // ---- in-app update bar
    {
        // the Update button does not install: it opens the window that lists the changes, and the install happens from
        // the button inside that window
        let st = ctx.upd.clone();
        let d = ctx.appdata.clone();
        let slot = ctx.notes.clone();
        let acc = ctx.accent.clone();
        let dk = ctx.dark.clone();
        ui.on_upd_install(move || {
            if let Some(nw) = slot.borrow().as_ref() {
                let _ = nw.show();
                return;
            }
            let Some(i) = st.info.lock().ok().and_then(|g| g.clone()) else { return };
            if let Some(nw) = open_notes(&i, acc.get(), dk.get(), &d, &st) {
                *slot.borrow_mut() = Some(nw);
            }
        });
        let st = ctx.upd.clone();
        let w = ui.as_weak();
        ui.on_upd_later(move || {
            st.dismissed.store(true, Relaxed);
            if let Some(u) = w.upgrade() {
                u.set_upd_show(false);
            }
        });
        let d = ctx.appdata.clone();
        let w = ui.as_weak();
        let dk = ctx.dark.clone();
        ui.on_theme_changed(move |dark: i32| {
            dk.set(dark == 1); // the open detached windows pick it up on the next tick
            if let Some(u) = w.upgrade() {
                // while Settings is open the change is only a preview: Cancel and the X take it
                // back, and the file is written by Save. Elsewhere the theme change is the
                // whole edit, so it still goes to disk straight away.
                if !u.get_settings_open() {
                    let _ = save_settings(&d, &u); // a failure already toasted inside
                }
            }
        });
        let st = ctx.upd.clone();
        let d = ctx.appdata.clone();
        let w = ui.as_weak();
        ui.on_upd_never(move || {
            let saved = update::set_enabled(&d, false);
            st.dismissed.store(true, Relaxed);
            if let Some(u) = w.upgrade() {
                u.set_upd_show(false);
                if let Err(e) = saved {
                    u.set_toast(format!("Could not save that choice: {}", e).into());
                }
            }
        });
        // How to install: the window with a section per browser
        let slot = ctx.help.clone();
        let ui2 = ui.as_weak();
        let ctxr = ctx.clone();
        ui.on_install_help(move || {
            if let Some(h) = slot.borrow().as_ref() {
                let _ = h.show();
                return;
            }
            // the window follows the theme the app is showing now, not the one it started with
            let _ = ui2.upgrade();
            if let Some(h) = open_help(&ctxr) {
                *slot.borrow_mut() = Some(h);
                if let Some(h) = slot.borrow().as_ref() {
                    let _ = h.show();
                }
            }
        });

        // the extension: one button that fetches the signed xpi from the release and hands it to the browser
        let st = ctx.upd.clone();
        let d = ctx.appdata.clone();
        let w = ui.as_weak();
        ui.on_ext_get(move || {
            if let Some(u) = w.upgrade() {
                u.set_ext_busy(true);
                u.set_ext_line("Downloading the extension...".into());
            }
            let (d, st) = (d.clone(), st.clone());
            std::thread::spawn(move || update::get_ext(d, st));
        });
        let st = ctx.upd.clone();
        let w = ui.as_weak();
        ui.on_ext_later(move || {
            st.ext_dismissed.store(true, Relaxed);
            if let Some(u) = w.upgrade() {
                u.set_ext_upd_show(false);
            }
        });
        // the X on that answer: it goes away, and the next press brings it back
        let w = ui.as_weak();
        ui.on_chk_close(move || {
            if let Some(u) = w.upgrade() {
                u.set_chk_open(false);
            }
        });
        // Check for updates: the app and the extension in one press, and the answer stays in the sidebar
        let st = ctx.upd.clone();
        let d = ctx.appdata.clone();
        let w = ui.as_weak();
        ui.on_chk_run(move || {
            if let Some(u) = w.upgrade() {
                u.set_chk_busy(true);
                u.set_chk_open(true);
                u.set_chk_app("Checking the app and the extension...".into());
                u.set_chk_ext("".into());
                u.set_chk_app_new(false);
                u.set_chk_ext_new(false);
            }
            update::check_now(d.clone(), st.clone());
        });
    }

    // ---- UI callbacks
    {
        let m = mgr.clone();
        let q = confirm_q.clone();
        let w = ui.as_weak();
        ui.on_add(move |text: SharedString| {
            let ask = w.upgrade().map(|u| u.get_opt_ask()).unwrap_or(false);
            for t in text.split_whitespace() {
                if t.starts_with("http://") || t.starts_with("https://") || t.starts_with("magnet:") {
                    if ask {
                        q.borrow_mut().push_back((t.to_string(), AddOpts::default()));
                    } else if let Err(e) = m.add_checked(t.to_string(), None, true, AddOpts::default()) {
                        if let Some(u) = w.upgrade() {
                            u.set_toast(format!("Could not save the download: {}", e).into());
                        }
                    }
                }
            }
        });
    }
    {
        let m = mgr.clone();
        ui.on_toggle(move |id| {
            if let Some(it) = m.get(id as i64) {
                match it.status() {
                    DOWNLOADING | QUEUED => m.pause(&it),
                    COMPLETED => open_file(&it.path()),
                    ASSEMBLING => {}
                    _ => m.start(&it),
                }
            }
        });
    }
    {
        let m = mgr.clone();
        ui.on_remove_confirm(move |id, delete_file| {
            if delete_file {
                m.remove_files(id as i64);
            } else {
                m.remove(id as i64);
            }
        });
    }
    {
        let m = mgr.clone();
        ui.on_folder(move |id| {
            if let Some(it) = m.get(id as i64) {
                if it.status() == COMPLETED {
                    open_folder(&it.path());
                } else {
                    let _ = std::process::Command::new("explorer").arg(&it.dir).spawn();
                }
            }
        });
    }
    {
        let f = filter.clone();
        ui.on_filter_changed(move |v| f.set(v));
    }
    {
        let m = mgr.clone();
        ui.on_pause_all(move || m.pause_all());
    }
    {
        let m = mgr.clone();
        ui.on_resume_all(move || m.resume_all());
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let c = cur.clone();
        let b = batch.clone();
        ui.on_dlg_start(move || finish_dlg(&m, &w, &c, &b, true));
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let c = cur.clone();
        let b = batch.clone();
        ui.on_dlg_later(move || finish_dlg(&m, &w, &c, &b, false));
    }
    {
        let w = ui.as_weak();
        let c = cur.clone();
        let b = batch.clone();
        ui.on_dlg_cancel(move || {
            c.borrow_mut().take();
            // a cancelled batch gives the links back in the Grab links box, so nothing is lost by looking first
            let items = std::mem::take(&mut b.lock().unwrap().items);
            if let Some(u) = w.upgrade() {
                u.set_dlg_open(false);
                u.set_dlg_batch(false);
                if !items.is_empty() {
                    u.set_grab_text(items.iter().map(|(l, _)| l.clone()).collect::<Vec<_>>().join("\n").into());
                    u.set_grab_status(("Cancelled. Nothing was added.").to_string().into());
                    u.set_grab_open(true);
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_dlg_change_folder(move || {
            if let Some(u) = w.upgrade() {
                let start = PathBuf::from(u.get_dlg_folder().to_string());
                let mut d = rfd::FileDialog::new();
                if start.is_dir() {
                    d = d.set_directory(&start);
                }
                if let Some(p) = d.pick_folder() {
                    u.set_dlg_folder(p.to_string_lossy().to_string().into());
                }
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let data = appdata.clone();
        let (c_clip, c_sound, c_finish) = (ctx.clip_on.clone(), ctx.sound_on.clone(), ctx.finish_on.clone());
        let c_done = ctx.done_on.clone();
        let c_toast = ctx.toast_on.clone();
        ui.on_save_settings(move || {
            if let Some(u) = w.upgrade() {
                apply_settings(&m, &u);
                if save_settings(&data, &u) {
                    u.set_accent_saved(u.get_accent_kind());
                    u.set_theme_saved(u.get_theme_pref());
                }
                accent_save.set(u.get_accent_kind());
                set_startup(u.get_opt_startup());
                set_magnet_handler(u.get_opt_magnet());
                c_clip.set(u.get_opt_clip());
                c_sound.set(u.get_opt_sound());
                c_finish.set(u.get_finish());
                c_done.set(u.get_opt_donewin());
                c_toast.set(u.get_opt_toast());
            }
        });
    }

    // ---- add trackers to a torrent (row menu)
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_trackers_save(move |id, text: SharedString| {
            let Some(it) = m.get(id as i64) else { return };
            let t = text.trim().to_string();
            if t.is_empty() {
                return;
            }
            m.bt_add_trackers(&it, t);
            if let Some(u) = w.upgrade() {
                u.set_toast(("Trackers added").to_string().into());
            }
        });
    }

    // ---- per-download schedule (row menu and the new-download window)
    {
        // the row menu asked for this download's formats: read them from the site and fill the list
        let m = mgr.clone();
        let w = ui.as_weak();
        let ids = cm_fmts.clone();
        ui.on_fmt_open(move |id| {
            let Some(it) = m.get(id as i64) else { return };
            if let Some(u) = w.upgrade() {
                u.set_cm_fmt_note(("Reading the formats...").to_string().into());
            }
            let url = it.link();
            let w2 = w.clone();
            let ids2 = ids.clone();
            let ck = it.cookie_header();
            m.formats(url, it.referer.clone(), ck, move |res| {
                let _ = w2.upgrade_in_event_loop(move |u| match res {
                    Ok(list) => {
                        let mut labels = Vec::new();
                        let mut sel = Vec::new();
                        for c in &list {
                            labels.push(SharedString::from(c.label.clone()));
                            sel.push(c.id.clone());
                        }
                        *ids2.lock().unwrap() = sel;
                        u.set_cm_fmt_list(ModelRc::new(VecModel::from(labels)));
                        u.set_cm_fmt_note("".into());
                    }
                    Err(e) => u.set_cm_fmt_note(e.into()),
                });
            });
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let ids = cm_fmts.clone();
        ui.on_fmt_pick(move |id, idx| {
            let Some(it) = m.get(id as i64) else { return };
            let at = idx.max(0) as usize;
            let fid = ids.lock().unwrap().get(at).cloned().unwrap_or_default();
            let Some(u) = w.upgrade() else { return };
            let label = u.get_cm_fmt_list().row_data(at).map(|x| x.to_string()).unwrap_or_default();
            m.set_fmt(&it, &fid, &label);
            u.set_cm_fmt_cur(if label.is_empty() { ("Settings").to_string() } else { label.clone() }.into());
            u.set_toast(format!("{}: {}", ("Quality").to_string(), if label.is_empty() { ("Settings").to_string() } else { label }).into());
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_schedule_open(move |id| {
            let Some(it) = m.get(id as i64) else { return };
            if let Some(u) = w.upgrade() {
                let st = *it.start_at.lock().unwrap();
                let sp = *it.stop_at.lock().unwrap();
                u.set_sched_id(id);
                u.set_sched_name(it.name().into());
                u.set_sched_start_text(if st > 0 { engine::clock_text(st).into() } else { "".into() });
                u.set_sched_stop_text(if sp > 0 { engine::clock_text(sp).into() } else { "".into() });
                u.set_sched_open(true);
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_schedule_save(move |id, start: SharedString, stop: SharedString| {
            let Some(it) = m.get(id as i64) else { return };
            let (a, b) = (start.trim().to_string(), stop.trim().to_string());
            let am = if a.is_empty() { -1 } else { parse_hhmm(&a) };
            let bm = if b.is_empty() { -1 } else { parse_hhmm(&b) };
            if (!a.is_empty() && am < 0) || (!b.is_empty() && bm < 0) {
                if let Some(u) = w.upgrade() {
                    u.set_toast(("Write the time as HH:MM, for example 21:30").to_string().into());
                }
                return;
            }
            m.set_item_schedule(&it, if am >= 0 { engine::epoch_at(am) } else { 0 }, if bm >= 0 { engine::epoch_at(bm) } else { 0 });
            if let Some(u) = w.upgrade() {
                u.set_toast(("Schedule saved").to_string().into());
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_schedule_clear(move |id| {
            if let Some(it) = m.get(id as i64) {
                m.set_item_schedule(&it, 0, 0);
                if let Some(u) = w.upgrade() {
                    u.set_toast(("Schedule cleared").to_string().into());
                }
            }
        });
    }
    {
        // Settings -> Temp folder: pick the folder with the normal Windows folder dialog
        let w = ui.as_weak();
        ui.on_temp_browse(move || {
            if let Some(u) = w.upgrade() {
                let start = PathBuf::from(u.get_temp_text().to_string());
                let mut d = rfd::FileDialog::new();
                if start.is_dir() {
                    d = d.set_directory(&start);
                }
                if let Some(p) = d.pick_folder() {
                    u.set_temp_text(p.to_string_lossy().to_string().into());
                }
            }
        });
    }

    // ---- per-download speed limit (the "..." menu and the detail window)
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_limit_save(move |id, num, mb, kb| {
            let Some(it) = m.get(id as i64) else { return };
            let k = resolve_limit_kb(num.as_str(), mb, kb.max(0) as u64);
            m.set_item_limit(&it, k);
            if let Some(u) = w.upgrade() {
                u.set_toast(format!("{} {}", ("Speed limit:").to_string(), limit_label(k)).into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_limit_custom(move || {
            if let Some(u) = w.upgrade() {
                let k = resolve_limit_kb(u.get_limit_num().as_str(), u.get_limit_unit_mb(), u.get_limit_kb().max(0) as u64);
                u.set_limit_kb(k as i32);
                u.set_limit_num("".into());
            }
        });
    }

    {
        // which header column was clicked, from the row width and the pointer: 0 Name, 1 Status, 2 Speed, 3 Size,
        // 4 Peers / Quality, 5 Completed, 6 ETA. The widths are the ones this window was given, and the narrow
        // layout's own (the header hides the last three there), so no binding in the header has to read the layout
        // back and the stack stays intact.
        let w = ui.as_weak();
        let sort = sort.clone();
        ui.on_sort_at(move |x: f32, row_w: f32| {
            let Some(u) = w.upgrade() else { return };
            let logical = u.window().size().width as f32 / u.window().scale_factor();
            let narrow = logical < 1370.0;
            let (st, sp, sz, pe, dn, et) = if narrow {
                (150.0, 100.0, 96.0, 0.0, 0.0, 0.0)
            } else {
                (
                    u.get_cw_status() as f32,
                    u.get_cw_speed() as f32,
                    u.get_cw_size() as f32,
                    u.get_cw_peers() as f32,
                    u.get_cw_done() as f32,
                    u.get_cw_eta() as f32,
                )
            };
            // the name column takes what is left of the row, after the 12px of padding on each side
            let name_w = (row_w - 24.0 - (st + sp + sz + pe + dn + et)).max(110.0);
            let widths = [name_w, st, sp, sz, pe, dn, et];
            let mut col = 6i32;
            let mut edge = 12.0f32;
            for (i, wd) in widths.iter().enumerate() {
                if x < edge + wd {
                    col = i as i32;
                    break;
                }
                edge += wd;
            }
            // the live columns never sort, and a column that is not on screen cannot be clicked either
            if !matches!(col, 0 | 1 | 3 | 5) {
                return;
            }
            let mut s = sort.lock().unwrap();
            // the same header again turns the list around; a different one starts at its beginning
            if s.0 == col {
                s.1 = !s.1;
            } else {
                s.0 = col;
                s.1 = false;
            }
            let (c, desc) = *s;
            u.set_sort_col(c);
            u.set_sort_desc(desc);
        });
    }

    // ---- Grab Link dialog
    {
        let w = ui.as_weak();
        ui.on_grab_paste(move || {
            if let Ok(mut cb) = arboard::Clipboard::new() {
                if let Ok(t) = cb.get_text() {
                    if let Some(u) = w.upgrade() {
                        let cur = u.get_grab_text().to_string();
                        let sep = if cur.is_empty() || cur.ends_with('\n') { "" } else { "\n" };
                        let all = format!("{}{}{}", cur, sep, t);
                        u.set_grab_status(format!("{} {}", extract_urls(&all).len(), ("links in the box").to_string()).into());
                        u.set_grab_text(all.into());
                    }
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_grab_load_file(move || {
            if let Some(p) = rfd::FileDialog::new().add_filter("Text files", &["txt", "lst", "csv", "md"]).pick_file() {
                if let Ok(t) = std::fs::read_to_string(&p) {
                    if let Some(u) = w.upgrade() {
                        u.set_grab_status(format!("{} {}", extract_urls(&t).len(), ("links loaded").to_string()).into());
                        u.set_grab_text(t.into());
                    }
                }
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let gs_scan = grab_scan.clone();
        ui.on_grab_scan(move |text: SharedString| {
            let Some(page) = extract_urls(&text).into_iter().next() else {
                if let Some(u) = w.upgrade() {
                    u.set_grab_status(("Paste a page link first, then press Scan page").to_string().into());
                }
                return;
            };
            if let Some(u) = w.upgrade() {
                u.set_grab_status(("Scanning the page...").to_string().into());
            }
            let w2 = w.clone();
            let gs = gs_scan.clone();
            let from = page.clone();
            m.scan_page(page, move |res| {
                // what a batch may claim as its referer: only a scan that worked, on a real http(s) page
                *gs.lock().unwrap() = match &res {
                    Ok(v) if !v.is_empty() && (from.starts_with("http://") || from.starts_with("https://")) => {
                        Some((from.clone(), v.clone()))
                    }
                    _ => None,
                };
                let _ = w2.upgrade_in_event_loop(move |u| match res {
                    Ok(v) if !v.is_empty() => {
                        u.set_grab_status(format!("{} {}", v.len(), ("links found. Remove the ones you don't want, then press Queue all").to_string()).into());
                        u.set_grab_text(v.join("\n").into());
                    }
                    Ok(_) => u.set_grab_status(("No download links found on that page").to_string().into()),
                    Err(e) => u.set_grab_status(format!("{}: {}", ("Could not open the page").to_string(), e).into()),
                });
            });
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let gs_dl = grab_scan.clone();
        ui.on_grab_download(move |text: SharedString| {
            let links = extract_urls(&text);
            // the page is claimed only when every link here was found by the last scan, so a page from an earlier
            // scan never attaches itself to links that were pasted later; no scan, no referer, as before
            let referer = scan_referer(&gs_dl.lock().unwrap(), &links);
            if links.is_empty() {
                if let Some(u) = w.upgrade() {
                    u.set_grab_status(("No links found in the box").to_string().into());
                }
                return;
            }
            // the names are found for the whole batch before anything is added, so the list shows real file
            // names from the first row instead of the URL's identifier that changes as each download starts
            if let Some(u) = w.upgrade() {
                let n = links.len();
                u.set_grab_status(format!("{} 0/{}", ("Reading the file names...").to_string(), n).into());
            }
            let w1 = w.clone();
            let w2 = w.clone();
            let b = batch.clone();
            let rf = referer.clone();
            m.name_batch(
                links,
                move |named, total| {
                    let _ = w1.upgrade_in_event_loop(move |u| {
                        u.set_grab_status(format!("{} {}/{}", ("Reading the file names...").to_string(), named, total).into());
                    });
                },
                move |items| {
                    let _ = w2.upgrade_in_event_loop(move |u| {
                        u.set_grab_text("".into());
                        u.set_grab_status("".into());
                        u.set_grab_open(false);
                        let last = b.lock().unwrap().last_dir.clone();
                        show_batch_confirm(&u, items, u.get_folder_text().to_string(), last, &b, rf);
                    });
                },
            );
        });
    }

    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_grab_torrent_file(move || {
            if let Some(p) = rfd::FileDialog::new().add_filter("Torrent files", &["torrent"]).pick_file() {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file.torrent".to_string());
                let msg = match std::fs::read(&p) {
                    Ok(bytes) => match m.add_torrent_file(bytes, &name, Some(p.as_path())) {
                        Ok(Some(_)) => ("Torrent added").to_string(),
                        Ok(None) => ("Reading the torrent files...").to_string(),
                        Err(e) => format!("{}: {}", ("Could not add it").to_string(), e),
                    },
                    Err(e) => format!("{}: {}", ("Could not read the file").to_string(), e),
                };
                if let Some(u) = w.upgrade() {
                    // the grab panel is not open when this runs (the button lives in the closed panel),
                    // so the result goes where every other add path puts it: the toast
                    u.set_toast(msg.into());
                }
            }
        });
    }
    {
        let m = mgr.clone();
        ui.on_clear_completed(move || {
            for it in m.snapshot() {
                if it.status() == COMPLETED {
                    m.remove(it.id);
                }
            }
        });
    }

    // ---- right-click menu on a download
    {
        let m = mgr.clone();
        let accent = accent_cell.clone();
        let dark = dark_cell.clone();
        let wins = wins.clone();
        let w = ui.as_weak();
        ui.on_menu_action(move |id, action: SharedString| {
            let Some(it) = m.get(id as i64) else { return };
            let toast = |msg: String| {
                if let Some(u) = w.upgrade() {
                    u.set_toast(msg.into());
                }
            };
            match action.as_str() {
                "open" => {
                    if it.status() == COMPLETED {
                        open_file(&it.path());
                    }
                }
                "folder" => {
                    if it.status() == COMPLETED {
                        open_folder(&it.path());
                    } else {
                        let _ = std::process::Command::new("explorer").arg(&it.dir).spawn();
                    }
                }
                "copy" => match arboard::Clipboard::new().and_then(|mut c| c.set_text(it.link())) {
                    Ok(_) => toast(("Link copied").to_string()),
                    Err(_) => toast(("Could not copy the link").to_string()),
                },
                "sha" => {
                    let path = it.path();
                    if !path.is_file() {
                        toast(("SHA-256 works on a single finished file").to_string());
                    } else {
                        toast(("Calculating SHA-256...").to_string());
                        let wk = w.clone();
                        std::thread::spawn(move || {
                            let msg = match sha256_file(&path) {
                                Ok(h) => match arboard::Clipboard::new().and_then(|mut c| c.set_text(h.clone())) {
                                    Ok(_) => format!("{}: {}...", ("SHA-256 copied").to_string(), &h[..16]),
                                    Err(_) => format!("SHA-256: {}", h),
                                },
                                Err(e) => format!("{}: {}", ("Could not read the file").to_string(), e),
                            };
                            let _ = wk.upgrade_in_event_loop(move |u| u.set_toast(msg.into()));
                        });
                    }
                }
                "pause" => m.pause(&it),
                "resume" => m.start(&it),
                "prio-up" => {
                    m.change_priority(&it, 1);
                    toast(format!("{} {:+}", ("Priority").to_string(), it.prio.load(Relaxed)));
                }
                "prio-down" => {
                    m.change_priority(&it, -1);
                    toast(format!("{} {:+}", ("Priority").to_string(), it.prio.load(Relaxed)));
                }
                "redownload" => {
                    m.redownload(&it);
                    toast(("Starting again from zero").to_string());
                }
                "trash" => {
                    m.trash(&it);
                    toast(("Moved to Trash").to_string());
                }
                "restore" => {
                    m.restore(&it);
                    toast(("Restored").to_string());
                }
                "delete-files" => m.remove_files(id as i64),
                // the toolbar's Progress button: the per-download progress window
                "progress" => open_progress(&m, &wins, id as i64, accent.get(), dark.get()),
                "remove" => m.remove(id as i64),
                _ => {}
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_move_to_queue(move |id, qid| {
            if let Some(it) = m.get(id as i64) {
                m.set_item_queue(&it, qid as i64);
                if let Some(u) = w.upgrade() {
                    u.set_toast(("Moved to the queue").to_string().into());
                }
            }
        });
    }

    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let md = model.clone();
        ui.on_confirm_yes(move |action: SharedString, id| {
            // every branch says what it actually did; a confirm that touched nothing says so
            let msg: String = match action.as_str() {
                "sel-remove" | "sel-delete-files" => {
                    let files = action.as_str() == "sel-delete-files";
                    let ids = bulk_ids(&md, id);
                    if ids.is_empty() {
                        ("Select a download first").to_string()
                    } else {
                        for sid in &ids {
                            if files {
                                m.remove_files(*sid);
                            } else {
                                m.remove(*sid);
                            }
                        }
                        format!("{}: {}", if files { ("Deleted with files") } else { ("Removed from the list") }, ids.len())
                    }
                }
                "delete-files" => {
                    m.remove_files(id as i64);
                    ("Deleted with files").to_string()
                }
                "remove" => {
                    m.remove(id as i64);
                    ("Removed from the list").to_string()
                }
                "clear-completed" => {
                    let mut n = 0;
                    for it in m.snapshot() {
                        if it.status() == COMPLETED && !it.trashed.load(Relaxed) {
                            m.remove(it.id);
                            n += 1;
                        }
                    }
                    format!("{}: {}", ("Cleared the completed downloads").to_string(), n)
                }
                _ => ("Done").to_string(),
            };
            if let Some(u) = w.upgrade() {
                u.set_toast(msg.into());
            }
        });
    }

    // ---- check boxes: tick several downloads, then pause / resume / remove them together
    {
        let md = model.clone();
        let w = ui.as_weak();
        ui.on_toggle_select(move |id| {
            for i in 0..md.row_count() {
                if let Some(mut r) = md.row_data(i) {
                    if r.id == id {
                        r.sel = !r.sel;
                        md.set_row_data(i, r);
                        break;
                    }
                }
            }
            sel_count_refresh(&w, &md);
        });
    }
    for all in [true, false] {
        let md = model.clone();
        let w = ui.as_weak();
        let f = move || {
            for i in 0..md.row_count() {
                if let Some(mut r) = md.row_data(i) {
                    r.sel = all;
                    md.set_row_data(i, r);
                }
            }
            sel_count_refresh(&w, &md);
        };
        if all {
            ui.on_select_all(f);
        } else {
            ui.on_select_none(f);
        }
    }
    {
        let m = mgr.clone();
        let md = model.clone();
        let w = ui.as_weak();
        ui.on_sel_pause(move || {
            let clicked = w.upgrade().map(|u| u.get_sel_id()).unwrap_or(0);
            for sid in bulk_ids(&md, clicked) {
                if let Some(it) = m.get(sid) {
                    if matches!(it.status(), DOWNLOADING | QUEUED) {
                        m.pause(&it);
                    }
                }
            }
        });
    }
    {
        let m = mgr.clone();
        let md = model.clone();
        let wins = wins.clone();
        let accent = accent_cell.clone();
        let dark = dark_cell.clone();
        let w = ui.as_weak();
        ui.on_sel_progress(move || {
            let clicked = w.upgrade().map(|u| u.get_sel_id()).unwrap_or(0);
            // one window, not one per ticked row: the first ticked download (else the clicked one)
            if let Some(sid) = bulk_ids(&md, clicked).first() {
                open_progress(&m, &wins, *sid, accent.get(), dark.get());
            }
        });
    }
    {
        let m = mgr.clone();
        let md = model.clone();
        let w = ui.as_weak();
        ui.on_sel_resume(move || {
            let clicked = w.upgrade().map(|u| u.get_sel_id()).unwrap_or(0);
            for sid in bulk_ids(&md, clicked) {
                if let Some(it) = m.get(sid) {
                    if matches!(it.status(), PAUSED | FAILED) && !it.trashed.load(Relaxed) {
                        m.start(&it);
                    }
                }
            }
        });
    }

    // ---- queues
    {
        let m = mgr.clone();
        ui.on_queue_start(move |id: i32| {
            // the queue the dialog has selected; 0 (a queue that does not exist yet) matches nothing
            let s = id as i64;
            for it in m.snapshot() {
                if !it.trashed.load(Relaxed) && (s == 0 || it.queue.load(Relaxed) == s) && matches!(it.status(), PAUSED | FAILED) {
                    m.start(&it);
                }
            }
        });
    }
    {
        let m = mgr.clone();
        ui.on_queue_stop(move |id: i32| {
            let s = id as i64;
            for it in m.snapshot() {
                if (s == 0 || it.queue.load(Relaxed) == s) && matches!(it.status(), QUEUED | DOWNLOADING) {
                    m.pause(&it);
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_queue_new(move || {
            if let Some(u) = w.upgrade() {
                u.set_qs_new(true);
                u.set_qs_id(0);
                u.set_qs_name("".into());
                u.set_qs_parallel(1);
                u.set_qs_can_delete(false);
                u.set_qs_open(true);
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        ui.on_queue_edit(move || {
            let Some(u) = w.upgrade() else { return };
            let qs = m.queues();
            // the queue the dialog was last on, if it still exists, otherwise the first one
            let want = u.get_qs_id();
            let q = qs.iter().find(|q| q.id as i32 == want).or_else(|| qs.first());
            if let Some(q) = q {
                u.set_qs_new(false);
                u.set_qs_id(q.id as i32);
                u.set_qs_name(q.name.clone().into());
                u.set_qs_parallel(q.parallel as i32);
                u.set_qs_can_delete(q.id != 1);
                u.set_qs_open(true);
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let sel = qsel.clone();
        ui.on_queue_save(move || {
            if let Some(u) = w.upgrade() {
                let name = u.get_qs_name().to_string();
                let par = u.get_qs_parallel().max(1) as usize;
                if u.get_qs_new() {
                    match m.add_queue(&name, par) {
                        Ok(id) => {
                            sel.set(id);
                            u.set_qs_new(false);
                            u.set_qs_id(id as i32);
                            u.set_qs_can_delete(id != 1);
                        }
                        // no queue was saved, so there is no id to select: the window stays as it is
                        Err(e) => u.set_toast(format!("Could not save the queue: {}", e).into()),
                    }
                } else if let Err(e) = m.update_queue(u.get_qs_id() as i64, &name, par) {
                    u.set_toast(format!("Could not save the queue: {}", e).into());
                }
                refresh_queues(&u, &m, sel.get());
            }
        });
    }
    {
        let m = mgr.clone();
        let w = ui.as_weak();
        let sel = qsel.clone();
        ui.on_queue_delete(move || {
            if let Some(u) = w.upgrade() {
                let id = u.get_qs_id() as i64;
                if let Err(e) = m.delete_queue(id) {
                    u.set_toast(format!("Could not delete the queue: {}", e).into());
                }
                if sel.get() == id {
                    sel.set(0);
                }
                refresh_queues(&u, &m, sel.get());
            }
        });
    }

    // ---- files dropped on the window (.torrent, link files, text files with links)
    {
        use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
        let w = ui.as_weak();
        let m = mgr.clone();
        let q = confirm_q.clone();
        ui.window().on_winit_window_event(move |_, ev| {
            match ev {
                // coming back from minimized / covered / resized: draw the whole window again (no blank window)
                winit::event::WindowEvent::Focused(true) | winit::event::WindowEvent::Occluded(false) | winit::event::WindowEvent::Resized(_) => {
                    if let Some(u) = w.upgrade() {
                        u.set_repaint(!u.get_repaint());
                    }
                }
                winit::event::WindowEvent::HoveredFile(_) => {
                    if let Some(u) = w.upgrade() {
                        u.set_drop_hover(true);
                    }
                }
                winit::event::WindowEvent::HoveredFileCancelled => {
                    if let Some(u) = w.upgrade() {
                        u.set_drop_hover(false);
                    }
                }
                winit::event::WindowEvent::DroppedFile(path) => {
                    if let Some(u) = w.upgrade() {
                        u.set_drop_hover(false);
                        handle_dropped(&u, &m, &q, path);
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    // ---- column widths: the end of a drag on a header divider writes the settings file
    {
        let d = ctx.appdata.clone();
        let w = ui.as_weak();
        ui.on_cols_changed(move || {
            if let Some(u) = w.upgrade() {
                save_cols(&d, &u);
            }
        });
    }

    Ok((ui, model))
}

/// Show the main window (create it if it doesn't exist) and bring it to the front.
fn open_window(ctx: &Ctx, slot: &UiSlot) {
    let existing = slot.borrow().as_ref().map(|(u, _)| u.clone_strong());
    if let Some(u) = existing {
        bring_front(&u);
        return;
    }
    if let Ok((u, model)) = create_window(ctx) {
        bring_front(&u);
        *slot.borrow_mut() = Some((u, model));
    }
}

/// Hand the memory that isn't needed right now back to Windows.
#[cfg(windows)]
fn trim_memory() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSize(h: isize, min: usize, max: usize) -> i32;
    }
    unsafe {
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}
#[cfg(not(windows))]
fn trim_memory() {}

/// Settings -> engine, without needing a window.
fn apply_saved_settings(m: &Arc<Manager>, s: &Settings, dir: &Path) {
    if std::fs::create_dir_all(dir).is_ok() {
        m.set_dir(dir.to_path_buf());
    }
    m.set_connections(s.conns.max(1) as usize);
    m.set_limit_kb(s.limit_kb.max(0) as u64);
    m.set_sort(s.sort);
    m.set_ask(s.ask);
    m.set_hd(s.hd);
    m.set_popup(s.popup);
    m.set_vquality(s.vq.clamp(0, 4) as u8);
    m.set_bt_peers(s.bt_peers.max(1) as usize);
    m.set_bt_ask(s.bt_ask);
    m.set_schedule(parse_hhmm(&s.sched_start), parse_hhmm(&s.sched_stop));
}

fn main() -> anyhow::Result<()> {
    // Portable mode: a file called portable.txt next to shadowstep.exe keeps everything in that folder
    // (data\ for the database, settings and tools, Downloads\ShadowStep for files), so it runs from a USB stick.
    let portable_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())).filter(|d| d.join("portable.txt").exists());
    let portable = portable_dir.is_some();
    let appdata = match &portable_dir {
        Some(d) => d.join("data"),
        None => std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(".")).join("ShadowStep"),
    };
    let home = match &portable_dir {
        Some(d) => d.clone(),
        None => std::env::var("USERPROFILE").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(".")),
    };
    let _ = std::fs::create_dir_all(&appdata);
    {
        // anything unexpected is written to crash.log (the app itself keeps running when it can)
        let log = appdata.join("crash.log");
        std::panic::set_hook(Box::new(move |info| {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                use std::io::Write;
                let _ = writeln!(f, "[{}] {}", t, info);
            }
        }));
    }
    // the setup screen's postinstall box: fetch the signed extension, hand it to the browser, and leave
    if std::env::args().any(|a| a == "--get-extension") {
        let st = Arc::new(update::State::default());
        if let Err(e) = update::get_ext_now(&appdata, &st) {
            rfd::MessageDialog::new()
                .set_title("ShadowStep")
                .set_description(format!(
                    "The extension did not download: {}.\n\nYou can try again from Settings, under Firefox extension.",
                    e
                ))
                .set_level(rfd::MessageLevel::Warning)
                .show();
        }
        return Ok(());
    }
    let token = load_token(&appdata);
    // a magnet or http(s) link given on the command line: `shadowstep.exe https://host/file.zip` (also ShadowStep set as the magnet handler)
    let launch_link = std::env::args().skip(1).find(|a| a.starts_with("magnet:") || a.starts_with("http://") || a.starts_with("https://"));
    if let Some(l) = &launch_link {
        let body = serde_json::json!({ "url": l }).to_string();
        if post_local(&token, "/add", &body).is_some() {
            return Ok(()); // the running ShadowStep took it
        }
    } else {
        let body = serde_json::json!({ "build": env!("SS_BUILD").parse::<u64>().unwrap_or(0) }).to_string();
        if let Some(r) = post_local(&token, "/handover", &body) {
            if r.contains("\"quit\":true") {
                // an older ShadowStep is running: it closes itself, then this one takes over
                let addr: std::net::SocketAddr = "127.0.0.1:6819".parse().unwrap();
                for _ in 0..40 {
                    if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            } else {
                return Ok(()); // the same version is running: it was asked to show its window
            }
        } else if post_local(&token, "/show", "").is_some() {
            return Ok(()); // an old version without hand-over: it shows its window
        }
    }
    let first_run = !appdata.join("settings.json").exists();
    let tray_start = std::env::args().any(|a| a == "--tray");
    let settings = load_settings(&appdata);
    let default_dir = settings.dir.clone().unwrap_or_else(|| home.join("Downloads").join("ShadowStep"));
    let proxy = if settings.proxy.trim().is_empty() { None } else { Some(settings.proxy.trim().to_string()) };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(6)
        .thread_keep_alive(Duration::from_secs(2))
        .thread_stack_size(1 << 20)
        .enable_all()
        .build()?;
    let tmp_root = settings.tmp_dir.clone().unwrap_or_else(|| appdata.join("tmp"));
    let mgr = Manager::new(rt.handle().clone(), appdata.clone(), default_dir.clone(), proxy, tmp_root)?;
    let api_ok = api::start(mgr.clone(), token.clone()).is_ok();

    // in-app update: one unauthenticated GET on the public releases API, then every six hours
    let upd_state: Arc<update::State> = Arc::new(update::State::default());
    update::spawn(appdata.clone(), upd_state.clone());
    let ctx = Ctx {
        accent: Rc::new(Cell::new(settings.accent)),
        dark: Rc::new(Cell::new(settings.theme == 2)),
        upd: upd_state,
        notes: Rc::new(RefCell::new(None)),
        help: Rc::new(RefCell::new(None)),
        mgr: mgr.clone(),
        appdata: appdata.clone(),
        home: home.clone(),
        filter: Rc::new(Cell::new(0i32)),
        // links waiting for the "new download" window (from the browser, or pasted while "ask before adding" is on)
        confirm_q: Rc::new(RefCell::new(VecDeque::new())),
        cur: Rc::new(RefCell::new(None)),
        batch: Arc::new(Mutex::new(GrabBatch::default())),
        sort: Arc::new(Mutex::new((-1, false))),
        grab_scan: Arc::new(Mutex::new(None)),
        dlg_size0: Rc::new(RefCell::new(String::new())),
        cm_fmts: Arc::new(Mutex::new(Vec::new())),
        wins: Rc::new(RefCell::new(HashMap::new())),
        qsel: Rc::new(Cell::new(0i64)), // 0 = all queues
        search: Rc::new(RefCell::new(String::new())),
        clip_on: Rc::new(Cell::new(settings.clip)),
        sound_on: Rc::new(Cell::new(settings.sound)),
        finish_on: Rc::new(Cell::new(settings.finish)),
        done_on: Rc::new(Cell::new(settings.done_win)),
        toast_on: Rc::new(Cell::new(settings.toast)),
    };
    let slot: UiSlot = Rc::new(RefCell::new(None));
    apply_saved_settings(&mgr, &settings, &default_dir);
    if let Some(l) = launch_link {
        mgr.add_ext(l, AddOpts::default());
    }
    if first_run {
        let _ = update_settings_json(&appdata.join("settings.json"), |_| {});
        if !portable {
            set_startup(true); // a portable copy leaves nothing in the registry unless the user switches it on
        }
    }
    // ---- tray
    let tray = TrayIconBuilder::new()
        .with_menu_on_left_click(false)
        .with_tooltip("ShadowStep")
        .with_icon(make_icon())
        .build()?;
    let mut ids = rebuild_menu(&tray, &[])?;
    let mut last_entries: Vec<(i64, String)> = Vec::new();
    let mut last_rebuild = Instant::now();
    let token_c = token.clone();

    // ---- refresh timer: rows, speeds, tray events, clipboard, browser requests
    let speeds: Rc<RefCell<HashMap<i64, (u64, Instant, f64)>>> = Rc::new(RefCell::new(HashMap::new()));
    let timer = Timer::default();
    {
        let m = mgr.clone();
        let slot = slot.clone();
        let ctx = ctx.clone();
        let filter = ctx.filter.clone();
        let accent = ctx.accent.clone();
        let dark = ctx.dark.clone();
        let q = ctx.confirm_q.clone();
        let sort = ctx.sort.clone();
        let cur = ctx.cur.clone();
        let wins = ctx.wins.clone();
        let qsel = ctx.qsel.clone();
        let search = ctx.search.clone();
        let (clip_on, sound_on, finish_on) = (ctx.clip_on.clone(), ctx.sound_on.clone(), ctx.finish_on.clone());
        let done_on = ctx.done_on.clone();
        let notify_on = ctx.toast_on.clone();
        let mut last_tip = String::new();
        let mut done_q: VecDeque<i64> = VecDeque::new();
        let mut done_win: Option<DoneWindow> = None;
        let mut pv_wins: HashMap<u64, TorrentFilesWindow> = HashMap::new();
        let mut pv_seen: HashSet<u64> = HashSet::new();
        let graph_model: Rc<VecModel<f32>> = Rc::new(VecModel::from(vec![0.0f32; 30]));
        let mut graph_set = false;
        let mut last_graph: Vec<f32> = Vec::new();
        let mut toast_last = String::new();
        let mut toast_until = Instant::now();
        let mut hist: VecDeque<f32> = VecDeque::from(vec![0.0f32; 30]);
        let mut was_busy = false;
        let mut done_seen: HashSet<i64> = HashSet::new();
        // ids already seen failing, so a failure is noticed once and a retry that fails again is too
        let mut failed_seen: HashSet<i64> = HashSet::new();
        let mut seen_init = false;
        let mut tick: u32 = 0;
        let mut last_accent = accent.get();
        let mut last_dark = dark.get();
        let mut clip: Option<arboard::Clipboard> = None;
        let mut last_clip = String::new();
        let mut last_ext_note = String::new();
        timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
          let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // the window was closed: free it completely (this is what keeps the tray-only memory tiny)
            let closed = slot.borrow().as_ref().map(|(w, _)| !w.window().is_visible()).unwrap_or(false);
            if closed {
                *slot.borrow_mut() = None;
                last_graph.clear();
                graph_set = false;
                trim_memory();
            }
            if m.take_quit() {
                let _ = slint::quit_event_loop();
            }
            if m.take_show() {
                open_window(&ctx, &slot);
            }
            // the installer runs on its own thread and clears its busy flag when it gives up, so the
            // badge can leave "Downloading..." instead of sticking there for the rest of the run
            if let Some((w, _)) = slot.borrow().as_ref() {
                if w.get_upd_busy() && !ctx.upd.busy.load(Relaxed) {
                    w.set_upd_busy(false);
                }
                // the extension button: the busy state leaves when the thread is done, and the line says where the
                // file went, so a press is never left without an answer
                if w.get_ext_busy() && !ctx.upd.ext_busy.load(Relaxed) {
                    w.set_ext_busy(false);
                }
                let n = ctx.upd.ext_note.lock().map(|g| g.clone()).unwrap_or_default();
                if !n.is_empty() && n != last_ext_note {
                    last_ext_note = n;
                    w.set_ext_line(last_ext_note.clone().into());
                }
                // a newer extension on the release: its own notice, apart from an app update
                if ctx.upd.ext_new.load(Relaxed) && !ctx.upd.ext_dismissed.load(Relaxed) && !w.get_ext_upd_show() {
                    if let Some(e) = ctx.upd.ext.lock().ok().and_then(|g| g.clone()) {
                        if !e.version.is_empty() {
                            w.set_ext_upd_text(format!("Extension {} is out", e.version).into());
                            w.set_ext_upd_show(true);
                        }
                    }
                }
                // Check for updates: both answers, said plainly, including when there is nothing new
                if w.get_chk_busy() && !ctx.upd.checking.load(Relaxed) {
                    w.set_chk_busy(false);
                    let r = ctx.upd.report.lock().map(|g| g.clone()).unwrap_or_default();
                    if !r.err.is_empty() {
                        w.set_chk_app(format!("Could not check: {}.", r.err).into());
                        w.set_chk_ext("".into());
                        w.set_chk_app_new(false);
                        w.set_chk_ext_new(false);
                    } else {
                        let app = if r.app_new.is_empty() { format!("App {} is the newest.", r.app_now) } else { format!("App {} is out.", r.app_new) };
                        let ext = if r.ext_now.is_empty() {
                            "This release does not carry the extension.".to_string()
                        } else if r.ext_new.is_empty() {
                            format!("Extension {} is the newest.", r.ext_now)
                        } else {
                            format!("Extension {} is out.", r.ext_new)
                        };
                        w.set_chk_app(app.into());
                        w.set_chk_ext(ext.into());
                        w.set_chk_app_new(!r.app_new.is_empty());
                        w.set_chk_ext_new(!r.ext_new.is_empty());
                    }
                    w.set_chk_open(true);
                }
            }
            // The two separate windows follow their own download from here. A Slint timer created inside a callback is
            // dropped as soon as the callback returns, and a dropped timer stops, so this is the only place that can
            // keep them honest: the button leaves "Downloading...", the line reports progress, and a stop always ends
            // in a sentence.
            update::ext_watchdog(&ctx.upd);
            if let Some(h) = ctx.help.borrow().as_ref() {
                let busy = ctx.upd.ext_busy.load(Relaxed);
                if h.get_busy() && !busy {
                    h.set_busy(false);
                }
                let line = if busy {
                    let (got, total) = ctx.upd.progress.lock().map(|g| *g).unwrap_or((0, 0));
                    if total > 0 {
                        format!("Downloading the extension... {} KB of {} KB", got / 1024, total / 1024)
                    } else {
                        "Downloading the extension...".to_string()
                    }
                } else {
                    ctx.upd.ext_note.lock().map(|g| g.clone()).unwrap_or_default()
                };
                if !line.is_empty() && line != h.get_ext_line().to_string() {
                    h.set_ext_line(line.into());
                }
            }
            if let Some(nw) = ctx.notes.borrow().as_ref() {
                let busy = ctx.upd.busy.load(Relaxed);
                let (done, total) = ctx.upd.progress.lock().map(|g| *g).unwrap_or((0, 0));
                let err = ctx.upd.error.lock().map(|g| g.clone()).unwrap_or_default();
                if nw.get_busy() && !busy {
                    nw.set_busy(false);
                }
                let status = if busy {
                    if total > 0 {
                        format!("Downloading: {:.1} MB of {:.1} MB", done as f64 / 1_048_576.0, total as f64 / 1_048_576.0)
                    } else {
                        "Downloading...".to_string()
                    }
                } else {
                    err
                };
                if nw.get_status() != status {
                    nw.set_status(status.into());
                }
            }
            // the update check can land after the window opened: show the bar when it does
            if !ctx.upd.dismissed.load(Relaxed) {
                if let Some((w, _)) = slot.borrow().as_ref() {
                    let pending = ctx.upd.info.lock().ok().and_then(|g| g.clone());
                    if let Some(i) = pending {
                        if !w.get_upd_show() {
                            let txt = format!("Update {}", i.version);
                            w.set_upd_text(txt.into());
                            w.set_upd_notes(i.notes.clone().into());
                            w.set_upd_show(true);
                        }
                    }
                }
            }
            // tray events
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if let Some(did) = ids.items.get(&ev.id) {
                    open_progress(&m, &wins, *did, accent.get(), dark.get());
                } else if ev.id == ids.show {
                    open_window(&ctx, &slot);
                } else if ev.id == ids.pause {
                    m.pause_all();
                } else if ev.id == ids.resume {
                    m.resume_all();
                } else if ev.id == ids.copy {
                    copy_to_clipboard(&token_c);
                } else if ev.id == ids.about {
                    open_window(&ctx, &slot);
                    if let Some((u, _)) = slot.borrow().as_ref() {
                        u.set_about_open(true);
                        bring_front(u);
                    }
                } else if ev.id == ids.quit {
                    let _ = slint::quit_event_loop();
                }
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                    open_window(&ctx, &slot);
                }
            }

            // browser downloads waiting for "ask before adding" -> the "new download" window
            for item in m.take_pending() {
                q.borrow_mut().push_back(item);
            }
            // a video page the browser sent: it goes through the window like a typed link, so the quality row is there
            while let Some((url, o)) = m.take_dialog() {
                q.borrow_mut().push_back((url, o));
            }
            if !q.borrow().is_empty() && slot.borrow().is_none() {
                open_window(&ctx, &slot);
            }
            let ui_opt: Option<MainWindow> = slot.borrow().as_ref().map(|(w, _)| w.clone_strong());
            let model_opt: Option<Rc<VecModel<Row>>> = slot.borrow().as_ref().map(|(_, md)| md.clone());
            if let Some(u) = ui_opt.as_ref() {
                if !u.get_dlg_open() {
                    let next = q.borrow_mut().pop_front();
                    if let Some((url, o)) = next {
                        let more = q.borrow().len();
                        show_confirm(u, &m, url, o, more, &cur, &ctx.dlg_size0);
                    }
                }
            }

            tick = tick.wrapping_add(1);
            // clipboard watcher (only when switched on in Settings)
            if tick % 2 == 0 && clip_on.get() {
                if clip.is_none() {
                    clip = arboard::Clipboard::new().ok();
                    if let Some(cb) = clip.as_mut() {
                        last_clip = cb.get_text().unwrap_or_default(); // what is already there is ignored
                    }
                } else if let Some(cb) = clip.as_mut() {
                    if let Ok(t) = cb.get_text() {
                        if t != last_clip {
                            last_clip = t.clone();
                            let links: Vec<String> = extract_urls(&t).into_iter().filter(|x| looks_like_file(x) || is_media_site(x) || is_gallery_site(x)).collect();
                            if !links.is_empty() {
                                open_window(&ctx, &slot);
                                if let Some((u, _)) = slot.borrow().as_ref() {
                                    if !u.get_grab_open() {
                                        u.set_grab_status(format!("{} {}", links.len(), ("links copied. Press Queue all to start them").to_string()).into());
                                        u.set_grab_text(links.join("\n").into());
                                        u.set_grab_open(true);
                                        bring_front(u);
                                    }
                                }
                            }
                        }
                    }
                }
            } else if !clip_on.get() && clip.is_some() {
                clip = None;
            }
            // nothing on screen (or minimized): give memory back to Windows now and then
            let minimized = ui_opt.as_ref().map(|u| u.window().is_minimized()).unwrap_or(false);
            if (ui_opt.is_none() && tick % 10 == 0) || (minimized && tick % 20 == 0) {
                trim_memory();
            }

            // tray only and nothing open: the list work below is needed every 2 s, not every 0.5 s
            if ui_opt.is_none() && wins.borrow().is_empty() && done_win.is_none() && pv_wins.is_empty() && tick % 4 != 0 {
                return;
            }
            let acc_now = accent.get();
            if acc_now != last_accent {
                last_accent = acc_now;
                for (_, w) in wins.borrow().iter() { w.set_accent_kind(acc_now); }
                if let Some(w) = done_win.as_ref() { w.set_accent_kind(acc_now); }
                if let Some(w) = ctx.notes.borrow().as_ref() { w.set_accent_kind(acc_now); }
                for (_, w) in pv_wins.iter() { w.set_accent_kind(acc_now); }
            }
            // the theme reaches every detached window too, including one that is already open
            let dark_now = dark.get();
            if dark_now != last_dark {
                last_dark = dark_now;
                for (_, w) in wins.borrow().iter() { w.set_dark_mode(dark_now); }
                if let Some(w) = done_win.as_ref() { w.set_dark_mode(dark_now); }
                for (_, w) in pv_wins.iter() { w.set_dark_mode(dark_now); }
            }
            let render_ui = ui_opt.is_some() && !minimized; // nothing to draw while minimized: save the work
            let now = Instant::now();
            let fsel = filter.get();
            let qsel_v = qsel.get();
            let sq = search.borrow().clone();
            let searching = !sq.is_empty() && !sq.starts_with("http") && !sq.starts_with("magnet:");
            let qlist = m.queues();
            let multi_q = qlist.len() > 1;
            let qnames: HashMap<i64, String> = qlist.iter().map(|q| (q.id, qname(q.id, &q.name))).collect();
            let mut sp = speeds.borrow_mut();
            let mut total_speed = 0.0f64;
            let mut total_done = 0.0f64;
            let mut remaining = 0.0f64;
            let mut active = 0;
            let (mut n_all, mut n_busy, mut n_done, mut n_paused, mut n_paused_only) = (0, 0, 0, 0, 0);
            let mut n_failed = 0;
            let mut n_trash = 0;
            let (mut n_http, mut n_torrent, mut n_video, mut n_gallery) = (0, 0, 0, 0);
            let mut new_done = false;
            let mut new_failed = false;
            let mut new_done_ids: Vec<i64> = Vec::new();
            let mut new_done_names: Vec<String> = Vec::new();
            let mut rows: Vec<Row> = Vec::new();
            // when each row finished, for a sort by the Completed column: the row itself carries that date as words
            let mut finished_at: HashMap<i32, i64> = HashMap::new();
            let mut entries: Vec<(i64, String)> = Vec::new();
            for it in m.snapshot() {
                let st = it.status();
                let trashed = it.trashed.load(Relaxed);
                let mut size = it.size.load(Relaxed) as f64;
                // a finished item with no size (the helper's printed path did not stat): read it from the disk once
                if st == COMPLETED && size <= 0.0 && !it.size_checked.swap(true, Relaxed) {
                    if let Some(sz) = m.size_from_disk(&it) {
                        if sz > 0 {
                            it.size.store(sz, Relaxed);
                            it.done.store(sz, Relaxed);
                            size = sz as f64;
                            let _ = m.save(&it); // a failure toasts inside, throttled
                        }
                    }
                }
                let done = it.done.load(Relaxed) as f64;
                let e = sp.entry(it.id).or_insert((done as u64, now, 0.0));
                let dt = now.duration_since(e.1).as_secs_f64();
                if dt >= 0.4 {
                    let inst = (done - e.0 as f64).max(0.0) / dt;
                    // Time-based smoothing with about a 2 s memory. The raw number jumps around (a chunk
                    // lands, a connection stalls), and a fast filter just copies that noise; this shows the
                    // rate the download is really holding. A stopped download still drops to 0 at once below.
                    let alpha = (1.0 - (-dt / 2.0).exp()).clamp(0.05, 0.5);
                    e.2 = if e.2 == 0.0 { inst } else { e.2 + alpha * (inst - e.2) };
                    e.0 = done as u64;
                    e.1 = now;
                }
                let spd = if st == DOWNLOADING { e.2 } else { 0.0 };
                if st != FAILED {
                    failed_seen.remove(&it.id); // retried: a second failure is a new one
                }
                if st != COMPLETED {
                    done_seen.remove(&it.id); // downloaded again later: it counts as a new finish
                } else if trashed {
                    done_seen.insert(it.id); // restoring it from the Trash is not a new finish
                }
                if trashed {
                    n_trash += 1;
                } else {
                n_all += 1;
                match st {
                    COMPLETED => {
                        n_done += 1;
                        if done_seen.insert(it.id) && seen_init {
                            new_done = true;
                            new_done_ids.push(it.id);
                            new_done_names.push(it.name());
                        }
                    }
                    PAUSED => {
                        n_paused += 1;
                        n_paused_only += 1;
                    }
                    FAILED => {
                        n_failed += 1;
                        if failed_seen.insert(it.id) && seen_init {
                            new_failed = true;
                        }
                    }
                    _ => n_busy += 1,
                }
                }
                total_done += done;
                if st == DOWNLOADING {
                    total_speed += spd;
                    active += 1;
                    remaining += (size - done).max(0.0);
                }
                // a finished download is 100% whatever the byte counters say (a 0 B total used to draw an empty bar)
                let pct = if st == COMPLETED { 1.0 } else if size > 0.0 { (done / size).min(1.0) } else { 0.0 };
                // one number per state, so the table never has to guess a state from the speed or the
                // eta: 0 downloading, 1 paused, 2 completed, 3 failed, 4 queued, 5 finding peers,
                // 6 finishing, 7 stalled
                // what a helper tool is doing right now ("Reading video info") is the state while it runs, not the
                // name: the name stays something the user recognises
                let note = it.note();
                let (state, kind) = match st {
                    QUEUED => (it.retry_text().unwrap_or_else(|| ("Queued").to_string()), 4),
                    DOWNLOADING => if !note.is_empty() { (note, 0) } else if it.torrent && it.gathering.load(Relaxed) { (("Finding peers").to_string(), 5) } else if it.torrent && it.stalled.load(Relaxed) { (("Stalled").to_string(), 7) } else { (("Downloading").to_string(), 0) },
                    PAUSED => (("Paused").to_string(), 1),
                    ASSEMBLING => (("Finishing…").to_string(), 6),
                    // a page with no video on it was saved as a file: the row says so instead of "Completed"
                    COMPLETED => ((if it.page_media.load(Relaxed) == 2 { "Page saved" } else { "Completed" }).to_string(), 2),
                    // why it failed belongs on the row: "Failed" alone is the one thing that cannot be acted on
                    _ => (format!("Failed: {}", why_short(&it.error())), 3),
                };
                let size_txt = if size > 0.0 { fmt_size(size) } else { "?".to_string() };
                // Peers / Quality is torrent telemetry and nothing else: seeds, peers and what the
                // torrent has uploaded. It used to reuse the speed/eta string, which is why an HTTP
                // row showed its own speed and progress in that column. Any other row leaves it blank.
                let info = if it.torrent {
                    // Compact on purpose: the wide layout's Peers cell is 143px and this must never
                    // elide at that width, so no double spaces, no spaces around the slash, and a
                    // whole number drops its ".0" (240.0 MB -> 240 MB).
                    let up = fmt_size(it.uploaded.load(Relaxed) as f64).replace(".0 ", " ");
                    format!("{}S/{}P · {} {}", it.seeds.load(Relaxed), it.peers.load(Relaxed), ("up").to_string(), up)
                } else {
                    String::new()
                };
                let action = match st {
                    DOWNLOADING | QUEUED => "Pause",
                    COMPLETED => "Open",
                    ASSEMBLING => "…",
                    _ => "Resume",
                };
                if !trashed && entries.len() < 20 && matches!(st, DOWNLOADING | ASSEMBLING | QUEUED | PAUSED) {
                    let nm = it.name();
                    let short = if nm.chars().count() > 38 { nm.chars().take(35).collect::<String>() + "…" } else { nm };
                    let tag = if matches!(st, DOWNLOADING | ASSEMBLING) { format!("{}%", ((pct * 100.0) as u32 / 2) * 2) } else { state.to_string() };
                    entries.push((it.id, format!("{}   {}", tag, short)));
                }
                // the type counters belong to the same pass as n_all above, so they must not sit
                // behind the render guard: a pass that skips drawing still has to count
                if !trashed {
                    match ttype_of(it.torrent, it.gallery, it.media) {
                        2 => n_torrent += 1,
                        4 => n_gallery += 1,
                        3 => n_video += 1,
                        _ => n_http += 1,
                    }
                }
                if !render_ui {
                    continue;
                }
                let show = (if trashed {
                    fsel == 4
                } else {
                    fsel != 4
                        && match fsel {
                            1 => matches!(st, QUEUED | DOWNLOADING | ASSEMBLING),
                            2 => st == COMPLETED,
                            3 => st == PAUSED,
                            // failed downloads keep their own view, so the Paused count and heading
                            // never cover something that broke
                            10 => st == FAILED,
                            // the type filters, through the same classification the counters use
                            5 => ttype_of(it.torrent, it.gallery, it.media) == 1,
                            7 => ttype_of(it.torrent, it.gallery, it.media) == 3,
                            8 => ttype_of(it.torrent, it.gallery, it.media) == 4,
                            9 => ttype_of(it.torrent, it.gallery, it.media) == 2,
                            _ => true,
                        }
                }) && (qsel_v == 0 || it.queue.load(Relaxed) == qsel_v)
                    && (!searching || it.name().to_lowercase().contains(&sq));
                if !show {
                    continue;
                }
                // the tag is the file's own type on every row, torrent or not: the engine is readable
                // from the Peers / Quality cell, it does not belong in the type tag
                let ext: String = if it.media && it.page_media.load(Relaxed) != 2 {
                    // a video is a video whatever its file is called, and its name may have no extension at all; a
                    // page saved in the video's place is the page, so it is tagged as the file it really is
                    "VID".to_string()
                } else if it.gallery {
                    "IMG".to_string()
                } else {
                    let nm = it.name();
                    let low = nm.to_lowercase();
                    // a double extension reads whole: something.tar.xz is TAR.XZ, not XZ
                    let compound = [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tar.zstd", ".tar.lz4"];
                    if let Some(sfx) = compound.iter().find(|x| low.ends_with(**x)) {
                        sfx.trim_start_matches('.').to_uppercase()
                    } else {
                        match nm.rsplit_once('.') {
                            Some((_, e)) if !e.is_empty() && e.chars().count() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric()) => e.to_uppercase(),
                            _ => "FILE".to_string(),
                        }
                    }
                };
                // values for the cards (active downloads); the list rows keep using `info`
                let c_eta = if st == DOWNLOADING && spd > 1.0 && size > done { fmt_clock((size - done) / spd) } else { "-".to_string() };
                let c_rem = if size > 0.0 { fmt_size((size - done).max(0.0)) } else { "?".to_string() };
                // the Completed column: the stored finish time, and nothing at all for any other state
                let c_fin = if st == COMPLETED { engine::done_text(it.done_at()) } else { String::new() };
                rows.push(Row {
                    id: it.id as i32,
                    name: it.name().into(),
                    ext: ext.into(),
                    pct: pct as f32,
                    pct_text: if st == COMPLETED { "100%".into() } else { format!("{}%", (pct * 100.0) as u32).into() },
                    state: state.into(),
                    info: info.into(),
                    action: action.into(),
                    kind,
                    trashed,
                    torrent: it.torrent,
                    can_pause: matches!(st, QUEUED | DOWNLOADING),
                    can_resume: matches!(st, PAUSED | FAILED),
                    done: st == COMPLETED,
                    sel: false, // the ticks live in the list model (kept below)
                    speed: fmt_size(spd).split(' ').next().unwrap_or("").to_string().into(),
                    unit: format!("{}/s", fmt_size(spd).split(' ').nth(1).unwrap_or("B")).into(),
                    eta: c_eta.into(),
                    remaining: c_rem.into(),
                    sizes: size_txt.clone().into(),
                    size_bytes: size as f32,
                    limit_kb: it.limit_kb.load(Relaxed) as i32,
                    limit_text: limit_label(it.limit_kb.load(Relaxed)).into(),
                    sched: sched_text(&it).into(),
                    finished: c_fin.into(),
                    host: host_of(&it.url).into(),
                    // the format can only be changed before it starts: a running file keeps the format it began with
                    fmt_show: it.media && matches!(st, QUEUED | PAUSED | FAILED),
                    fmt_cur: {
                        let l = it.fmt_label();
                        if l.is_empty() { ("Settings").to_string() } else { l }
                    }
                    .into(),
                });
                finished_at.insert(it.id as i32, if st == COMPLETED { it.done_at() } else { 0 });
            }
            // separate progress windows
            {
                let mut dead: Vec<i64> = Vec::new();
                for (id, w) in wins.borrow().iter() {
                    if !w.window().is_visible() {
                        dead.push(*id);
                        continue;
                    }
                    match m.get(*id) {
                        Some(it) => {
                            let spd = if it.status() == DOWNLOADING { sp.get(id).map(|e| e.2).unwrap_or(0.0) } else { 0.0 };
                            fill_progress(w, &it, spd);
                        }
                        None => {
                            let _ = w.hide();
                            dead.push(*id);
                        }
                    }
                }
                for id in dead {
                    wins.borrow_mut().remove(&id);
                }
            }
            // torrents: the files are chosen BEFORE the torrent is added to the list
            for pv in m.bt_previews() {
                match pv.state.load(Relaxed) {
                    0 => {
                        if pv_seen.insert(pv.id) {
                            if let Some((u, _)) = slot.borrow().as_ref() {
                                u.set_toast(("Reading the torrent files...").to_string().into());
                            }
                        }
                    }
                    1 => {
                        if !pv_wins.contains_key(&pv.id) {
                            if let Some(w) = open_bt_preview(&m, &pv, accent.get(), dark.get()) {
                                pv_wins.insert(pv.id, w);
                            }
                        }
                    }
                    2 => {
                        let e = pv.error.lock().unwrap().clone();
                        if let Some((u, _)) = slot.borrow().as_ref() {
                            u.set_toast(format!("{}: {}", ("Could not read the torrent").to_string(), e).into());
                        }
                        m.bt_preview_cancel(pv.id);
                    }
                    _ => m.bt_preview_cancel(pv.id),
                }
            }
            {
                let t = m.take_toast();
                if !t.is_empty() {
                    if let Some((u, _)) = slot.borrow().as_ref() {
                        u.set_toast(t.into());
                    }
                }
            }
            {
                let ids: Vec<u64> = pv_wins.keys().copied().collect();
                for id in ids {
                    let closed = pv_wins.get(&id).map(|w| !w.window().is_visible()).unwrap_or(false);
                    if closed {
                        pv_wins.remove(&id);
                        m.bt_preview_cancel(id); // closed without Start: nothing is added (does nothing after Start)
                    }
                }
            }
            sp.retain(|id, _| m.get(*id).is_some());
            seen_init = true;

            // "Download complete" window: one at a time, the next one appears when it is closed
            if done_on.get() {
                // a download whose own progress window is open shows its completion there, so the
                // separate completion window is only for a download that has no progress window
                for id in new_done_ids.iter().copied() {
                    if !wins.borrow().contains_key(&id) {
                        done_q.push_back(id);
                    }
                }
            }
            if done_win.as_ref().map(|w| !w.window().is_visible()).unwrap_or(false) {
                done_win = None; // closed: free it
            }
            if ctx.notes.borrow().as_ref().map(|w| !w.window().is_visible()).unwrap_or(false) {
                *ctx.notes.borrow_mut() = None; // closed: free it
            }
            if done_win.is_none() {
                while let Some(id) = done_q.pop_front() {
                    if let Some(it) = m.get(id) {
                        if it.status() == COMPLETED && !it.trashed.load(Relaxed) {
                            done_win = open_done(&it, done_q.len(), accent.get(), dark.get());
                            break;
                        }
                    }
                }
            }
            if let Some(w) = done_win.as_ref() {
                w.set_more(done_q.len() as i32);
            }

            // a clicked header decides the order of everything shown; until one is clicked, the active downloads go
            // first and the rest keep the order they were added in. Either way this is the view only: the queue,
            // the priorities and what runs next are untouched.
            let (sort_col, sort_desc) = *sort.lock().unwrap();
            match sort_col {
                0 => rows.sort_by_cached_key(|r| r.name.to_lowercase()),
                1 => rows.sort_by_key(|r| state_rank(r.kind)),
                3 => rows.sort_by(|a, b| a.size_bytes.partial_cmp(&b.size_bytes).unwrap_or(std::cmp::Ordering::Equal)),
                5 => rows.sort_by_key(|r| finished_at.get(&r.id).copied().unwrap_or(0)),
                _ => rows.sort_by_key(|r| if r.kind == 0 && !r.trashed { 0u8 } else { 1u8 }),
            }
            if sort_col >= 0 && sort_desc {
                rows.reverse();
            }
            let card_n = rows.iter().filter(|r| r.kind == 0 && !r.trashed).count().min(4) as i32;

            // update in place when the list didn't change shape, and only the rows that really changed
            if let Some(model) = model_opt.as_ref().filter(|_| render_ui) {
                // one read of the model per tick (not three): keep the ticked check boxes, compare, write only what changed
                let old: Vec<Row> = (0..model.row_count()).filter_map(|i| model.row_data(i)).collect();
                for (r, o) in rows.iter_mut().zip(old.iter()) {
                    if o.id == r.id {
                        r.sel = o.sel;
                    }
                }
                if old.len() != rows.len() || rows.iter().zip(old.iter()).any(|(r, o)| r.id != o.id) {
                    // shape changed: carry the ticks over by id
                    let ticked: HashSet<i32> = old.iter().filter(|r| r.sel).map(|r| r.id).collect();
                    for r in rows.iter_mut() {
                        r.sel = ticked.contains(&r.id);
                    }
                    if let Some(u) = ui_opt.as_ref() {
                        u.set_sel_count(rows.iter().filter(|r| r.sel).count() as i32);
                    }
                    model.set_vec(rows);
                } else {
                    if let Some(u) = ui_opt.as_ref() {
                        u.set_sel_count(rows.iter().filter(|r| r.sel).count() as i32);
                    }
                    for (i, r) in rows.into_iter().enumerate() {
                        if old[i] != r {
                            model.set_row_data(i, r);
                        }
                    }
                }
            }

            if entries != last_entries && now.duration_since(last_rebuild) > Duration::from_secs(3) {
                if let Ok(n) = rebuild_menu(&tray, &entries) {
                    ids = n;
                    last_entries = entries;
                    last_rebuild = now;
                }
            }

            // speed graph
            hist.push_back(total_speed as f32);
            while hist.len() > 30 {
                hist.pop_front();
            }
            let mx = hist.iter().cloned().fold(1_000_000.0f32, f32::max);
            let graph: Vec<f32> = hist.iter().map(|v| v / mx).collect();

            if let Some(u) = ui_opt.as_ref().filter(|_| render_ui) {
                let ext = if api_ok {
                    ("extension ready (port 6819)").to_string()
                } else {
                    ("extension port 6819 is busy").to_string()
                };
                let line = if active > 0 {
                    format!("{} {}  ·  {}/s", active, ("active").to_string(), fmt_size(total_speed))
                } else {
                    ("Idle").to_string()
                };
                u.set_footer(format!("{}\n{}", line, ext).into());
                u.set_bridge_ok(api_ok);
                let (spd_num, spd_unit) = speed_parts(total_speed);
                u.set_speed_text(spd_num.into());
                u.set_speed_unit(spd_unit.into());
                u.set_total_text(fmt_size(total_done).into());
                let eta_txt = if total_speed > 1.0 && remaining > 0.0 { fmt_eta(remaining / total_speed) } else { "-".to_string() };
                u.set_eta_text(eta_txt.into());
                u.set_active_count(active);
                u.set_card_n(card_n);
                u.set_count_all(n_all);
                u.set_count_http(n_http);
                u.set_count_torrents(n_torrent);
                u.set_count_video(n_video);
                u.set_count_gallery(n_gallery);
                u.set_count_active(n_busy);
                u.set_count_done(n_done);
                u.set_count_paused(n_paused);
                u.set_count_failed(n_failed);
                u.set_count_trash(n_trash);
                let tt = u.get_toast().to_string();
                if !tt.is_empty() {
                    if tt != toast_last {
                        toast_last = tt;
                        toast_until = now + Duration::from_secs(3);
                    } else if now > toast_until {
                        u.set_toast("".into());
                        toast_last.clear();
                    }
                }
                if graph != last_graph {
                    // the same model is updated in place (a new model each time rebuilt all bars and made the graph flicker)
                    if !graph_set {
                        u.set_graph(ModelRc::from(graph_model.clone()));
                        graph_set = true;
                    }
                    for (i, v) in graph.iter().enumerate() {
                        if graph_model.row_data(i) != Some(*v) {
                            graph_model.set_row_data(i, *v);
                        }
                    }
                    last_graph = graph;
                }
            }
            // everything finished (not just paused by the user) -> run the chosen action once
            // a download that broke is not a download that finished: Exit / Sleep / Shut down
            // must not run because the last thing running failed
            if n_busy == 0 && was_busy && n_paused_only == 0 && !new_failed {
                run_finish(finish_on.get());
            }
            was_busy = n_busy > 0;
            if new_done && sound_on.get() {
                play_done_sound();
            }
            if new_done && notify_on.get() {
                let title = "Download complete";
                let body = if new_done_names.len() == 1 {
                    new_done_names[0].clone()
                } else {
                    format!("{} downloads", new_done_names.len())
                };
                notify::show(title, &body);
            }
            if tick % 4 == 0 {
                let tip = if total_speed > 0.0 { format!("ShadowStep  ·  {}/s", fmt_size(total_speed)) } else { "ShadowStep".to_string() };
                if tip != last_tip {
                    let _ = tray.set_tooltip(Some(tip.clone()));
                    last_tip = tip;
                }
            }
          }));
        });
    }

    if !tray_start {
        open_window(&ctx, &slot);
    }
    // Windows 11: give every window of the app the app's own black title bar (no effect on Windows 10)
    #[cfg(windows)]
    dwm::start();
    slint::run_event_loop_until_quit()?;
    drop(timer);
    *slot.borrow_mut() = None;
    mgr.shutdown();
    drop(rt);
    let _ = mgr;
    Ok(())
}

/// The Windows title bar is painted by the system, not by Slint. On Windows 11 the caption, border and caption text
/// colours can be set per window, so the bar becomes the same black as the app and the window reads as one surface.
/// On Windows 10 (or if DWM refuses) every call simply fails and the normal title bar stays: nothing else changes.
/// Only the colours are touched, so dragging, resizing, snapping, double-click maximise, the min/max/close buttons and
/// the native shadow keep working exactly as before.
#[cfg(windows)]
mod dwm {
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    // the same declarations winfocus uses (one declaration per symbol, same types)
    use super::winfocus::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};

    type Hwnd = *mut c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(name: *const u8) -> isize;
        fn GetProcAddress(lib: isize, name: *const u8) -> *const c_void;
        fn GetCurrentProcessId() -> u32;
    }

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;

    // The app's own colours, as COLORREF (0x00BBGGRR).
    const CAPTION: u32 = 0x0006_0507; // #070506, the window background
    const BORDER: u32 = 0x0018_1416; // a slightly lighter line, like the app's own borders
    const TEXT: u32 = 0x00f0_f0f4; // #f4f0f0, the app's text colour

    fn seen() -> &'static Mutex<HashSet<usize>> {
        static SEEN: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
        SEEN.get_or_init(|| Mutex::new(HashSet::new()))
    }

    /// dwmapi is loaded when first needed and the call is looked up by name: nothing is linked in, so an older Windows
    /// (or a toolchain without the import library) simply gets no change instead of a build or start-up error.
    fn setter() -> Option<unsafe extern "system" fn(Hwnd, u32, *const c_void, u32) -> i32> {
        static F: OnceLock<Option<unsafe extern "system" fn(Hwnd, u32, *const c_void, u32) -> i32>> = OnceLock::new();
        *F.get_or_init(|| unsafe {
            let lib = LoadLibraryA(b"dwmapi.dll\0".as_ptr());
            if lib == 0 {
                return None;
            }
            let p = GetProcAddress(lib, b"DwmSetWindowAttribute\0".as_ptr());
            if p.is_null() {
                return None;
            }
            Some(std::mem::transmute::<*const c_void, unsafe extern "system" fn(Hwnd, u32, *const c_void, u32) -> i32>(p))
        })
    }

    fn set(hwnd: Hwnd, attr: u32, val: u32) {
        if let Some(f) = setter() {
            unsafe {
                f(hwnd, attr, &val as *const u32 as *const c_void, 4);
            }
        }
    }

    extern "system" fn visit(hwnd: Hwnd, _l: isize) -> i32 {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != GetCurrentProcessId() || IsWindowVisible(hwnd) == 0 {
                return 1; // another program's window, or not shown yet
            }
            let mut known = match seen().lock() {
                Ok(g) => g,
                Err(_) => return 1,
            };
            if known.contains(&(hwnd as usize)) {
                return 1;
            }
            set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
            set(hwnd, DWMWA_CAPTION_COLOR, CAPTION);
            set(hwnd, DWMWA_BORDER_COLOR, BORDER);
            set(hwnd, DWMWA_TEXT_COLOR, TEXT);
            if known.len() > 400 {
                known.clear(); // a window handle can be reused: start over instead of skipping a real window
            }
            known.insert(hwnd as usize);
        }
        1
    }

    /// A window can be created at any moment (the progress window, dialogs), so a small background thread looks for new
    /// windows of this program a few times a second and colours each one once.
    pub fn start() {
        std::thread::spawn(|| loop {
            unsafe {
                EnumWindows(visit, 0);
            }
            std::thread::sleep(Duration::from_millis(700));
        });
    }
}

// ---- Windows notification when a download finishes (a tray balloon: no app id, no extra crate)
#[cfg(windows)]
mod notify {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type Hwnd = *mut c_void;
    type Hicon = *mut c_void;

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        hwnd: Hwnd,
        uid: u32,
        flags: u32,
        callback_message: u32,
        hicon: Hicon,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: [u8; 16],
        balloon_icon: Hicon,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(msg: u32, data: *mut NotifyIconDataW) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Hwnd,
            menu: Hwnd,
            inst: Hwnd,
            param: *mut c_void,
        ) -> Hwnd;
        fn LoadIconW(inst: Hwnd, name: *const u16) -> Hicon;
    }

    const NIM_ADD: u32 = 0x0;
    const NIM_MODIFY: u32 = 0x1;
    const NIF_MESSAGE: u32 = 0x1;
    const NIF_ICON: u32 = 0x2;
    const NIF_TIP: u32 = 0x4;
    const NIF_STATE: u32 = 0x8;
    const NIF_INFO: u32 = 0x10;
    const NIS_HIDDEN: u32 = 0x1;
    const NIIF_INFO: u32 = 0x1;
    const NIIF_NOSOUND: u32 = 0x10; // the app plays its own sound
    const HWND_MESSAGE: isize = -3;
    const IDI_APPLICATION: usize = 32512;

    fn fill(dst: &mut [u16], s: &str) {
        let n = dst.len();
        for c in dst.iter_mut() {
            *c = 0;
        }
        for (i, c) in s.encode_utf16().take(n.saturating_sub(1)).enumerate() {
            dst[i] = c;
        }
    }

    fn icon() -> Hicon {
        static ICON: OnceLock<usize> = OnceLock::new();
        *ICON.get_or_init(|| unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16) as usize }) as Hicon
    }

    fn data(hwnd: Hwnd) -> NotifyIconDataW {
        let mut d = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            hwnd,
            uid: 1,
            flags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_STATE,
            callback_message: 0,
            hicon: icon(),
            tip: [0; 128],
            state: NIS_HIDDEN,
            state_mask: NIS_HIDDEN,
            info: [0; 256],
            version: 0,
            info_title: [0; 64],
            info_flags: 0,
            guid: [0; 16],
            balloon_icon: std::ptr::null_mut(),
        };
        fill(&mut d.tip, "ShadowStep");
        d
    }

    /// A hidden message-only window to own the tray icon (nothing is added to the visible tray).
    fn hwnd() -> Hwnd {
        static W: OnceLock<usize> = OnceLock::new();
        let h = *W.get_or_init(|| unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let title: Vec<u16> = "ShadowStepNotify\0".encode_utf16().collect();
            let h = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE as Hwnd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if !h.is_null() {
                let mut d = data(h);
                Shell_NotifyIconW(NIM_ADD, &mut d);
            }
            h as usize
        }) as Hwnd;
        h
    }

    /// Show a notification with a title and one line of text.
    pub fn show(title: &str, body: &str) {
        unsafe {
            let h = hwnd();
            if h.is_null() {
                return;
            }
            let mut d = data(h);
            d.flags = NIF_INFO;
            fill(&mut d.info, body);
            fill(&mut d.info_title, title);
            d.info_flags = NIIF_INFO | NIIF_NOSOUND;
            Shell_NotifyIconW(NIM_MODIFY, &mut d);
        }
    }
}

#[cfg(not(windows))]
mod notify {
    pub fn show(_title: &str, _body: &str) {}
}

#[cfg(test)]
mod limit_tests {
    use super::{limit_label, resolve_limit_kb};

    #[test]
    fn limit_units_are_decimal_everywhere() {
        assert_eq!(resolve_limit_kb("1", true, 0), 1000);
        assert_eq!(resolve_limit_kb("1.5", true, 0), 1500);
        assert_eq!(resolve_limit_kb("350", false, 0), 350);
        assert_eq!(limit_label(1000), "1 MB/s");
        assert_eq!(limit_label(1500), "1.5 MB/s");
        assert_eq!(limit_label(350), "350 KB/s");
        assert_eq!(limit_label(0), "Global");
    }
}
