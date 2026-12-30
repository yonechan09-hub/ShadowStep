//! ShadowStep download engine: segmented HTTP download with resume, part files, one merge at a time, SQLite persistence.

use anyhow::{bail, Result};
use futures_util::StreamExt;
use reqwest::{header, Client, StatusCode};
use rusqlite::{params, Connection};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed, AtomicI32, AtomicI64, AtomicU32},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt}, runtime::Handle, sync::Semaphore};

pub const QUEUED: u8 = 0;
pub const DOWNLOADING: u8 = 1;
pub const PAUSED: u8 = 2;
pub const ASSEMBLING: u8 = 3;
pub const COMPLETED: u8 = 4;
pub const FAILED: u8 = 5;

const RUN: u8 = 0;
const PAUSE: u8 = 1;
const CANCEL: u8 = 2;

const CONNECTIONS: usize = 16;
const MAX_PARALLEL_DOWNLOADS: usize = 6; // hard cap over all queues together
// A refusal that usually passes gets another go: the waits before each attempt after the first, in seconds. Four
// attempts in all, about seven minutes of trying, and then it is Failed for real.
const RETRY_WAITS: [i64; 3] = [30, 120, 300];
// tries for the size/metadata request, in place: half a second, then a second
const PROBE_TRIES: u32 = 3;

/// The sentence a person needs from a failure. reqwest's own sentence is only "error sending request for url (…)",
/// which tells nobody anything, so the cause behind it is kept instead; a plain "HTTP 403" is already the whole story.
fn err_text(e: &anyhow::Error) -> String {
    let mut best = String::new();
    for c in e.chain() {
        let t = c.to_string();
        let t = t.trim();
        if t.is_empty()
            || t.starts_with("error sending request")
            || t.starts_with("error decoding response body")
            || t.starts_with("request or response body error")
        {
            continue;
        }
        best = t.to_string();
    }
    if best.is_empty() {
        e.to_string()
    } else {
        best
    }
}

/// "Retrying in 2m (2/4)": how long is left, and which attempt is coming. Rounding is up, so a wait never reads as
/// finished while it is still running.
fn retry_wait_text(left: i64, n: usize) -> String {
    let when = if left >= 60 {
        let m = (left + 59) / 60;
        if m >= 60 {
            format!("{}h", (m + 59) / 60)
        } else {
            format!("{}m", m)
        }
    } else {
        format!("{}s", left.max(1))
    };
    let total = RETRY_WAITS.len() + 1;
    format!("Retrying in {} ({}/{})", when, (n + 1).min(total), total)
}

/// Whether a failed transfer is worth trying again: the host said "not now" rather than "not ever". A link that is
/// gone (401, 403, 404, 410) is not retried here - the run loop already looked for a fresh link on the page it came
/// from, once, and after that it should fail.
fn is_transient_err(e: &anyhow::Error) -> bool {
    // reqwest knows what happened, so ask it rather than reading the sentence it prints: its Display is only
    // "error sending request for url (…)", and the cause (reset, refused, DNS, TLS, connect timeout, body cut short)
    // lives in the source, out of reach of a word list
    if let Some(r) = e.downcast_ref::<reqwest::Error>() {
        if r.is_timeout() || r.is_connect() || r.is_body() || r.is_request() {
            return true;
        }
    }
    let t = e.to_string();
    if let Some(code) = t.strip_prefix("HTTP ") {
        return matches!(code.parse::<u16>(), Ok(429) | Ok(500..=599));
    }
    let low = t.to_ascii_lowercase();
    [
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "unexpected eof",
        "broken pipe",
        "connection closed",
        "incomplete",
        "error decoding response body",
        "request or response body error",
        "the server did not answer",
        "temporarily unavailable",
        // a 206 for the wrong bytes (see check_content_range): one bad cache node can answer that way
        // while the next try lands on a good one, so it is worth the same second chances as a reset
        "content-range",
    ]
    .iter()
    .any(|n| low.contains(n))
}
const MIN_BLOCK: u64 = 1 << 20; // 1 MiB: a 20 MB file splits into all 16 parts instead of 5, so the connections are actually used
const MAX_BLOCK: u64 = 64 << 20;
const NAME_BATCH_CAP_SECS: u64 = 15; // a Grab links batch is never held up longer than this by a slow host
// A page smaller than this is an error or consent page, not a video page: a real one is never that small
const PAGE_MIN_BYTES: u64 = 4096;

// ---------------------------------------------------------------------------
// Resume metadata and range answers: what proves the parts on disk and the
// bytes arriving now belong to the same file.
// ---------------------------------------------------------------------------

/// What the `meta` file next to the parts remembers: the file's size, the block size the parts were cut
/// with, and the validators the server gave for that file. The validators are what stops a file that
/// changed on the server at exactly the same size from being assembled out of old and new parts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PartMeta {
    total: u64,
    block: u64,
    etag: Option<String>,
    last_modified: Option<String>,
}

/// The meta file as written by older versions is one line, "total,block". The validators go on their own
/// lines after it, because both can contain commas (a Last-Modified date always does, an ETag may), so
/// they can never be extra comma fields on the first line. An older build reading a new file cannot
/// parse the block size with the extra lines behind it, so it throws the parts away and starts over:
/// going back a version loses the resume, never the file's correctness.
fn format_part_meta(m: &PartMeta) -> String {
    let mut out = format!("{},{}", m.total, m.block);
    // a header value cannot contain a newline; strip one defensively so a hostile server can never
    // forge extra meta lines
    if let Some(e) = m.etag.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        out.push_str(&format!("\netag:{}", e.replace(['\r', '\n'], "")));
    }
    if let Some(l) = m.last_modified.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
        out.push_str(&format!("\nlast-modified:{}", l.replace(['\r', '\n'], "")));
    }
    out
}

fn parse_part_meta(text: &str) -> Option<PartMeta> {
    let mut lines = text.lines();
    let first = lines.next()?;
    let mut fields = first.trim().split(',');
    let total: u64 = fields.next()?.trim().parse().ok()?;
    let block: u64 = fields.next()?.trim().parse().ok()?;
    if block == 0 {
        return None;
    }
    let mut meta = PartMeta { total, block, etag: None, last_modified: None };
    for line in lines {
        if let Some(v) = line.strip_prefix("etag:") {
            let v = v.trim();
            if !v.is_empty() {
                meta.etag = Some(v.to_string());
            }
        } else if let Some(v) = line.strip_prefix("last-modified:") {
            let v = v.trim();
            if !v.is_empty() {
                meta.last_modified = Some(v.to_string());
            }
        }
        // an unknown line is ignored, so a future field never breaks resume on this build
    }
    Some(meta)
}

/// ETags compare weakly here: `W/"x"` and `"x"` are the same file for resume purposes, and a server that
/// flips the prefix between answers must not throw the parts away.
fn etag_same(a: &str, b: &str) -> bool {
    fn strip(e: &str) -> &str {
        let e = e.trim();
        e.strip_prefix("W/").unwrap_or(e).trim()
    }
    strip(a) == strip(b)
}

/// Whether the parts on disk may be kept for the file the server describes now. A validator only
/// contradicts the parts when both sides have it and they differ: an old meta file has none (resume is
/// kept, exactly as before this check existed), and a server that stops sending one has said nothing
/// either. Either validator differing is enough: the file changed.
fn validators_match(saved: &PartMeta, etag: Option<&str>, last_modified: Option<&str>) -> bool {
    if let (Some(a), Some(b)) = (saved.etag.as_deref(), etag) {
        if !etag_same(a, b) {
            return false;
        }
    }
    if let (Some(a), Some(b)) = (saved.last_modified.as_deref(), last_modified) {
        if a.trim() != b.trim() {
            return false;
        }
    }
    true
}

/// One parsed `Content-Range: bytes start-end/total` answer (`total` is None for `bytes start-end/*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // `end` is parsed and tested; the checks below deliberately do not require it (see content_range_ok)
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_content_range(v: &str) -> Option<ContentRange> {
    let v = v.trim();
    let (unit, rest) = v.split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.trim().split_once('/')?;
    let (start, end) = range.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    // an end at or past the total is a server describing a file that cannot exist
    if let Some(t) = total {
        if t == 0 || end >= t {
            return None;
        }
    }
    Some(ContentRange { start, end, total })
}

/// Whether a 206 answer is the piece that was asked for. The start must be exactly the requested one
/// and the total, when the server states it, exactly the file's size: a 206 from the wrong offset
/// written into a part is a corrupt file that still reads as finished. The end is deliberately not
/// required to be the requested one: a server may legitimately answer with a shorter piece (some cap
/// the range length) or a longer one, and both are safe here — the shorter piece is continued from
/// where it stopped, the longer one is cut at the block boundary when it is written. What is refused
/// is an end before the start or past the end of the file, which parse_content_range already rejects.
fn content_range_ok(cr: &ContentRange, want_start: u64, want_total: Option<u64>) -> bool {
    cr.start == want_start && (cr.total.is_none() || want_total.is_none() || cr.total == want_total)
}

/// Read and check the Content-Range of a 206 answer. A 206 without one, or with one that does not parse
/// or does not describe the requested piece, is refused instead of written: there is no way to know
/// which bytes of the file it carries.
fn check_content_range(headers: &header::HeaderMap, want_start: u64, want_total: Option<u64>) -> Result<ContentRange> {
    let raw = headers.get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let cr = parse_content_range(raw).ok_or_else(|| {
        anyhow::anyhow!("the server answered with the wrong part of the file (Content-Range: {})", if raw.is_empty() { "missing" } else { raw })
    })?;
    if !content_range_ok(&cr, want_start, want_total) {
        bail!("the server answered with the wrong part of the file (Content-Range: {}, wanted from byte {})", raw, want_start);
    }
    Ok(cr)
}

/// What the size request learned about the file: its size, whether ranges work, the name and type the
/// server gave, and the validators that identify this version of it.
struct Probe {
    total: u64,
    ranged: bool,
    fname: Option<String>,
    mtime: Option<u64>,
    ctype: String,
    etag: Option<String>,
    last_modified: Option<String>,
}

// ---------------------------------------------------------------------------
// Atomic file writes, shared by the settings writers in main.rs / update.rs.
// ---------------------------------------------------------------------------

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write `contents` to `path` so a reader (or a crash, or the power going) never sees half a file: the
/// bytes go to a temporary file in the same folder, are flushed to disk, and are then renamed over the
/// target, which replaces it in one step. The temporary name carries the process id and a counter, so
/// two writers in this process (the Settings window and the update check both write settings.json)
/// never share one. The parent folder must already exist.
pub fn write_file_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no file name to write"))?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).map(|d| d.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let seq = ATOMIC_SEQ.fetch_add(1, Relaxed);
    let tmp = dir.join(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

/// One lock for every read-modify-write of settings.json in this process, so the Settings window, a
/// column drag and the update check cannot read the same old file and overwrite each other's change.
static SETTINGS_LOCK: Mutex<()> = Mutex::new(());

/// Change settings.json through `edit`, keeping every key the edit does not touch. A file that exists
/// but does not parse as a JSON object is left exactly as it is and the error is returned: replacing it
/// with `{}` (or with only the new keys) would silently throw away every setting in it, and the user
/// would never know why. A missing or empty file starts from an empty object: there is nothing in it
/// to lose. The write itself is atomic.
pub fn update_settings_json(path: &Path, edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) -> std::io::Result<()> {
    let _guard = SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut root = match fs::read_to_string(path) {
        Ok(t) if t.trim().is_empty() => serde_json::Map::new(),
        Ok(t) => match serde_json::from_str::<serde_json::Value>(&t) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "settings.json is not valid JSON, so it was left unchanged",
                ));
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(e) => return Err(e),
    };
    edit(&mut root);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    write_file_atomic(path, format!("{text}\n").as_bytes())
}

/// Extra info the browser extension sends along with a link.
#[derive(Default)]
pub struct AddOpts {
    pub referer: String,
    pub cookie: String,
    pub filename: String,
    pub force_media: bool, // use the video tool even if the site isn't in the known list
    pub src_file: String,  // torrent: the .torrent file the user picked / dropped ("Delete with files" removes it too)
    pub gallery: bool,     // image gallery: use the gallery tool (gallery-dl) even if the site isn't in the known list
    pub vq: Option<u8>,    // video: quality chosen for this one download (0 best, 1 = 1080p, 2 = 720p, 3 = 480p, 4 = audio only); None = the saved setting
    pub fmt: String,       // video: the exact format picked for this download as "id|label"; empty = the saved quality setting
    pub src: String,       // video: the media element's own address, tried as a plain download if the tool cannot read the page
    pub audio: String,     // sniffed: the audio track's own address, joined to the video by ffmpeg
    pub alt: String,       // sniffed: the next freshest address for the same video, one retry when a signed one expires
    pub sniff: bool,       // the address came from the page's own request: the sniffed path, whatever else is empty
}

/// One entry of a quality list: the yt-dlp selector, and what the user reads next to it.
#[derive(Clone)]
pub struct FmtChoice {
    pub id: String,
    pub label: String,
    pub height: u32, // the picture height this entry downloads at; 0 for the two entries that are not a height
}

pub struct Item {
    pub id: i64,
    pub url: String,
    pub dir: PathBuf,
    pub name: Mutex<String>,
    pub size: AtomicU64,
    pub done: AtomicU64,
    pub status: AtomicU8,
    pub error: Mutex<String>,
    // how many times this transfer has failed since it was last started by hand, and when the next automatic attempt
    // is due (unix seconds, 0 = none). A waiting item stays QUEUED: it is going to try again, so it is not Failed.
    pub retry_n: AtomicU8,
    pub retry_at: Mutex<i64>,
    pub referer: String,
    pub media: bool, // true = handled by the video tool (YouTube and friends); galleries are marked too
    pub gallery: bool, // true = an image gallery, handled by the gallery tool (gallery-dl)
    pub torrent: bool, // true = magnet link / .torrent, handled by the torrent tool
    pub seeds: AtomicU32, // torrent: seeders connected right now
    pub peers: AtomicU32, // torrent: other peers connected right now
    cookie: Mutex<String>, // kept in memory only, never written to disk
    link: Mutex<String>,   // the address used right now (a refreshed link replaces an expired one)
    expired: AtomicBool,   // the server refused the link (expired / forbidden)
    pub bt_files: Mutex<Vec<BtFile>>, // torrent: files of the torrent, shown in the "choose files" window
    pub bt_select: AtomicU8,          // torrent: 0 nothing to ask, 1 waiting for the user's choice, 2 answered
    bt_sel: Mutex<String>,            // torrent: "" = not asked yet, "*" = everything, "1,3,4" = chosen files
    name_fixed: bool,
    ctl: AtomicU8,
    running: AtomicBool,
    pub queue: AtomicI64,
    pub prio: AtomicI32,
    pub trashed: AtomicBool,
    pub bt_known: AtomicBool, // torrent: the real name came from the torrent itself (safe to delete by that name)
    pub stalled: AtomicBool,   // torrent: connected but nothing arrives for 30 s (qBittorrent's "Stalled")
    pub gathering: AtomicBool, // torrent: still finding peers before the first data arrives
    pub up_speed: AtomicU64,   // torrent: upload speed B/s right now
    pub uploaded: AtomicU64,   // torrent: total bytes uploaded
    bt_trackers: Mutex<String>, // torrent: extra trackers the user added (comma separated)
    bt_gid: Mutex<String>,     // torrent: its job id inside the tool while it runs
    pub src_file: Mutex<String>, // torrent: the .torrent file the user picked / dropped
    pub vq: AtomicU8,            // video: quality for this download, 255 = use the saved setting
    pub limit_kb: AtomicU64,     // this download's own speed cap in KB/s, 0 = use the global limit
    pub tmp_root: Mutex<PathBuf>, // temp folder it keeps its parts in (empty = the one in Settings)
    pub start_at: Mutex<i64>, // epoch secs to start it at (0 = none): set from the new-download window or the row menu
    pub stop_at: Mutex<i64>,  // epoch secs to pause it at (0 = none)
    pub done_at: Mutex<i64>,  // epoch secs when it reached COMPLETED (0 = never): the list's "Completed" column
    pace: std::sync::Mutex<std::time::Instant>, // its own rate bucket, so one download's cap never paces another
    removed: AtomicBool,      // taken out of the list: must never start again
    slot: AtomicBool,    // holds a running slot right now
    waiting: AtomicBool, // waiting for a slot
    pub size_checked: AtomicBool, // the size of a finished item was looked up on disk already
    pub page_media: AtomicU8, // a link with no file extension that answered with a page: 0 not tried yet,
                              // 1 the video tool is having a go at it, 2 no video there, the page itself was saved
    fmt: Mutex<(String, String)>, // video: the format picked for this download (id, label); empty = the saved setting
    note: Mutex<String>, // what a helper tool is doing right now ("Reading video info"): shown while it runs,
                         // cleared when the run ends, and never stored as the name
    src_fallback: Mutex<String>, // video: the element's own address, for the plain download that follows a tool failure
    audio: Mutex<String>, // sniffed: the audio track's own address, joined to the video by ffmpeg
    alt: Mutex<String>,   // sniffed: the next freshest address for the same video, the one retry
    pub sniff: AtomicBool, // true = the address is one the page itself requested, so nothing else identifies the file
    hold_done: AtomicBool, // one step of a longer job: finishing it must not read as the whole download finishing
}

#[derive(Clone)]
pub struct QueueInfo {
    pub id: i64,
    pub name: String,
    pub parallel: usize, // how many of its downloads may run at the same time
}

impl Item {
    #[allow(clippy::too_many_arguments)]
    fn new(id: i64, url: String, dir: PathBuf, name: String, size: u64, done: u64, status: u8, referer: String, cookie: String, name_fixed: bool, kind: u8) -> Arc<Item> {
        Arc::new(Item {
            id,
            link: Mutex::new(url.clone()),
            expired: AtomicBool::new(false),
            bt_files: Mutex::new(Vec::new()),
            bt_select: AtomicU8::new(0),
            bt_sel: Mutex::new(String::new()),
            url,
            dir,
            name: Mutex::new(name),
            size: AtomicU64::new(size),
            done: AtomicU64::new(done),
            status: AtomicU8::new(status),
            error: Mutex::new(String::new()),
            referer,
            media: kind == 1 || kind == 3,
            gallery: kind == 3,
            torrent: kind == 2,
            seeds: AtomicU32::new(0),
            peers: AtomicU32::new(0),
            cookie: Mutex::new(cookie),
            name_fixed,
            ctl: AtomicU8::new(RUN),
            running: AtomicBool::new(false),
            queue: AtomicI64::new(1),
            prio: AtomicI32::new(0),
            trashed: AtomicBool::new(false),
            bt_known: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            gathering: AtomicBool::new(false),
            up_speed: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            bt_trackers: Mutex::new(String::new()),
            bt_gid: Mutex::new(String::new()),
            src_file: Mutex::new(String::new()),
            vq: AtomicU8::new(255),
            limit_kb: AtomicU64::new(0),
            tmp_root: Mutex::new(PathBuf::new()),
            start_at: Mutex::new(0),
            stop_at: Mutex::new(0),
            done_at: Mutex::new(0),
            pace: std::sync::Mutex::new(std::time::Instant::now()),
            removed: AtomicBool::new(false),
            slot: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            size_checked: AtomicBool::new(false),
            page_media: AtomicU8::new(0),
            fmt: Mutex::new((String::new(), String::new())),
            note: Mutex::new(String::new()),
            retry_n: AtomicU8::new(0),
            retry_at: Mutex::new(0),
            src_fallback: Mutex::new(String::new()),
            audio: Mutex::new(String::new()),
            alt: Mutex::new(String::new()),
            sniff: AtomicBool::new(false),
            hold_done: AtomicBool::new(false),
        })
    }
    /// What the helper tool is doing right now, empty when nothing is: a running item's state, never its name.
    pub fn note(&self) -> String {
        self.note.lock().unwrap().clone()
    }
    /// The label of the format picked for this download, empty when it uses the saved quality setting.
    pub fn fmt_label(&self) -> String {
        self.fmt.lock().unwrap().1.clone()
    }
    pub fn name(&self) -> String {
        self.name.lock().unwrap().clone()
    }
    pub fn path(&self) -> PathBuf {
        // the name can come from a torrent (or an old database row), so it is joined the safe way: a name that
        // would escape the download folder falls back to its sanitized form inside it, which simply won't exist
        let name = self.name();
        safe_join(&self.dir, &name).unwrap_or_else(|| self.dir.join(sanitize(&name)))
    }
    pub fn status(&self) -> u8 {
        self.status.load(Relaxed)
    }
    /// Reached the end: stamp the finish time before the status, so a row that paints as completed
    /// always has the moment it finished behind it (and the stamp is what the database keeps).
    pub fn mark_completed(&self) {
        *self.done_at.lock().unwrap() = now_secs() as i64;
        self.status.store(COMPLETED, Relaxed);
    }
    pub fn done_at(&self) -> i64 {
        *self.done_at.lock().unwrap()
    }
    /// "Retrying in 2m (2/4)" while this download waits for its next automatic attempt, or nothing.
    pub fn retry_text(&self) -> Option<String> {
        if self.status() != QUEUED {
            return None;
        }
        let at = *self.retry_at.lock().unwrap();
        if at <= 0 {
            return None;
        }
        Some(retry_wait_text((at - now_secs() as i64).max(0), self.retry_n.load(Relaxed) as usize))
    }

    pub fn error(&self) -> String {
        self.error.lock().unwrap().clone()
    }
    /// The cookies that came with this download, for a tool that needs the same session. Read-only: they are cleared
    /// by the engine once the attempts are over.
    pub fn cookie_header(&self) -> String {
        self.cookie.lock().map(|c| c.clone()).unwrap_or_default()
    }

    /// The address the download uses right now.
    pub fn link(&self) -> String {
        self.link.lock().unwrap().clone()
    }
    pub fn bt_files(&self) -> Vec<BtFile> {
        self.bt_files.lock().unwrap().clone()
    }
}

#[derive(Clone)]
pub struct BtFile {
    pub idx: u32,
    pub path: String,
    pub size: u64,
}

/// A torrent whose file list is being read (or is waiting for the user's choice). Nothing is in the download list
/// yet: the item is created only when the user presses "Start download" in the file window.
pub struct BtPreview {
    pub id: u64,
    pub url: String,
    dir: Option<PathBuf>,
    start: bool,
    opts: Mutex<Option<AddOpts>>,
    pub state: AtomicU8, // 0 reading the torrent info, 1 ready (the file window can open), 2 failed, 3 cancelled
    pub name: Mutex<String>,
    pub files: Mutex<Vec<BtFile>>,
    pub error: Mutex<String>,
    pub cancel: AtomicBool,
    meta: Mutex<Option<PathBuf>>, // the .torrent data found for a magnet / link (kept for the real download)
}

// --- a tiny bencode reader: just enough to list the files of a .torrent
enum Ben {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Ben>),
    Dict(Vec<(Vec<u8>, Ben)>),
}

fn ben_parse(d: &[u8], i: &mut usize, depth: u32) -> Option<Ben> {
    if depth > 32 {
        return None;
    }
    match *d.get(*i)? {
        b'i' => {
            *i += 1;
            let st = *i;
            while *d.get(*i)? != b'e' {
                *i += 1;
            }
            let n = std::str::from_utf8(&d[st..*i]).ok()?.parse::<i64>().ok()?;
            *i += 1;
            Some(Ben::Int(n))
        }
        b'l' => {
            *i += 1;
            let mut v = Vec::new();
            while *d.get(*i)? != b'e' {
                v.push(ben_parse(d, i, depth + 1)?);
            }
            *i += 1;
            Some(Ben::List(v))
        }
        b'd' => {
            *i += 1;
            let mut v = Vec::new();
            while *d.get(*i)? != b'e' {
                let k = match ben_parse(d, i, depth + 1)? {
                    Ben::Bytes(b) => b,
                    _ => return None,
                };
                let val = ben_parse(d, i, depth + 1)?;
                v.push((k, val));
            }
            *i += 1;
            Some(Ben::Dict(v))
        }
        b'0'..=b'9' => {
            let st = *i;
            while *d.get(*i)? != b':' {
                *i += 1;
            }
            let n = std::str::from_utf8(&d[st..*i]).ok()?.parse::<usize>().ok()?;
            *i += 1;
            let end = (*i).checked_add(n)?;
            if end > d.len() {
                return None;
            }
            let b = d[*i..end].to_vec();
            *i = end;
            Some(Ben::Bytes(b))
        }
        _ => None,
    }
}

fn ben_get<'a>(d: &'a Ben, key: &str) -> Option<&'a Ben> {
    match d {
        Ben::Dict(v) => v.iter().find(|(k, _)| k.as_slice() == key.as_bytes()).map(|(_, x)| x),
        _ => None,
    }
}

fn ben_text(d: &Ben) -> Option<String> {
    match d {
        Ben::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}

fn ben_int(d: &Ben) -> Option<i64> {
    match d {
        Ben::Int(n) => Some(*n),
        _ => None,
    }
}

/// Name and files of a .torrent (file numbers start at 1, like the torrent tool's "select-file").
/// Padding files (BitTorrent v2 / hybrid torrents) are left out of the list.
pub fn torrent_files(bytes: &[u8]) -> Option<(String, Vec<BtFile>)> {
    let mut i = 0usize;
    let root = ben_parse(bytes, &mut i, 0)?;
    let info = ben_get(&root, "info")?;
    let name = ben_get(info, "name.utf-8").or_else(|| ben_get(info, "name")).and_then(ben_text).unwrap_or_default();
    let mut out: Vec<BtFile> = Vec::new();
    match ben_get(info, "files") {
        Some(Ben::List(fs_)) => {
            for (n, f) in fs_.iter().enumerate() {
                let size = ben_get(f, "length").and_then(ben_int).unwrap_or(0).max(0) as u64;
                let pad = ben_get(f, "attr").and_then(ben_text).map(|a| a.contains('p')).unwrap_or(false);
                if pad {
                    continue;
                }
                let parts: Vec<String> = match ben_get(f, "path.utf-8").or_else(|| ben_get(f, "path")) {
                    Some(Ben::List(pp)) => pp.iter().filter_map(ben_text).collect(),
                    _ => Vec::new(),
                };
                out.push(BtFile { idx: (n + 1) as u32, path: format!("{}/{}", name, parts.join("/")), size });
            }
        }
        _ => {
            let size = ben_get(info, "length").and_then(ben_int).unwrap_or(0).max(0) as u64;
            out.push(BtFile { idx: 1, path: name.clone(), size });
        }
    }
    Some((name, out))
}

/// Join an untrusted relative path (a torrent's name / file path, which whoever made the torrent chose) onto
/// `base`, or refuse it. A plain `base.join(rel)` is not safe here: an absolute `rel` replaces `base` outright and
/// a `..` component walks out of it, so a crafted torrent could make the sparse-file creation, the move out of the
/// work folder or the cleanup of unchosen files touch files anywhere the user can write. Both separators are
/// treated as separators on every platform (a torrent made for Windows must not smuggle a `..\` past a check that
/// only knows `/`), and a component is refused when it is empty, `.` or `..`, carries a `:` (a drive letter or an
/// NTFS alternate stream, `file.txt:hidden`), or ends in a dot or space (Windows strips those, so `.. ` and `...`
/// would not mean what they read as). What survives is rebuilt component by component under `base`, so the result
/// is inside `base` by construction rather than by comparing strings afterwards.
fn safe_join(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    // second layer, in the platform's own terms: a root or a prefix (C:, \\server\share) is never a file inside base
    if Path::new(rel).components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return None;
    }
    let mut out = base.to_path_buf();
    let mut any = false;
    for part in rel.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." || part.contains(':') || part.ends_with(['.', ' ']) {
            return None;
        }
        out.push(part);
        any = true;
    }
    if any {
        Some(out)
    } else {
        None
    }
}

/// Paths (inside `dir`) of the torrent's files that are not in the chosen list `sel` ("1,3,4"). These paths are
/// deleted later, so a file whose path escapes `dir` is left out entirely: not deleting a crafted path is the
/// safe failure, deleting whatever it points at is not.
fn unselected_paths(dir: &Path, torrent: &[u8], sel: &str) -> Vec<PathBuf> {
    let chosen: std::collections::HashSet<u32> = sel.split(',').filter_map(|x| x.trim().parse::<u32>().ok()).collect();
    match torrent_files(torrent) {
        Some((_, files)) => files.into_iter().filter(|f| !chosen.contains(&f.idx)).filter_map(|f| safe_join(dir, &f.path)).collect(),
        None => Vec::new(),
    }
}

/// The one folder inside the user's chosen Temp folder that is ShadowStep's own. Everything unfinished (a
/// download's parts, a torrent preview, a cookie jar) is kept under `<temp>/.shadowstep/`, never directly in
/// `<temp>`: the Temp folder is the user's to point anywhere (a drive root, Downloads), so a bare numeric folder
/// or a `cookies-*.txt` file sitting in it cannot be told apart from the user's own, and the startup sweep must
/// never delete on a guess. Inside `.shadowstep` the name alone is proof enough.
const TMP_OWNED_DIR: &str = ".shadowstep";

fn owned_tmp(root: &Path) -> PathBuf {
    root.join(TMP_OWNED_DIR)
}

/// Proof that a folder left directly in the Temp root by an older version (before the owned subfolder existed) is
/// really a download's parts folder: it holds something and everything in it is a part file, the block-size
/// `meta` file, or one of the video tool's `.part` / `.ytdl` files. Anything else in there means it may be the
/// user's, and it is left exactly as it is.
fn legacy_parts_dir(p: &Path) -> bool {
    let Ok(rd) = fs::read_dir(p) else { return false };
    let mut any = false;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let ours = n == "meta" || n.ends_with(".part") || n.ends_with(".ytdl") || n.contains(".part-Frag");
        if !ours || !e.path().is_file() {
            return false;
        }
        any = true;
    }
    any
}

/// The same proof for a torrent preview folder from an older version: only the torrent info the tool saved
/// (`*.torrent`) and its control file (`*.aria2`) may be in it.
fn legacy_preview_dir(p: &Path) -> bool {
    let Ok(rd) = fs::read_dir(p) else { return false };
    let mut any = false;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_ascii_lowercase();
        if !(n.ends_with(".torrent") || n.ends_with(".aria2")) || !e.path().is_file() {
            return false;
        }
        any = true;
    }
    any
}

/// Where the video tool is, when something asks for it before it is on disk: being fetched, or the reason it could
/// not be. Ready is not a state here: the file itself is the answer.
#[derive(Clone)]
enum ToolGet {
    Getting,
    Failed(String),
}

pub struct Manager {
    items: Mutex<Vec<Arc<Item>>>,
    db: Mutex<Connection>,
    rt: Handle,
    client: Client,
    tmp: Mutex<PathBuf>, // where unfinished download data is kept (Settings -> Temp folder)
    default_dir: Mutex<PathBuf>,
    conns: AtomicUsize,
    tools: PathBuf,
    sort: AtomicBool,
    hd: AtomicBool,
    ask: AtomicBool,
    show_req: AtomicBool,
    ask_q: std::sync::Mutex<std::collections::VecDeque<(String, AddOpts)>>,
    quit_req: AtomicBool,
    tool_get: Mutex<Option<ToolGet>>, // the video tool being fetched for the size probe, when it is not on disk yet
    vq: AtomicU8,       // video quality: 0 best, 1 = 1080p, 2 = 720p, 3 = 480p, 4 = audio only
    popup: AtomicBool,  // bring the window up when a browser download arrives
    queues: Mutex<Vec<QueueInfo>>,
    cur_queue: AtomicI64, // queue that new downloads go to
    aria: Mutex<Option<std::process::Child>>,
    aria_cfg: tokio::sync::Mutex<Option<(u16, String)>>,
    rpc: Client,
    pending: Mutex<Vec<(String, AddOpts)>>,
    wake: tokio::sync::Notify, // wakes the downloads that wait for a free slot (no polling)
    bt_active: AtomicUsize,    // torrents running right now
    bt_last: AtomicU64,        // when the last torrent stopped (unix seconds)
    bt_ask: AtomicBool,        // ask which files to download for multi-file torrents
    previews: Mutex<Vec<Arc<BtPreview>>>, // torrents waiting for the user's file choice (not in the list yet)
    pv_next: AtomicU64,
    toast: Mutex<String>, // a short message for the UI (shown once by the main window's timer)
    db_err_at: AtomicU64, // when a database save failure was last shown, so the 2 s progress save cannot toast it forever
    sched_start: AtomicI32,    // scheduler: minute of the day to resume everything, -1 = off
    sched_stop: AtomicI32,     // scheduler: minute of the day to pause everything, -1 = off
    sched_last: AtomicI32,
    #[allow(dead_code)]
    sem: Arc<Semaphore>,
}

impl Manager {
    pub fn new(rt: Handle, data_dir: PathBuf, default_dir: PathBuf, proxy: Option<String>, tmp_root: PathBuf) -> Result<Arc<Manager>> {
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&default_dir)?;
        let tools = data_dir.join("tools");
        // unfinished download data lives here: <appdata>/tmp unless Settings points it somewhere else
        let tmp = tmp_root;
        fs::create_dir_all(&tmp)?;
        sweep_jars(&tmp); // a cookie jar from a run that was killed never deleted itself
        let conn = Connection::open(data_dir.join("shadowstep.db"))?;
        // the database is a few hundred rows at most: 512 KB of page cache instead of SQLite's
        // default 2 MB is plenty, and it is memory that is never given back while the app runs
        let _ = conn.execute_batch("PRAGMA cache_size = -512;");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS downloads(
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                url TEXT NOT NULL, dir TEXT NOT NULL, name TEXT NOT NULL,
                size INTEGER NOT NULL DEFAULT 0, done INTEGER NOT NULL DEFAULT 0,
                status INTEGER NOT NULL DEFAULT 0, referer TEXT NOT NULL DEFAULT '');",
        )?;
        // Columns added after the first release. Which ones are already there is read first, so a
        // migration that really fails (a read-only database, a full disk) stops the start with the
        // reason instead of being swallowed here and surfacing later as a download that never saves.
        // "duplicate column" is still accepted, in case another copy migrated between the read and
        // the write. The journal mode is deliberately left at SQLite's default: switching to WAL
        // rewrites how the file lives on disk (-wal/-shm side files, a portable copy carrying them),
        // and that wants a tested migration of its own rather than a line in this batch.
        {
            let mut have: std::collections::HashSet<String> = std::collections::HashSet::new();
            {
                let mut st = conn.prepare("PRAGMA table_info(downloads)")?;
                let rows = st.query_map([], |r| r.get::<_, String>(1))?;
                for c in rows {
                    have.insert(c?);
                }
            }
            for (col, ddl) in [
                ("referer", "TEXT NOT NULL DEFAULT ''"), // old databases
                ("media", "INTEGER NOT NULL DEFAULT 0"),
                ("queue", "INTEGER NOT NULL DEFAULT 1"),
                ("prio", "INTEGER NOT NULL DEFAULT 0"),
                ("trashed", "INTEGER NOT NULL DEFAULT 0"),
                ("btname", "INTEGER NOT NULL DEFAULT 0"),
                ("btsel", "TEXT NOT NULL DEFAULT ''"),
                ("srcfile", "TEXT NOT NULL DEFAULT ''"),
                ("bttrack", "TEXT NOT NULL DEFAULT ''"), // torrent: extra trackers the user added
                ("vq", "INTEGER NOT NULL DEFAULT 255"), // per-download video quality
                // why the last run failed, so the Failed view still says it after a restart
                ("error", "TEXT NOT NULL DEFAULT ''"),
                ("limkb", "INTEGER NOT NULL DEFAULT 0"), // per-download speed limit
                ("tmpdir", "TEXT NOT NULL DEFAULT ''"), // temp folder it was started with
                ("startat", "INTEGER NOT NULL DEFAULT 0"), // per-download schedule
                ("stopat", "INTEGER NOT NULL DEFAULT 0"),
                ("doneat", "INTEGER NOT NULL DEFAULT 0"), // when it finished
                ("fmt", "TEXT NOT NULL DEFAULT ''"), // video: the format picked for it, "id|label"
            ] {
                if have.contains(col) {
                    continue;
                }
                match conn.execute(&format!("ALTER TABLE downloads ADD COLUMN {col} {ddl}"), []) {
                    Ok(_) => {}
                    Err(e) if e.to_string().contains("duplicate column") => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        conn.execute("CREATE TABLE IF NOT EXISTS queues(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, parallel INTEGER NOT NULL DEFAULT 1)", [])?;
        let _ = conn.execute("INSERT OR IGNORE INTO queues(id,name,parallel) VALUES(1,'Main queue',5)", []);
        let mut queues: Vec<QueueInfo> = Vec::new();
        {
            let mut st = conn.prepare("SELECT id,name,parallel FROM queues ORDER BY id")?;
            let rows = st.query_map([], |r| {
                Ok(QueueInfo { id: r.get::<_, i64>(0)?, name: r.get::<_, String>(1)?, parallel: r.get::<_, i64>(2)?.max(1) as usize })
            })?;
            for q in rows {
                queues.push(q?);
            }
        }
        let mut items = Vec::new();
        {
            let mut st = conn.prepare("SELECT id,url,dir,name,size,done,status,referer,media,queue,prio,trashed,btname,btsel,srcfile,vq,limkb,tmpdir,startat,stopat,bttrack,doneat,fmt,error FROM downloads ORDER BY id")?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, String>(14)?,
                    r.get::<_, i64>(15)?,
                    r.get::<_, i64>(16)?,
                    r.get::<_, String>(17)?,
                    r.get::<_, i64>(18)?,
                    r.get::<_, i64>(19)?,
                    r.get::<_, String>(20)?,
                    r.get::<_, i64>(21)?,
                    r.get::<_, String>(22)?,
                    r.get::<_, String>(23)?,
                ))
            })?;
            for row in rows {
                let (id, url, dir, name, size, done, status, referer, media, queue, prio, trashed, btname, btsel, srcfile, vq, limkb, tmpdir, startat, stopat, bttrack, doneat, fmt, why) = row?;
                let status = status as u8;
                // anything that was running when the app closed comes back paused
                let status = if status == COMPLETED || status == FAILED { status } else { PAUSED };
                let it = Item::new(id, url, PathBuf::from(dir), name, size as u64, done as u64, status, referer, String::new(), false, media as u8);
                it.queue.store(queue, Relaxed);
                it.prio.store(prio as i32, Relaxed);
                it.trashed.store(trashed != 0, Relaxed);
                it.bt_known.store(btname != 0, Relaxed);
                *it.fmt.lock().unwrap() = split_fmt(&fmt);
                *it.error.lock().unwrap() = why; // the reason the last run failed, kept across restarts
                *it.bt_sel.lock().unwrap() = btsel;
                *it.src_file.lock().unwrap() = srcfile;
                *it.bt_trackers.lock().unwrap() = bttrack;
                it.vq.store(if (0..=4).contains(&vq) { vq as u8 } else { 255 }, Relaxed);
                it.limit_kb.store(limkb.max(0) as u64, Relaxed);
                // the temp folder this download was started with (a later change of the setting does not move it)
                if !tmpdir.trim().is_empty() {
                    *it.tmp_root.lock().unwrap() = PathBuf::from(tmpdir);
                }
                // per-download schedule: a stop time that went by while the app was closed means nothing any more, a
                // start time that went by still does (the tick starts it right after the window comes up)
                *it.start_at.lock().unwrap() = startat.max(0);
                let stp = stopat.max(0);
                *it.stop_at.lock().unwrap() = if stp > 0 && stp <= now_secs() as i64 { 0 } else { stp };
                // when it finished, so the list shows the same day and time after a restart
                *it.done_at.lock().unwrap() = doneat.max(0);
                items.push(it);
            }
        }
        // leftovers of downloads that are no longer in the list (old versions never cleaned them). Every temp folder
        // that is in use is checked: the one in Settings and the one each download was started with.
        {
            let mut roots: Vec<PathBuf> = vec![tmp.clone()];
            for i in items.iter() {
                let r = i.tmp_root.lock().unwrap().clone();
                if !r.as_os_str().is_empty() {
                    roots.push(r);
                }
            }
            roots.sort();
            roots.dedup();
            for root in roots {
                // a per-download folder is a leftover only when no download with that id lives in this temp folder
                let used = |n: &str| {
                    items.iter().any(|i| {
                        let r = i.tmp_root.lock().unwrap().clone();
                        let r = if r.as_os_str().is_empty() { tmp.clone() } else { r };
                        r == root && i.id.to_string() == n
                    })
                };
                // inside ShadowStep's own subfolder the name is proof enough: a numeric folder no download owns
                // and any torrent preview (previews never survive a restart) are leftovers
                if let Ok(rd) = fs::read_dir(owned_tmp(&root)) {
                    for e in rd.flatten() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        let is_id = !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
                        if e.path().is_dir() && ((is_id && !used(&n)) || n.starts_with("bt-preview-")) {
                            let _ = fs::remove_dir_all(e.path());
                        }
                    }
                }
                // directly in the Temp root, only what an older version left there and only when its contents
                // prove it is ShadowStep's (see legacy_parts_dir / legacy_preview_dir): the root is the user's
                // folder, and a numeric name there (a year, a photo folder) is not ours to delete
                if let Ok(rd) = fs::read_dir(&root) {
                    for e in rd.flatten() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        let is_id = !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
                        let p = e.path();
                        if !p.is_dir() {
                            continue;
                        }
                        if (is_id && !used(&n) && legacy_parts_dir(&p)) || (n.starts_with("bt-preview-") && legacy_preview_dir(&p)) {
                            let _ = fs::remove_dir_all(&p);
                        }
                    }
                }
            }
        }
        let mut cb = Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36")
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(16);
        if let Some(p) = proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            if let Ok(px) = reqwest::Proxy::all(p) {
                cb = cb.proxy(px);
            }
        }
        let client = cb.build()?;
        let m = Arc::new(Manager {
            items: Mutex::new(items),
            db: Mutex::new(conn),
            rt: rt.clone(),
            client,
            tmp: Mutex::new(tmp),
            default_dir: Mutex::new(default_dir),
            conns: AtomicUsize::new(CONNECTIONS),
            tools,
            sort: AtomicBool::new(false),
            hd: AtomicBool::new(false),
            ask: AtomicBool::new(false),
            show_req: AtomicBool::new(false),
            ask_q: std::sync::Mutex::new(std::collections::VecDeque::new()),
            quit_req: AtomicBool::new(false),
            vq: AtomicU8::new(0),
            tool_get: Mutex::new(None),
            popup: AtomicBool::new(true),
            queues: Mutex::new(queues),
            cur_queue: AtomicI64::new(1),
            aria: Mutex::new(None),
            aria_cfg: tokio::sync::Mutex::new(None),
            rpc: Client::builder().no_proxy().timeout(Duration::from_secs(30)).build()?, // a busy tool must not freeze Pause / Resume forever
            pending: Mutex::new(Vec::new()),
            wake: tokio::sync::Notify::new(),
            bt_active: AtomicUsize::new(0),
            bt_last: AtomicU64::new(0),
            bt_ask: AtomicBool::new(true),
            previews: Mutex::new(Vec::new()),
            pv_next: AtomicU64::new(1),
            toast: Mutex::new(String::new()),
            db_err_at: AtomicU64::new(0),
            sched_start: AtomicI32::new(-1),
            sched_stop: AtomicI32::new(-1),
            sched_last: AtomicI32::new(-1),
            sem: Arc::new(Semaphore::new(MAX_PARALLEL_DOWNLOADS)),
        });
        // save progress of running downloads every 2 s
        let m2 = m.clone();
        rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                for it in m2.snapshot() {
                    if it.running.load(Relaxed) {
                        let _ = m2.save(&it);
                    }
                }
                m2.schedule_tick();
                m2.item_schedule_tick();
                m2.retry_tick();
                m2.close_idle_aria().await;
            }
        });
        Ok(m)
    }

    pub fn set_bt_ask(&self, on: bool) {
        self.bt_ask.store(on, Relaxed);
    }

    /// Scheduler: minute of the day (0..1439) to resume everything / to pause everything; -1 = off.
    pub fn set_schedule(&self, start: i32, stop: i32) {
        self.sched_start.store(start, Relaxed);
        self.sched_stop.store(stop, Relaxed);
    }

    fn schedule_tick(self: &Arc<Self>) {
        let (a, b) = (self.sched_start.load(Relaxed), self.sched_stop.load(Relaxed));
        if a < 0 && b < 0 {
            return;
        }
        let now = local_minute();
        if now == self.sched_last.swap(now, Relaxed) {
            return; // this minute was handled already
        }
        if now == a {
            self.resume_all();
        }
        if now == b {
            self.pause_all();
        }
    }

    /// Per-download schedule: start the ones whose time came, pause the ones whose stop time came. One-shot: the time
    /// is cleared once it fires, so a download never starts twice by itself.
    fn item_schedule_tick(self: &Arc<Self>) {
        let now = now_secs() as i64;
        for it in self.snapshot() {
            let st = *it.start_at.lock().unwrap();
            if st > 0 && now >= st {
                *it.start_at.lock().unwrap() = 0;
                if !it.trashed.load(Relaxed) && matches!(it.status(), PAUSED | FAILED) {
                    self.start(&it);
                }
                let _ = self.save(&it);
            }
            let sp = *it.stop_at.lock().unwrap();
            if sp > 0 && now >= sp {
                *it.stop_at.lock().unwrap() = 0;
                if matches!(it.status(), DOWNLOADING | QUEUED | ASSEMBLING) {
                    self.pause(&it);
                }
                let _ = self.save(&it);
            }
        }
    }

    /// Start the downloads whose automatic retry has come due. They were left queued, so they take their place in the
    /// queue and a free slot like anything else - a retry never jumps ahead of other work.
    fn retry_tick(self: &Arc<Self>) {
        let now = now_secs() as i64;
        for it in self.snapshot() {
            let at = *it.retry_at.lock().unwrap();
            if at > 0 && now >= at && it.status() == QUEUED && !it.trashed.load(Relaxed) {
                *it.retry_at.lock().unwrap() = 0;
                self.start_retry(&it);
            }
        }
    }

    /// Set (or clear, with 0) the per-download start / stop time.
    pub fn set_item_schedule(&self, it: &Item, start_at: i64, stop_at: i64) {
        *it.start_at.lock().unwrap() = start_at.max(0);
        *it.stop_at.lock().unwrap() = stop_at.max(0);
        let _ = self.save(it);
    }

    /// No torrent for 2 minutes: close the torrent helper (it frees its memory; it starts again by itself when needed).
    async fn close_idle_aria(&self) {
        if self.bt_active.load(Relaxed) != 0 || now_secs().saturating_sub(self.bt_last.load(Relaxed)) < 120 {
            return;
        }
        let Ok(mut g) = self.aria_cfg.try_lock() else { return };
        if g.is_none() || self.bt_active.load(Relaxed) != 0 {
            return;
        }
        *g = None;
        if let Ok(mut c) = self.aria.lock() {
            if let Some(mut ch) = c.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }

    /// The user's answer in the "choose files" window: Some(list) = only those, None (or all of them) = everything.
    pub fn bt_choose(&self, id: i64, sel: Option<Vec<u32>>) {
        let Some(it) = self.get(id) else { return };
        let total = it.bt_files.lock().unwrap().len();
        let s = match sel {
            Some(mut v) if !v.is_empty() && v.len() < total => {
                v.sort_unstable();
                v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
            }
            _ => "*".to_string(),
        };
        *it.bt_sel.lock().unwrap() = s;
        it.bt_select.store(2, Relaxed);
        let _ = self.save(&it);
    }

    /// The real size of a finished file on disk. The name the helper printed can differ from the file it made
    /// (title encoding, the merge step of the video tool), so the item's own path is tried first and then the
    /// folder: only a file with the same extension, changed in the last 30 minutes, can be the one we mean.
    pub fn size_from_disk(&self, it: &Arc<Item>) -> Option<u64> {
        let p = it.path();
        if let Ok(m) = fs::metadata(&p) {
            if m.len() > 0 {
                dbg_log(&format!("size_from_disk id={} own path {} -> {}", it.id, p.display(), m.len()));
                return Some(m.len());
            }
        }
        let dir = if it.dir.as_os_str().is_empty() { self.default_dir() } else { it.dir.clone() };
        let want_ext = it.name().rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        // the file the tool made can have a different name (a fullwidth character in place of "|"): adopt the real one
        if let Some(real) = find_real_file(&dir, &it.name()) {
            if let Ok(m) = fs::metadata(&real) {
                if m.len() > 0 {
                    if let Some(n) = real.file_name() {
                        let n = n.to_string_lossy().into_owned();
                        if n != it.name() {
                            dbg_log(&format!("size_from_disk id={} real name {:?} (was {:?})", it.id, n, it.name()));
                            *it.name.lock().unwrap() = n;
                        }
                    }
                    dbg_log(&format!("size_from_disk id={} found {} -> {}", it.id, real.display(), m.len()));
                    return Some(m.len());
                }
            }
        }
        let now = std::time::SystemTime::now();
        let mut best: Option<(std::time::SystemTime, u64, PathBuf)> = None;
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let ep = e.path();
                if ep.is_dir() {
                    continue;
                }
                let Ok(md) = e.metadata() else { continue };
                if !want_ext.is_empty() {
                    let ext = ep.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                    if ext != want_ext {
                        continue;
                    }
                }
                let mt = md.modified().unwrap_or(std::time::UNIX_EPOCH);
                if now.duration_since(mt).map(|d| d.as_secs() > 1800).unwrap_or(true) {
                    continue; // not from this download
                }
                if best.as_ref().map(|(t, _, _)| mt > *t).unwrap_or(true) {
                    best = Some((mt, md.len(), ep));
                }
            }
        }
        match best {
            Some((_, len, path)) => {
                dbg_log(&format!("size_from_disk id={} used {} -> {} (own path {} did not stat)", it.id, path.display(), len, p.display()));
                Some(len)
            }
            None => {
                dbg_log(&format!("size_from_disk id={} nothing in {} matches {:?}", it.id, dir.display(), it.name()));
                None
            }
        }
    }

    /// New downloads go to this folder (existing ones keep theirs).
    pub fn set_dir(&self, p: PathBuf) {
        *self.default_dir.lock().unwrap() = p;
    }

    /// The folder new downloads go to.
    pub fn default_dir(&self) -> PathBuf {
        self.default_dir.lock().unwrap().clone()
    }

    /// Connections per download, applied to downloads that start after this call.
    pub fn set_connections(&self, n: usize) {
        self.conns.store(n.clamp(1, 24), Relaxed);
    }

    /// The speed limit for all downloads together, in KB/s (0 = no limit).
    pub fn set_limit_kb(&self, kb: u64) {
        LIMIT.store(kb.min(1_000_000).saturating_mul(KB_BPS), Relaxed);
    }
    /// The speed limit for one download, in KB/s (0 = use the global limit). Saved with the item.
    pub fn set_item_limit(&self, it: &Item, kb: u64) {
        it.limit_kb.store(kb.min(1_000_000), Relaxed);
        let _ = self.save(it);
    }
    /// Torrent: how many peers one torrent may connect to (applied live to running torrents too).
    pub fn set_bt_peers(&self, n: usize) {
        BT_PEERS.store(n.clamp(10, 500), Relaxed);
    }
    pub fn set_sort(&self, on: bool) {
        self.sort.store(on, Relaxed);
    }
    pub fn set_vquality(&self, q: u8) {
        self.vq.store(q.min(4), Relaxed);
    }
    pub fn set_popup(&self, on: bool) {
        self.popup.store(on, Relaxed);
    }
    pub fn set_hd(&self, on: bool) {
        self.hd.store(on, Relaxed);
    }
    /// Stop the torrent helper process (called when the app exits).
    pub fn shutdown(&self) {
        if let Ok(mut g) = self.aria.lock() {
            if let Some(c) = g.as_mut() {
                let _ = c.kill();
            }
        }
    }

    /// Another ShadowStep.exe was started: ask the running one to show its window.
    pub fn request_show(&self) {
        self.show_req.store(true, Relaxed);
    }
    /// A request from the browser that should open the New download window instead of starting at once, so the quality
    /// row is there for it exactly as it is for a link typed into the app.
    pub fn ask_dialog(&self, url: String, opts: AddOpts) {
        if let Ok(mut q) = self.ask_q.lock() {
            q.push_back((url, opts));
        }
    }
    pub fn take_dialog(&self) -> Option<(String, AddOpts)> {
        self.ask_q.lock().ok().and_then(|mut q| q.pop_front())
    }
    /// A newer ShadowStep.exe wants to take over: this one closes.
    pub fn request_quit(&self) {
        self.quit_req.store(true, Relaxed);
    }
    pub fn take_quit(&self) -> bool {
        self.quit_req.swap(false, Relaxed)
    }
    pub fn take_show(&self) -> bool {
        self.show_req.swap(false, Relaxed)
    }
    pub fn set_ask(&self, on: bool) {
        self.ask.store(on, Relaxed);
    }

    pub fn pause_all(&self) {
        for it in self.snapshot() {
            if matches!(it.status(), QUEUED | DOWNLOADING) {
                self.pause(&it);
            }
        }
    }

    pub fn resume_all(self: &Arc<Self>) {
        for it in self.snapshot() {
            if matches!(it.status(), PAUSED | FAILED) && !it.trashed.load(Relaxed) {
                self.start(&it);
            }
        }
    }

    /// From the browser extension: either starts right away, or (when "ask before adding" is on) waits for the user.
    pub fn add_ext(self: &Arc<Self>, url: String, opts: AddOpts) -> Option<i64> {
        if self.ask.load(Relaxed) {
            self.pending.lock().unwrap().push((url, opts));
            return None;
        }
        let id = match self.add_checked(url, None, true, opts) {
            Ok(it) => it.map(|it| it.id),
            Err(e) => {
                // the download was not saved, so it does not exist: say so instead of letting the
                // extension believe it was queued (the id is never a stale one from an earlier insert)
                *self.toast.lock().unwrap() = format!("Could not save the download: {}", err_text(&e));
                None
            }
        };
        if self.popup.load(Relaxed) {
            self.request_show();
        }
        id
    }

    /// Look up the real file name of every link in a batch (Grab links), a few links at a time, and hand the whole
    /// list back in one go as (link, name). A link whose server says nothing comes back with an empty name, so the
    /// caller keeps the URL's own name for it.
    /// The pass has a hard ceiling over the whole batch (NAME_BATCH_CAP_SECS), so one dead host can never hold a
    /// batch hostage: whatever has not answered by then is handed back with an empty name and the batch still lands.
    pub fn name_batch(
        self: &Arc<Self>,
        links: Vec<String>,
        progress: impl Fn(usize, usize) + Send + 'static,
        done: impl FnOnce(Vec<(String, String)>) + Send + 'static,
    ) {
        let total = links.len();
        if total == 0 {
            done(Vec::new());
            return;
        }
        let c = self.client.clone();
        self.rt.spawn(async move {
            let mut names: Vec<Option<String>> = vec![None; total];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(NAME_BATCH_CAP_SECS);
            let mut pending = futures_util::stream::iter(links.iter().cloned().enumerate().map(|(i, u)| {
                let c = c.clone();
                async move {
                    // a magnet link or a local .torrent has no server to ask
                    let n = if u.starts_with("http") {
                        probe_link(&c, &u, "", "", 8).await.ok().map(|(n, _)| n).filter(|n| !n.is_empty())
                    } else {
                        None
                    };
                    (i, n)
                }
            }))
            .buffer_unordered(8);
            let mut named = 0usize;
            while let Some((i, n)) = pending.next().await {
                names[i] = n;
                named += 1;
                progress(named, total);
                // the ceiling is checked between answers, and every probe has its own 8s limit, so the
                // whole pass ends within a few seconds of the ceiling whatever the hosts do
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
            }
            drop(pending);
            done(links.into_iter().zip(names).map(|(u, n)| (u, n.unwrap_or_default())).collect());
        });
    }

    /// Add links that already have their names, in one go, into `dir` (None = the normal folder, with the usual
    /// per-type sorting). An empty name keeps the URL's own name, which the download still fixes when it starts.
    pub fn add_named(self: &Arc<Self>, items: Vec<(String, String)>, dir: Option<PathBuf>, start: bool, referer: Option<String>) -> usize {
        // the names were found before the window opened, so each link is added straight away; the count is
        // how many the engine actually took, not how many were handed over
        let mut added = 0;
        let mut failed = 0usize;
        let mut why = String::new();
        for (u, name) in items {
            // the page a Grab links batch was scanned from, so a link that expired can be refreshed from it
            let opts = AddOpts { filename: name, referer: referer.clone().unwrap_or_default(), ..Default::default() };
            match self.add_checked(u, dir.clone(), start, opts) {
                Ok(Some(_)) => added += 1,
                Ok(None) => {} // a torrent waiting for its file choice is not added yet, and not a failure
                Err(e) => {
                    failed += 1;
                    why = err_text(&e);
                }
            }
        }
        if failed > 0 {
            *self.toast.lock().unwrap() = format!("{} link(s) could not be saved: {}", failed, why);
        }
        added
    }

    /// A short message from the engine for the UI (returned once, then cleared).
    pub fn take_toast(&self) -> String {
        std::mem::take(&mut *self.toast.lock().unwrap())
    }

    pub fn take_pending(&self) -> Vec<(String, AddOpts)> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }

    /// Open a web page, return the download links found in it (like a link grabber).
    pub fn scan_page(self: &Arc<Self>, url: String, done: impl FnOnce(Result<Vec<String>, String>) + Send + 'static) {
        let c = self.client.clone();
        self.rt.spawn(async move {
            let r: Result<Vec<String>> = async {
                let resp = c.get(&url).send().await?;
                if !resp.status().is_success() {
                    bail!("HTTP {}", resp.status().as_u16());
                }
                let base = resp.url().clone();
                let body = resp.text().await?;
                Ok(extract_links(&base, &body))
            }
            .await;
            done(r.map_err(|e| e.to_string()));
        });
    }

    /// Ask the server about a link (file name + size) without downloading it. Used by the "new download" window.
    pub fn peek(self: &Arc<Self>, url: String, referer: String, cookie: String, done: impl FnOnce(Result<(String, u64), String>) + Send + 'static) {
        let c = self.client.clone();
        self.rt.spawn(async move {
            let r = probe_link(&c, &url, &referer, &cookie, 12).await;
            done(r.map_err(|e| e.to_string()));
        });
    }

    /// Remove from the list AND delete everything it left on the disk: the finished file, the unfinished
    /// parts, the video tool's temp files and the torrent's data + aria2 control file.
    pub fn remove_files(self: &Arc<Self>, id: i64) {
        self.remove_impl(id, true);
    }

    /// Called by a waiting download every 400 ms. True = it may run now (and holds a slot until it ends).
    fn try_slot(&self, it: &Arc<Item>) -> bool {
        let items = self.items.lock().unwrap();
        if items.iter().filter(|i| i.slot.load(Relaxed) && !i.stalled.load(Relaxed)).count() >= MAX_PARALLEL_DOWNLOADS {
            return false;
        }
        let q = it.queue.load(Relaxed);
        if items.iter().filter(|i| i.slot.load(Relaxed) && !i.stalled.load(Relaxed) && i.queue.load(Relaxed) == q).count() >= self.queue_limit(q) {
            return false;
        }
        // somebody in the same queue with a higher priority (or the same priority but added earlier) goes first
        let me = (it.prio.load(Relaxed), -it.id);
        let better = items.iter().any(|i| {
            i.id != it.id && i.waiting.load(Relaxed) && i.queue.load(Relaxed) == q && (i.prio.load(Relaxed), -i.id) > me
        });
        if better {
            return false;
        }
        it.slot.store(true, Relaxed);
        true
    }

    fn queue_limit(&self, qid: i64) -> usize {
        self.queues.lock().unwrap().iter().find(|q| q.id == qid).map(|q| q.parallel).unwrap_or(3)
    }

    pub fn queues(&self) -> Vec<QueueInfo> {
        self.queues.lock().unwrap().clone()
    }

    pub fn set_cur_queue(&self, id: i64) {
        self.cur_queue.store(id, Relaxed);
    }

    /// A new queue, saved first: on a failed insert there is no queue and no id, because the id a
    /// failed insert leaves behind belongs to whatever was inserted before it.
    pub fn add_queue(&self, name: &str, parallel: usize) -> Result<i64> {
        let name = if name.trim().is_empty() { "New queue".to_string() } else { name.trim().to_string() };
        let parallel = parallel.clamp(1, 6);
        let id = {
            let db = self.db.lock().map_err(|_| anyhow::anyhow!("the database is unavailable"))?;
            let n = db.execute("INSERT INTO queues(name,parallel) VALUES(?1,?2)", params![name, parallel as i64])?;
            if n != 1 {
                bail!("the queue could not be saved");
            }
            db.last_insert_rowid()
        };
        self.queues.lock().unwrap().push(QueueInfo { id, name, parallel });
        Ok(id)
    }

    pub fn update_queue(&self, id: i64, name: &str, parallel: usize) -> Result<()> {
        let name = if name.trim().is_empty() { "Queue".to_string() } else { name.trim().to_string() };
        let parallel = parallel.clamp(1, 6);
        {
            // saved first, so the list never shows a change the database refused
            let db = self.db.lock().map_err(|_| anyhow::anyhow!("the database is unavailable"))?;
            db.execute("UPDATE queues SET name=?1,parallel=?2 WHERE id=?3", params![name, parallel as i64, id])?;
        }
        if let Some(q) = self.queues.lock().unwrap().iter_mut().find(|q| q.id == id) {
            q.name = name;
            q.parallel = parallel;
        }
        self.wake.notify_waiters();
        Ok(())
    }

    /// Delete a queue; its downloads move to the main queue. The main queue itself can't be deleted.
    pub fn delete_queue(&self, id: i64) -> Result<()> {
        if id == 1 {
            return Ok(());
        }
        for it in self.snapshot() {
            if it.queue.load(Relaxed) == id {
                it.queue.store(1, Relaxed);
                let _ = self.save(&it);
            }
        }
        {
            let db = self.db.lock().map_err(|_| anyhow::anyhow!("the database is unavailable"))?;
            db.execute("DELETE FROM queues WHERE id=?1", params![id])?;
        }
        self.queues.lock().unwrap().retain(|q| q.id != id);
        self.wake.notify_waiters();
        if self.cur_queue.load(Relaxed) == id {
            self.cur_queue.store(1, Relaxed);
        }
        Ok(())
    }

    pub fn set_item_queue(&self, it: &Arc<Item>, qid: i64) {
        it.queue.store(qid, Relaxed);
        let _ = self.save(it);
        self.wake.notify_waiters();
    }

    pub fn change_priority(&self, it: &Arc<Item>, delta: i32) {
        let p = (it.prio.load(Relaxed) + delta).clamp(-5, 5);
        it.prio.store(p, Relaxed);
        let _ = self.save(it);
        self.wake.notify_waiters();
    }

    /// "Move to Trash": stops it and hides it from the lists (the file is not touched).
    pub fn trash(&self, it: &Arc<Item>) {
        self.pause(it);
        it.trashed.store(true, Relaxed);
        let _ = self.save(it);
    }

    pub fn restore(&self, it: &Arc<Item>) {
        it.trashed.store(false, Relaxed);
        let _ = self.save(it);
    }

    /// Start the download again from zero (a finished file is kept; the new copy gets its own name).
    pub fn redownload(self: &Arc<Self>, it: &Arc<Item>) {
        self.pause(it);
        let m = self.clone();
        let it = it.clone();
        self.rt.spawn(async move {
            for _ in 0..50 {
                if !it.running.load(Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let _ = tokio::fs::remove_dir_all(m.item_tdir(&it)).await;
            it.done.store(0, Relaxed);
            it.size.store(0, Relaxed);
            it.error.lock().unwrap().clear();
            m.start(&it);
        });
    }

    pub fn snapshot(&self) -> Vec<Arc<Item>> {
        self.items.lock().unwrap().clone()
    }

    pub fn get(&self, id: i64) -> Option<Arc<Item>> {
        self.items.lock().unwrap().iter().find(|i| i.id == id).cloned()
    }

    pub fn add(self: &Arc<Self>, url: String, dir: Option<PathBuf>, start: bool, opts: AddOpts) -> Result<Arc<Item>> {
        let kind = if is_torrent(&url) {
            2
        } else if opts.gallery || (is_gallery_site(&url) && !opts.force_media) {
            3
        } else if opts.force_media || is_media_site(&url) {
            1
        } else {
            0
        };
        self.add_inner(url, dir, start, opts, kind)
    }

    /// Force the video tool (yt-dlp) for this link, whatever the site.
    #[allow(dead_code)]
    pub fn add_media(self: &Arc<Self>, url: String, opts: AddOpts) -> Result<Arc<Item>> {
        self.add_inner(url, None, true, opts, 1)
    }

    /// A .torrent file picked from the disk. Returns None while the user still has to choose the files.
    pub fn add_torrent_file(self: &Arc<Self>, bytes: Vec<u8>, name: &str, orig: Option<&Path>) -> Result<Option<Arc<Item>>> {
        let dir = self.tools.parent().map(|p| p.join("torrents")).unwrap_or_else(|| PathBuf::from("torrents"));
        fs::create_dir_all(&dir)?;
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let file = dir.join(format!("{}-{}", stamp, sanitize(name)));
        fs::write(&file, bytes)?;
        let opts = AddOpts { src_file: orig.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(), ..Default::default() };
        self.add_checked(file.to_string_lossy().to_string(), None, true, opts)
    }

    fn meta_dir(&self) -> PathBuf {
        self.tools.parent().map(|p| p.join("meta")).unwrap_or_else(|| PathBuf::from("meta"))
    }

    /// The temp folder unfinished data is kept in right now (Settings -> Temp folder).
    pub fn tmp_dir(&self) -> PathBuf {
        self.tmp.lock().unwrap().clone()
    }

    /// Point the temp folder somewhere else. Downloads already in the list keep the folder they were started with, so a
    /// paused one still resumes; new ones use the new folder. False = that folder could not be created.
    pub fn set_tmp_dir(&self, p: PathBuf) -> bool {
        if p.as_os_str().is_empty() || fs::create_dir_all(&p).is_err() {
            return false;
        }
        *self.tmp.lock().unwrap() = p;
        true
    }

    /// The temp folder of one download: its own, or the current one when it was started before a change.
    fn item_tmp(&self, it: &Item) -> PathBuf {
        let r = it.tmp_root.lock().unwrap().clone();
        if r.as_os_str().is_empty() {
            self.tmp_dir()
        } else {
            r
        }
    }

    /// The folder holding this download's parts (.part / .ytdl / the video tool's temp files): inside
    /// ShadowStep's own subfolder of the Temp folder. A parts folder an older version left directly in the Temp
    /// root is still used when it is provably this download's (so a paused download resumes where it stopped
    /// instead of starting over after an update), but a numeric folder that is merely there is never adopted.
    fn item_tdir(&self, it: &Item) -> PathBuf {
        let root = self.item_tmp(it);
        let owned = owned_tmp(&root).join(it.id.to_string());
        if owned.exists() {
            return owned;
        }
        let legacy = root.join(it.id.to_string());
        if legacy_parts_dir(&legacy) {
            return legacy;
        }
        owned
    }

    /// The folder a torrent preview reads its info into, inside ShadowStep's own subfolder of the Temp folder.
    fn bt_preview_dir(&self, id: u64) -> PathBuf {
        owned_tmp(&self.tmp_dir()).join(format!("bt-preview-{id}"))
    }

    /// Like `add`, but a torrent first shows its file list, so the files are chosen BEFORE anything is added or
    /// started. Returns None while that choice is pending: the download appears in the list when the user presses
    /// "Start download" (see bt_preview_finish).
    pub fn add_checked(self: &Arc<Self>, url: String, dir: Option<PathBuf>, start: bool, opts: AddOpts) -> Result<Option<Arc<Item>>> {
        if dbg_on() && is_torrent(&url) {
            let ex: Vec<String> = self
                .snapshot()
                .into_iter()
                .filter(|i| i.url == url || i.link() == url)
                .map(|i| format!("id{}:status{}:trashed{}", i.id, i.status(), i.trashed.load(Relaxed)))
                .collect();
            dbg_log(&format!(
                "add_checked url={} bt_ask={} start={} existing=[{}]",
                dbg_short(&url),
                self.bt_ask.load(Relaxed),
                start,
                ex.join(",")
            ));
        }
        if !is_torrent(&url) || !self.bt_ask.load(Relaxed) {
            if dbg_on() && is_torrent(&url) {
                dbg_log("add_checked branch: bt_ask is OFF, the torrent is added at once with ALL files");
            }
            return self.add(url, dir, start, opts).map(Some);
        }
        // The same torrent is already running / waiting: leave it alone. A paused or failed copy does NOT count:
        // it must not silently restart with an old file choice, so the file window opens again (see bt_preview_finish).
        let known = self.snapshot().into_iter().find(|i| {
            (i.url == url || i.link() == url) && matches!(i.status(), QUEUED | DOWNLOADING | ASSEMBLING) && !i.trashed.load(Relaxed)
        });
        if let Some(ex) = known {
            dbg_log("add_checked branch: known item (already queued/downloading), nothing is added");
            *self.toast.lock().unwrap() = "Already downloading".to_string();
            return Ok(Some(ex));
        }
        if self.previews.lock().unwrap().iter().any(|p| p.url == url) {
            dbg_log("add_checked branch: already being read (preview exists)");
            return Ok(None); // already being read
        }
        dbg_log("add_checked branch: new preview");
        let pv = Arc::new(BtPreview {
            id: self.pv_next.fetch_add(1, Relaxed),
            url: url.clone(),
            dir,
            start,
            opts: Mutex::new(Some(opts)),
            state: AtomicU8::new(0),
            name: Mutex::new(torrent_name(&url)),
            files: Mutex::new(Vec::new()),
            error: Mutex::new(String::new()),
            cancel: AtomicBool::new(false),
            meta: Mutex::new(None),
        });
        self.previews.lock().unwrap().push(pv.clone());
        self.bt_preview_run(pv);
        Ok(None)
    }

    pub fn bt_previews(&self) -> Vec<Arc<BtPreview>> {
        self.previews.lock().unwrap().clone()
    }

    /// The user closed the file window (or the reading failed): nothing is added.
    pub fn bt_preview_cancel(&self, id: u64) {
        let pv = {
            let mut g = self.previews.lock().unwrap();
            g.iter().position(|p| p.id == id).map(|i| g.remove(i))
        };
        if let Some(pv) = pv {
            dbg_log(&format!("chooser cancelled pv={} (nothing was added)", id));
            pv.cancel.store(true, Relaxed);
            // the cleanup runs on the engine's threads: this function is called from the UI thread and must not wait for the disk
            let pdir = self.bt_preview_dir(id);
            let own = self.tools.parent().map(|p| p.join("torrents"));
            self.rt.spawn(async move {
                let _ = tokio::fs::remove_dir_all(&pdir).await;
                // a .torrent picked from the disk was copied into ShadowStep's own folder: that copy is useless now
                if !pv.url.starts_with("magnet:") && !pv.url.starts_with("http") {
                    let f = PathBuf::from(&pv.url);
                    if f.parent().map(|p| Some(p.to_path_buf()) == own).unwrap_or(false) {
                        let _ = tokio::fs::remove_file(&f).await;
                    }
                }
            });
        }
    }

    /// The user's choice: only now the torrent is added to the list, with exactly these files.
    /// `sel` = the file numbers to download, None (or all of them) = everything.
    pub fn bt_preview_finish(self: &Arc<Self>, id: u64, sel: Option<Vec<u32>>, dir: Option<PathBuf>) {
        let pv = {
            let mut g = self.previews.lock().unwrap();
            match g.iter().position(|p| p.id == id) {
                Some(i) => g.remove(i),
                None => return,
            }
        };
        if dbg_on() {
            let m = self.clone();
            self.rt.spawn(async move {
                m.dbg_aria("bt_preview_finish").await;
            });
        }
        let total = pv.files.lock().unwrap().len();
        let s = match sel {
            Some(mut v) if !v.is_empty() && v.len() < total => {
                v.sort_unstable();
                v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
            }
            _ => "*".to_string(),
        };
        // The same torrent is already in the list (paused / failed earlier): the new choice replaces it, so the
        // old item can never start again with an old file choice. Data already on disk is kept and continued.
        let old: Vec<Arc<Item>> = self
            .snapshot()
            .into_iter()
            .filter(|i| i.torrent && (i.url == pv.url || i.link() == pv.url) && i.status() != COMPLETED && !i.trashed.load(Relaxed))
            .collect();
        if old.is_empty() {
            self.bt_preview_add(pv, s, dir);
            return;
        }
        for o in &old {
            self.remove(o.id);
        }
        let m = self.clone();
        self.rt.spawn(async move {
            for _ in 0..100 {
                if old.iter().all(|o| !o.running.load(Relaxed)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            m.bt_preview_add(pv, s, dir);
        });
    }

    /// Adds the torrent to the list with the files the user chose (`s`: "*" = everything, "1,3,4" = those files).
    fn bt_preview_add(self: &Arc<Self>, pv: Arc<BtPreview>, s: String, dir: Option<PathBuf>) {
        let opts = pv.opts.lock().unwrap().take().unwrap_or_default();
        let dir = dir.or_else(|| pv.dir.clone()); // the folder chosen in the file window wins over the one from the link
        let it = match self.add_inner(pv.url.clone(), dir, false, opts, 2) {
            Ok(it) => it,
            Err(e) => {
                // nothing was saved, so there is no download to attach the choice to: clean the
                // preview up and say why, instead of running under some earlier download's id
                *self.toast.lock().unwrap() = format!("Could not save the download: {}", err_text(&e));
                let _ = fs::remove_dir_all(self.bt_preview_dir(pv.id));
                return;
            }
        };
        dbg_log(&format!("bt_preview_add id={} selection={} start={}", it.id, s, pv.start));
        *it.bt_sel.lock().unwrap() = s;
        let src = pv.meta.lock().unwrap().clone();
        if let Some(src) = src {
            let d = self.meta_dir();
            let _ = fs::create_dir_all(&d);
            let _ = fs::copy(&src, d.join(format!("{}.torrent", it.id)));
        }
        let _ = fs::remove_dir_all(self.bt_preview_dir(pv.id));
        let _ = self.save(&it);
        if pv.start {
            self.start(&it);
        }
    }

    fn bt_preview_run(self: &Arc<Self>, pv: Arc<BtPreview>) {
        let m = self.clone();
        self.rt.spawn(async move {
            // reading the torrent info counts as a running torrent: otherwise the idle check closes the torrent tool
            // (aria2) in the middle of it ("error sending request for url ... jsonrpc")
            m.bt_active.fetch_add(1, Relaxed);
            let r = m.bt_preview_inner(&pv).await;
            m.bt_active.fetch_sub(1, Relaxed);
            m.bt_last.store(now_secs(), Relaxed);
            match r {
                Ok(()) => {
                    let n = pv.files.lock().unwrap().len();
                    dbg_log(&format!("preview ready: {} files, window opens next", n));
                    m.dbg_aria("preview-ready").await;
                    if pv.cancel.load(Relaxed) {
                        let _ = tokio::fs::remove_dir_all(m.bt_preview_dir(pv.id)).await;
                    } else if n <= 1 {
                        m.bt_preview_finish(pv.id, None, None); // one file: nothing to choose
                    } else {
                        pv.state.store(1, Relaxed);
                    }
                }
                Err(e) => {
                    if pv.cancel.load(Relaxed) {
                        pv.state.store(3, Relaxed);
                    } else {
                        *pv.error.lock().unwrap() = e.to_string();
                        pv.state.store(2, Relaxed);
                    }
                    let _ = tokio::fs::remove_dir_all(m.bt_preview_dir(pv.id)).await;
                }
            }
        });
    }

    /// Get the torrent's info (file list) without downloading any file.
    async fn bt_preview_inner(&self, pv: &Arc<BtPreview>) -> Result<()> {
        let url = pv.url.clone();
        let pdir = self.bt_preview_dir(pv.id);
        let _ = tokio::fs::remove_dir_all(&pdir).await;
        tokio::fs::create_dir_all(&pdir).await?;
        let bytes: Vec<u8>;
        if url.starts_with("magnet:") {
            let dummy = Item::new(0, url.clone(), PathBuf::new(), "Torrent".to_string(), 0, 0, DOWNLOADING, String::new(), String::new(), false, 2);
            let (port, secret) = self.aria_ensure(&dummy).await?;
            let mut opts = serde_json::Map::new();
            opts.insert("dir".to_string(), serde_json::json!(pdir.to_string_lossy()));
            opts.insert("bt-metadata-only".to_string(), serde_json::json!("true"));
            opts.insert("bt-save-metadata".to_string(), serde_json::json!("true"));
            opts.insert("follow-torrent".to_string(), serde_json::json!("false"));
            let first = self.rpc_call(port, &secret, "aria2.addUri", vec![serde_json::json!([url.clone()]), serde_json::Value::Object(opts)]).await?;
            let gid = first.as_str().unwrap_or("").to_string();
            if gid.is_empty() {
                bail!("the torrent tool gave no id");
            }
            dbg_log(&format!("bt_preview_inner: magnet job created gid={} dir={}", gid, pdir.display()));
            let started = std::time::Instant::now();
            loop {
                if pv.cancel.load(Relaxed) {
                    self.aria_stop(port, &secret, &gid).await;
                    bail!("cancelled");
                }
                if started.elapsed() > Duration::from_secs(240) {
                    self.aria_stop(port, &secret, &gid).await;
                    bail!("no answer from the torrent network (no peers found for this magnet link)");
                }
                tokio::time::sleep(Duration::from_millis(700)).await;
                let st = match self.rpc_call(port, &secret, "aria2.tellStatus", vec![serde_json::json!(gid), serde_json::json!(["status", "errorMessage"])]).await {
                    Ok(v) => v,
                    Err(e) => {
                        self.aria_stop(port, &secret, &gid).await; // no job of the preview may stay behind
                        return Err(e);
                    }
                };
                match st.get("status").and_then(|x| x.as_str()).unwrap_or("") {
                    "complete" => break,
                    "error" => {
                        let msg = st.get("errorMessage").and_then(|x| x.as_str()).unwrap_or("the torrent failed").to_string();
                        self.aria_stop(port, &secret, &gid).await;
                        bail!("{}", msg)
                    }
                    "removed" => bail!("the torrent was removed"),
                    _ => {}
                }
            }
            dbg_log(&format!("bt_preview_inner: metadata finished gid={}", gid));
            // the preview job must not survive: stop it and drop its result
            self.aria_stop(port, &secret, &gid).await;
            let mut found: Option<PathBuf> = None;
            let mut rd = tokio::fs::read_dir(&pdir).await?;
            while let Some(e) = rd.next_entry().await? {
                let pth = e.path();
                if pth.extension().map(|x| x.to_string_lossy().eq_ignore_ascii_case("torrent")).unwrap_or(false) {
                    found = Some(pth);
                    break;
                }
            }
            let Some(fp) = found else { bail!("the torrent info was not saved") };
            bytes = tokio::fs::read(&fp).await?;
            *pv.meta.lock().unwrap() = Some(fp);
        } else if url.starts_with("http") {
            let resp = self.client.get(&url).send().await?;
            if !resp.status().is_success() {
                bail!("HTTP {}", resp.status().as_u16());
            }
            bytes = resp.bytes().await?.to_vec();
            let fp = pdir.join("meta.torrent");
            tokio::fs::write(&fp, &bytes).await?;
            *pv.meta.lock().unwrap() = Some(fp);
        } else {
            bytes = tokio::fs::read(&url).await?; // a .torrent saved by ShadowStep: the real download reads the same file
        }
        let Some((name, files)) = torrent_files(&bytes) else { bail!("this is not a valid torrent") };
        if !name.is_empty() {
            *pv.name.lock().unwrap() = sanitize(&name);
        }
        *pv.files.lock().unwrap() = files;
        Ok(())
    }

    fn add_inner(self: &Arc<Self>, url: String, dir: Option<PathBuf>, start: bool, opts: AddOpts, kind: u8) -> Result<Arc<Item>> {
        // the same link twice: don't make a second copy (an unfinished one is just resumed)
        if let Some(ex) = self.snapshot().into_iter().find(|i| (i.url == url || i.link() == url) && i.status() != COMPLETED && !i.trashed.load(Relaxed)) {
            if ex.media && matches!(ex.status(), PAUSED | FAILED) {
                if let Some(q) = opts.vq.filter(|q| *q <= 4) {
                    ex.vq.store(q, Relaxed);
                    if let Ok(db) = self.db.lock() {
                        let _ = db.execute("UPDATE downloads SET vq=?1 WHERE id=?2", params![q as i64, ex.id]);
                    }
                }
            }
            if start && matches!(ex.status(), PAUSED | FAILED) {
                self.start(&ex);
            }
            return Ok(ex);
        }
        // the browser sends the same file again after its link expired: continue the old download with the new link
        if kind == 0 && !opts.referer.is_empty() {
            let nm = {
                let f = sanitize(&opts.filename);
                if f.is_empty() { name_from_url(&url) } else { f }
            };
            let found = self.snapshot().into_iter().find(|i| {
                !i.torrent
                    && !i.media
                    && !i.trashed.load(Relaxed)
                    && matches!(i.status(), PAUSED | FAILED)
                    && (i.expired.load(Relaxed) || i.status() == FAILED)
                    && i.referer == opts.referer
                    && (i.name().eq_ignore_ascii_case(&nm) || name_from_url(&i.link()).eq_ignore_ascii_case(&nm))
            });
            if let Some(ex) = found {
                *ex.cookie.lock().unwrap() = opts.cookie.clone();
                self.set_link(&ex, &url);
                ex.error.lock().unwrap().clear();
                ex.expired.store(false, Relaxed);
                // a download that is picked up again takes the choice made for this attempt, not the one it was first
                // started with: the newest pick is the one that decides
                ex.vq.store(opts.vq.filter(|q| *q <= 4).unwrap_or(255), Relaxed);
                *ex.fmt.lock().unwrap() = split_fmt(&opts.fmt);
                if start {
                    self.start(&ex);
                }
                return Ok(ex);
            }
        }
        let custom = dir.is_some();
        let base = dir.unwrap_or_else(|| self.default_dir.lock().unwrap().clone());
        let fixed = sanitize(&opts.filename);
        let name_fixed = !fixed.is_empty() && kind == 0;
        let name = match kind {
            // a video is named after its own address until the tool reports the title, never after a placeholder
            1 => {
                let n = name_from_url(&url);
                if n.is_empty() {
                    "Video".to_string()
                } else {
                    n
                }
            }
            3 => gallery_folder(&url),
            2 => torrent_name(&url),
            _ => if name_fixed { fixed } else { name_from_url(&url) },
        };
        let dir = if self.sort.load(Relaxed) && !custom {
            base.join(match kind {
                1 => "Videos",
                3 => "Galleries",
                2 => "Torrents",
                _ => category(&name),
            })
        } else {
            base
        };
        let opts_src = opts.src_file.clone();
        // saved before it exists anywhere else: a failed insert is an error the caller shows, never an
        // item running under the previous insert's id (its parts folder, its row and another download's
        // would be the same, and each save would overwrite the other)
        let id = {
            let db = self.db.lock().map_err(|_| anyhow::anyhow!("the database is unavailable"))?;
            let n = db.execute(
                "INSERT INTO downloads(url,dir,name,size,done,status,referer,media,queue,srcfile,vq,tmpdir,fmt) VALUES(?1,?2,?3,0,0,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![url, dir.to_string_lossy().to_string(), name, QUEUED as i64, opts.referer, kind as i64, self.cur_queue.load(Relaxed), opts.src_file, opts.vq.filter(|q| *q <= 4).map(|q| q as i64).unwrap_or(255), self.tmp_dir().to_string_lossy().to_string(), opts.fmt],
            )?;
            if n != 1 {
                bail!("the download could not be saved");
            }
            db.last_insert_rowid()
        };
        let it = Item::new(id, url, dir, name, 0, 0, if start { QUEUED } else { PAUSED }, opts.referer, opts.cookie, name_fixed, kind);
        *it.tmp_root.lock().unwrap() = self.tmp_dir();
        it.queue.store(self.cur_queue.load(Relaxed), Relaxed);
        *it.src_file.lock().unwrap() = opts_src;
        if kind == 1 && !opts.src.trim().is_empty() && opts.src != it.url {
            *it.src_fallback.lock().unwrap() = opts.src.clone();
        }
        it.vq.store(opts.vq.filter(|q| *q <= 4).unwrap_or(255), Relaxed);
        // the format picked in the window, on the item itself: the database row had it and the running download did not,
        // so a picked format only took effect after a restart
        if !opts.fmt.trim().is_empty() {
            *it.fmt.lock().unwrap() = split_fmt(&opts.fmt);
        }
        // the address came from the page's own request: nothing in the page names this file, so it is downloaded as it
        // is, with one retry on the next freshest address and, when it came with one, its audio track joined on.
        if opts.sniff || !opts.audio.trim().is_empty() || !opts.alt.trim().is_empty() {
            it.sniff.store(true, Relaxed);
            *it.audio.lock().unwrap() = opts.audio.clone();
            *it.alt.lock().unwrap() = opts.alt.clone();
        }
        self.items.lock().unwrap().push(it.clone());
        if start {
            self.start(&it);
        }
        Ok(it)
    }

    pub fn start(self: &Arc<Self>, it: &Arc<Item>) {
        // started by hand (or by a schedule): the attempts start again from the first one
        it.retry_n.store(0, Relaxed);
        *it.retry_at.lock().unwrap() = 0;
        self.start_inner(it);
    }

    /// The retry tick's own start: the count of attempts so far has to survive it.
    fn start_retry(self: &Arc<Self>, it: &Arc<Item>) {
        self.start_inner(it);
    }

    fn start_inner(self: &Arc<Self>, it: &Arc<Item>) {
        if it.torrent {
            dbg_log(&format!(
                "start: torrent id={} selection={:?} status_before={} previews_open={}",
                it.id,
                it.bt_sel.lock().unwrap().clone(),
                it.status(),
                self.previews.lock().unwrap().len()
            ));
        }
        it.status.store(QUEUED, Relaxed);
        *it.start_at.lock().unwrap() = 0; // started now, so a pending start time is done with
        let m = self.clone();
        let it = it.clone();
        self.rt.spawn(async move {
            // wait for a previous run of this item to finish winding down
            while it.running.swap(true, Relaxed) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if it.removed.load(Relaxed) {
                it.running.store(false, Relaxed);
                return;
            }
            it.ctl.store(RUN, Relaxed);
            it.note.lock().unwrap().clear(); // what the last run was doing says nothing about this one
            it.waiting.store(true, Relaxed);
            // wait for a free slot: the global cap, the queue's own limit, and priority order inside the queue
            // sleeps until a slot is freed, paused or re-prioritised (the 5 s timeout is only a safety net)
            while it.ctl.load(Relaxed) == RUN {
                let woke = m.wake.notified();
                if m.try_slot(&it) {
                    break;
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), woke).await;
            }
            it.waiting.store(false, Relaxed);
            let r = if it.ctl.load(Relaxed) != RUN {
                Err(anyhow::anyhow!("stopped"))
            } else if it.vq.load(Relaxed) == 4 && is_direct_media(&it.url) {
                m.run_audio_only(&it).await
            } else if it.vq.load(Relaxed) <= 3 && page_to_try(&it).is_some() {
                m.run_page_first(&it).await
            } else if it.sniff.load(Relaxed) {
                m.run_sniffed(&it).await
            } else if it.torrent {
                m.run_torrent(&it).await
            } else if it.gallery {
                m.run_gallery(&it).await
            } else if it.media {
                match m.run_media(&it).await {
                    Ok(()) => Ok(()),
                    // the tool could not read it: the address itself gets one more try before this reads as failed
                    Err(e) => {
                        if it.ctl.load(Relaxed) != RUN {
                            Err(e)
                        } else {
                            let link = it.link();
                            let is_page = !looks_like_file(&link);
                            m.video_then_file(&it, e.to_string(), is_page).await
                        }
                    }
                }
            } else {
                let mut r = m.run(&it).await;
                // the address turned out to be a page, not a file: the video tool tries it first, and if there is
                // nothing to play there the page itself is saved, which is exactly what happened before
                if let Err(e) = &r {
                    if is_page_err(e) && it.ctl.load(Relaxed) == RUN {
                        r = m.video_then_file(&it, ("No video on that page").to_string(), true).await;
                    }
                }
                // the server refused the link (expired token): look for a fresh one on the page it came from, then try again
                if let Err(e) = &r {
                    if is_expired_err(e) && it.ctl.load(Relaxed) == RUN {
                        it.expired.store(true, Relaxed);
                        if m.refresh_link(&it).await {
                            it.expired.store(false, Relaxed);
                            r = m.run(&it).await;
                        }
                    }
                }
                r
            };
            it.slot.store(false, Relaxed);
            // the run is over, whichever way it ended: the tool's progress sentence stops being true now
            it.note.lock().unwrap().clear();
            m.wake.notify_waiters();
            if let Err(e) = r {
                if it.ctl.load(Relaxed) == RUN {
                    *it.error.lock().unwrap() = err_text(&e);
                    let n = it.retry_n.load(Relaxed) as usize;
                    if is_transient_err(&e) && n < RETRY_WAITS.len() {
                        // a refusal that usually passes: wait, then try again by itself. It stays queued, so it is
                        // not in the Failed view and the row can say what is happening.
                        it.retry_n.store(n as u8 + 1, Relaxed);
                        *it.retry_at.lock().unwrap() = now_secs() as i64 + RETRY_WAITS[n];
                        it.status.store(QUEUED, Relaxed);
                    } else {
                        *it.retry_at.lock().unwrap() = 0;
                        it.status.store(FAILED, Relaxed);
                    }
                } else {
                    *it.retry_at.lock().unwrap() = 0;
                    it.status.store(PAUSED, Relaxed);
                }
            } else if it.status() == COMPLETED {
                it.retry_n.store(0, Relaxed);
                *it.retry_at.lock().unwrap() = 0;
                // finished: nothing is left to resume, so its temp folder goes (the parts were moved or deleted already)
                let _ = tokio::fs::remove_dir_all(m.item_tdir(&it)).await;
            }
            let _ = m.save(&it);
            it.running.store(false, Relaxed);
        });
    }

    /// The exact format picked for this download (empty id = the saved quality setting). Only meaningful before it
    /// starts: yt-dlp has to begin the file with the format it will finish with.
    pub fn set_fmt(self: &Arc<Self>, it: &Arc<Item>, id: &str, label: &str) {
        *it.fmt.lock().unwrap() = (id.to_string(), label.to_string());
        let _ = self.save(it);
    }

    fn set_link(&self, it: &Item, link: &str) {
        *it.link.lock().unwrap() = link.to_string();
        if let Ok(db) = self.db.lock() {
            let _ = db.execute("UPDATE downloads SET url=?1 WHERE id=?2", params![link, it.id]);
        }
    }

    /// Expired link: open the page the download came from and look for the same file name there.
    async fn refresh_link(&self, it: &Item) -> bool {
        if !it.referer.starts_with("http") {
            return false;
        }
        let old = it.link();
        let want = [name_from_url(&old).to_lowercase(), it.name().to_lowercase()];
        let fetch = async {
            let resp = ctx(self.client.get(&it.referer), it).send().await.ok()?;
            if !resp.status().is_success() || resp.content_length().unwrap_or(0) > (8 << 20) {
                return None;
            }
            let base = resp.url().clone();
            let body = resp.text().await.ok()?;
            Some(extract_links(&base, &body))
        };
        let Ok(Some(links)) = tokio::time::timeout(Duration::from_secs(20), fetch).await else { return false };
        match links.into_iter().find(|u| *u != old && want.contains(&name_from_url(u).to_lowercase())) {
            Some(u) => {
                self.set_link(it, &u);
                it.error.lock().unwrap().clear();
                true
            }
            None => false,
        }
    }

    pub fn pause(&self, it: &Arc<Item>) {
        it.ctl.store(PAUSE, Relaxed);
        // a pause cancels a pending automatic attempt: the user asked for it to stop
        *it.retry_at.lock().unwrap() = 0;
        it.retry_n.store(0, Relaxed);
        if matches!(it.status(), QUEUED | DOWNLOADING) {
            it.status.store(PAUSED, Relaxed);
        }
        self.wake.notify_waiters();
    }

    /// Remove from the list (a finished file on disk is kept); unfinished parts are deleted.
    pub fn remove(self: &Arc<Self>, id: i64) {
        self.remove_impl(id, false);
    }

    fn remove_impl(self: &Arc<Self>, id: i64, delete_files: bool) {
        let it = {
            let mut v = self.items.lock().unwrap();
            match v.iter().position(|x| x.id == id) {
                Some(p) => v.remove(p),
                None => return,
            }
        };
        it.removed.store(true, Relaxed);
        it.ctl.store(CANCEL, Relaxed);
        self.wake.notify_waiters();
        if let Ok(db) = self.db.lock() {
            let _ = db.execute("DELETE FROM downloads WHERE id=?1", params![id]);
        }
        let tdir = self.item_tdir(&it);
        let own_torrents = self.tools.parent().map(|p| p.join("torrents"));
        let own_meta = self.meta_dir();
        let dl_dir = self.default_dir.lock().unwrap().clone();
        self.rt.spawn(async move {
            // "Delete with files": the .torrent file goes first. It is not held open by anything, so it must not wait
            // for the torrent to stop (that can take a while) and it must still find ShadowStep's own copy of the info.
            if delete_files && it.torrent {
                rm_saved_torrent(&it, &own_meta.join(format!("{}.torrent", it.id)), &dl_dir).await;
            }
            // wait until the download really stopped: Windows won't delete files that are still open
            for _ in 0..3000 {
                if !it.running.load(Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            rm_any(&tdir).await;
            // a half-merged output (the app was closed while the parts were being joined) is never a finished file
            let nm = it.name();
            if !nm.contains(['/', '\\']) {
                if let Some(p) = safe_join(&it.dir, &nm) {
                    rm_any(&p.with_extension("shadowstep-tmp")).await;
                }
            }
            if it.torrent {
                rm_any(&bt_stage(&it)).await;
                // a torrent's data and the tool's .aria2 control file sit in the download folder, not in tmp: an
                // unfinished torrent that leaves the list must not leave them behind
                if !delete_files && it.status() != COMPLETED {
                    delete_partial_torrent(&it).await;
                }
            }
            // the .torrent copy ShadowStep made for itself is useless once the item is gone
            if it.torrent && !it.url.starts_with("magnet:") && !it.url.starts_with("http") {
                let f = PathBuf::from(&it.url);
                if f.parent().map(|p| Some(p.to_path_buf()) == own_torrents).unwrap_or(false) {
                    rm_any(&f).await;
                }
            }
            if it.torrent {
                rm_any(&own_meta.join(format!("{}.torrent", it.id))).await;
                rm_any(&own_meta.join(format!("{}.pre", it.id))).await;
            }
            if delete_files {
                delete_outputs(&it).await;
            }
        });
    }

    /// Add extra trackers to a torrent (the user's own list). Kept for the next start, and sent to the
    /// running job right away (the tool announces to them on its next tracker cycle).
    pub fn bt_add_trackers(self: &Arc<Self>, it: &Arc<Item>, csv: String) {
        let csv: String = csv
            .split(',')
            .map(|t| t.trim())
            .filter(|t| t.starts_with("http") || t.starts_with("udp"))
            .collect::<Vec<_>>()
            .join(",");
        if csv.is_empty() {
            return;
        }
        {
            let mut cur = it.bt_trackers.lock().unwrap();
            let have: std::collections::HashSet<String> = cur.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect();
            let add: Vec<&str> = csv.split(',').filter(|t| !have.contains(*t)).collect();
            if add.is_empty() {
                return;
            }
            *cur = if cur.is_empty() { add.join(",") } else { format!("{},{}", cur, add.join(",")) };
        }
        let _ = self.save(it);
        let gid = it.bt_gid.lock().unwrap().clone();
        if gid.is_empty() || !it.running.load(Relaxed) {
            return;
        }
        let m = self.clone();
        let it = it.clone();
        self.rt.spawn(async move {
            let cfg = m.aria_cfg.lock().await.clone();
            if let Some((port, secret)) = cfg {
                let cur = it.bt_trackers.lock().unwrap().clone();
                let merged = if cur.is_empty() { PUBLIC_TRACKERS.to_string() } else { format!("{},{}", PUBLIC_TRACKERS, cur) };
                let _ = m.rpc_call(port, &secret, "aria2.changeOption", vec![serde_json::json!(gid), serde_json::json!({ "bt-tracker": merged })]).await;
            }
        });
    }

    /// Write one download's row. The result is returned for callers that can act on it; most cannot, so
    /// a failure is also shown here, at most once a minute — the progress save runs every two seconds
    /// and a database that stays broken (full disk, read-only folder) must not toast forever. A row
    /// that is simply gone (the download was removed while it was finishing) updates nothing and is
    /// not an error.
    pub fn save(&self, it: &Item) -> Result<()> {
        // one lock, taken once: two `it.fmt.lock()` calls in a single expression would deadlock on the same mutex
        let fmt = {
            let f = it.fmt.lock().unwrap();
            join_fmt(&f.0, &f.1)
        };
        let r = (|| -> Result<()> {
            let db = self.db.lock().map_err(|_| anyhow::anyhow!("the database is unavailable"))?;
            db.execute(
                "UPDATE downloads SET name=?1,size=?2,done=?3,status=?4,queue=?5,prio=?6,trashed=?7,btname=?8,btsel=?9,limkb=?10,tmpdir=?11,startat=?12,stopat=?13,bttrack=?14,doneat=?16,fmt=?17,error=?18 WHERE id=?15",
                params![it.name(), it.size.load(Relaxed) as i64, it.done.load(Relaxed) as i64, it.status() as i64, it.queue.load(Relaxed), it.prio.load(Relaxed) as i64, it.trashed.load(Relaxed) as i64, it.bt_known.load(Relaxed) as i64, it.bt_sel.lock().unwrap().clone(), it.limit_kb.load(Relaxed) as i64, it.tmp_root.lock().unwrap().to_string_lossy().to_string(), *it.start_at.lock().unwrap(), *it.stop_at.lock().unwrap(), it.bt_trackers.lock().unwrap().clone(), it.id, *it.done_at.lock().unwrap(), fmt, it.error()],
            )?;
            Ok(())
        })();
        if let Err(e) = &r {
            let now = now_secs();
            if now.saturating_sub(self.db_err_at.load(Relaxed)) >= 60 {
                self.db_err_at.store(now, Relaxed);
                if let Ok(mut t) = self.toast.lock() {
                    *t = format!("Could not save download progress: {}", err_text(e));
                }
            }
        }
        r
    }

    async fn probe(&self, it: &Item) -> Result<Probe> {
        let r = ctx(self.client.get(it.link()), it).header(header::RANGE, "bytes=0-0").send().await?;
        let st = r.status();
        // what the server says it is sending: a page here means the address is not a file (see run)
        let ctype = r.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let fname = r
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_cd);
        // the server's own "last changed" time: the finished file gets it as its modified date (like IDM),
        // and the raw value is also kept as a resume validator (see PartMeta)
        let last_modified = r
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let mtime = last_modified.as_deref().and_then(parse_http_date);
        let etag = r
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        if st == StatusCode::PARTIAL_CONTENT {
            // the one byte asked for must be byte 0 of the file it claims: a 206 for some other piece
            // would give a size (and validators) for a file the parts do not belong to
            let cr = check_content_range(r.headers(), 0, None)?;
            // a total of "*" means the server will not say how big the file is: no size, no ranges,
            // the stream is taken as it comes, exactly as before
            let total = cr.total.unwrap_or(0);
            return Ok(Probe { total, ranged: total > 0, fname, mtime, ctype, etag, last_modified });
        }
        if !st.is_success() {
            bail!("HTTP {}", st.as_u16());
        }
        Ok(Probe { total: r.content_length().unwrap_or(0), ranged: false, fname, mtime, ctype, etag, last_modified })
    }

    async fn run(&self, it: &Arc<Item>) -> Result<()> {
        if it.ctl.load(Relaxed) != RUN {
            it.status.store(PAUSED, Relaxed);
            return Ok(());
        }
        it.status.store(DOWNLOADING, Relaxed);
        // running again: the old finish time no longer describes this transfer
        *it.done_at.lock().unwrap() = 0;
        it.error.lock().unwrap().clear();
        it.note.lock().unwrap().clear();

        // the size request is the first thing to touch the host, and it used to have no second chance at all: a blip
        // there lost the download before it started. It now gets the same few tries as a block, then says why.
        let mut probe_try = 0u32;
        let Probe { total, ranged, fname, mtime, ctype, etag, last_modified } = loop {
            probe_try += 1;
            match tokio::time::timeout(Duration::from_secs(30), self.probe(it)).await {
                Ok(Ok(v)) => break v,
                Ok(Err(e)) => {
                    if !is_transient_err(&e) || probe_try >= PROBE_TRIES {
                        return Err(e);
                    }
                }
                Err(_) => {
                    if probe_try >= PROBE_TRIES {
                        return Err(anyhow::anyhow!("the server did not answer"));
                    }
                }
            }
            // a pause or a stop during the wait ends it here, without a retry
            if it.ctl.load(Relaxed) != RUN {
                it.status.store(PAUSED, Relaxed);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500 * (1 << (probe_try - 1)))).await;
        };
        // The address has no file extension and the server answered with a page: that is a video page, not a file.
        // The video tool gets one go at it (see video_then_page); a link that returns a real file type never
        // reaches this point, so ordinary downloads are untouched.
        if it.page_media.load(Relaxed) == 0 && it.done.load(Relaxed) == 0 {
            let page = {
                let link = it.link.lock().unwrap();
                looks_like_page(&link, &ctype, fname.is_some())
            };
            // a video is never an HTML body: on a video request an HTML reply is a page whatever the address looks
            // like (a /watch/episode-36.html address is a page, not a file), so it is never saved as the video
            let html = it.media && is_html_type(&ctype);
            // a tiny HTML reply is an error or consent page ("URL signature expired" and friends): handing that to
            // the video tool only dresses a refusal up as a success, so it is downloaded as the file it is
            let tiny = total > 0 && total < PAGE_MIN_BYTES;
            if (page || html) && (!tiny || it.media) {
                it.page_media.store(1, Relaxed);
                *it.note.lock().unwrap() = ("Looking for a video").to_string();
                it.size.store(0, Relaxed);
                return Err(anyhow::anyhow!("{}", PAGE_ERR));
            }
        }
        if it.ctl.load(Relaxed) != RUN {
            it.status.store(PAUSED, Relaxed);
            return Ok(());
        }
        if let (Some(n), false) = (fname, it.name_fixed) {
            let n = sanitize(&n);
            if !n.is_empty() {
                *it.name.lock().unwrap() = n;
            }
        }
        it.size.store(total, Relaxed);

        let tdir = self.item_tdir(it);
        // The block size is remembered next to the parts, so pausing, changing the connections in Settings and
        // resuming (or restarting the app) still lines the parts up. A different file size = the file changed:
        // start over. So is the same size with a different ETag or Last-Modified: without that, a file
        // replaced on the server at the same size would be assembled out of old and new parts. An old meta
        // file carries no validators and a server may send none; either way nothing contradicts the parts,
        // so resume is kept exactly as it was before validators were remembered.
        let meta = tdir.join("meta");
        let saved: Option<PartMeta> = match tokio::fs::read_to_string(&meta).await {
            Ok(t) => match parse_part_meta(&t) {
                // the block size must also be one this program could have written (see below): a meta
                // claiming a 1-byte block for a big file would cut it into millions of parts
                Some(m)
                    if m.total == total
                        && (total <= MIN_BLOCK || (MIN_BLOCK..=MAX_BLOCK).contains(&m.block))
                        && validators_match(&m, etag.as_deref(), last_modified.as_deref()) =>
                {
                    Some(m)
                }
                _ => {
                    let _ = tokio::fs::remove_dir_all(&tdir).await; // other file: the old parts are useless
                    None
                }
            },
            Err(_) => None,
        };
        let saved_bs: Option<u64> = saved.as_ref().map(|m| m.block);
        // the validators written back: this probe's, or the saved ones when this answer carried none, so
        // one answer without them does not strip the protection from the next resume. When the parts were
        // thrown away the saved ones describe the old file and are not carried over.
        let keep_etag = etag.clone().or_else(|| saved.as_ref().and_then(|m| m.etag.clone()));
        let keep_last_modified = last_modified.clone().or_else(|| saved.as_ref().and_then(|m| m.last_modified.clone()));
        let mut block_size = total.max(1);
        let blocks: Vec<(u64, u64)> = if ranged && total > MIN_BLOCK {
            let conns = self.conns.load(Relaxed).clamp(1, 24);
            let bs = saved_bs.unwrap_or_else(|| (total / (conns as u64 * 8)).clamp(MIN_BLOCK, MAX_BLOCK));
            block_size = bs;
            (0..total.div_ceil(bs)).map(|i| (i * bs, ((i + 1) * bs).min(total) - 1)).collect()
        } else {
            vec![(0, total.saturating_sub(1))]
        };

        if !ranged {
            let _ = tokio::fs::remove_dir_all(&tdir).await; // can't resume a stream
        }
        tokio::fs::create_dir_all(&tdir).await?;
        if ranged {
            // written atomically like the settings: a meta torn by a kill would read as another file
            // and throw every part away on the next resume
            let m = PartMeta { total, block: block_size, etag: keep_etag, last_modified: keep_last_modified };
            let _ = write_file_atomic(&meta, format_part_meta(&m).as_bytes());
        }

        let mut have_total = 0u64;
        if ranged {
            for (i, (s, e)) in blocks.iter().enumerate() {
                let l = tokio::fs::metadata(tdir.join(format!("{i}.part"))).await.map(|m| m.len()).unwrap_or(0);
                have_total += l.min(e - s + 1);
            }
        }
        it.done.store(have_total, Relaxed);

        let abort = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicUsize::new(0));
        let blocks = Arc::new(blocks);
        let n = if blocks.len() == 1 { 1 } else { self.conns.load(Relaxed).clamp(1, 24).min(blocks.len()) };
        let slots = Arc::new(AtomicUsize::new(0));
        let active_guard = ActiveGuard::new();
        let mut handles = Vec::new();
        for _ in 0..n {
            handles.push(tokio::spawn(worker(
                self.client.clone(),
                it.clone(),
                blocks.clone(),
                next.clone(),
                tdir.clone(),
                ranged,
                total,
                abort.clone(),
                slots.clone(),
                n,
            )));
        }
        let mut first_err: Option<anyhow::Error> = None;
        for h in handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    first_err.get_or_insert(e);
                }
                Err(e) => {
                    first_err.get_or_insert(e.into());
                }
            }
        }
        drop(active_guard); // done fetching: the others get this download's share
        if let Some(e) = first_err {
            return Err(e);
        }
        if it.ctl.load(Relaxed) != RUN {
            it.status.store(PAUSED, Relaxed);
            return Ok(());
        }
        if ranged {
            for (i, (s, e)) in blocks.iter().enumerate() {
                let l = tokio::fs::metadata(tdir.join(format!("{i}.part"))).await.map(|m| m.len()).unwrap_or(0);
                if l < e - s + 1 {
                    bail!("part {i} is incomplete");
                }
            }
        }

        // merge: one file at a time so a hard disk isn't hammered by two merges together
        it.status.store(ASSEMBLING, Relaxed);
        let parts: Vec<(PathBuf, u64)> = (0..blocks.len())
            .map(|i| (tdir.join(format!("{i}.part")), if ranged { blocks[i].1 - blocks[i].0 + 1 } else { u64::MAX }))
            .collect();
        let final_path;
        {
            let _g = asm_lock().lock().await;
            tokio::fs::create_dir_all(&it.dir).await?;
            final_path = unique_path(&it.dir, &it.name());
            let fp = final_path.clone();
            tokio::task::spawn_blocking(move || assemble(parts, &fp)).await??;
        }
        if let Some(n) = final_path.file_name() {
            *it.name.lock().unwrap() = n.to_string_lossy().into_owned();
        }
        if let Some(t) = mtime {
            if let Ok(f) = fs::OpenOptions::new().write(true).open(&final_path) {
                let _ = f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(t));
            }
        }
        let sz = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        if total > 0 && sz != total {
            // a stream that ended early (or a merge that came up short) is not a finished file, however
            // cleanly it ended: say so, and keep what landed where it is for inspection
            it.size.store(total, Relaxed);
            it.done.store(sz, Relaxed);
            bail!("the download came up short ({} of {} bytes)", sz, total);
        }
        it.size.store(sz, Relaxed);
        it.done.store(sz, Relaxed);
        if !it.hold_done.load(Relaxed) {
            it.mark_completed(); // a track of a sniffed pair holds this until the merge is done
        }
        let _ = tokio::fs::remove_dir_all(&tdir).await;
        Ok(())
    }
}

/// HTTP date ("Sun, 06 Nov 1994 08:49:37 GMT") -> seconds since 1970. Anything else = None.
fn parse_http_date(s: &str) -> Option<u64> {
    let p: Vec<&str> = s.trim().split([' ', ':', ',']).filter(|x| !x.is_empty()).collect();
    if p.len() < 7 {
        return None;
    }
    let day: i64 = p[1].parse().ok()?;
    let mon = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| m.eq_ignore_ascii_case(p[2]))? as i64 + 1;
    let year: i64 = p[3].parse().ok()?;
    let (h, mi, se): (i64, i64, i64) = (p[4].parse().ok()?, p[5].parse().ok()?, p[6].parse().ok()?);
    if !(1..=31).contains(&day) || year < 1970 || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let y = if mon <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mon + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let t = (era * 146097 + doe - 719468) * 86400 + h * 3600 + mi * 60 + se;
    if t < 0 { None } else { Some(t as u64) }
}

/// The server refused the link itself (not a network problem): it probably expired.
/// A link's playback offset (`t=`, `start=`, `end=`, and a `#t=` fragment) means nothing to a download: the tool is
/// given the same address the video has without it. YouTube links carry one whenever a video is shared from a
/// moment, and that is the only difference between an address that works and one that does not.
fn without_play_offset(u: &str) -> String {
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return u.to_string();
    }
    let (base, hash) = match u.split_once('#') {
        Some((b, h)) => (b, Some(h)),
        None => (u, None),
    };
    let (path, query) = match base.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (base, None),
    };
    let kept: Vec<&str> = match query {
        Some(q) => q
            .split('&')
            .filter(|kv| !kv.is_empty())
            .filter(|kv| {
                let k = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
                !matches!(k.as_str(), "t" | "start" | "end")
            })
            .collect(),
        None => Vec::new(),
    };
    let mut out = path.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(h) = hash {
        if !h.is_empty() && !h.to_ascii_lowercase().starts_with("t=") {
            out.push('#');
            out.push_str(h);
        }
    }
    out
}

/// The stored "id|label" of a picked video format (empty = the saved quality setting). A format selector never
/// contains a pipe, so the first one splits the two.
fn split_fmt(s: &str) -> (String, String) {
    match s.split_once('|') {
        Some((id, label)) => (id.to_string(), label.to_string()),
        None => (s.trim().to_string(), String::new()),
    }
}

fn join_fmt(id: &str, label: &str) -> String {
    if id.is_empty() {
        String::new()
    } else {
        format!("{id}|{label}")
    }
}

/// A size the way a person reads it, for the quality list.
fn size_text(n: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", v as u64, units[i])
    } else {
        format!("{:.1} {}", v, units[i])
    }
}

/// The quality list for a page, built from what the video tool says the site really offers: one entry per
/// resolution it can actually give, then "Audio only", which is always there. The first entry is the saved
/// quality setting, so a user who never opens the list gets exactly what they get today.
fn fmt_choices(j: &serde_json::Value) -> Vec<FmtChoice> {
    let mut out = vec![FmtChoice { id: String::new(), label: ("From Settings").to_string(), height: 0 }];
    let mut best: std::collections::BTreeMap<u32, (f64, String, String, u64)> = std::collections::BTreeMap::new();
    if let Some(list) = j.get("formats").and_then(|f| f.as_array()) {
        for f in list {
            let vcodec = f.get("vcodec").and_then(|v| v.as_str()).unwrap_or("none");
            let height = f.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let id = f.get("format_id").and_then(|v| v.as_str()).unwrap_or("");
            if vcodec == "none" || height == 0 || id.is_empty() {
                continue; // no picture: the "Audio only" entry covers it
            }
            let acodec = f.get("acodec").and_then(|v| v.as_str()).unwrap_or("none");
            let ext = f.get("ext").and_then(|v| v.as_str()).unwrap_or("");
            let tbr = f.get("tbr").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let size = f
                .get("filesize")
                .and_then(|v| v.as_u64())
                .or_else(|| f.get("filesize_approx").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            // a picture-only stream needs the best sound next to it; a stream that already has sound is taken as it is
            let sel = if acodec == "none" { format!("{id}+ba[ext=m4a]/{id}+ba/{id}") } else { id.to_string() };
            // prefer a stream that already carries sound, then the higher bitrate
            let score = tbr + if acodec != "none" { 1_000_000.0 } else { 0.0 };
            let e = best.entry(height).or_insert((f64::MIN, String::new(), String::new(), 0));
            if score > e.0 {
                *e = (score, sel, ext.to_string(), size);
            }
        }
    }
    for (h, (_, sel, ext, size)) in best.iter().rev().take(8) {
        let mut label = format!("{h}p");
        if !ext.is_empty() {
            label.push_str(&format!(" \u{00b7} {ext}"));
        }
        if *size > 0 {
            label.push_str(&format!(" \u{00b7} {}", size_text(*size as f64)));
        }
        out.push(FmtChoice { id: sel.clone(), label, height: *h });
    }
    // audio only always has a place, even when the site offers nothing else worth showing
    out.push(FmtChoice { id: ("audio").to_string(), label: ("Audio only (m4a)").to_string(), height: 0 });
    out
}

/// Not a failure: the address answered with a page, so the video tool gets a turn before the page is saved.
const PAGE_ERR: &str = "shadowstep: the link answered with a page, not a file";

/// yt-dlp reads cookies from a jar, not from a header, and the site's own cookies came with the request. They are
/// written to a file in ShadowStep's own subfolder of the temp folder (`dir` is the temp root) for the length of
/// one run and removed the moment the tool exits; they are never written anywhere the user keeps files, never
/// shown and never logged. The subfolder is what lets sweep_jars tell a leftover jar from the user's own file.
fn cookie_file(dir: &Path, url: &str, header: &str) -> Option<PathBuf> {
    if header.trim().is_empty() {
        return None;
    }
    let host = url.split("//").nth(1)?.split(['/', '?', '#']).next()?.split(':').next()?.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let mut body = String::from("# Netscape HTTP Cookie File\n");
    let mut n = 0;
    for part in header.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() {
            continue;
        }
        body.push_str(&format!("{host}\tFALSE\t/\tFALSE\t0\t{k}\t{v}\n"));
        n += 1;
    }
    if n == 0 {
        return None;
    }
    let dir = owned_tmp(dir);
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let p = dir.join(format!("cookies-{stamp}.txt"));
    std::fs::write(&p, body).ok()?;
    #[cfg(unix)]
    {
        // on Windows the file inherits the user's own profile ACLs; elsewhere the mode is set explicitly
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Some(p)
}

/// A cookie jar must never outlive the run that asked for it: this is called on every way out, including the failure
/// and timeout paths, and anything a crash leaves behind is swept at the next start.
async fn drop_jar(p: &Option<PathBuf>) {
    if let Some(p) = p {
        let _ = tokio::fs::remove_file(p).await;
    }
}

/// Remove every cookie jar a previous run left behind (a crash or a kill cannot delete its own): called once at start
/// and again before each new jar is written. Only ShadowStep's own subfolder of the temp root is swept, and only
/// the exact `cookies-<digits>.txt` shape cookie_file writes: a jar an older version left directly in the temp
/// root is indistinguishable from the user's own file of that name, so it is left alone rather than guessed at.
fn sweep_jars(root: &Path) {
    let Ok(rd) = fs::read_dir(owned_tmp(root)) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let stamp = name.strip_prefix("cookies-").and_then(|n| n.strip_suffix(".txt"));
        if p.is_file() && stamp.map(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) {
            let _ = fs::remove_file(&p);
        }
    }
}

/// What the user reads when the tool cannot read a site. The tool's own words go to the log, never to a window.
fn tool_short(raw: &str) -> String {
    let r = raw.to_ascii_lowercase();
    let has = |needle: &str| r.contains(needle);
    if has("authentication is required") || has("--cookies") || has("sign in") || has("logged in") || has("login") {
        return "This site needs a sign-in to read it".to_string();
    }
    if has("unsupported url") {
        return "This site is not one the video tool can read".to_string();
    }
    if has("private") {
        return "That video is private".to_string();
    }
    if has("unavailable") || has("removed") || has("no longer available") {
        return "That video is not available".to_string();
    }
    if has("http error 404") || has("not found") {
        return "The page is gone (404)".to_string();
    }
    if has("http error 403") || has("forbidden") {
        return "The site refused the request (403)".to_string();
    }
    if has("timed out") || has("timeout") {
        return "The site did not answer in time".to_string();
    }
    if has("geo") && has("countr") {
        return "That video is not available here".to_string();
    }
    "The video tool could not read this page".to_string()
}

/// A sniffed address that lands less than this is a byte range out of the middle of a stream, not a video.
const SNIFF_MIN_BYTES: u64 = 32 * 1024;

/// The video of a sniffed pair landed and its audio track did not: a silent file must never read as a success.
const AUDIO_FAILED: &str = "the video downloaded but its audio track did not, so the file would have been silent";

fn is_page_err(e: &anyhow::Error) -> bool {
    e.to_string() == PAGE_ERR
}

/// A link that is not a file at all: no file extension in the address, and the server answered with a page.
fn looks_like_page(url: &str, ctype: &str, server_named: bool) -> bool {
    if server_named || looks_like_file(url) {
        return false; // the server named a file, or the address ends in one: it is a download, not a page
    }
    is_html_type(ctype)
}

/// The reply is a web page, whatever the address or the server calls it.
fn is_html_type(ctype: &str) -> bool {
    let ct = ctype.trim().to_ascii_lowercase();
    ct.starts_with("text/html") || ct.starts_with("application/xhtml")
}

/// The name the page is saved under when there is no video on it: the address's own name, marked .html so the
/// disk says what the file is.
fn page_file_name(url: &str) -> String {
    let n = name_from_url(url);
    let has_ext = n
        .rsplit_once('.')
        .map(|(_, e)| !e.is_empty() && e.chars().count() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or(false);
    if n.is_empty() {
        "page.html".to_string()
    } else if has_ext {
        n
    } else {
        format!("{n}.html")
    }
}

fn is_expired_err(e: &anyhow::Error) -> bool {
    matches!(e.to_string().as_str(), "HTTP 401" | "HTTP 403" | "HTTP 404" | "HTTP 410")
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Decode a line of a helper tool's output. yt-dlp / gallery-dl write the Windows ANSI code page (cp1252,
/// cp1256, ...) when their output is a pipe, and PYTHONIOENCODING does not change that in the frozen .exe builds:
/// a title with a curly apostrophe arrived as 0x92 and became U+FFFD. So: valid UTF-8 wins, anything else is
/// decoded with the machine's ANSI code page (MultiByteToWideChar, CP_ACP).
fn decode_helper_bytes(b: &[u8]) -> String {
    if let Ok(t) = std::str::from_utf8(b) {
        return t.to_string();
    }
    #[cfg(windows)]
    {
        if let Some(t) = ansi_to_string(b) {
            return t;
        }
    }
    // last resort: latin-1 never fails
    b.iter().map(|&c| c as char).collect()
}

#[cfg(windows)]
fn ansi_to_string(b: &[u8]) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(cp: u32, flags: u32, s: *const u8, cb: i32, out: *mut u16, cch: i32) -> i32;
    }
    const CP_ACP: u32 = 0;
    if b.is_empty() {
        return Some(String::new());
    }
    unsafe {
        let n = MultiByteToWideChar(CP_ACP, 0, b.as_ptr(), b.len() as i32, std::ptr::null_mut(), 0);
        if n <= 0 {
            return None;
        }
        let mut w = vec![0u16; n as usize];
        let m = MultiByteToWideChar(CP_ACP, 0, b.as_ptr(), b.len() as i32, w.as_mut_ptr(), n);
        if m <= 0 {
            return None;
        }
        w.truncate(m as usize);
        Some(String::from_utf16_lossy(&w))
    }
}

/// Read one line of a helper tool's output without ever failing on bad bytes.
/// yt-dlp and gallery-dl are Python programs: on Windows they write their output in the console code page
/// (cp1252 / cp1256 / ...), not UTF-8, so a title with any non-ASCII character made `lines()` fail the whole
/// download with "invalid utf-8 sequence of 1 bytes from index N". Bytes are kept across calls, so a timeout
/// that interrupts a read never loses a half-read line.
async fn next_line_lossy<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> std::io::Result<Option<String>> {
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(decode_helper_bytes(&line)));
        }
        let n = r.read_until(b'\n', buf).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            let line = std::mem::take(buf);
            return Ok(Some(decode_helper_bytes(&line)));
        }
    }
}

/// Debug log: only active when a file named debug.txt exists next to the exe. Lines go to shadowstep-debug.log there.
fn dbg_dir() -> Option<PathBuf> {
    let d = std::env::current_exe().ok()?.parent()?.to_path_buf();
    if d.join("debug.txt").exists() {
        Some(d)
    } else {
        None
    }
}

fn dbg_on() -> bool {
    dbg_dir().is_some()
}

pub fn dbg_log(msg: &str) {
    let Some(d) = dbg_dir() else { return };
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|x| x.as_millis()).unwrap_or(0);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(d.join("shadowstep-debug.log")) {
        let _ = writeln!(f, "[{}] {}", ms, msg);
    }
}

fn dbg_short(s: &str) -> String {
    s.chars().take(90).collect()
}

/// "HH:MM" -> minute of the day; empty or wrong text = -1 (off).
pub fn parse_hhmm(t: &str) -> i32 {
    let mut s = t.trim().to_lowercase();
    if s.is_empty() {
        return -1;
    }
    // "9:30 PM" / "9:30pm" / "9:30 p.m." / "9 pm": the letters decide morning or evening
    let mut pm: Option<bool> = None;
    for (suf, is_pm) in [("p.m.", true), ("a.m.", false), ("pm", true), ("am", false), ("p", true), ("a", false)] {
        if let Some(rest) = s.strip_suffix(suf) {
            let rest = rest.trim_end().to_string();
            if !rest.is_empty() {
                pm = Some(is_pm);
                s = rest;
                break;
            }
        }
    }
    let s = s.trim_end_matches('.').trim().to_string();
    let (h, m) = match s.split_once(':') {
        Some((h, m)) => (h.trim().parse::<i32>(), m.trim().parse::<i32>()),
        None => (s.parse::<i32>(), Ok(0)),
    };
    let (h, m) = match (h, m) {
        (Ok(h), Ok(m)) => (h, m),
        _ => return -1,
    };
    if !(0..60).contains(&m) {
        return -1;
    }
    match pm {
        // 12-hour: 12 AM = 00:00, 12 PM = 12:00
        Some(is_pm) => {
            if !(1..=12).contains(&h) {
                return -1;
            }
            let h24 = if is_pm { if h == 12 { 12 } else { h + 12 } } else if h == 12 { 0 } else { h };
            h24 * 60 + m
        }
        None => {
            if !(0..24).contains(&h) {
                return -1;
            }
            h * 60 + m
        }
    }
}

/// Epoch seconds of the next time the clock shows `min` (a minute of the day). A minute that already went by today
/// means tomorrow; the minute it is now means now.
pub fn epoch_at(min: i32) -> i64 {
    let now = now_secs() as i64;
    let d = (min - local_minute()).rem_euclid(1440) as i64;
    if d == 0 {
        now
    } else {
        now - now % 60 + d * 60
    }
}

/// An epoch time as the local clock reads it, 12-hour: "9:30 PM". The local offset is taken from
/// the clock itself, so the minute shown is exactly the minute that was set (no rounding through "minutes from now").
/// The day and the time a download finished, as the list's Completed column shows it: "07 Dec 2:24 PM".
/// The time half is clock_text, so it reads exactly like a scheduled start or stop does.
pub fn done_text(epoch: i64) -> String {
    if epoch <= 0 {
        return String::new();
    }
    let now = now_secs() as i64;
    let local_secs = (local_minute() as i64) * 60 + (now % 60) as i64;
    let offset = local_secs - (now % 86400) as i64;
    let (_, mo, d) = civil_from_days((epoch + offset).div_euclid(86400));
    let mon_en = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = mon_en[(mo - 1) as usize];
    format!("{:02} {} {}", d, m, clock_text(epoch))
}

/// Days since 1970-01-01 to (year, month, day), Howard Hinnant's civil_from_days.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as i64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn clock_text(epoch: i64) -> String {
    let now = now_secs();
    let local_secs = (local_minute() as i64) * 60 + (now % 60) as i64; // seconds since local midnight
    let offset = local_secs - (now % 86400) as i64; // local offset in seconds
    let t = (epoch + offset).rem_euclid(86400);
    let (h, m) = (t / 3600, (t % 3600) / 60);
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    let sfx = if h < 12 { "AM" } else { "PM" };
    format!("{}:{:02} {}", h12, m, sfx)
}

#[cfg(windows)]
fn local_minute() -> i32 {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        dow: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }
    extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }
    let mut st = SystemTime { year: 0, month: 0, dow: 0, day: 0, hour: 0, minute: 0, second: 0, ms: 0 };
    unsafe { GetLocalTime(&mut st) };
    st.hour as i32 * 60 + st.minute as i32
}

#[cfg(not(windows))]
fn local_minute() -> i32 {
    ((now_secs() / 60) % 1440) as i32
}

/// Mark a file as sparse (NTFS): gaps in it take no disk space and are never written. Ignored where it is not supported.
#[cfg(windows)]
fn make_sparse(f: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    extern "system" {
        fn DeviceIoControl(
            h: *mut core::ffi::c_void,
            code: u32,
            inb: *mut core::ffi::c_void,
            inlen: u32,
            outb: *mut core::ffi::c_void,
            outlen: u32,
            ret: *mut u32,
            ov: *mut core::ffi::c_void,
        ) -> i32;
    }
    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(f.as_raw_handle() as *mut core::ffi::c_void, 0x0009_00C4, std::ptr::null_mut(), 0, std::ptr::null_mut(), 0, &mut ret, std::ptr::null_mut());
    }
}

#[cfg(not(windows))]
fn make_sparse(_f: &std::fs::File) {}

/// Hidden work folder of a torrent with a partial file choice (next to the download, so the final move is instant).
fn bt_stage(it: &Item) -> PathBuf {
    it.dir.join(format!(".shadowstep-bt-{}", it.id))
}

/// Delete a file or folder; retries because antivirus / the just-stopped download may still hold it for a moment.
async fn rm_any(p: &Path) {
    for _ in 0..25 {
        let r = if p.is_dir() { tokio::fs::remove_dir_all(p).await } else { tokio::fs::remove_file(p).await };
        match r {
            Ok(_) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
        }
    }
}

/// "Delete with files" also removes the .torrent file of this torrent: the file the user picked / dropped, and any
/// copy of it lying next to the download or in the download folder (a copy is recognised by its content: same
/// torrent name and same file sizes, so no other .torrent is ever touched).
async fn rm_saved_torrent(it: &Item, meta: &Path, dl_dir: &Path) {
    let data: Option<Vec<u8>> = match tokio::fs::read(meta).await {
        Ok(d) => Some(d),
        Err(_) if it.url.starts_with("magnet:") || it.url.starts_with("http") => None,
        Err(_) => tokio::fs::read(&it.url).await.ok(),
    };
    let ident: Option<(String, Vec<u64>)> = data.as_deref().and_then(torrent_files).map(|(n, f)| (n, f.iter().map(|x| x.size).collect()));
    // the file that was picked or dropped into ShadowStep
    let src = it.src_file.lock().unwrap().clone();
    if src.to_ascii_lowercase().ends_with(".torrent") {
        rm_any(Path::new(&src)).await;
    }
    // copies next to the download / in the download folder / in the folder above them (where a browser saves)
    let mut dirs: Vec<PathBuf> = vec![it.dir.clone(), dl_dir.to_path_buf()];
    if let Some(p) = it.dir.parent() {
        dirs.push(p.to_path_buf());
    }
    if let Some(p) = dl_dir.parent() {
        dirs.push(p.to_path_buf());
    }
    // where a browser saves a .torrent by default (a copy is only removed when its content matches this torrent)
    if let Some(h) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        dirs.push(PathBuf::from(h).join("Downloads"));
    }
    dirs.sort();
    dirs.dedup();
    for d in dirs {
        let Ok(mut rd) = tokio::fs::read_dir(&d).await else { continue };
        let mut seen = 0u32;
        while let Ok(Some(e)) = rd.next_entry().await {
            seen += 1;
            if seen > 3000 {
                break;
            }
            let n = e.file_name().to_string_lossy().into_owned();
            if !n.to_ascii_lowercase().ends_with(".torrent") {
                continue;
            }
            let Ok(md) = e.metadata().await else { continue };
            if !md.is_file() || md.len() > (16 << 20) {
                continue;
            }
            let same = match &ident {
                Some((name, sizes)) => match tokio::fs::read(e.path()).await {
                    Ok(b) => torrent_files(&b).map(|(n2, f2)| n2 == *name && f2.iter().map(|x| x.size).collect::<Vec<u64>>() == *sizes).unwrap_or(false),
                    Err(_) => false,
                },
                // no copy of the torrent info to compare with: only a file named exactly like the torrent, next to its data
                None => d == it.dir && it.bt_known.load(Relaxed) && n.eq_ignore_ascii_case(&format!("{}.torrent", it.name())),
            };
            if same {
                rm_any(&e.path()).await;
            }
        }
    }
}

/// A torrent's data in the download folder plus the torrent tool's .aria2 control file (only when the name is the
/// torrent's own: a guessed name could hit an unrelated file).
async fn delete_partial_torrent(it: &Item) {
    let name = it.name();
    // the name is the torrent's own, chosen by whoever made it: it must be one plain component inside the
    // download folder, never a path out of it, or "delete" would delete whatever the torrent pointed at
    if !it.bt_known.load(Relaxed) || name.contains(['/', '\\']) {
        return;
    }
    let Some(p) = safe_join(&it.dir, &name) else { return };
    rm_any(&p).await;
    let mut ctl = p.into_os_string();
    ctl.push(".aria2");
    rm_any(Path::new(&ctl)).await;
}

/// "Delete with files": everything the download put in its folder (the temp parts are removed by the caller).
async fn delete_outputs(it: &Item) {
    let name = it.name();
    // every name here came from outside (the torrent, the link, the server): one plain component inside the
    // download folder or nothing is deleted at all
    let inside = |n: &str| if n.contains(['/', '\\']) { None } else { safe_join(&it.dir, n) };
    if it.gallery {
        // the gallery's own folder (named from the link, so it is found even while the list shows "(12 files)")
        let f = gallery_folder(&it.url);
        if let Some(p) = inside(&f) {
            rm_any(&p).await;
        }
        return;
    }
    if it.torrent {
        // only when the name is the real one from the torrent (a guessed name could hit an unrelated folder)
        delete_partial_torrent(it).await;
        // a .torrent link that aria2 saved next to the data
        if it.url.starts_with("http") {
            let n = name_from_url(&it.url);
            if n.to_ascii_lowercase().ends_with(".torrent") {
                if let Some(p) = inside(&n) {
                    rm_any(&p).await;
                }
            }
        }
    } else if it.status() == COMPLETED {
        if let Some(p) = inside(&name) {
            rm_any(&p).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Fair sharing: every running download gets the same number of connections, so the speed is split
// between them instead of one download (with more connections) taking almost everything.
// ---------------------------------------------------------------------------
static ACTIVE_HTTP: AtomicUsize = AtomicUsize::new(0); // downloads that are fetching right now
static BT_PEERS: AtomicUsize = AtomicUsize::new(150);

/// Well-known public trackers, added to PUBLIC torrents only (more places to find peers / seeds).
const PUBLIC_TRACKERS: &str = "udp://tracker.opentrackr.org:1337/announce,udp://open.tracker.cl:1337/announce,udp://tracker.torrent.eu.org:451/announce,udp://open.stealth.si:80/announce,udp://exodus.desync.com:6969/announce,udp://explodie.org:6969/announce,udp://tracker.dler.org:6969/announce,udp://opentracker.i2p.rocks:6969/announce,udp://tracker.tiny-vps.com:6969/announce,udp://p4p.arenabg.com:1337/announce,udp://tracker.theoks.net:6969/announce,udp://open.demonii.com:1337/announce";

struct ActiveGuard;
impl ActiveGuard {
    fn new() -> Self {
        ACTIVE_HTTP.fetch_add(1, Relaxed);
        ActiveGuard
    }
}
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE_HTTP.fetch_sub(1, Relaxed);
    }
}

/// Connections one download may use right now: its own limit divided by the number of running downloads.
fn fair_conns(base: usize) -> usize {
    let a = ACTIVE_HTTP.load(Relaxed).max(1);
    (base / a).clamp(1, base.max(1))
}

/// Wait for a free connection slot. Returns the rank of the slot (0 = first), or None when stopped.
async fn acquire(slots: &AtomicUsize, base: usize, it: &Item, abort: &AtomicBool) -> Option<usize> {
    loop {
        if it.ctl.load(Relaxed) != RUN || abort.load(Relaxed) {
            return None;
        }
        let c = slots.load(Relaxed);
        if c < fair_conns(base) {
            if slots.compare_exchange(c, c + 1, Relaxed, Relaxed).is_ok() {
                return Some(c);
            }
            continue;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

// ---------------------------------------------------------------------------
// Speed limit (all downloads together)
// ---------------------------------------------------------------------------
static LIMIT: AtomicU64 = AtomicU64::new(0); // bytes per second, 0 = unlimited
static APPLIED_GLOBAL: AtomicU64 = AtomicU64::new(0); // the allocated global limit the torrent tool already has
static ACTIVE_TORRENT: AtomicUsize = AtomicUsize::new(0); // torrent downloads running right now

/// Speed limits use decimal units everywhere they are entered, stored or shown:
/// 1 KB/s is 1000 bytes/s and 1 MB/s is 1000 KB/s. (File sizes elsewhere keep
/// their binary display; that is a different label and is not a limit.)
const KB_BPS: u64 = 1000;
const HELPER_RESTART: &str = "__shadowstep_helper_restart_for_speed_limit__";

/// Video/gallery helper processes currently running and the cap each was
/// launched with (0 = launched unlimited). A helper cannot change its
/// --limit-rate while it runs, so when its fair share drops it is restarted
/// once with the new cap; both tools resume what already landed.
static HELPER_CAPS: Mutex<Vec<(i64, u64)>> = Mutex::new(Vec::new());

struct TorrentGuard;
impl TorrentGuard {
    fn new() -> Self {
        ACTIVE_TORRENT.fetch_add(1, Relaxed);
        TorrentGuard
    }
}
impl Drop for TorrentGuard {
    fn drop(&mut self) {
        ACTIVE_TORRENT.fetch_sub(1, Relaxed);
    }
}

/// One helper's cap: its own limit, and its share of the global limit. The
/// global limit is split between every running helper plus one share for
/// HTTP downloads together and one for torrents together when those run.
fn helper_share_bps(own: u64, global: u64, helpers: usize, http: bool, torrent: bool) -> u64 {
    if global == 0 {
        return own;
    }
    let shares = helpers.max(1) as u64 + http as u64 + torrent as u64;
    let share = (global / shares).max(1);
    if own == 0 { share } else { own.min(share) }
}

struct HelperCapGuard {
    id: i64,
    cap: u64,
}

impl HelperCapGuard {
    fn new(it: &Item) -> Self {
        let mut caps = HELPER_CAPS.lock().unwrap_or_else(|e| e.into_inner());
        caps.push((it.id, 0));
        let cap = helper_share_bps(
            item_limit_bps(it),
            LIMIT.load(Relaxed),
            caps.len(),
            ACTIVE_HTTP.load(Relaxed) > 0,
            ACTIVE_TORRENT.load(Relaxed) > 0,
        );
        if let Some(entry) = caps.iter_mut().rev().find(|(id, _)| *id == it.id) {
            entry.1 = cap;
        }
        HelperCapGuard { id: it.id, cap }
    }

    /// True when this process now runs above its fair share (another helper,
    /// HTTP or a torrent started, or a limit was lowered): restart it with
    /// the lower cap. A share that only grew never restarts anything; the
    /// process simply keeps its older, lower cap until it next starts.
    fn over_share(&self, it: &Item) -> bool {
        let helpers = HELPER_CAPS.lock().unwrap_or_else(|e| e.into_inner()).len();
        let want = helper_share_bps(
            item_limit_bps(it),
            LIMIT.load(Relaxed),
            helpers,
            ACTIVE_HTTP.load(Relaxed) > 0,
            ACTIVE_TORRENT.load(Relaxed) > 0,
        );
        want > 0 && (self.cap == 0 || want < self.cap)
    }
}

impl Drop for HelperCapGuard {
    fn drop(&mut self) {
        let mut caps = HELPER_CAPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = caps.iter().rposition(|(id, cap)| *id == self.id && *cap == self.cap) {
            caps.remove(pos);
        }
    }
}

fn helper_reserved_bps() -> u64 {
    HELPER_CAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .fold(0u64, |sum, (_, cap)| sum.saturating_add(*cap))
}

/// The share of the global limit left for one whole category (all HTTP
/// downloads together, or all torrents together) after the running helpers'
/// caps, split with the other category when it is also running. The 1 KB/s
/// floor only matters in the brief moment before an over-share helper has
/// restarted: the category crawls instead of running unlimited.
fn category_cap_bps(global: u64, helper_reserved: u64, other_category: bool) -> u64 {
    if global == 0 {
        return 0;
    }
    let left = global.saturating_sub(helper_reserved);
    (left / if other_category { 2 } else { 1 }).max(KB_BPS)
}

fn http_global_cap_bps() -> u64 {
    category_cap_bps(LIMIT.load(Relaxed), helper_reserved_bps(), ACTIVE_TORRENT.load(Relaxed) > 0)
}

fn torrent_global_cap_bps() -> u64 {
    category_cap_bps(LIMIT.load(Relaxed), helper_reserved_bps(), ACTIVE_HTTP.load(Relaxed) > 0)
}

fn bucket() -> &'static tokio::sync::Mutex<std::time::Instant> {
    static B: OnceLock<tokio::sync::Mutex<std::time::Instant>> = OnceLock::new();
    B.get_or_init(|| tokio::sync::Mutex::new(std::time::Instant::now()))
}

async fn throttle(n: usize) {
    let lim = http_global_cap_bps();
    if lim == 0 {
        return;
    }
    let wait = {
        let mut next = bucket().lock().await;
        let now = std::time::Instant::now();
        let start = if *next > now { *next } else { now };
        *next = start + Duration::from_secs_f64(n as f64 / lim as f64);
        start.saturating_duration_since(now)
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
}

/// This download's own cap in bytes per second, 0 = none.
pub fn item_limit_bps(it: &Item) -> u64 {
    it.limit_kb.load(Relaxed).saturating_mul(KB_BPS)
}

/// A rate for aria2 / yt-dlp / gallery-dl as plain bytes per second ("0" for
/// none). The K/M suffixes are not used: aria2 reads 1K as 1024 bytes and 1M
/// as 1024K, which silently raised every decimal limit by about 2.4%.
fn aria_rate(bps: u64) -> String {
    bps.to_string()
}

/// One download's own cap: its own bucket, so it never paces the other downloads.
async fn pace_item(it: &Item, n: usize, bps: u64) {
    let wait = {
        let mut next = match it.pace.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let now = std::time::Instant::now();
        let start = if *next > now { *next } else { now };
        *next = start + Duration::from_secs_f64(n as f64 / bps as f64);
        start.saturating_duration_since(now)
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
}

/// Both caps apply: the download's own limit and the global one (the lower one wins).
async fn throttle_item(it: &Item, n: usize) {
    let own = item_limit_bps(it);
    if own > 0 {
        pace_item(it, n, own).await;
    }
    throttle(n).await;
}

// ---------------------------------------------------------------------------
// Helpers: file type folders, link detection, page scanning
// ---------------------------------------------------------------------------
fn is_part_ext(e: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    digits(e) || ((e.starts_with('r') || e.starts_with('z')) && digits(&e[1..]))
}

/// yt-dlp replaces the characters Windows forbids with fullwidth look-alikes (| -> U+FF5C, ? -> U+FF1F, ...)
/// and sometimes prints the name without them. Compare names with every such character mapped back to ASCII and
/// every run of spaces or punctuation collapsed, so "STAGE ｜ Official" and "STAGE  Official" are the same name.
fn normalize_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{3000}' => ' ',
            _ => c,
        };
        out.push(if c.is_alphanumeric() { c } else { ' ' });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The "[id]" yt-dlp puts in the file name (the video id), lowercased.
fn bracketed_id(name: &str) -> Option<String> {
    let start = name.rfind('[')?;
    let end = name.rfind(']')?;
    if end > start + 1 {
        Some(name[start + 1..end].to_lowercase())
    } else {
        None
    }
}

/// Find the file the video tool really made, when the path it printed does not exist (a fullwidth character it
/// dropped from the printed name, or the merge step renaming the file). Returns the real path.
pub fn find_real_file(dir: &std::path::Path, printed: &str) -> Option<PathBuf> {
    if printed.is_empty() {
        return None;
    }
    let want_ext = printed.rsplit_once('.').map(|(_, e)| e.to_lowercase());
    let want_norm = normalize_name(printed);
    let want_id = bracketed_id(printed);
    let mut best: Option<(u8, PathBuf)> = None;
    let rd = fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let ep = e.path();
        if ep.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(printed) {
            return Some(ep); // same name, different case: that is it
        }
        if let (Some(w), Some(got)) = (&want_ext, ep.extension()) {
            if got.to_string_lossy().to_lowercase() != *w {
                continue;
            }
        } else if want_ext.is_some() {
            continue;
        }
        let score = if normalize_name(&name) == want_norm {
            2
        } else if want_id.is_some() && bracketed_id(&name) == want_id {
            1
        } else {
            0
        };
        if score > 0 && best.as_ref().map(|(b, _)| score > *b).unwrap_or(true) {
            best = Some((score, ep));
        }
    }
    best.map(|(_, p)| p)
}

pub fn category(name: &str) -> &'static str {
    let e = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match e.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "ts" => "Videos",
        "mp3" | "flac" | "wav" | "m4a" | "aac" | "ogg" | "opus" => "Music",
        "iso" | "img" => "ISO",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" => "Compressed",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "epub" => "Documents",
        "exe" | "msi" | "apk" | "dmg" | "bat" => "Programs",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" => "Images",
        _ if is_part_ext(&e) => "Compressed",
        _ => "Other",
    }
}

/// Sites that need the video tool (yt-dlp) instead of a plain download.
pub fn is_media_site(u: &str) -> bool {
    let host = u.split("//").nth(1).unwrap_or("").split('/').next().unwrap_or("").to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    ["youtube.com", "youtu.be", "vimeo.com", "dailymotion.com", "twitch.tv", "tiktok.com", "twitter.com", "x.com", "facebook.com", "fb.watch", "instagram.com", "soundcloud.com", "reddit.com"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Total size of the files inside a folder (and its sub-folders).
fn dir_size(p: &Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                total += if m.is_dir() { dir_size(&e.path()) } else { m.len() };
            }
        }
    }
    total
}

/// Pages that hold a whole set of pictures (an album / gallery page, not a single image file).
pub fn is_gallery_site(u: &str) -> bool {
    if looks_like_file(u) {
        return false;
    }
    let rest = u.split("//").nth(1).unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    let on = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    if on("imgur.com") {
        return host == "imgur.com" && (path.starts_with("a/") || path.starts_with("gallery/"));
    }
    if on("wikimedia.org") {
        return host == "commons.wikimedia.org" && path.starts_with("wiki/Category:");
    }
    on("flickr.com") || on("deviantart.com") || on("pixiv.net") || on("artstation.com")
}

/// The folder a gallery goes into, made from the link: "<site>-<last part of the address>".
pub fn gallery_folder(u: &str) -> String {
    let rest = u.split("//").nth(1).unwrap_or(u);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let host = host.trim_start_matches("www.");
    let site = host.split('.').rev().nth(1).unwrap_or(host);
    let last = path.split(['?', '#']).next().unwrap_or("").rsplit('/').find(|x| !x.is_empty()).unwrap_or("");
    let n = sanitize(&format!("{site}-{last}"));
    if n.is_empty() { "Gallery".to_string() } else { n }
}

/// True when the link ends in a typical file extension (rar, zip, mp4, part001 ...).
/// The address is a video or audio file itself, not a page: there is one file behind it and nothing to choose.
/// Whether an address names ONE video rather than a listing. The probe asks the video tool about the page, and on a
/// page holding hundreds of videos that answer is not the video the person pressed: a wrong video is worse than a
/// missing size, so anything that looks like a listing is refused, and an address nobody recognises is refused too.
pub fn is_single_video_page(u: &str) -> bool {
    let t = u.trim();
    let Some((_, rest)) = t.split_once("://") else { return false };
    let (host, after) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (path, query) = match after.split_once('?') {
        Some((p, q)) => (p, q),
        None => (after, ""),
    };
    let segs: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(|s| s.to_ascii_lowercase()).collect();
    let has_v = query
        .split('&')
        .any(|kv| matches!(kv.split_once('='), Some((k, v)) if !v.is_empty() && matches!(k.to_ascii_lowercase().as_str(), "v" | "video_id" | "videoid" | "clip_id")));
    // a listing wins over any id in the query: if the path says feed, home, explore and the like, it is a listing
    const LISTING: [&str; 12] = ["feed", "home", "explore", "search", "results", "profile", "channel", "playlist", "hashtag", "category", "trending", "discover"];
    if segs.iter().any(|s| LISTING.contains(&s.as_str())) {
        return false;
    }
    if segs.iter().any(|s| s == "watch") && !has_v {
        return false; // /watch with no video id is the site's own listing
    }
    let idword = |s: &str| matches!(s, "watch" | "shorts" | "reel" | "reels" | "videos" | "video" | "embed" | "status" | "p");
    let looks_id = |s: &str| s.len() >= 6 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let mut ids = 0;
    for (i, s) in segs.iter().enumerate() {
        if idword(s) {
            if let Some(n) = segs.get(i + 1) {
                if looks_id(n) {
                    ids += 1;
                }
            }
        }
    }
    // youtu.be/<id> and any host whose whole path is one id: vimeo.com/123456789, youtu.be/<11 chars>
    if ids == 0 {
        if let Some(last) = segs.last() {
            let all_digits = last.chars().all(|c| c.is_ascii_digit());
            let one_id = (all_digits && last.len() >= 6) || (looks_id(last) && last.len() >= 11);
            if segs.len() == 1 && one_id {
                ids = 1;
            }
        }
    }
    if ids > 1 {
        return false; // more than one id in the path: a list of videos, not one
    }
    let _ = host;
    ids == 1 || has_v
}

/// The page an item came from, when probing it is worth anything: only a real page address that names one video and
/// is not already the item's own address.
fn page_to_try(it: &Item) -> Option<String> {
    let page = it.referer.trim().to_string();
    if page.is_empty() || !page.starts_with("http") || looks_like_file(&page) {
        return None;
    }
    if it.link() == page || !is_single_video_page(&page) {
        return None;
    }
    Some(page)
}

pub fn is_direct_media(u: &str) -> bool {
    let path = u.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    let Some((_, ext)) = last.rsplit_once('.') else { return false };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "m4v" | "webm" | "mkv" | "mov" | "avi" | "mp3" | "m4a" | "aac" | "ogg" | "flac" | "wav" | "opus"
    )
}

pub fn looks_like_file(u: &str) -> bool {
    let path = u.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    let Some((_, ext)) = last.rsplit_once('.') else { return false };
    let e = ext.to_ascii_lowercase();
    matches!(
        e.as_str(),
        "torrent" | "rar" | "zip" | "7z" | "tar" | "gz" | "iso" | "exe" | "msi" | "dmg" | "apk" | "mp4" | "mkv" | "avi" | "mov" | "webm" | "mp3" | "flac" | "wav" | "m4a" | "pdf" | "epub" | "docx" | "xlsx" | "pptx" | "bin"
    ) || is_part_ext(&e)
}

fn extract_links(base: &reqwest::Url, html: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut push = |u: String| {
        if (looks_like_file(&u) || is_media_site(&u) || is_gallery_site(&u) || u.starts_with("magnet:")) && seen.insert(u.clone()) {
            out.push(u);
        }
    };
    // href="..." / src="..." (relative links are resolved against the page)
    for key in ["href=", "src=", "data-url=", "data-href="] {
        for (i, _) in html.match_indices(key) {
            let rest = &html[i + key.len()..];
            let Some(q) = rest.chars().next() else { continue };
            if q != '"' && q != '\'' {
                continue;
            }
            let inner = &rest[1..];
            let Some(end) = inner.find(q) else { continue };
            let v = inner[..end].replace("&amp;", "&");
            if let Ok(u) = base.join(v.trim()) {
                if u.scheme() == "http" || u.scheme() == "https" || u.scheme() == "magnet" {
                    push(u.to_string());
                }
            }
        }
    }
    // plain links written as text on the page
    for tok in html.split(|c: char| c.is_whitespace() || "\"'<>()[]".contains(c)) {
        if tok.starts_with("http://") || tok.starts_with("https://") || tok.starts_with("magnet:") {
            push(tok.replace("&amp;", "&"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Helper tools (yt-dlp, gallery-dl, ffmpeg, aria2), downloaded on first use into the tools folder and then run.
// A tool is code from the network, so what is fetched is pinned: one exact release, and the SHA-256 the project
// publishes for that file, checked before the file is put in place (fetch_file fails closed on a mismatch).
// "latest" is never fetched: it would make the pinned hash meaningless and hand the choice of what runs to
// whoever controls the release that day. Re-pinning is a deliberate edit of the four constants below (new
// version, new hash from the project's own checksum file), the same way a dependency is bumped.
// ---------------------------------------------------------------------------

/// yt-dlp 2026.12.12, yt-dlp.exe. Hash from the release's SHA2-256SUMS
/// (https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12). The pin only governs the first fetch: after
/// that yt-dlp updates itself with -U (see update_ytdlp), which replaces the file with a newer release whose
/// hash this build cannot know, so an existing copy is never re-checked against the pin - only a missing or
/// plainly broken one (tool_ok) is fetched again, and that fetch is verified.
const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe";
const YTDLP_SHA256: &str = "4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6";
/// gallery-dl 1.32.23, gallery-dl.exe. The project moved to Codeberg; the GitHub releases are announcements
/// only now, so the old github.com/.../latest link is gone for good. The release publishes SHA256SUMS
/// (https://codeberg.org/mikf/gallery-dl/releases/tag/v1.32.23); the hash below is the one the winget
/// manifest for this exact asset carries, matching that file - re-check it there when bumping the pin.
const GALLERY_URL: &str = "https://codeberg.org/mikf/gallery-dl/releases/download/v1.32.23/gallery-dl.exe";
const GALLERY_SHA256: &str = "558efa58ac58504c2a2612f91598f6d60cd55d7a07bf7b075007c89ad2c68397";
/// ffmpeg (master, GPL, static), BtbN FFmpeg-Builds autobuild-2026-11-30-12-45. Hash from that release's
/// checksums.sha256. A month-end autobuild is pinned on purpose: the project keeps only the last 14 daily
/// builds but the last build of each month for two years, so a daily pin would start 404ing within a fortnight
/// while this one stays fetchable. There is no unverified "latest" fallback: if the pinned build ever goes
/// away, ffmpeg is simply reported missing (the merge it would have done is skipped) until the pin is bumped.
const FFMPEG_URL: &str =
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-N-129410-g7deb6639f9-win64-gpl.zip";
const FFMPEG_SHA256: &str = "18fbb8bf7aea6afd9defd850778e71f5944131b7cab49f5e32931fe8826a3822";
/// aria2 1.37.0, aria2-1.37.0-win-64bit-build1.zip (the version was already pinned). The project publishes no
/// checksum file for the Windows zip, so the hash is the one the package manifests that fetch this exact asset
/// from the official release carry (Scoop's main bucket, winget), cross-checked between them:
/// https://github.com/aria2/aria2/releases/tag/release-1.37.0
const ARIA2_URL: &str = "https://github.com/aria2/aria2/releases/download/release-1.37.0/aria2-1.37.0-win-64bit-build1.zip";
const ARIA2_SHA256: &str = "67d015301eef0b612191212d564c5bb0a14b5b9c4796b76454276a4d28d9b288";

// One fetch at a time per tool: two downloads that both need yt-dlp (or ffmpeg) must not download it twice into
// the same place, and a self-update (-U) must not run while another job is fetching or updating the same file.
static YTDLP_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
static GALLERY_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
static FFMPEG_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Whether a tool already on disk is plausibly the real thing: a regular file, at least `min` bytes, starting
/// with the MZ header every Windows executable has. Existence alone is not enough - a fetch that was killed, a
/// disk that filled up or an error page saved under the tool's name all "exist", and every later run then fails
/// with a cryptic spawn error instead of fetching the tool again. This is deliberately not a hash check: an
/// existing copy may be an older release or a yt-dlp that updated itself, and re-downloading a working tool
/// (ffmpeg is ~190 MB) just to match today's pin would punish exactly the users the pin is meant to protect.
/// The hash guards what is fetched; this only spots what is plainly broken.
fn tool_ok(p: &Path, min: u64) -> bool {
    let Ok(m) = fs::metadata(p) else { return false };
    if !m.is_file() || m.len() < min {
        return false;
    }
    let mut head = [0u8; 2];
    fs::File::open(p).and_then(|mut f| f.read_exact(&mut head)).map(|_| head == *b"MZ").unwrap_or(false)
}

impl Manager {
    /// Fetch one pinned helper tool to `dest`, verifying it against `sha256` (the hash the project publishes
    /// for exactly this file) before it is put in place. The bytes land in a temp file unique to this fetch -
    /// two jobs fetching tools at once, or a leftover from a killed run, can never share or truncate each
    /// other's file - and only a complete, hash-matching file is renamed over `dest` (same folder, so the
    /// rename is atomic and nobody ever sees a half-written tool). A mismatch, a stall or a stop deletes the
    /// temp file and fails: a tool that is not byte-for-byte the pinned release is never run.
    async fn fetch_file(&self, url: &str, dest: &Path, sha256: &str, it: &Item) -> Result<()> {
        use sha2::{Digest, Sha256};
        // a server that never answers must not hold the job (and the tool's lock) forever
        let r = tokio::time::timeout(Duration::from_secs(60), self.client.get(url).send()).await
            .map_err(|_| anyhow::anyhow!("the tool download did not answer"))??;
        if !r.status().is_success() {
            bail!("HTTP {} while getting a tool", r.status().as_u16());
        }
        it.size.store(r.content_length().unwrap_or(0), Relaxed);
        it.done.store(0, Relaxed);
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let tmp = dest.with_file_name(format!(
            ".{}.{}-{}-{}.tmp",
            dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "tool".to_string()),
            std::process::id(),
            stamp,
            SEQ.fetch_add(1, Relaxed)
        ));
        let got = async {
            let mut f = tokio::fs::File::create(&tmp).await?;
            let mut hasher = Sha256::new();
            let mut stream = r.bytes_stream();
            loop {
                // idle timeout, not a total one: a slow connection that keeps delivering is fine (ffmpeg is
                // ~190 MB), a minute with no byte at all means the connection is dead
                let next = tokio::time::timeout(Duration::from_secs(60), stream.next()).await
                    .map_err(|_| anyhow::anyhow!("the tool download stalled"))?;
                let Some(c) = next else { break };
                let c = c?;
                // getting a helper tool is a download too: it obeys this item's cap and the global one
                throttle_item(it, c.len()).await;
                hasher.update(&c);
                f.write_all(&c).await?;
                it.done.fetch_add(c.len() as u64, Relaxed);
                if it.ctl.load(Relaxed) != RUN {
                    bail!("stopped");
                }
            }
            f.flush().await?;
            drop(f);
            if format!("{:x}", hasher.finalize()) != sha256 {
                bail!("the downloaded tool did not match its published checksum, so it was not used");
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(e) = got {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // Windows will not rename over an existing file: that is the broken copy this fetch is replacing, and
        // the per-tool lock means nobody is running it right now
        if tokio::fs::rename(&tmp, dest).await.is_err() {
            let _ = fs::remove_file(dest);
            if let Err(e) = tokio::fs::rename(&tmp, dest).await {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// ffmpeg.exe in the tools folder (downloaded once). Ok(false) = it could not be fetched.
    async fn ensure_ffmpeg(&self, it: &Arc<Item>) -> Result<bool> {
        let ff = self.tools.join("ffmpeg.exe");
        if tool_ok(&ff, 10 << 20) {
            return Ok(true);
        }
        // one fetch at a time, and the check is repeated inside the lock: the job that waited here usually
        // finds ffmpeg already fetched by the job it waited for
        let _guard = FFMPEG_LOCK.lock().await;
        if tool_ok(&ff, 10 << 20) {
            return Ok(true);
        }
        tokio::fs::create_dir_all(&self.tools).await?;
        *it.note.lock().unwrap() = "Getting ffmpeg".to_string();
        // a zip name of this fetch's own, so a leftover from a killed run is never mistaken for this download
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let zip = self.tools.join(format!(".ffmpeg-{}-{stamp}.zip", std::process::id()));
        let got = match self.fetch_file(FFMPEG_URL, &zip, FFMPEG_SHA256, it).await {
            Ok(_) => true,
            Err(e) => {
                if it.ctl.load(Relaxed) != RUN {
                    return Err(e); // paused or removed, not a download problem
                }
                false
            }
        };
        if got {
            let mut tar = tokio::process::Command::new("tar"); // built into Windows 10/11
            tar.arg("-xf").arg(&zip).arg("-C").arg(&self.tools).arg("--strip-components=2").arg("*/bin/ffmpeg.exe");
            #[cfg(windows)]
            tar.creation_flags(0x0800_0000);
            let _ = tar.status().await;
        }
        let _ = fs::remove_file(&zip);
        Ok(tool_ok(&ff, 10 << 20))
    }

    /// yt-dlp.exe in the tools folder, fetched (pinned + verified) when it is missing or plainly broken.
    /// One fetch at a time; see YTDLP_URL for why an existing copy is not hash-checked.
    async fn ensure_ytdlp(&self, it: &Item) -> Result<PathBuf> {
        let yt = self.tools.join("yt-dlp.exe");
        if tool_ok(&yt, 5 << 20) {
            return Ok(yt);
        }
        let _guard = YTDLP_LOCK.lock().await;
        if tool_ok(&yt, 5 << 20) {
            return Ok(yt);
        }
        tokio::fs::create_dir_all(&self.tools).await?;
        *it.note.lock().unwrap() = "Getting the video tool".to_string();
        self.fetch_file(YTDLP_URL, &yt, YTDLP_SHA256, it).await?;
        Ok(yt)
    }

    /// yt-dlp updates itself (YouTube changes often, an old copy stops working). This is the one place a tool
    /// replaces itself with an unpinned release, and it is deliberate: yt-dlp's own updater fetches the newest
    /// stable from the project's own GitHub releases, and a copy pinned
    /// forever would stop reading YouTube within weeks. The pin (YTDLP_URL) therefore only covers the first
    /// fetch; from then on the file is whatever -U last put there, which is why ensure_ytdlp never compares an
    /// existing copy against the pinned hash. The lock keeps two jobs from updating (or fetching) it at once.
    async fn update_ytdlp(&self, it: &Arc<Item>, yt: &Path) {
        let _guard = YTDLP_LOCK.lock().await;
        *it.note.lock().unwrap() = "Updating the video tool".to_string();
        let mut up = tokio::process::Command::new(yt);
        up.arg("--ignore-config").arg("-U").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)]
        up.creation_flags(0x0800_0000);
        let _ = tokio::time::timeout(Duration::from_secs(90), up.status()).await;
    }

    async fn run_media(&self, it: &Arc<Item>) -> Result<()> {
        it.status.store(DOWNLOADING, Relaxed);
        it.size.store(0, Relaxed);
        it.done.store(0, Relaxed);
        tokio::fs::create_dir_all(&self.tools).await?;
        let fresh = !tool_ok(&self.tools.join("yt-dlp.exe"), 5 << 20);
        let yt = self.ensure_ytdlp(it).await?;
        if !fresh {
            let stale = fs::metadata(&yt)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs() > 3 * 86400)
                .unwrap_or(false);
            if stale {
                self.update_ytdlp(it, &yt).await;
            }
        }
        let own = it.vq.load(Relaxed);
        let q = if own <= 4 { own } else { self.vq.load(Relaxed) };
        let chosen = it.fmt.lock().unwrap().0.clone();
        let audio_only = q == 4 || chosen == "audio";
        let mut use_ff = tool_ok(&self.tools.join("ffmpeg.exe"), 10 << 20);
        // a picked format that pairs a picture with the sound needs the merge, so ffmpeg has to be there for it
        let needs_merge = chosen.contains('+');
        if !use_ff && !audio_only && (self.hd.load(Relaxed) || needs_merge) {
            use_ff = self.ensure_ffmpeg(it).await?;
        }
        let mut res = self.run_ytdlp(it, &yt, use_ff, q).await;
        let no_format = |r: &Result<()>| matches!(r, Err(e) if e.to_string().contains("Requested format is not available"));
        // YouTube mostly offers picture and sound as two files now: that needs ffmpeg to join them
        if no_format(&res) && !use_ff && !audio_only && self.ensure_ffmpeg(it).await? {
            use_ff = true;
            res = self.run_ytdlp(it, &yt, use_ff, q).await;
        }
        // still no luck: an old copy of the tool is the usual reason
        if no_format(&res) {
            self.update_ytdlp(it, &yt).await;
            res = self.run_ytdlp(it, &yt, use_ff, q).await;
        }
        res
    }

    /// Image galleries (Flickr, DeviantArt, Pixiv, Imgur albums ...) through gallery-dl. The tool is fetched once into the
    /// tools folder, like yt-dlp. Every picture goes into one folder; files that are already there are skipped, so
    /// Pause / Resume (and a restart) continue where it stopped.
    /// The formats a page really offers, for the quality list. This never starts the video tool's own download:
    /// when the tool is not on disk yet it answers at once, so a window never waits on 15 MB.
    pub fn formats(
        self: &Arc<Self>,
        url: String,
        referer: String,
        cookie: String,
        done: impl FnOnce(Result<Vec<FmtChoice>, String>) + Send + 'static,
    ) {
        let m = self.clone();
        self.rt.spawn(async move {
            let yt = m.tools.join("yt-dlp.exe");
            if !tool_ok(&yt, 5 << 20) {
                done(Err(("The video tool is not downloaded yet").to_string()));
                return;
            }
            let mut cmd = tokio::process::Command::new(&yt);
            // --ignore-config: the tool's own config files are not the app's business. One of them carrying a -f line
            // made every probe on a machine fail with "Requested format is not available", which reads as a video with
            // no sizes. What the app puts on the command line is the only thing that decides what a run does.
            cmd.arg("--ignore-config").arg("--no-playlist").arg("--no-warnings").arg("--no-colors").arg("-J");
            if !referer.is_empty() {
                cmd.arg("--referer").arg(&referer);
            }
            // the site's own cookies, so a site that asks for a session can be read without a sign-in prompt
            sweep_jars(&m.tmp_dir());
            let jar = cookie_file(&m.tmp_dir(), &url, &cookie);
            // how many cookies went in, never what they were
            let jar_cookies = jar
                .as_ref()
                .and_then(|p| fs::read_to_string(p).ok())
                .map(|t| t.lines().filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty()).count())
                .unwrap_or(0);
            // The tool refuses a cookie file whole over one line it does not like, and what a browser puts in a cookie
            // header is not something this app can promise to get right - a signed-in browser and a signed-out one send
            // different cookies for the same page. So a run that had a jar and failed is tried once more without it, and
            // the second answer is the one used, errors included.
            let mut attempt = 0;
            loop {
                attempt += 1;
                let use_jar = attempt == 1 && jar.is_some();
                let mut cmd = tokio::process::Command::new(&yt);
                // --ignore-config: the tool's own config files are not the app's business. What the app puts on the
                // command line is the only thing that decides what a run does.
                cmd.arg("--ignore-config").arg("--no-playlist").arg("--no-warnings").arg("--no-colors").arg("-J");
                if !referer.is_empty() {
                    cmd.arg("--referer").arg(&referer);
                }
                if use_jar {
                    if let Some(p) = &jar {
                        cmd.arg("--cookies").arg(p);
                    }
                }
                cmd.arg(without_play_offset(&url));
                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                cmd.env("PYTHONIOENCODING", "utf-8:backslashreplace").env("PYTHONUTF8", "1");
                #[cfg(windows)]
                cmd.creation_flags(0x0800_0000);
                // the whole command line, without any cookie value: a probe that fails on one machine and works on
                // another can then be compared instead of guessed at
                dbg_log(&format!(
                    "formats: argv=--ignore-config --no-playlist --no-warnings --no-colors -J{} cookies={} attempt={} url={}",
                    if referer.is_empty() { "" } else { " --referer <page>" },
                    if use_jar { jar_cookies } else { 0 },
                    attempt,
                    without_play_offset(&url)
                ));
                let out = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
                    Ok(Ok(o)) => o,
                    Ok(Err(e)) => {
                        drop_jar(&jar).await;
                        return done(Err(e.to_string()));
                    }
                    Err(_) => {
                        drop_jar(&jar).await;
                        return done(Err(("The site took too long to answer").to_string()));
                    }
                };
                if out.status.success() {
                    drop_jar(&jar).await; // the jar lives for this one call, whatever the tool said
                    dbg_log(&format!("formats: the list came from attempt {} (cookies: {})", attempt, use_jar));
                    return match serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                        Ok(j) => done(Ok(fmt_choices(&j))),
                        Err(_) => done(Err(("Could not read this site's formats").to_string())),
                    };
                }
                let err = decode_helper_bytes(&out.stderr);
                let line = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().trim_start_matches("ERROR: ").to_string();
                dbg_log(&format!("formats: tool said {:?} (cookies: {})", line, use_jar));
                // the tool's own last words in one short file next to the program, overwritten each time: a window
                // cannot say them, and a probe that fails on one machine and not another is when they are wanted
                if let Some(d) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
                    let _ = std::fs::write(d.join("probe-error.txt"), format!("{}\n", line));
                }
                if use_jar {
                    continue; // the jar may be what the tool refused: one more run without it
                }
                drop_jar(&jar).await;
                let msg = if line.contains("Unsupported URL") { ("No video on that page").to_string() } else { tool_short(&line) };
                return done(Err(msg));
            }
        });
    }

    /// The video tool, fetched the first time the size probe needs it. Never blocks: Ok when it is on disk, Err("")
    /// while it is being fetched (ask again in a moment), Err(reason) when it could not be had.
    pub fn ensure_tool(self: &Arc<Self>) -> Result<(), String> {
        let yt = self.tools.join("yt-dlp.exe");
        if tool_ok(&yt, 5 << 20) {
            return Ok(());
        }
        let mut g = self.tool_get.lock().unwrap();
        match g.as_ref() {
            Some(ToolGet::Getting) => return Err(String::new()), // one fetch at a time: a second press waits on this one
            Some(ToolGet::Failed(e)) => return Err(e.clone()),
            None => {}
        }
        *g = Some(ToolGet::Getting);
        drop(g);
        let m = self.clone();
        self.rt.spawn(async move {
            let r = m.get_tool(&yt).await;
            let mut g = m.tool_get.lock().unwrap();
            *g = match r {
                Ok(()) => None, // on disk now: the exists() check answers from here on
                Err(e) => Some(ToolGet::Failed(format!("{e}"))),
            };
        });
        Err(String::new())
    }

    async fn get_tool(&self, _yt: &Path) -> Result<()> {
        // a throwaway item carries the progress of the fetch: nobody is watching this one, the probe is what is waiting
        let it = Item::new(-1, String::new(), self.tools.clone(), "yt-dlp.exe".to_string(), 0, 0, DOWNLOADING, String::new(), String::new(), true, 0);
        *it.tmp_root.lock().unwrap() = self.tmp_dir();
        self.ensure_ytdlp(&it).await.map(|_| ())
    }

    /// The video tool could not read this. The address itself gets one more try as a plain download, so a link that
    /// is really a file still lands and a page is saved as the page it is. Both attempts are one job with one state:
    /// nothing is written to the row between them, so it never flashes a failure and recovers. Only when the second
    /// attempt fails too does the row read as failed, and then the message names both.
    async fn video_then_file(&self, it: &Arc<Item>, media_err: String, is_page: bool) -> Result<()> {
        if it.ctl.load(Relaxed) != RUN {
            return Err(anyhow::anyhow!("stopped")); // paused or removed while the tool ran, not a "no video here"
        }
        let _ = tokio::fs::remove_dir_all(self.item_tdir(it)).await;
        // the video element's own address, when the extension sent one: on a site the tool has no extractor for it is
        // the only thing that identifies the file. One plain download with the referer and cookies that came with it,
        // and the cookies are dropped the moment it is over, whichever way it went.
        let src = it.src_fallback.lock().unwrap().clone();
        let mut src_err = String::new();
        if !src.is_empty() && src != it.link() {
            let page_link = it.link();
            // named after the address we are actually downloading, so the row says what the file is
            let n = name_from_url(&src);
            if !n.is_empty() && n != "download" {
                *it.name.lock().unwrap() = n;
            }
            self.set_link(it, &src);
            let r = self.run(it).await;
            it.cookie.lock().unwrap().clear();
            if r.is_ok() {
                return Ok(());
            }
            if let Err(e) = r {
                src_err = if is_page_err(&e) { "it was a page, not a video".to_string() } else { e.to_string() };
            }
            self.set_link(it, &page_link);
            let _ = tokio::fs::remove_dir_all(self.item_tdir(it)).await;
        }
        if it.media {
            // the request was a video (the button over one, the right-click on one, or a link on a video site), so the
            // page is not what was asked for and is never saved in the video's place: this fails, writes nothing, and
            // says what was tried. Saving the page here is what once reported a web page as a finished video.
            it.page_media.store(0, Relaxed);
            it.size.store(0, Relaxed);
            it.done.store(0, Relaxed);
            it.note.lock().unwrap().clear();
            let what = if src_err.is_empty() {
                format!("the video tool could not read it: {}", media_err)
            } else {
                format!("the video tool could not read it: {}; the video's own address did not download either: {}", media_err, src_err)
            };
            return Err(anyhow::anyhow!("no video found on this page ({})", what));
        }
        if is_page {
            // the reply was a page: it is not sent to the tool a second time, and if it lands it is named as the page
            // it is (the rename waits for the download, so a failure never leaves a .html name with no file behind it)
            it.page_media.store(2, Relaxed);
        }
        it.size.store(0, Relaxed);
        it.done.store(0, Relaxed);
        it.note.lock().unwrap().clear();
        match self.run(it).await {
            Ok(()) => {
                if is_page {
                    let n = it.name();
                    if !n.contains('.') {
                        // the file on disk carries the name it was downloaded under, so it is renamed with the row:
                        // otherwise the row says 31340.html while the disk still has 31340, and "Open file" finds
                        // nothing. If the rename does not go through, the row keeps the name the file really has.
                        let new = page_file_name(&it.url);
                        // only a file inside the download folder is ever renamed: the row's name is not a path
                        let from = if n.contains(['/', '\\']) { None } else { safe_join(&it.dir, &n) };
                        let to = it.dir.join(&new);
                        if let Some(from) = from.filter(|f| *f != to) {
                            if tokio::fs::rename(&from, &to).await.is_ok() {
                                *it.name.lock().unwrap() = new;
                            }
                        }
                    }
                }
                Ok(())
            }
            Err(e) => {
                let plain = e.to_string();
                if plain == media_err {
                    Err(anyhow::anyhow!("{}", plain))
                } else {
                    Err(anyhow::anyhow!("{} (the address itself also failed: {})", media_err, plain))
                }
            }
        }
    }

    /// A video file asked for as audio only: the file is fetched, its sound is taken out with ffmpeg, and the video is
    /// removed. A file that ffmpeg cannot read stays as it is, and the row says so rather than pretending.
    async fn run_audio_only(&self, it: &Arc<Item>) -> Result<()> {
        it.hold_done.store(true, Relaxed); // the download landing is not the job landing
        let r = self.audio_only_inner(it).await;
        it.hold_done.store(false, Relaxed);
        r
    }

    async fn audio_only_inner(&self, it: &Arc<Item>) -> Result<()> {
        self.run(it).await?;
        let src = it.path();
        let stem = match src.file_stem() {
            Some(s) => s.to_string_lossy().into_owned(),
            None => "audio".to_string(),
        };
        let out = it.dir.join(format!("{stem}.m4a"));
        if !self.ensure_ffmpeg(it).await? {
            bail!("this file was downloaded, but ffmpeg is missing, so its sound could not be taken out");
        }
        let ff = self.tools.join("ffmpeg.exe");
        let mut cmd = tokio::process::Command::new(&ff);
        cmd.arg("-y")
            .arg("-i")
            .arg(&src)
            .arg("-vn")
            .arg("-c:a")
            .arg("copy")
            .arg(&out)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let res = cmd.output().await?;
        if !res.status.success() || !out.exists() {
            let err = decode_helper_bytes(&res.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("ffmpeg failed").trim().to_string();
            bail!("the file was downloaded but its sound could not be taken out ({}); it is kept as it is", last);
        }
        let sz = tokio::fs::metadata(&out).await.map(|m| m.len()).unwrap_or(0);
        if sz == 0 {
            // an empty extraction is not a finished audio file, and the downloaded video is the only
            // copy of the sound: it stays until a real file exists
            bail!("the file was downloaded but its sound came out empty; it is kept as it is");
        }
        let _ = tokio::fs::remove_file(&src).await;
        *it.name.lock().unwrap() = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(stem);
        it.size.store(sz, Relaxed);
        it.done.store(sz, Relaxed);
        it.mark_completed();
        Ok(())
    }

    /// A download whose address the page itself used (a feed preview, where the element plays from a blob: and the
    /// page address is only the site). The addresses are signed and expire, so the freshest one is tried and then the
    /// next one, once, and a failure says which attempt failed and why.
    /// The resolution picked in the window, honoured whenever the video tool can honour it. An address that came with
    /// a page is one rendition on its own (a feed grab, or the direct address the extension picked off a watch page),
    /// so the tool is asked about the PAGE first. Only a rung that was actually picked for this item comes here:
    /// "From Settings" never pays for a probe. When the tool cannot read the page the item is downloaded exactly as it
    /// is today, and the window says in one sentence why the size is not the one picked.
    async fn run_page_first(self: &Arc<Self>, it: &Arc<Item>) -> Result<()> {
        let page = page_to_try(it).unwrap_or_default();
        let own = it.link();
        let cookie = it.cookie.lock().map(|g| g.clone()).unwrap_or_default();
        // the probe reads the page and downloads no media; formats() caps it at 20 s and kills the tool on drop
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.formats(page.clone(), page.clone(), cookie, move |r| {
            let _ = tx.send(r);
        });
        let readable = matches!(
            tokio::time::timeout(Duration::from_secs(25), rx).await,
            Ok(Ok(Ok(list))) if !list.is_empty()
        );
        if readable {
            *it.note.lock().unwrap() = "Reading the sizes this site offers".to_string();
            self.set_link(it, &page);
            match self.run_media(it).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if it.ctl.load(Relaxed) != RUN {
                        return Err(e); // the person stopped it: not a fallback
                    }
                    self.set_link(it, &own);
                    it.error.lock().unwrap().clear();
                    it.status.store(DOWNLOADING, Relaxed);
                    it.size.store(0, Relaxed);
                    it.done.store(0, Relaxed);
                }
            }
            *it.note.lock().unwrap() =
                "The site would not give the size you picked, so this is the stream the page played".to_string();
        }
        // exactly the path this item took before, unchanged
        if it.sniff.load(Relaxed) {
            self.run_sniffed(it).await
        } else if it.media {
            self.run_media(it).await
        } else {
            self.run(it).await
        }
    }

    async fn run_sniffed(&self, it: &Arc<Item>) -> Result<()> {
        let first = it.link();
        let alt = it.alt.lock().unwrap().clone();
        let audio = it.audio.lock().unwrap().clone();
        if first.is_empty() {
            bail!("no video address was recorded for that page");
        }
        let mut tries: Vec<(String, &str)> = vec![(first.clone(), "the address the page played")];
        if !alt.trim().is_empty() && alt != first {
            tries.push((alt, "the next address recorded for that page"));
        }
        let mut said: Vec<String> = Vec::new();
        for (url, what) in tries {
            self.set_link(it, &url);
            match self.fetch_sniffed(it, &audio).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if e.to_string().starts_with(AUDIO_FAILED) {
                        it.cookie.lock().unwrap().clear();
                        let _ = tokio::fs::remove_dir_all(self.item_tdir(it)).await;
                        *it.name.lock().unwrap() = sniffed_name(&it.url, false); // the row names the video it tried
                        return Err(e); // the audio track is the failure: another video address cannot fix it
                    }
                    said.push(format!("{} did not download ({})", what, e));
                    let _ = tokio::fs::remove_dir_all(self.item_tdir(it)).await;
                    it.size.store(0, Relaxed);
                    it.done.store(0, Relaxed);
                }
            }
        }
        it.cookie.lock().unwrap().clear(); // the cookies live for these attempts only
        *it.name.lock().unwrap() = sniffed_name(&it.url, false); // the row names the video it tried, not a part file
        bail!("{}", said.join("; "))
    }

    /// The video track, then the audio track when the page played them apart, then the two joined by ffmpeg.
    async fn fetch_sniffed(&self, it: &Arc<Item>, audio: &str) -> Result<()> {
        it.hold_done.store(true, Relaxed); // a track landing is not the download landing
        let r = self.fetch_sniffed_inner(it, audio).await;
        it.hold_done.store(false, Relaxed);
        r
    }

    async fn fetch_sniffed_inner(&self, it: &Arc<Item>, audio: &str) -> Result<()> {
        // the video track under a name of its own: the row's real name is decided once the merge is done
        *it.name.lock().unwrap() = "video part.mp4".to_string();
        self.run(it).await?;
        let vpath = it.path();
        // the player asks for byte ranges of one address, so an address that answers with a few kilobytes is a piece of
        // the middle of the stream: downloading that and calling it done is the one outcome that must never happen
        let vsz = tokio::fs::metadata(&vpath).await.map(|m| m.len()).unwrap_or(0);
        if vsz < SNIFF_MIN_BYTES {
            let _ = tokio::fs::remove_file(&vpath).await;
            bail!("the address answered with {} bytes, which is a piece of the video and not the video itself", vsz);
        }
        if audio.trim().is_empty() {
            return self.finish_sniffed(it, &vpath, None).await;
        }
        let page_link = it.link();
        *it.name.lock().unwrap() = "audio part.m4a".to_string();
        self.set_link(it, audio);
        let r = self.run(it).await;
        it.cookie.lock().unwrap().clear();
        let apath = it.path();
        self.set_link(it, &page_link);
        if let Err(e) = r {
            // the video is on disk and the audio is not: a silent file is not a download, and the address that failed
            // is the audio one, so there is nothing to gain from retrying the video address
            let _ = tokio::fs::remove_file(&vpath).await;
            bail!("{} ({})", AUDIO_FAILED, e);
        }
        self.finish_sniffed(it, &vpath, Some(&apath)).await
    }

    /// The result of a sniffed download: the video as it is, or the two tracks joined. Nothing reads as done until the
    /// file the row points at is the file that exists.
    async fn finish_sniffed(&self, it: &Arc<Item>, vpath: &Path, apath: Option<&Path>) -> Result<()> {
        let name = sniffed_name(&it.link(), apath.is_some()); // the address that worked, not the one that failed
        let to = it.dir.join(&name);
        match apath {
            None => {
                if vpath != to {
                    tokio::fs::rename(vpath, &to).await?;
                }
            }
            Some(a) => {
                if !self.ensure_ffmpeg(it).await? {
                    bail!("the video and its audio track were both downloaded, but ffmpeg is missing, so they could not be joined");
                }
                let ff = self.tools.join("ffmpeg.exe");
                let mut cmd = tokio::process::Command::new(&ff);
                cmd.arg("-y")
                    .arg("-i")
                    .arg(vpath)
                    .arg("-i")
                    .arg(a)
                    .arg("-map")
                    .arg("0:v:0")
                    .arg("-map")
                    .arg("1:a:0")
                    .arg("-c")
                    .arg("copy")
                    .arg("-movflags")
                    .arg("+faststart")
                    .arg(&to)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped());
                #[cfg(windows)]
                cmd.creation_flags(0x0800_0000);
                let out = cmd.output().await?;
                if !out.status.success() {
                    let err = decode_helper_bytes(&out.stderr);
                    let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("ffmpeg failed").trim().to_string();
                    bail!(
                        "the two tracks were downloaded but could not be joined ({}); they are in {}",
                        last,
                        it.dir.to_string_lossy()
                    );
                }
                if tokio::fs::metadata(&to).await.map(|m| m.len()).unwrap_or(0) == 0 {
                    bail!("the two tracks were downloaded but joining them produced an empty file; they are in {}", it.dir.to_string_lossy());
                }
                let _ = tokio::fs::remove_file(vpath).await;
                let _ = tokio::fs::remove_file(a).await;
            }
        }
        *it.name.lock().unwrap() = name;
        let sz = tokio::fs::metadata(it.path()).await.map(|m| m.len()).unwrap_or(0);
        if sz == 0 {
            bail!("the video came out as an empty file");
        }
        it.size.store(sz, Relaxed);
        it.done.store(sz, Relaxed);
        it.mark_completed();
        Ok(())
    }

    async fn run_gallery(&self, it: &Arc<Item>) -> Result<()> {
        let mut restarted = false;
        loop {
            let r = self.run_gallery_once(it, restarted).await;
            // the global limit's fair share dropped while gallery-dl ran: start it again with the
            // lower cap (pictures already saved are skipped, so nothing is fetched twice)
            if it.ctl.load(Relaxed) == RUN && matches!(&r, Err(e) if e.to_string() == HELPER_RESTART) {
                restarted = true;
                continue;
            }
            return r;
        }
    }

    async fn run_gallery_once(&self, it: &Arc<Item>, restarted: bool) -> Result<()> {
        it.status.store(DOWNLOADING, Relaxed);
        if !restarted {
            it.size.store(0, Relaxed);
            it.done.store(0, Relaxed);
        }
        tokio::fs::create_dir_all(&self.tools).await?;
        let gd = self.tools.join("gallery-dl.exe");
        if !tool_ok(&gd, 5 << 20) {
            // one fetch at a time, re-checked inside the lock (see ensure_ffmpeg)
            let _guard = GALLERY_LOCK.lock().await;
            if !tool_ok(&gd, 5 << 20) {
                *it.note.lock().unwrap() = "Getting the gallery tool".to_string();
                self.fetch_file(GALLERY_URL, &gd, GALLERY_SHA256, it).await?;
            }
        }
        let folder = gallery_folder(&it.url);
        let dest = it.dir.join(&folder);
        tokio::fs::create_dir_all(&dest).await?;
        *it.name.lock().unwrap() = folder.clone();
        let mut cmd = tokio::process::Command::new(&gd);
        cmd.arg("-D").arg(&dest);
        // this process's share of the global limit (see HelperCapGuard)
        let cap_guard = HelperCapGuard::new(it);
        if cap_guard.cap > 0 {
            cmd.arg("--limit-rate").arg(aria_rate(cap_guard.cap));
        }
        cmd.arg(&it.url);
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        // both helpers are Python programs: ask them for UTF-8 instead of the Windows console code page
        cmd.env("PYTHONIOENCODING", "utf-8:backslashreplace").env("PYTHONUTF8", "1");
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no output from the gallery tool"))?;
        let mut stderr = child.stderr.take().ok_or_else(|| anyhow::anyhow!("no output from the gallery tool"))?;
        let eh = tokio::spawn(async move {
            let mut b = Vec::new();
            let _ = stderr.read_to_end(&mut b).await;
            decode_helper_bytes(&b)
        });
        let mut out_rd = tokio::io::BufReader::new(stdout);
        let mut lbuf: Vec<u8> = Vec::new();
        let mut files = 0u64;
        let mut last_cap_check = std::time::Instant::now();
        loop {
            if it.ctl.load(Relaxed) != RUN {
                let _ = child.kill().await;
                bail!("stopped");
            }
            if last_cap_check.elapsed() >= Duration::from_millis(400) {
                last_cap_check = std::time::Instant::now();
                if cap_guard.over_share(it) {
                    let _ = child.kill().await;
                    bail!("{}", HELPER_RESTART);
                }
            }
            match tokio::time::timeout(Duration::from_millis(400), next_line_lossy(&mut out_rd, &mut lbuf)).await {
                Err(_) => continue,
                Ok(Err(e)) => return Err(e.into()),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(line))) => {
                    // gallery-dl prints the path of every picture it saved (and "# path" for one that was already there)
                    if !line.trim().is_empty() {
                        files += 1;
                        *it.name.lock().unwrap() = format!("{} ({} files)", folder, files);
                        if files <= 5 || files % 10 == 0 {
                            it.done.store(dir_size(&dest), Relaxed);
                        }
                    }
                }
            }
        }
        let status = child.wait().await?;
        let err_text = eh.await.unwrap_or_default();
        let total = dir_size(&dest);
        // whatever landed stays, and the row keeps saying so, whichever way this ends
        *it.name.lock().unwrap() = folder;
        it.size.store(total, Relaxed);
        it.done.store(total, Relaxed);
        if it.ctl.load(Relaxed) != RUN {
            bail!("stopped"); // paused or cancelled as the tool ended: that is not a failure
        }
        if !status.success() {
            // a failed run is failed even when some pictures landed: marking it completed because
            // bytes exist would call a half-fetched album finished. The files stay in place, so
            // starting again continues from them (the tool skips what is already there).
            let msg = err_text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the gallery tool failed").trim().trim_start_matches("[error] ").to_string();
            if total > 0 {
                bail!("{} (what downloaded so far is kept; starting again continues from it)", msg);
            }
            bail!("{}", msg);
        }
        if files == 0 && total == 0 {
            bail!("the gallery tool downloaded nothing");
        }
        it.mark_completed();
        Ok(())
    }

    /// A download through the video tool. A run that had a cookie jar and died before a single byte landed is tried
    /// once more without it: the tool refuses a whole cookie file over one line it does not like, and a size picked
    /// from a list the site gave without cookies must be downloadable without them too.
    async fn run_ytdlp(&self, it: &Arc<Item>, yt: &Path, use_ff: bool, q: u8) -> Result<()> {
        let had_jar = !it.cookie.lock().unwrap().trim().is_empty();
        let mut use_jar = true;
        let mut restarted = false;
        loop {
            let r = self.run_ytdlp_once(it, yt, use_ff, q, use_jar, restarted).await;
            // the global limit's fair share dropped while yt-dlp ran: start it again with the
            // lower cap (the .part file in the work folder is continued, not fetched again)
            if it.ctl.load(Relaxed) == RUN && matches!(&r, Err(e) if e.to_string() == HELPER_RESTART) {
                restarted = true;
                continue;
            }
            if r.is_err() && !restarted && use_jar && had_jar && it.done.load(Relaxed) == 0 && it.ctl.load(Relaxed) == RUN {
                dbg_log("ytdlp: nothing landed and a cookie jar was used, retrying without it");
                *it.note.lock().unwrap() = "Reading video info".to_string();
                use_jar = false;
                restarted = false;
                continue;
            }
            return r;
        }
    }

    async fn run_ytdlp_once(&self, it: &Arc<Item>, yt: &Path, use_ff: bool, q: u8, use_jar: bool, restarted: bool) -> Result<()> {
        *it.note.lock().unwrap() = "Reading video info".to_string();
        if !restarted {
            it.size.store(0, Relaxed);
            it.done.store(0, Relaxed);
        }
        tokio::fs::create_dir_all(&it.dir).await?;
        // unfinished .part / .ytdl files live in tmp/<id>: Pause keeps them (yt-dlp continues from them), Delete wipes them
        let vtmp = self.item_tdir(it);
        tokio::fs::create_dir_all(&vtmp).await?;
        let height: Option<u32> = match q {
            1 => Some(1080),
            2 => Some(720),
            3 => Some(480),
            _ => None,
        };
        let mut cmd = tokio::process::Command::new(yt);
        // --ignore-config for the same reason as the probe: a config file must never decide a download's format
        cmd.arg("--ignore-config").arg("--no-playlist").arg("--no-warnings").arg("--quiet").arg("--progress").arg("--newline").arg("--no-colors");
        // the page's own cookies in a jar for this run: a site that asks for a session is read without a sign-in prompt
        let jar = if use_jar {
            let c = it.cookie.lock().unwrap().clone();
            let root = self.tmp_dir();
            sweep_jars(&root);
            cookie_file(&root, &it.link(), &c)
        } else {
            None
        };
        if let Some(p) = &jar {
            cmd.arg("--cookies").arg(p);
        }
        // the format picked for this download (if any) replaces the quality setting; empty = exactly as before
        let chosen = it.fmt.lock().unwrap().0.clone();
        if chosen == "audio" || (chosen.is_empty() && q == 4) {
            cmd.arg("-f").arg("ba[ext=m4a]/ba/b");
            if use_ff {
                // ffmpeg is already there: an audio stream that is not m4a (opus / webm) is converted, an m4a one is copied as it is
                cmd.arg("-x").arg("--audio-format").arg("m4a").arg("--ffmpeg-location").arg(&self.tools);
            }
        } else if !chosen.is_empty() {
            cmd.arg("-f").arg(&chosen);
            if use_ff {
                cmd.arg("-S").arg("res,ext:mp4:m4a").arg("--merge-output-format").arg("mp4");
                cmd.arg("--ffmpeg-location").arg(&self.tools);
            }
        } else if use_ff {
            // the height is a sort preference, never a filter with "best" behind it: res:H = the best H, else the highest
            // under H, else the lowest above it, so a 480 request can no longer fall through to a 720 file
            let sort = match height {
                Some(h) => format!("res:{h},ext:mp4:m4a"),
                None => "res,ext:mp4:m4a".to_string(),
            };
            cmd.arg("-f").arg("bv*+ba/b").arg("-S").arg(sort).arg("--merge-output-format").arg("mp4");
            cmd.arg("--ffmpeg-location").arg(&self.tools);
        } else {
            match height {
                Some(h) => {
                    cmd.arg("-f").arg("b").arg("-S").arg(format!("res:{h},ext:mp4"));
                }
                None => {
                    cmd.arg("-f").arg("b[ext=mp4]/b");
                }
            }
        }
        cmd.arg("-P").arg(format!("home:{}", it.dir.display()));
        cmd.arg("-P").arg(format!("temp:{}", vtmp.display()));
        cmd.arg("--continue");
        cmd.arg("-o").arg("%(title).120B [%(id)s].%(ext)s");
        // this process's share of the global limit (see HelperCapGuard). yt-dlp applies it to the
        // process it starts; when the share drops, the process is restarted with the lower cap.
        let cap_guard = HelperCapGuard::new(it);
        if cap_guard.cap > 0 {
            cmd.arg("--limit-rate").arg(aria_rate(cap_guard.cap));
        }
        cmd.arg("--progress-template").arg("download:SSP|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s");
        cmd.arg("--print").arg("pre_process:SST|%(title)s");
        cmd.arg("--print").arg("after_move:SSF|%(filepath)s");
        if !it.referer.is_empty() {
            cmd.arg("--referer").arg(&it.referer);
        }
        cmd.arg(without_play_offset(&it.url));
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        // yt-dlp is a Python program: ask it for UTF-8 instead of the Windows console code page
        cmd.env("PYTHONIOENCODING", "utf-8:backslashreplace").env("PYTHONUTF8", "1");
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no output from the video tool"))?;
        let mut stderr = child.stderr.take().ok_or_else(|| anyhow::anyhow!("no output from the video tool"))?;
        let eh = tokio::spawn(async move {
            let mut b = Vec::new();
            let _ = stderr.read_to_end(&mut b).await;
            decode_helper_bytes(&b)
        });
        let mut out_rd = tokio::io::BufReader::new(stdout);
        let mut lbuf: Vec<u8> = Vec::new();
        let mut final_path: Option<PathBuf> = None;
        let mut last_cap_check = std::time::Instant::now();
        loop {
            if it.ctl.load(Relaxed) != RUN {
                let _ = child.kill().await;
                bail!("stopped");
            }
            if last_cap_check.elapsed() >= Duration::from_millis(400) {
                last_cap_check = std::time::Instant::now();
                // never interrupt the merge at the end: once every byte has landed there is
                // no network left to limit, and killing ffmpeg's work would only redo it
                let landed = it.size.load(Relaxed) > 0 && it.done.load(Relaxed) >= it.size.load(Relaxed);
                if !landed && final_path.is_none() && cap_guard.over_share(it) {
                    let _ = child.kill().await;
                    drop_jar(&jar).await;
                    bail!("{}", HELPER_RESTART);
                }
            }
            match tokio::time::timeout(Duration::from_millis(400), next_line_lossy(&mut out_rd, &mut lbuf)).await {
                Err(_) => continue,
                Ok(Err(e)) => return Err(e.into()),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(line))) => {
                    if let Some(t) = line.strip_prefix("SST|") {
                        *it.name.lock().unwrap() = sanitize(t);
                    } else if let Some(f) = line.strip_prefix("SSF|") {
                        final_path = Some(PathBuf::from(f.trim()));
                    } else if let Some(p) = line.strip_prefix("SSP|") {
                        let v: Vec<f64> = p.split('|').map(|x| x.trim().parse::<f64>().unwrap_or(0.0)).collect();
                        let done = v.first().copied().unwrap_or(0.0);
                        let total = if v.get(1).copied().unwrap_or(0.0) > 0.0 { v[1] } else { v.get(2).copied().unwrap_or(0.0) };
                        it.size.store(total as u64, Relaxed);
                        it.done.store(done as u64, Relaxed);
                    }
                }
            }
        }
        let status = child.wait().await?;
        drop_jar(&jar).await; // whichever way the tool ended, the jar is gone before anything else happens
        let err_text = eh.await.unwrap_or_default();
        if !status.success() {
            let raw = err_text
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("the video tool failed")
                .trim()
                .trim_start_matches("ERROR: ")
                .to_string();
            // "Unsupported URL" is the tool saying there is nothing to play on that page: say that, not its jargon.
            // Anything else is one short line: the tool's own text is logged, never shown.
            dbg_log(&format!("ytdlp: tool said {:?}", raw));
            let msg = if raw.contains("Unsupported URL") { ("No video on that page").to_string() } else { tool_short(&raw) };
            bail!("{}", msg);
        }
        let Some(mut p) = final_path else { bail!("the video tool produced no file") };
        if !p.exists() {
            // the printed name can be missing a fullwidth character the tool substituted for "|" and friends
            let printed = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(real) = find_real_file(&it.dir, &printed) {
                dbg_log(&format!("ytdlp path fixed id={} printed={:?} real={:?}", it.id, printed, real.display().to_string()));
                p = real;
            }
        }
        let mut sz = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        dbg_log(&format!("ytdlp finished id={} printed_path={:?} exists={} stat_size={}", it.id, p.display().to_string(), p.exists(), sz));
        if sz == 0 {
            // the path the tool printed can differ from the real file (encoding of the title, the merge step):
            // look for the same name in the download folder and in the work folder before reporting a 0 B file
            if let Some(n) = p.file_name() {
                for d in [it.dir.clone(), vtmp.clone()] {
                    let alt = d.join(n);
                    let l = fs::metadata(&alt).map(|m| m.len()).unwrap_or(0);
                    if l > 0 {
                        dbg_log(&format!("ytdlp size fallback id={} used {} -> {}", it.id, alt.display(), l));
                        sz = l;
                        break;
                    }
                }
            }
        }
        if let Some(n) = p.file_name() {
            *it.name.lock().unwrap() = n.to_string_lossy().into_owned();
        }
        if sz == 0 {
            // the tool said it finished and left an empty file: that is a failure with a name, not a
            // completed download. The empty file and the work folder stay for inspection / resume.
            it.size.store(0, Relaxed);
            it.done.store(0, Relaxed);
            bail!("the video tool produced an empty file");
        }
        it.size.store(sz, Relaxed);
        it.done.store(sz, Relaxed);
        it.mark_completed();
        if dbg_on() {
            let listing: Vec<String> = fs::read_dir(&it.dir)
                .map(|rd| rd.flatten().take(20).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
                .unwrap_or_default();
            dbg_log(&format!("ytdlp final size={} dir={:?} has=[{}]", sz, it.dir.display().to_string(), listing.join(", ")));
        }
        let _ = tokio::fs::remove_dir_all(&vtmp).await;
        Ok(())
    }

}

// ---------------------------------------------------------------------------
// Torrents: magnet links and .torrent files, through aria2 (downloaded once, driven over its local RPC)
// ---------------------------------------------------------------------------
pub fn is_torrent(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    l.starts_with("magnet:") || l.split(['?', '#']).next().unwrap_or("").ends_with(".torrent")
}

/// A readable name before the torrent tool has told us the real one.
pub fn torrent_name(url: &str) -> String {
    if let Some(q) = url.strip_prefix("magnet:?") {
        for part in q.split('&') {
            if let Some(v) = part.strip_prefix("dn=") {
                let n = sanitize(&pct_decode(&v.replace('+', " ")));
                if !n.is_empty() {
                    return n;
                }
            }
        }
        return "Torrent".to_string();
    }
    if url.starts_with("http") {
        return name_from_url(url);
    }
    let stem = Path::new(url).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = match stem.split_once('-') {
        Some((a, rest)) if !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()) => rest.to_string(),
        _ => stem.clone(),
    };
    if stem.is_empty() { "Torrent".to_string() } else { stem }
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for ch in data.chunks(3) {
        let b0 = ch[0] as u32;
        let b1 = *ch.get(1).unwrap_or(&0) as u32;
        let b2 = *ch.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if ch.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if ch.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Manager {
    async fn rpc_call(&self, port: u16, secret: &str, method: &str, mut params: Vec<serde_json::Value>) -> Result<serde_json::Value> {
        params.insert(0, serde_json::Value::String(format!("token:{}", secret)));
        let body = serde_json::json!({ "jsonrpc": "2.0", "id": "ss", "method": method, "params": params });
        let resp = self
            .rpc
            .post(format!("http://127.0.0.1:{}/jsonrpc", port))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await?;
        let text = resp.text().await?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        if let Some(e) = v.get("error") {
            bail!("{}", e.get("message").and_then(|m| m.as_str()).unwrap_or("the torrent tool refused the request"));
        }
        Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null))
    }

    /// Start the torrent helper (aria2) once and keep it running. Returns its local RPC port and secret.
    async fn aria_ensure(&self, it: &Item) -> Result<(u16, String)> {
        let mut g = self.aria_cfg.lock().await;
        if let Some(c) = g.as_ref() {
            return Ok(c.clone());
        }
        tokio::fs::create_dir_all(&self.tools).await?;
        let exe = self.tools.join("aria2c.exe");
        // aria_cfg's lock is held across this, so the fetch itself is already once-only; a missing or plainly
        // broken copy (tool_ok) is fetched again, verified against the pinned hash before anything is unpacked
        if !tool_ok(&exe, 1 << 20) {
            *it.note.lock().unwrap() = "Getting the torrent tool".to_string();
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let zip = self.tools.join(format!(".aria2-{}-{stamp}.zip", std::process::id()));
            let fetched = self.fetch_file(ARIA2_URL, &zip, ARIA2_SHA256, it).await;
            if fetched.is_ok() {
                let mut tar = tokio::process::Command::new("tar"); // built into Windows 10/11
                tar.arg("-xf").arg(&zip).arg("-C").arg(&self.tools).arg("--strip-components=1").arg("*/aria2c.exe");
                #[cfg(windows)]
                tar.creation_flags(0x0800_0000);
                let _ = tar.status().await;
            }
            let _ = fs::remove_file(&zip);
            fetched?;
            if !tool_ok(&exe, 1 << 20) {
                bail!("could not unpack the torrent tool");
            }
        }
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?.port()
        };
        let mut raw = [0u8; 12];
        getrandom::getrandom(&mut raw).map_err(|e| anyhow::anyhow!("{}", e))?;
        let secret: String = raw.iter().map(|b| format!("{:02x}", b)).collect();
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--enable-rpc")
            .arg(format!("--rpc-listen-port={}", port))
            .arg(format!("--rpc-secret={}", secret))
            .arg("--seed-time=0")
            .arg("--file-allocation=none")
            .arg("--continue=true")
            .arg("--auto-save-interval=10") // control file (.aria2) saved often: a crash or a pause loses almost nothing
            .arg("--check-integrity=false") // a full hash check of a big torrent freezes aria2 (disk 100%, no network); turned on per torrent only when needed
            .arg("--disk-cache=128M")        // fewer small random writes
            .arg("--peer-id-prefix=-qB4650-") // many peers / trackers refuse aria2's own peer id
            .arg("--peer-agent=qBittorrent/4.6.5")
            .arg("--max-concurrent-downloads=5")
            .arg(format!("--bt-max-peers={}", BT_PEERS.load(Relaxed)))
            .arg("--enable-dht=true")
            .arg("--enable-peer-exchange=true")
            .arg("--enable-dht6=true")
            .arg("--bt-request-peer-speed-limit=20M") // below this total speed aria2 keeps looking for more / faster peers (default 50K: it gave up too early)
            .arg("--bt-max-open-files=500")           // a game torrent has many files; the default 100 closes and reopens them all the time
            .arg("--bt-min-crypto-level=arc4")        // encrypted connections: not throttled by the provider as plain BitTorrent often is
            .arg("--bt-enable-lpd=true")
            .arg("--follow-torrent=true")
            .arg("--rpc-save-upload-metadata=false") // no "<hash>.torrent" copy next to the downloaded files
            .arg("--quiet=true")
            .arg(format!("--stop-with-process={}", std::process::id()))
            .arg(format!("--dir={}", self.tools.display()))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        // the torrent category's share of the global speed limit applies from the start
        let gcap = torrent_global_cap_bps();
        if gcap > 0 {
            cmd.arg(format!("--max-overall-download-limit={}", aria_rate(gcap)));
        }
        let child = cmd.spawn()?;
        *self.aria.lock().unwrap() = Some(child);
        let mut ready = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if self.rpc_call(port, &secret, "aria2.getVersion", Vec::new()).await.is_ok() {
                ready = true;
                break;
            }
        }
        if !ready {
            bail!("the torrent tool did not start");
        }
        *g = Some((port, secret.clone()));
        Ok((port, secret))
    }

    /// Debug only (debug.txt next to the exe): log every job aria2 has right now.
    async fn dbg_aria(&self, tag: &str) {
        if !dbg_on() {
            return;
        }
        let cfg = self.aria_cfg.lock().await.clone();
        let Some((port, secret)) = cfg else {
            dbg_log(&format!("{}: aria2 is not running", tag));
            return;
        };
        let keys = serde_json::json!(["gid", "status", "totalLength", "completedLength", "dir", "files"]);
        let calls: Vec<(&str, Vec<serde_json::Value>)> = vec![
            ("aria2.tellActive", vec![keys.clone()]),
            ("aria2.tellWaiting", vec![serde_json::json!(0), serde_json::json!(100), keys.clone()]),
        ];
        for (method, params) in calls {
            match self.rpc_call(port, &secret, method, params).await {
                Ok(v) => {
                    let arr = v.as_array().cloned().unwrap_or_default();
                    dbg_log(&format!("{}: {} -> {} job(s)", tag, method, arr.len()));
                    for j in &arr {
                        let g = |k: &str| j.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let (sel, tot) = j
                            .get("files")
                            .and_then(|f| f.as_array())
                            .map(|a| (a.iter().filter(|f| f.get("selected").and_then(|x| x.as_str()) == Some("true")).count(), a.len()))
                            .unwrap_or((0, 0));
                        dbg_log(&format!(
                            "  gid={} status={} total={} done={} dir={} files_selected={}/{}",
                            g("gid"),
                            g("status"),
                            g("totalLength"),
                            g("completedLength"),
                            g("dir"),
                            sel,
                            tot
                        ));
                    }
                }
                Err(e) => dbg_log(&format!("{}: {} failed: {}", tag, method, e)),
            }
        }
    }

    /// Stop one torrent so that its data and .aria2 control file stay on disk (that is what makes Resume work).
    /// It is paused first (aria2 then writes the control file and closes the files), then removed from aria2's list.
    async fn aria_stop(&self, port: u16, secret: &str, gid: &str) {
        let g = || vec![serde_json::json!(gid)];
        let paused = self.rpc_call(port, secret, "aria2.forcePause", g()).await.is_ok();
        for _ in 0..25 {
            if !paused {
                break; // the tool does not answer (busy with the disk): do not wait for it again and again
            }
            let st = self.rpc_call(port, secret, "aria2.tellStatus", vec![serde_json::json!(gid), serde_json::json!(["status"])]).await;
            match st.ok().and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s.to_string())) {
                Some(s) if s == "active" || s == "waiting" => tokio::time::sleep(Duration::from_millis(200)).await,
                _ => break,
            }
        }
        let _ = self.rpc_call(port, secret, "aria2.forceRemove", g()).await;
        let _ = self.rpc_call(port, secret, "aria2.removeDownloadResult", g()).await;
    }

    /// True when the tool has exactly the chosen files selected (padding files are ignored). An answer that cannot be
    /// read counts as "fine": a hiccup of the local tool must not block a download.
    async fn bt_selection_ok(&self, port: u16, secret: &str, gid: &str, torrent: &[u8], sel: &str) -> bool {
        let Some((_, files)) = torrent_files(torrent) else { return true };
        let real: std::collections::HashSet<u32> = files.iter().map(|f| f.idx).collect();
        let want: std::collections::HashSet<u32> = sel.split(',').filter_map(|x| x.trim().parse::<u32>().ok()).filter(|i| real.contains(i)).collect();
        let Ok(fl) = self.rpc_call(port, secret, "aria2.getFiles", vec![serde_json::json!(gid)]).await else { return true };
        let Some(arr) = fl.as_array() else { return true };
        if arr.is_empty() {
            return true;
        }
        let got: std::collections::HashSet<u32> = arr
            .iter()
            .filter(|f| f.get("selected").and_then(|x| x.as_str()) == Some("true"))
            .filter_map(|f| f.get("index").and_then(|x| x.as_str()).and_then(|x| x.parse::<u32>().ok()))
            .filter(|i| real.contains(i))
            .collect();
        got == want
    }

    async fn run_torrent(&self, it: &Arc<Item>) -> Result<()> {
        let _torrent_guard = TorrentGuard::new();
        self.bt_active.fetch_add(1, Relaxed);
        let r = self.run_torrent_inner(it).await;
        self.bt_active.fetch_sub(1, Relaxed);
        self.bt_last.store(now_secs(), Relaxed);
        it.bt_select.store(0, Relaxed);
        r
    }

    async fn run_torrent_inner(&self, it: &Arc<Item>) -> Result<()> {
        it.stalled.store(false, Relaxed);
        it.gathering.store(true, Relaxed);
        it.uploaded.store(0, Relaxed);
        it.up_speed.store(0, Relaxed);
        it.status.store(DOWNLOADING, Relaxed);
        it.bt_select.store(0, Relaxed);
        it.bt_files.lock().unwrap().clear();
        it.size.store(0, Relaxed);
        it.done.store(0, Relaxed);
        it.seeds.store(0, Relaxed);
        it.peers.store(0, Relaxed);
        let (port, secret) = self.aria_ensure(it).await?;
        if !it.bt_known.load(Relaxed) {
            *it.name.lock().unwrap() = torrent_name(&it.url);
        }
        tokio::fs::create_dir_all(&it.dir).await?;
        let mut opts = serde_json::Map::new();
        opts.insert("dir".to_string(), serde_json::json!(it.dir.to_string_lossy()));
        opts.insert("seed-time".to_string(), serde_json::json!("0"));
        opts.insert("bt-max-peers".to_string(), serde_json::json!(BT_PEERS.load(Relaxed).to_string()));
        // which files: "" or "*" = all, "1,3" = the chosen ones (kept for Resume). The choice was made BEFORE the
        // torrent was added (bt_preview_*) and goes to aria2 right here, when the download is created: that is the
        // reliable way. (Changing it later, on a download that already exists, was not honoured: everything came.)
        let sel_now = it.bt_sel.lock().unwrap().clone();
        if !sel_now.is_empty() && sel_now != "*" {
            opts.insert("select-file".to_string(), serde_json::json!(sel_now));
        }
        // the torrent data: the info read while the files were chosen (no second search for it), or the .torrent file itself
        let meta = tokio::fs::read(self.meta_dir().join(format!("{}.torrent", it.id))).await.ok();
        let data: Option<Vec<u8>> = match meta {
            Some(d) => Some(d),
            None if it.url.starts_with("magnet:") || it.url.starts_with("http") => None,
            None => Some(tokio::fs::read(&it.url).await?),
        };
        let partial = !sel_now.is_empty() && sel_now != "*";
        // Files that were NOT chosen: aria2 still creates the ones that share a piece with a chosen file (a little data
        // of them has to be fetched). Remember which of them already existed before this download, so that at the end
        // only the ones this download made are cleaned up and nothing of yours is ever deleted.
        // With a partial choice everything is fetched inside a hidden work folder and only the chosen files are moved
        // into the real folder when they are finished: the unchosen files (even the empty placeholders the tool makes
        // for pieces shared with a chosen file) never appear in your folder.
        let stage: Option<PathBuf> = if partial && data.is_some() { Some(bt_stage(it)) } else { None };
        if let Some(st) = &stage {
            tokio::fs::create_dir_all(st).await?;
            opts.insert("dir".to_string(), serde_json::json!(st.to_string_lossy()));
        }
        // The integrity check re-reads ALL data of the torrent and stalls the tool while it runs: only do it when the
        // data is on disk but the tool's control file (.aria2) is gone (after a crash), never on a normal resume.
        {
            let wd = stage.clone().unwrap_or_else(|| it.dir.clone());
            // the name is the torrent's own: only a plain path inside the work folder counts as "data on disk"
            let data_p = if it.name().contains(['/', '\\']) { None } else { safe_join(&wd, &it.name()) };
            let recover = it.bt_known.load(Relaxed)
                && data_p.as_ref().map(|p| {
                    let mut ctl = p.clone().into_os_string();
                    ctl.push(".aria2");
                    p.exists() && !Path::new(&ctl).exists()
                }).unwrap_or(false);
            opts.insert("check-integrity".to_string(), serde_json::json!(if recover { "true" } else { "false" }));
        }
        // more trackers = more peers (public torrents only: a private torrent must only use its own tracker)
        if let Some(d) = &data {
            if !d.windows(12).any(|w| w == b"7:privatei1e") {
                let extra = it.bt_trackers.lock().unwrap().clone();
                let trackers = if extra.is_empty() { PUBLIC_TRACKERS.to_string() } else { format!("{},{}", PUBLIC_TRACKERS, extra) };
                opts.insert("bt-tracker".to_string(), serde_json::json!(trackers));
            }
        }
        // Windows (NTFS) fills the gap with zeros when a file is written far from its end. A torrent writes its pieces
        // in random order, so a big file made the disk write at 30 MB/s with no network traffic and froze the tool.
        // The files are created first and marked SPARSE: then nothing is written for the gaps.
        if let Some(d) = &data {
            let wd = stage.clone().unwrap_or_else(|| it.dir.clone());
            if let Some((_, files)) = torrent_files(d) {
                let chosen: Option<std::collections::HashSet<u32>> =
                    if partial { Some(sel_now.split(',').filter_map(|x| x.trim().parse::<u32>().ok()).collect()) } else { None };
                for f in &files {
                    if chosen.as_ref().map(|c| !c.contains(&f.idx)).unwrap_or(false) {
                        continue;
                    }
                    // the path is the torrent's own: a file that would land outside the work folder is not
                    // created at all (aria2 is left to refuse it on its own, nothing here writes there first)
                    let Some(pth) = safe_join(&wd, &f.path) else { continue };
                    if pth.exists() {
                        continue;
                    }
                    if let Some(par) = pth.parent() {
                        let _ = std::fs::create_dir_all(par);
                    }
                    if let Ok(fh) = std::fs::OpenOptions::new().create_new(true).write(true).open(&pth) {
                        make_sparse(&fh);
                    }
                }
            }
            // the files exist now (empty): the tool must be allowed to use them
            opts.insert("allow-overwrite".to_string(), serde_json::json!("true"));
        }
        let unsel: Vec<PathBuf> = match (&data, partial, &stage) {
            (Some(d), true, None) => unselected_paths(&it.dir, d, &sel_now),
            _ => Vec::new(),
        };
        let pre_file = self.meta_dir().join(format!("{}.pre", it.id));
        if !unsel.is_empty() && !pre_file.exists() {
            let existing: Vec<String> = unsel.iter().filter(|p| p.exists()).map(|p| p.to_string_lossy().into_owned()).collect();
            let _ = tokio::fs::create_dir_all(self.meta_dir()).await;
            let _ = tokio::fs::write(&pre_file, existing.join("\n")).await;
        }
        // Like qBittorrent: with a partial choice the torrent is added PAUSED, the file choice is checked, and only then
        // does it start. So not a single byte of an unchosen file is fetched even if the tool ignores the choice.
        let hold = partial && data.is_some();
        if hold {
            opts.insert("pause".to_string(), serde_json::json!("true"));
        }
        dbg_log(&format!(
            "run_torrent_inner id={} selection={:?} partial={} hold={} has_data={} options={}",
            it.id,
            sel_now,
            partial,
            hold,
            data.is_some(),
            serde_json::Value::Object(opts.clone())
        ));
        // this torrent's own speed cap (aria2 applies it live, and changeGlobalOption carries the global one)
        let own_cap = item_limit_bps(it);
        if own_cap > 0 {
            opts.insert("max-download-limit".to_string(), serde_json::json!(aria_rate(own_cap)));
        }
        let first = match &data {
            Some(d) => self.rpc_call(port, &secret, "aria2.addTorrent", vec![serde_json::json!(b64(d)), serde_json::json!([]), serde_json::Value::Object(opts.clone())]).await?,
            None => self.rpc_call(port, &secret, "aria2.addUri", vec![serde_json::json!([it.url.clone()]), serde_json::Value::Object(opts.clone())]).await?,
        };
        let mut gid = first.as_str().unwrap_or("").to_string();
        if gid.is_empty() {
            bail!("the torrent tool gave no id");
        }
        dbg_log(&format!("run_torrent_inner id={} added to aria2 gid={}", it.id, gid));
        self.dbg_aria("after-add").await;
        if hold {
            let d = data.as_deref().unwrap_or(&[]);
            let mut ok = self.bt_selection_ok(port, &secret, &gid, d, &sel_now).await;
            if !ok {
                // the choice was not taken at add time: change it on the paused download and check again
                let _ = self.rpc_call(port, &secret, "aria2.changeOption", vec![serde_json::json!(gid), serde_json::json!({ "select-file": sel_now.clone() })]).await;
                ok = self.bt_selection_ok(port, &secret, &gid, d, &sel_now).await;
            }
            if !ok {
                self.aria_stop(port, &secret, &gid).await;
                bail!("the torrent tool did not apply the file choice, so nothing was downloaded. Try again or choose all files");
            }
            self.rpc_call(port, &secret, "aria2.unpause", vec![serde_json::json!(gid)]).await?;
        }
        let keys = serde_json::json!(["status", "totalLength", "completedLength", "followedBy", "errorMessage", "bittorrent", "numSeeders", "connections", "downloadSpeed", "uploadSpeed", "uploadLength", "files"]);
        let mut applied_peers = BT_PEERS.load(Relaxed);
        let mut applied_limit: Option<u64> = None; // this torrent's own cap as last sent to aria2
        // unchosen files (and the empty placeholders made for them) are deleted from the work folder as soon as they appear
        let stage_unsel: Vec<PathBuf> = match (&stage, &data) {
            (Some(sd), Some(d)) => unselected_paths(sd, d, &sel_now),
            _ => Vec::new(),
        };
        let mut tick = 0u32;
        let mut rpc_errs = 0u32;
        let mut last_done: u64 = 0;
        let mut stall_since: Option<std::time::Instant> = None;
        let start_t = std::time::Instant::now();
        loop {
            if it.ctl.load(Relaxed) != RUN {
                self.aria_stop(port, &secret, &gid).await;
                bail!("stopped");
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
            // a tool that is busy writing to the disk may not answer for a while: that is not a failure
            let st = match self.rpc_call(port, &secret, "aria2.tellStatus", vec![serde_json::json!(gid), keys.clone()]).await {
                Ok(v) => {
                    rpc_errs = 0;
                    v
                }
                Err(e) => {
                    rpc_errs += 1;
                    if rpc_errs >= 10 {
                        return Err(e);
                    }
                    continue;
                }
            };
            tick += 1;
            if tick % 3 == 1 {
                for p in &stage_unsel {
                    if p.is_file() {
                        let _ = tokio::fs::remove_file(p).await; // best effort: a file the tool holds open is removed on a later tick
                    }
                }
            }
            let num = |k: &str| st.get(k).and_then(|x| x.as_str()).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
            if let Some(n) = st.get("bittorrent").and_then(|b| b.get("info")).and_then(|i| i.get("name")).and_then(|n| n.as_str()) {
                let n = sanitize(n);
                if !n.is_empty() {
                    *it.name.lock().unwrap() = n;
                    it.bt_known.store(true, Relaxed);
                }
            }
            let mut total = num("totalLength");
            let mut done = num("completedLength");
            // with a partial choice the tool reports the size of the WHOLE torrent: count only the chosen files
            if partial {
                if let Some(fl) = st.get("files").and_then(|f| f.as_array()) {
                    let n = |f: &serde_json::Value, k: &str| f.get(k).and_then(|x| x.as_str()).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                    let (mut t2, mut d2) = (0u64, 0u64);
                    for f in fl.iter().filter(|f| f.get("selected").and_then(|x| x.as_str()) == Some("true")) {
                        t2 += n(f, "length");
                        d2 += n(f, "completedLength");
                    }
                    if t2 > 0 {
                        total = t2;
                        done = d2.min(t2);
                    }
                }
            }
            if total > 0 {
                it.size.store(total, Relaxed);
            }
            it.done.store(done, Relaxed);
            let seeds = num("numSeeders") as u32;
            let conns = num("connections") as u32;
            it.seeds.store(seeds, Relaxed);
            it.peers.store(conns.saturating_sub(seeds), Relaxed);
            it.up_speed.store(num("uploadSpeed"), Relaxed);
            it.uploaded.store(num("uploadLength"), Relaxed);
            *it.bt_gid.lock().unwrap() = gid.clone();
            // Gathering phase: the torrent just started and no data arrived yet. The row shows "Finding peers"
            // for up to 2 minutes (the tool is announcing to trackers + DHT in the background); after that the
            // stalled state below takes over.
            let spd_now = num("downloadSpeed");
            if it.gathering.load(Relaxed) && (done > 0 || spd_now > 0 || start_t.elapsed() >= Duration::from_secs(120)) {
                it.gathering.store(false, Relaxed);
            }
            // Stalled state + watchdog: peers are connected but nothing arrives. After 30 s of zero progress the
            // row shows "Stalled" (like qBittorrent); after 5 minutes the swarm gets a nudge: pause + unpause
            // reconnects the peers and re-announces to the trackers (a "force reannounce", done for you). A
            // really dead swarm just keeps stalling; a stuck one usually starts again after the first nudges.
            if spd_now == 0 && done == last_done && !it.gathering.load(Relaxed) {
                let since = stall_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= Duration::from_secs(30) {
                    it.stalled.store(true, Relaxed);
                }
                if since.elapsed() >= Duration::from_secs(300) {
                    dbg_log(&format!("torrent id={} stalled for 5 min ({} peers, {} seeders): pause+unpause nudge", it.id, conns, seeds));
                    let _ = self.rpc_call(port, &secret, "aria2.pause", vec![serde_json::json!(gid)]).await;
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    let _ = self.rpc_call(port, &secret, "aria2.unpause", vec![serde_json::json!(gid)]).await;
                    stall_since = Some(std::time::Instant::now());
                }
            } else {
                stall_since = None;
                it.stalled.store(false, Relaxed);
            }
            last_done = done;
            // debug log only (needs debug.txt next to the exe): how the torrent is really doing, every ~7 s
            if dbg_on() && tick % 10 == 2 {
                let trk = st
                    .get("bittorrent")
                    .and_then(|b| b.get("announceList"))
                    .and_then(|a| a.as_array())
                    .map(|a| a.iter().filter_map(|t| t.get(0)).filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "))
                    .unwrap_or_default();
                dbg_log(&format!(
                    "torrent id={} state={} speed={}B/s up={}B/s seeders={} conns={} peers={} done={}/{} partial={} trackers=[{}]",
                    it.id,
                    st.get("status").and_then(|x| x.as_str()).unwrap_or(""),
                    num("downloadSpeed"),
                    num("uploadSpeed"),
                    seeds,
                    conns,
                    conns.saturating_sub(seeds),
                    done,
                    total,
                    partial,
                    dbg_short(&trk)
                ));
            }
            // this download's speed limit was changed while the torrent runs (its own cap, and the global one)
            let want_limit = item_limit_bps(it);
            if applied_limit != Some(want_limit) {
                let _ = self
                    .rpc_call(port, &secret, "aria2.changeOption", vec![serde_json::json!(gid), serde_json::json!({ "max-download-limit": aria_rate(want_limit) })])
                    .await;
                applied_limit = Some(want_limit);
            }
            let want_global = torrent_global_cap_bps();
            if want_global != APPLIED_GLOBAL.load(Relaxed) {
                let _ = self
                    .rpc_call(port, &secret, "aria2.changeGlobalOption", vec![serde_json::json!({ "max-overall-download-limit": aria_rate(want_global) })])
                    .await;
                APPLIED_GLOBAL.store(want_global, Relaxed);
            }
            // the peers limit was changed in Settings while this torrent runs
            let want = BT_PEERS.load(Relaxed);
            if want != applied_peers {
                let _ = self
                    .rpc_call(port, &secret, "aria2.changeOption", vec![serde_json::json!(gid), serde_json::json!({ "bt-max-peers": want.to_string() })])
                    .await;
                applied_peers = want;
            }
            match st.get("status").and_then(|s| s.as_str()).unwrap_or("") {
                "complete" => {
                    // a magnet / .torrent link first downloads the torrent info, then continues as a new download
                    if let Some(next) = st.get("followedBy").and_then(|f| f.get(0)).and_then(|g| g.as_str()) {
                        gid = next.to_string();
                        applied_peers = 0; // the new download gets the limit again
                        it.size.store(0, Relaxed);
                        it.done.store(0, Relaxed);
                        continue;
                    }
                    // the real folder / file name the torrent tool made, so "Open folder" and "Delete" find it
                    if let Ok(fl) = self.rpc_call(port, &secret, "aria2.getFiles", vec![serde_json::json!(gid)]).await {
                        let work_dir = stage.clone().unwrap_or_else(|| it.dir.clone());
                        let base = work_dir.to_string_lossy().replace('\\', "/");
                        let base = base.trim_end_matches('/').to_string();
                        if let Some(pth) = fl.get(0).and_then(|f| f.get("path")).and_then(|x| x.as_str()) {
                            let pth = pth.replace('\\', "/");
                            let rel = pth.strip_prefix(base.as_str()).unwrap_or(pth.as_str()).trim_start_matches('/').to_string();
                            if let Some(top) = rel.split('/').next() {
                                if safe_join(&work_dir, top).map(|p| p.exists()).unwrap_or(false) {
                                    *it.name.lock().unwrap() = top.to_string();
                                    it.bt_known.store(true, Relaxed);
                                }
                            }
                        }
                    }
                    break;
                }
                "error" => {
                    let m = st.get("errorMessage").and_then(|x| x.as_str()).unwrap_or("the torrent failed");
                    bail!("{}", m);
                }
                "removed" => bail!("the torrent was removed"),
                _ => {}
            }
        }
        if !unsel.is_empty() {
            if let Ok(t) = tokio::fs::read_to_string(&pre_file).await {
                let before: std::collections::HashSet<&str> = t.lines().collect();
                for p in &unsel {
                    if !before.contains(p.to_string_lossy().as_ref()) {
                        rm_any(p).await;
                        let mut d = p.parent();
                        while let Some(dd) = d {
                            if dd == it.dir.as_path() || !dd.starts_with(&it.dir) || fs::remove_dir(dd).is_err() {
                                break;
                            }
                            d = dd.parent();
                        }
                    }
                }
            }
            let _ = tokio::fs::remove_file(&pre_file).await;
        }
        if let (Some(st), Some(d)) = (&stage, &data) {
            let chosen: std::collections::HashSet<u32> = sel_now.split(',').filter_map(|x| x.trim().parse::<u32>().ok()).collect();
            let mut all_ok = true;
            if let Some((_, files)) = torrent_files(d) {
                for f in files.iter().filter(|f| chosen.contains(&f.idx)) {
                    // both ends are built from the torrent's own path: a chosen file that would land outside
                    // the download folder (or be read from outside the work folder) is not moved, and the
                    // work folder is kept so the user can see what the torrent tried to do
                    let (Some(src), Some(dst)) = (safe_join(st, &f.path), safe_join(&it.dir, &f.path)) else {
                        all_ok = false;
                        continue;
                    };
                    if let Some(par) = dst.parent() {
                        let _ = tokio::fs::create_dir_all(par).await;
                    }
                    if tokio::fs::rename(&src, &dst).await.is_err() {
                        match tokio::fs::copy(&src, &dst).await {
                            Ok(_) => {
                                let _ = tokio::fs::remove_file(&src).await;
                            }
                            Err(_) => all_ok = false,
                        }
                    }
                }
            }
            if !all_ok {
                bail!("could not move the downloaded files out of the work folder: {}", st.display());
            }
            rm_any(st).await;
        }
        let sz = it.size.load(Relaxed).max(it.done.load(Relaxed));
        it.size.store(sz, Relaxed);
        it.done.store(sz, Relaxed);
        it.seeds.store(0, Relaxed);
        it.peers.store(0, Relaxed);
        it.mark_completed();
        Ok(())
    }
}

fn ctx(mut r: reqwest::RequestBuilder, it: &Item) -> reqwest::RequestBuilder {
    if let Ok(v) = header::HeaderValue::from_str(&it.referer) {
        if !it.referer.is_empty() {
            r = r.header(header::REFERER, v);
        }
    }
    let cookie = it.cookie.lock().unwrap().clone();
    if !cookie.is_empty() {
        if let Ok(v) = header::HeaderValue::from_str(&cookie) {
            r = r.header(header::COOKIE, v);
        }
    }
    r
}

fn asm_lock() -> &'static tokio::sync::Mutex<()> {
    static L: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    L.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[allow(clippy::too_many_arguments)]
async fn worker(
    client: Client,
    it: Arc<Item>,
    blocks: Arc<Vec<(u64, u64)>>,
    next: Arc<AtomicUsize>,
    tdir: PathBuf,
    ranged: bool,
    total: u64,
    abort: Arc<AtomicBool>,
    slots: Arc<AtomicUsize>,
    base: usize,
) -> Result<()> {
    loop {
        let i = next.fetch_add(1, Relaxed);
        if i >= blocks.len() {
            return Ok(());
        }
        let (s, e) = blocks[i];
        let part = tdir.join(format!("{i}.part"));
        let blen = if ranged { e - s + 1 } else { 0 };
        let mut tries = 0u64;
        loop {
            if it.ctl.load(Relaxed) != RUN || abort.load(Relaxed) {
                return Ok(());
            }
            // wait for a connection slot (the share of this download changes when other downloads start or end)
            let Some(rank) = acquire(&slots, base, &it, &abort).await else { return Ok(()) };
            let res = fetch_block(&client, &it, s, e, &part, blen, ranged, total, &abort, rank, base).await;
            slots.fetch_sub(1, Relaxed);
            match res {
                Ok(()) => {
                    if !ranged {
                        break;
                    }
                    let l = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
                    if l >= blen {
                        break;
                    }
                    // not finished: this connection stepped aside for another download, it continues later
                }
                Err(err) => {
                    tries += 1;
                    if tries >= 6 || is_expired_err(&err) {
                        abort.store(true, Relaxed);
                        return Err(err);
                    }
                    for _ in 0..(tries * 10) {
                        if it.ctl.load(Relaxed) != RUN || abort.load(Relaxed) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_block(
    client: &Client,
    it: &Item,
    s: u64,
    e: u64,
    part: &Path,
    blen: u64,
    ranged: bool,
    total: u64,
    abort: &AtomicBool,
    rank: usize,
    base: usize,
) -> Result<()> {
    let have = if ranged { tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0) } else { 0 };
    if ranged && have >= blen {
        return Ok(());
    }
    let mut req = ctx(client.get(it.link()), it);
    if ranged {
        req = req.header(header::RANGE, format!("bytes={}-{}", s + have, e));
    }
    let resp = req.send().await?;
    let st = resp.status();
    if ranged && st != StatusCode::PARTIAL_CONTENT {
        bail!("server ignored the range request (HTTP {})", st.as_u16());
    }
    if !st.is_success() {
        bail!("HTTP {}", st.as_u16());
    }
    if ranged {
        // before a single byte is written: this piece must start where the part left off and belong to
        // a file of the probed size. A 206 from the wrong offset appended here would corrupt the file
        // silently; refusing it lets the worker ask again, and fail honestly if it keeps happening.
        check_content_range(resp.headers(), s + have, if total > 0 { Some(total) } else { None })?;
    } else if st == StatusCode::PARTIAL_CONTENT {
        // no range was asked for, so a partial answer is a piece of something, never the whole file
        bail!("the server answered with the wrong part of the file (Content-Range: {})", resp.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).unwrap_or("missing"));
    }
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(ranged)
        .write(!ranged)
        .truncate(!ranged)
        .open(part)
        .await?;
    let mut w = tokio::io::BufWriter::with_capacity(64 << 10, file);
    let mut stream = resp.bytes_stream();
    let mut written = have;
    loop {
        // wait for data in short slices so Pause / Delete react at once even on a stalled connection
        let idle = std::time::Instant::now();
        let next = loop {
            match tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
                Ok(v) => break v,
                Err(_) => {
                    if it.ctl.load(Relaxed) != RUN || abort.load(Relaxed) {
                        w.flush().await?;
                        return Ok(());
                    }
                    if idle.elapsed() > Duration::from_secs(30) {
                        let _ = w.flush().await;
                        bail!("connection timed out");
                    }
                }
            }
        };
        let Some(chunk) = next else { break };
        let chunk = match chunk {
            Ok(c) => c,
            Err(err) => {
                let _ = w.flush().await;
                return Err(err.into());
            }
        };
        if ranged && written + chunk.len() as u64 > blen {
            let take = (blen - written) as usize;
            w.write_all(&chunk[..take]).await?;
            it.done.fetch_add(take as u64, Relaxed);
            written = blen;
            break;
        }
        w.write_all(&chunk).await?;
        written += chunk.len() as u64;
        it.done.fetch_add(chunk.len() as u64, Relaxed);
        throttle_item(it, chunk.len()).await;
        if ranged && rank >= fair_conns(base) {
            // other downloads are running too: step aside, the block is resumed from here later
            w.flush().await?;
            return Ok(());
        }
        if it.ctl.load(Relaxed) != RUN || abort.load(Relaxed) {
            w.flush().await?;
            return Ok(());
        }
    }
    w.flush().await?;
    if ranged && written < blen {
        bail!("connection closed early");
    }
    Ok(())
}

/// Append the parts into the final file (written as *.shadowstep-tmp then renamed). Parts are deleted every 256 MB after an fsync.
fn assemble(parts: Vec<(PathBuf, u64)>, out_path: &Path) -> std::io::Result<()> {
    if parts.len() == 1 && parts[0].1 == u64::MAX && fs::rename(&parts[0].0, out_path).is_ok() {
        return Ok(());
    }
    let tmp_out = out_path.with_extension("shadowstep-tmp");
    // 256 KB each way: the copy is sequential and the parts are read in 256 KB pieces anyway, so
    // the 1 MB buffers only added 2 MB of peak memory to a step that runs while the window is up
    let mut out = std::io::BufWriter::with_capacity(256 << 10, File::create(&tmp_out)?);
    let mut buf = vec![0u8; 256 << 10];
    let mut pend: Vec<PathBuf> = Vec::new();
    let mut pend_bytes = 0u64;
    for (p, len) in &parts {
        let mut f = File::open(p)?.take(*len);
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            pend_bytes += n as u64;
        }
        pend.push(p.clone());
        if pend_bytes >= (256 << 20) {
            out.flush()?;
            out.get_ref().sync_data()?;
            for q in pend.drain(..) {
                let _ = fs::remove_file(q);
            }
            pend_bytes = 0;
        }
    }
    let file = out.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_out, out_path)?;
    for q in pend {
        let _ = fs::remove_file(q);
    }
    Ok(())
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    // the name came from the server / the link: one plain component inside `dir`, or its sanitized form, so the
    // finished file can never be written outside the folder the user picked
    let owned;
    let name = if name.contains(['/', '\\']) || safe_join(dir, name).is_none() {
        owned = sanitize(name);
        if owned.is_empty() { "download" } else { &owned }
    } else {
        name
    };
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    let mut i = 1;
    loop {
        let c = dir.join(format!("{stem} ({i}){ext}"));
        if !c.exists() {
            return c;
        }
        i += 1;
    }
}

fn pct_decode(s: &str) -> String {
    fn hex(c: u8) -> Option<u8> {
        (c as char).to_digit(16).map(|d| d as u8)
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize(n: &str) -> String {
    let cleaned: String = n
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim().to_string();
    cleaned.chars().take(150).collect()
}

/// The name a sniffed download lands under: the address's own name, always a video file, and the join of two tracks
/// is an mp4 whatever the two parts were called.
fn sniffed_name(url: &str, merged: bool) -> String {
    let n = name_from_url(url);
    let base = if n.is_empty() { "video".to_string() } else { n };
    let stem = match base.rsplit_once('.') {
        Some((s, e)) if !e.is_empty() && e.chars().count() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric()) => s.to_string(),
        _ => base.clone(),
    };
    if merged {
        format!("{stem}.mp4")
    } else if stem == base {
        format!("{base}.mp4")
    } else {
        base
    }
}

pub fn name_from_url(u: &str) -> String {
    let p = u.split(['?', '#']).next().unwrap_or(u);
    let last = p.rsplit('/').next().unwrap_or("");
    let n = sanitize(&pct_decode(last));
    if n.is_empty() {
        "download".to_string()
    } else {
        n
    }
}

/// One link, without downloading it: the name the server itself gives (Content-Disposition, else the last part of
/// the URL it finally lands on) and the file's size. An empty name means the server did not say, so the caller falls
/// back to the URL's own name. Shared by the "new download" window and by a whole Grab links batch.
async fn probe_link(c: &Client, url: &str, referer: &str, cookie: &str, secs: u64) -> Result<(String, u64)> {
    let mut req = c.get(url).header(header::RANGE, "bytes=0-0");
    if !referer.is_empty() {
        req = req.header(header::REFERER, referer);
    }
    if !cookie.is_empty() {
        req = req.header(header::COOKIE, cookie);
    }
    let resp = tokio::time::timeout(Duration::from_secs(secs), req.send()).await??;
    let st = resp.status();
    let fname = resp.headers().get(header::CONTENT_DISPOSITION).and_then(|v| v.to_str().ok()).and_then(parse_cd);
    let total = if st == StatusCode::PARTIAL_CONTENT {
        // the same check as the download probe: byte 0 was asked for, and the size shown in the
        // window must be that file's size, not whatever piece the server chose to describe
        check_content_range(resp.headers(), 0, None)?.total.unwrap_or(0)
    } else if st.is_success() {
        resp.content_length().unwrap_or(0)
    } else {
        bail!("HTTP {}", st.as_u16());
    };
    let name = fname.map(|f| sanitize(&f)).filter(|f| !f.is_empty()).unwrap_or_else(|| name_from_url(resp.url().as_str()));
    Ok((name, total))
}

fn parse_cd(v: &str) -> Option<String> {
    let low = v.to_ascii_lowercase();
    if let Some(i) = low.find("filename*=") {
        let rest = v[i + 10..].split(';').next()?.trim();
        let rest = rest.splitn(3, '\'').nth(2).unwrap_or(rest);
        return Some(pct_decode(rest.trim_matches('"')));
    }
    if let Some(i) = low.find("filename=") {
        let rest = v[i + 9..].split(';').next()?.trim().trim_matches('"');
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_limits_are_decimal_and_rates_are_exact_bytes() {
        // 1 KB/s = 1000 B/s and 1 MB/s = 1000 KB/s, in storage and on the wire
        assert_eq!(KB_BPS, 1000);
        assert_eq!(aria_rate(0), "0");
        assert_eq!(aria_rate(500 * KB_BPS), "500000");
        assert_eq!(aria_rate(1000 * KB_BPS), "1000000"); // not aria2's "1M" = 1048576
    }

    #[test]
    fn helper_share_splits_the_global_limit() {
        let g = 10_000_000; // 10 MB/s
        assert_eq!(helper_share_bps(0, g, 1, false, false), g);
        assert_eq!(helper_share_bps(0, g, 2, false, false), g / 2);
        assert_eq!(helper_share_bps(0, g, 2, true, true), g / 4);
        // a lower own limit still wins; no global limit leaves the own cap alone
        assert_eq!(helper_share_bps(1_000_000, g, 1, false, false), 1_000_000);
        assert_eq!(helper_share_bps(1_000_000, 0, 3, true, true), 1_000_000);
        assert_eq!(helper_share_bps(0, 0, 3, true, true), 0);
    }

    #[test]
    fn category_cap_is_what_the_helpers_left() {
        let g = 10_000_000;
        assert_eq!(category_cap_bps(g, 0, false), g);
        assert_eq!(category_cap_bps(g, g / 2, false), g / 2);
        assert_eq!(category_cap_bps(g, g / 2, true), g / 4);
        assert_eq!(category_cap_bps(0, 0, true), 0);
        // helpers momentarily over their share: crawl at the floor, never unlimited
        assert_eq!(category_cap_bps(g, g + 1, false), KB_BPS);
    }

    #[test]
    fn safe_join_accepts_a_normal_nested_torrent_path() {
        let base = Path::new("downloads");
        assert_eq!(
            safe_join(base, "Album/Disc 1/track.flac"),
            Some(base.join("Album").join("Disc 1").join("track.flac"))
        );
        assert_eq!(safe_join(base, "movie.mkv"), Some(base.join("movie.mkv")));
        // dots inside a component are a name, not a step up
        assert_eq!(safe_join(base, ".hidden/a..b"), Some(base.join(".hidden").join("a..b")));
    }

    #[test]
    fn safe_join_refuses_paths_that_escape_the_base() {
        let base = Path::new("downloads");
        for rel in [
            "../secret.txt",
            "..\\secret.txt",
            "Album/../../secret.txt",
            "Album\\..\\..\\secret.txt",
            "/etc/passwd",
            "\\Windows\\evil.exe",
            "C:\\Windows\\evil.exe",
            "C:/Windows/evil.exe",
            "C:evil.exe",
            "\\\\server\\share\\evil.exe",
        ] {
            assert_eq!(safe_join(base, rel), None, "{rel} must be refused");
        }
    }

    #[test]
    fn safe_join_refuses_empty_and_dot_components() {
        let base = Path::new("downloads");
        for rel in ["", ".", "..", "./movie.mkv", "Album/./track.flac", "Album//track.flac", "Album/", "/"] {
            assert_eq!(safe_join(base, rel), None, "{rel:?} must be refused");
        }
    }

    #[test]
    fn safe_join_refuses_windows_aliases() {
        let base = Path::new("downloads");
        // Windows strips a trailing dot or space, and a colon names a drive or an alternate stream:
        // none of these may mean something other than what they read as
        for rel in [".. /secret.txt", ".../secret.txt", "Album/.. ", "movie.mkv:hidden", "Album/track.flac."] {
            assert_eq!(safe_join(base, rel), None, "{rel:?} must be refused");
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("shadowstep-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn legacy_dirs_are_only_ours_when_their_contents_prove_it() {
        let parts = scratch("parts");
        fs::write(parts.join("meta"), "1,2").unwrap();
        fs::write(parts.join("0.part"), "x").unwrap();
        assert!(legacy_parts_dir(&parts));
        // one foreign file and it may be the user's folder: hands off
        fs::write(parts.join("photo.jpg"), "x").unwrap();
        assert!(!legacy_parts_dir(&parts));
        let _ = fs::remove_dir_all(&parts);

        let preview = scratch("preview");
        assert!(!legacy_preview_dir(&preview)); // empty proves nothing
        fs::write(preview.join("abc.torrent"), "x").unwrap();
        assert!(legacy_preview_dir(&preview));
        let _ = fs::remove_dir_all(&preview);
    }

    #[test]
    fn part_meta_round_trips_with_validators() {
        // both validators contain commas: they must survive as their own lines, never as fields
        let m = PartMeta {
            total: 1_000_000,
            block: 262_144,
            etag: Some("\"abc,def\"".to_string()),
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string()),
        };
        let text = format_part_meta(&m);
        assert!(text.starts_with("1000000,262144\n"), "{text}");
        assert_eq!(parse_part_meta(&text), Some(m));
    }

    #[test]
    fn part_meta_reads_the_old_format_without_validators() {
        // a resume started by an older build: size and block size, nothing else, still usable
        let m = parse_part_meta("1000000,262144").unwrap();
        assert_eq!((m.total, m.block), (1_000_000, 262_144));
        assert_eq!(m.etag, None);
        assert_eq!(m.last_modified, None);
        // and writing it back without validators is byte-identical to the old format
        assert_eq!(format_part_meta(&m), "1000000,262144");
    }

    #[test]
    fn part_meta_rejects_nonsense() {
        for t in ["", "abc", "1000", "1000,0", "1000,-1", ",262144"] {
            assert_eq!(parse_part_meta(t), None, "{t:?}");
        }
        // an unknown line is ignored, so a future field cannot break resume here
        let m = parse_part_meta("1000,100\nfuture-field:whatever").unwrap();
        assert_eq!(m.block, 100);
    }

    #[test]
    fn validators_only_contradict_when_both_sides_have_them() {
        let saved = PartMeta { total: 10, block: 5, etag: Some("\"v1\"".into()), last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".into()) };
        assert!(validators_match(&saved, Some("\"v1\""), Some("Wed, 21 Oct 2015 07:28:00 GMT")));
        // weak and strong spellings of the same tag are the same file
        assert!(validators_match(&saved, Some("W/\"v1\""), None));
        // either one changing means the file changed, even at the same size
        assert!(!validators_match(&saved, Some("\"v2\""), Some("Wed, 21 Oct 2015 07:28:00 GMT")));
        assert!(!validators_match(&saved, Some("\"v1\""), Some("Thu, 22 Oct 2015 07:28:00 GMT")));
        // a server that sends neither now has said nothing: the parts stay
        assert!(validators_match(&saved, None, None));
        // an old meta file with no validators never contradicts a probe that has them
        let old = PartMeta { total: 10, block: 5, etag: None, last_modified: None };
        assert!(validators_match(&old, Some("\"v9\""), Some("Thu, 22 Oct 2015 07:28:00 GMT")));
    }

    #[test]
    fn content_range_parses_what_servers_send() {
        assert_eq!(parse_content_range("bytes 0-0/1000"), Some(ContentRange { start: 0, end: 0, total: Some(1000) }));
        assert_eq!(parse_content_range("bytes 500-999/1000"), Some(ContentRange { start: 500, end: 999, total: Some(1000) }));
        assert_eq!(parse_content_range("bytes 500-999/*"), Some(ContentRange { start: 500, end: 999, total: None }));
        assert_eq!(parse_content_range("Bytes 500-999/1000").map(|c| c.start), Some(500));
        assert_eq!(parse_content_range(" bytes 500 - 999 / 1000 ").map(|c| c.end), Some(999));
    }

    #[test]
    fn content_range_rejects_nonsense() {
        for t in [
            "",
            "bytes */1000",      // the 416 form: not a piece of the file
            "bytes 999-500/1000", // end before start
            "bytes 0-1000/1000",  // end at the total: that byte does not exist
            "bytes 0-0/0",
            "items 0-0/1000",
            "bytes a-b/1000",
            "bytes 0-0/xyz",
            "0-0/1000",
        ] {
            assert_eq!(parse_content_range(t), None, "{t:?}");
        }
    }

    #[test]
    fn content_range_must_start_where_asked_and_match_the_size() {
        let ok = parse_content_range("bytes 500-999/1000").unwrap();
        assert!(content_range_ok(&ok, 500, Some(1000)));
        // a shorter piece than asked for is still the right piece, continued from where it stops
        let short = parse_content_range("bytes 500-599/1000").unwrap();
        assert!(content_range_ok(&short, 500, Some(1000)));
        // from the wrong offset, or for a file of another size: refused before anything is written
        assert!(!content_range_ok(&ok, 0, Some(1000)));
        assert!(!content_range_ok(&ok, 500, Some(2000)));
        // a server that will not state the total is taken at its start alone
        let unknown = parse_content_range("bytes 500-999/*").unwrap();
        assert!(content_range_ok(&unknown, 500, Some(1000)));
        assert!(!content_range_ok(&unknown, 501, Some(1000)));
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let dir = scratch("atomic");
        let p = dir.join("settings.json");
        write_file_atomic(&p, b"{\"a\":1}").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"a\":1}");
        write_file_atomic(&p, b"{\"a\":2}").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"a\":2}");
        let left: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, vec!["settings.json".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_update_keeps_other_keys_and_creates_a_missing_file() {
        let dir = scratch("settings-keep");
        let p = dir.join("settings.json");
        update_settings_json(&p, |j| {
            j.insert("upd".into(), serde_json::json!(false));
        })
        .unwrap();
        update_settings_json(&p, |j| {
            j.insert("cols".into(), serde_json::json!("1,2,3"));
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["upd"], serde_json::json!(false));
        assert_eq!(v["cols"], serde_json::json!("1,2,3"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_update_never_touches_a_file_it_cannot_parse() {
        let dir = scratch("settings-broken");
        let p = dir.join("settings.json");
        for broken in ["{not json", "[1,2,3]", "\"a string\""] {
            fs::write(&p, broken).unwrap();
            let r = update_settings_json(&p, |j| {
                j.insert("upd".into(), serde_json::json!(false));
            });
            assert!(r.is_err(), "{broken:?} must be refused");
            assert_eq!(fs::read_to_string(&p).unwrap(), broken, "the file must be left exactly as it was");
        }
        // an empty file holds no settings to lose (an old build killed mid-write could leave one):
        // it starts again from an empty object instead of refusing forever
        fs::write(&p, "").unwrap();
        update_settings_json(&p, |j| {
            j.insert("upd".into(), serde_json::json!(false));
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_ok_spots_a_broken_tool() {
        let dir = scratch("tool");
        let exe = dir.join("yt-dlp.exe");
        assert!(!tool_ok(&exe, 4)); // missing
        fs::write(&exe, "").unwrap();
        assert!(!tool_ok(&exe, 4)); // zero bytes
        fs::write(&exe, "<html>not a tool</html>").unwrap();
        assert!(!tool_ok(&exe, 4)); // an error page under the tool's name
        fs::write(&exe, b"MZ....").unwrap();
        assert!(tool_ok(&exe, 4));
        assert!(!tool_ok(&exe, 1 << 20)); // truncated
        let _ = fs::remove_dir_all(&dir);
    }
}
