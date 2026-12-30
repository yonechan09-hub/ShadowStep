// ShadowStep browser extension (Chrome / Brave / Edge / Firefox)
const api = globalThis.browser ?? globalThis.chrome;
const DEFAULTS = { port: 6819, token: "", enabled: true, shiftBypass: true, pausedHosts: [], vq: 0 };
const handled = new Set();

// --- Firefox: stop the request at the network layer, so Firefox never starts its own download ---
// (Firefox MV2 allows blocking webRequest. Chrome MV3 does not, so everything below stays inactive there
//  and Chrome keeps using downloads.onCreated / onDeterminingFilename exactly as before.)
const IS_MV2 = (() => { try { return api.runtime.getManifest().manifest_version === 2; } catch (e) { return false; } })();
// Chrome MV3 still has observational webRequest (with the webRequest permission): responses can be watched, they just
// cannot be cancelled. So the sniffer runs in both browsers and only the download interception is Firefox-only.
const CAN_BLOCK = IS_MV2;
// Chrome stops an idle background after about thirty seconds, and everything held in memory goes with it, so the
// per-tab list is mirrored into session storage there.
const SESS = (() => { try { return api.storage && api.storage.session ? api.storage.session : null; } catch (e) { return null; } })();
// settings the blocking listener needs synchronously (it may not await anything)
const cache = { ...DEFAULTS };
async function refreshCache() {
  try { Object.assign(cache, await cfg()); } catch (e) {}
}
refreshCache();
try { api.storage.onChanged.addListener(() => refreshCache()); } catch (e) {}

// A site the user paused in the popup: nothing is taken there and the video button never appears. The list is
// kept in storage.local, which is the same API in Firefox MV2 and Chrome MV3, and read from the copy that is
// refreshed on every storage change, so the change takes effect on the next request without a page reload.
function hostKey(h) {
  return String(h || "").toLowerCase().replace(/^www\./, "").replace(/\.$/, "");
}
function isPaused(list, ...urls) {
  const keys = (Array.isArray(list) ? list : []).map(hostKey).filter(Boolean);
  if (!keys.length) return false;
  return urls.some((u) => {
    const h = hostKey(hostOf(u || ""));
    return !!h && keys.some((k) => h === k || h.endsWith("." + k));
  });
}

// What pause and enabled mean, everywhere (background, content script, popup):
// - pausedHosts: that site is out completely. No automatic capture, no remembering its media, and no manual
//   command either (context menu, video button, drop zone, popup video button, magnet link): ShadowStep is
//   never contacted for anything from that site.
// - enabled=false: only automatic capture stops (browser downloads, the Firefox network block, magnet-link
//   hijacking, remembering media). An explicit manual command still works, because the user just asked for
//   ShadowStep by name; the toggle's own label is "Send browser downloads to ShadowStep", the automatic path.

// Is ShadowStep answering right now? Only then is it safe to cancel a request: if the app is not
// running the browser must keep the download, so the user never loses a file.
const alive = { until: 0 };
async function pingApp() {
  const c = await cfg();
  if (!c.enabled || !c.token) { alive.until = 0; return; }
  const r = await call(c, "/ping");
  alive.until = r.ok ? Date.now() + 15000 : 0; // a wrong token (bad-token) counts as not answering: never cancel
}
if (IS_MV2) { // Chrome MV3 must not keep a service worker awake just for this
  pingApp();
  setInterval(pingApp, 10000);
}

// One explicit state per URL, instead of two sets that could both claim it:
// - "taken": we cancelled the request / are handing it to ShadowStep, so a browser download entry for it is a
//   leftover to erase.
// - "handed-back": ShadowStep refused it and we started a replacement browser download ourselves, so that
//   entry is the user's file and must never be cancelled or erased. Handed-back replaces taken, and every
//   check tests handed-back FIRST, so the replacement can never be mistaken for the leftover.
// Remaining limit: the state is keyed by URL alone (a download item carries no request id to link it to the
// request we cancelled), so a genuinely new download of the very same URL inside the 20 s window is treated
// as the same one. After handed-back that only means the browser keeps it (the safe direction); a taken mark
// is consumed when its leftover entry is erased, and cleared when the hand-over fails.
const urlState = new Map(); // url -> { state: "taken" | "handed-back", at, owner }
function setUrlState(url, state, owner) {
  if (!url) return;
  urlState.set(url, { state, at: Date.now(), owner: owner || null });
  if (urlState.size > 100) urlState.delete(urlState.keys().next().value);
}
function markTaken(url, owner) { setUrlState(url, "taken", owner); }
function markHandedBack(url) { setUrlState(url, "handed-back", null); }
function urlStateOf(url) {
  const s = urlState.get(url);
  if (!s) return "";
  if (Date.now() - s.at > 20000) { urlState.delete(url); return ""; }
  return s.state;
}
function wasTaken(url) { return urlStateOf(url) === "taken"; }
function isHandedBack(url) { return urlStateOf(url) === "handed-back"; }
// Only the attempt that marked it may unmark it, so a failed hand-over cannot clear another attempt's mark.
function clearTaken(url, owner) {
  const s = urlState.get(url);
  if (s && s.state === "taken" && (owner === undefined || s.owner === owner)) urlState.delete(url);
}

// request types that can turn into a download; everything else (media, xhr, images, scripts) is a page load
const DL_TYPES = new Set(["main_frame", "sub_frame", "object", "object_subrequest", "other"]);
const BINARY_TYPE = /^(application\/(octet-stream|force-download|x-download|download|x-bittorrent|x-msdownload|x-msi|x-apple-diskimage|vnd\.android\.package-archive|zip|x-7z-compressed|x-rar-compressed|x-tar|gzip|x-gzip|x-zip-compressed)|binary\/octet-stream)/i;

function headerVal(headers, name) {
  const h = (headers || []).find((x) => (x.name || "").toLowerCase() === name);
  return h ? h.value || "" : "";
}
function filenameFromDisposition(cd) {
  if (!cd) return "";
  const star = /filename\*\s*=\s*([^;]+)/i.exec(cd);
  if (star) {
    let v = star[1].trim().replace(/^"|"$/g, "");
    const m = /^[^']*'[^']*'(.*)$/.exec(v);
    if (m) v = m[1];
    try { return decodeURIComponent(v); } catch (e) { return v; }
  }
  const plain = /filename\s*=\s*("([^"]*)"|[^;]+)/i.exec(cd);
  if (plain) return (plain[2] != null ? plain[2] : plain[1]).trim();
  return "";
}
function isOwnUrl(u) {
  return /^https?:\/\/(127\.0\.0\.1|localhost)(:|\/|$)/i.test(u || "");
}

// Shift state, read synchronously (the content script has already told us before the request goes out).
// This only PEEKS: the pending bypass is used up in doIntercept, so a request stopped here cannot eat the
// bypass that belongs to the download which follows it.
function peekBypass(url, tabId, referrer) {
  if (!cache.shiftBypass) return false;
  const now = Date.now();
  if (tabId != null && tabId >= 0) {
    const st = shiftTabs.get(tabId) || shiftTabs.get(openerOf.get(tabId));
    if (st && now - st < 60000) return true; // Shift is held in this tab right now
  }
  if (!pending) return false;
  if (now > pending.until) { pending = null; dbg("bypass expired"); return false; }
  if (pending.url && pending.url === url) return true;
  if (pending.tab != null && tabId != null && tabId >= 0 && (pending.tab === tabId || pending.tab === openerOf.get(tabId))) return true;
  const hd = regDomain(hostOf(url)) || regDomain(hostOf(referrer));
  if (pending.domain && hd && (hd === pending.domain || hd.endsWith("." + pending.domain))) return true;
  return false;
}
function setPending(url, tabId, domain) {
  pending = {
    url: url || "",
    tab: tabId != null && tabId >= 0 ? tabId : null,
    domain: domain || "",
    until: Date.now() + 5000, // a safety net only: a Shift+click whose download never comes
  };
}
function consumeBypass(url, tabId, referrer) {
  if (!peekBypass(url, tabId, referrer)) return false;
  if (pending) {
    dbg("bypass consumed: " + (pending.url || pending.domain || ("tab " + pending.tab)).slice(0, 60));
    pending = null;
  }
  return true;
}

// the request is stopped here; the file is handed to ShadowStep in the background
async function sendTaken(info) {
  const c = await cfg();
  markTaken(info.url, info.owner);
  // the settings may have changed between stopping the request and now: hand it back rather than send it
  const res = !c.enabled || !c.token || isPaused(c.pausedHosts, info.referer, info.url)
    ? { ok: false, why: !c.token ? "no-token" : !c.enabled ? "disabled" : "paused" }
    : await call(c, "/add", {
        url: info.url,
        referer: info.referer || "",
        cookie: await cookieHeader(info.url, info.storeId),
        filename: info.filename || "",
      });
  if (res.ok) {
    dbg("ShadowStep took (before Firefox): " + (info.filename || info.url).slice(0, 60));
    return;
  }
  // ShadowStep did not take it: give the download back to the browser instead of losing it. The handed-back
  // mark replaces the taken one BEFORE the replacement download starts, and onCreated checks it first.
  markHandedBack(info.url);
  try { api.downloads.download({ url: info.url, saveAs: false }); } catch (e) {}
  dbg("ShadowStep did not take it (" + res.why + "), browser took it: " + (info.filename || info.url).slice(0, 60));
}

// --- what the page itself fetched ---------------------------------------------------------------
// A site that plays from a blob: (Facebook's feed) never puts a file address anywhere in the page, so the only thing
// that can be downloaded is the request the page itself made. Every response already passes through the listener
// below, so they are written down here, per tab, and offered when he asks. Nothing is cancelled or changed: this only
// watches. The addresses are signed and short-lived, so an old one is never offered.
const MEDIA_TTL = 10 * 60 * 1000; // an entry older than this is not worth offering
const MEDIA_FRESH = 20 * 1000; // "the one he is looking at": fetched within this window of the click
const MEDIA_MAX = 40; // per tab
const mediaByTab = new Map(); // tabId -> [{ url, ct, kind, len, page, at }]

// Facebook says which track a stream address is for inside its efg parameter, and the content type does not say it: the
// audio track is served as video/mp4 exactly like the video. It also carries the video's own id, which is how a track is
// matched to the video he is looking at instead of to whichever request happened to arrive last.
function efgInfo(u) {
  try {
    const p = new URL(u).searchParams.get("efg");
    if (!p) return null;
    const b = p.replace(/-/g, "+").replace(/_/g, "/");
    const pad = b + "=".repeat((4 - (b.length % 4)) % 4);
    const o = JSON.parse(atob(pad));
    const tag = String(o.vencode_tag || "");
    const audio = /audio|heaac|aac/i.test(tag) && !/video|avc|h264|h265|vp9|av1/i.test(tag);
    return { vid: o.video_id ? String(o.video_id) : "", audio, tag, bitrate: Number(o.bitrate || 0) };
  } catch (e) {
    return null;
  }
}

// The player asks for byte ranges of one address, so a captured request is a few kilobytes out of the middle of a
// stream. The address without the range is the track itself, and that is what has to be handed on.
function trackAddress(u) {
  try {
    const x = new URL(u);
    if (!x.searchParams.has("bytestart") && !x.searchParams.has("byteend")) return u;
    x.searchParams.delete("bytestart");
    x.searchParams.delete("byteend");
    return x.toString();
  } catch (e) {
    return u;
  }
}

function mediaKind(url, ct) {
  const e = efgInfo(url);
  if (e && e.vid) return e.audio ? "audio" : "video"; // the site's own word beats the content type
  if (/^audio\//i.test(ct)) return "audio";
  if (/mpegurl|dash\+xml/i.test(ct) || /\.(m3u8|mpd)(\?|#|$)/i.test(url)) return "manifest";
  if (/\.(m4a|mp4a|aac|mp3|ogg|flac|wav)(\?|#|$)/i.test(url)) return "audio";
  return "video";
}

function rememberMedia(details) {
  try {
    // remembering is automatic capture: it stops when the extension is disabled, when there is no token to
    // ever send with, and on a paused site. (It still fills while the app itself is closed, so a manual
    // command a moment later has something to offer.)
    if (!cache.enabled || !cache.token) return;
    if (isPaused(cache.pausedHosts, details.documentUrl, details.originUrl, details.url)) return;
    if (details.tabId == null || details.tabId < 0) return;
    const type = details.type || "";
    if (type === "main_frame" || type === "sub_frame") return; // a page is not a video
    const ct = (headerVal(details.responseHeaders, "content-type") || "").toLowerCase();
    const isMedia = /^(video|audio)\//i.test(ct) || /mpegurl|dash\+xml/i.test(ct);
    if (!isMedia) return; // a page, a script, an image: not this
    const url = trackAddress(details.url);
    const at = Date.now();
    // a fragment says how far into the track it is, which is the only size hint there is for a track still buffering
    let len = Number(headerVal(details.responseHeaders, "content-length") || 0) || 0;
    try {
      const be = Number(new URL(details.url).searchParams.get("byteend") || 0);
      if (be > 0) len = Math.max(len, be + 1);
    } catch (e) {}
    const efg = efgInfo(details.url);
    const list = mediaByTab.get(details.tabId) || [];
    const i = list.findIndex((r) => r.url === url);
    if (i >= 0) {
      list[i].at = at;
      list[i].len = Math.max(list[i].len || 0, len);
      if (ct) list[i].ct = ct;
      if (efg && efg.vid) list[i].vid = efg.vid;
      if (details.cookieStoreId) list[i].store = details.cookieStoreId;
    } else {
      list.push({ url, ct, kind: mediaKind(details.url, ct), len, vid: (efg && efg.vid) || "", page: details.documentUrl || details.originUrl || "", store: details.cookieStoreId || "", at });
    }
    list.sort((a, b) => a.at - b.at);
    mediaByTab.set(details.tabId, list.filter((r) => at - r.at <= MEDIA_TTL).slice(-MEDIA_MAX));
    saveTab(details.tabId);
  } catch (e) {}
}

function saveTab(tabId) {
  if (!SESS) return;
  try {
    const o = {};
    o["m:" + tabId] = mediaByTab.get(tabId) || [];
    SESS.set(o);
  } catch (e) {}
}

function forgetTab(tabId) {
  mediaByTab.delete(tabId);
  if (!SESS) return;
  try {
    SESS.remove("m:" + tabId);
  } catch (e) {}
}

async function loadTab(tabId) {
  if (mediaByTab.has(tabId) || !SESS) return;
  try {
    const k = "m:" + tabId;
    const got = await SESS.get(k);
    if (got && Array.isArray(got[k])) mediaByTab.set(tabId, got[k]);
  } catch (e) {}
}

// the newest candidate first: the preview he is looking at is the one still being fetched, and a preload for the next
// post in the feed was fetched earlier. Size only breaks a tie inside the same couple of seconds.
function sniffedCandidates(tabId) {
  const now = Date.now();
  const live = (mediaByTab.get(tabId) || []).filter((r) => now - r.at <= MEDIA_TTL);
  if (!live.length) return {};
  // the newest request names the video: a preview buffers in one burst, so the track that just asked for bytes is the
  // one on screen, and every other track of that same video belongs with it whatever its content type said
  live.sort((a, b) => b.at - a.at || (b.len || 0) - (a.len || 0));
  const newest = live[0];
  const sameVideo = newest.vid ? (r) => r.vid === newest.vid : (r) => now - r.at <= MEDIA_FRESH;
  const group = live.filter(sameVideo);
  const big = (list) => list.slice().sort((a, b) => (b.len || 0) - (a.len || 0));
  const vids = big(group.filter((r) => r.kind === "video"));
  const auds = big(group.filter((r) => r.kind === "audio"));
  const mans = big(group.filter((r) => r.kind === "manifest"));
  return { v: vids[0], alt: vids[1], a: auds[0], m: mans[0], vid: newest.vid };
}

// Nothing the page exposes can be downloaded here, so the request the page made is the only route. Returns
// { ok, why }: why is "no-candidate" when nothing was remembered, otherwise the call's own classification.
async function offerSniffed(c, tab, page, vq) {
  try {
    if (!tab || tab.id == null || tab.id < 0) return { ok: false, why: "no-candidate" };
    await loadTab(tab.id); // Chrome may have woken from sleep with an empty map
    const b = sniffedCandidates(tab.id);
    const cand = b.v || b.m;
    if (!cand) return { ok: false, why: "no-candidate" };
    const r = await call(c, "/sniff", {
      vq: typeof vq === "number" ? vq : undefined,
      url: cand.url,
      audio: cand.kind === "video" && b.a && b.a.url !== cand.url ? b.a.url : "",
      alt: b.alt ? b.alt.url : "",
      referer: page || "",
      cookie: await cookieHeader(cand.url, cand.store || tab.cookieStoreId),
    });
    dbg("sniffed offer: " + cand.kind + " vid=" + (b.vid || "?") + " audio=" + (b.a ? "yes" : "no") + " " + (r.ok ? "taken" : "refused (" + r.why + ")"));
    return { ok: !!r.ok, why: r.why || "" };
  } catch (e) {
    return { ok: false, why: "no-answer" };
  }
}

function onHeadersReceived(details) {
  try {
    rememberMedia(details); // before every early return; it gates itself on enabled / token / paused site
    // Chrome cannot cancel here, and a return value is ignored there: Chrome's own download goes ahead and
    // downloads.onCreated hands it over and cancels it. Recording the media above is all this listener does there.
    if (!CAN_BLOCK) return {};
    if (!cache.enabled || !cache.token) return {};
    if (isPaused(cache.pausedHosts, details.originUrl, details.documentUrl, details.url)) return {}; // paused site: Firefox keeps it
    if (!DL_TYPES.has(details.type)) return {};
    if (isOwnUrl(details.url) || isHandedBack(details.url)) return {};
    if (wasTaken(details.url)) return { cancel: true }; // the download event already handed this one over
    const cd = headerVal(details.responseHeaders, "content-disposition");
    const ct = headerVal(details.responseHeaders, "content-type");
    const byDisposition = /^\s*attachment/i.test(cd);
    if (!byDisposition && !BINARY_TYPE.test(ct)) return {}; // a normal page, a video stream, a script
    const referer = details.originUrl || details.documentUrl || "";
    if (peekBypass(details.url, details.tabId, referer)) {
      dbg("browser kept (Shift): " + (filenameFromDisposition(cd) || details.url).slice(0, 60));
      return {};
    }
    if (Date.now() > alive.until) return {}; // ShadowStep is not answering: Firefox downloads it normally
    const filename = filenameFromDisposition(cd);
    const owner = {}; // marks this attempt, so only it can clear its own taken mark
    markTaken(details.url, owner);
    sendTaken({ url: details.url, referer, filename, owner, storeId: details.cookieStoreId });
    return { cancel: true };
  } catch (e) {
    return {};
  }
}
try {
  if (api.webRequest && api.webRequest.onHeadersReceived) {
    api.webRequest.onHeadersReceived.addListener(
      onHeadersReceived,
      { urls: ["http://*/*", "https://*/*"] },
      CAN_BLOCK ? ["blocking", "responseHeaders"] : ["responseHeaders"]
    );
  }
} catch (e) {}

// one tab's list can never be offered to another: the key is the tab id, and it goes when the tab does, and when the
// tab loads a different page.
try {
  api.tabs.onRemoved.addListener((id) => forgetTab(id));
} catch (e) {}
try {
  if (api.webRequest && api.webRequest.onBeforeRequest) {
    api.webRequest.onBeforeRequest.addListener(
      (d) => {
        if (d.type === "main_frame" && d.tabId >= 0) forgetTab(d.tabId);
      },
      { urls: ["http://*/*", "https://*/*"] },
      []
    );
  }
} catch (e) {}

async function cfg() {
  const s = await api.storage.local.get(DEFAULTS);
  return { ...DEFAULTS, ...s };
}

// Every call answers a structured result: the app's own fields, plus ok and why.
//   why "bad-token": the app answered HTTP 401/403, so it is running and the token is wrong.
//   why "no-answer": timeout, connection refused, or any network failure: the app is not answering.
//   why "refused":   any other HTTP error, or the app answering ok:false (its own why is kept when it sent one).
// Callers must not treat these alike: a wrong token is fixed in the popup, a silent app is started, and
// neither is a reason to send the same thing again automatically.
async function call(c, path, body, waitMs) {
  const ctl = new AbortController();
  // the app answers a request at once, except the size probe: that one reads the page and takes seconds, so the
  // caller that knows it is waiting on a probe says how long it is willing to wait
  const timer = setTimeout(() => ctl.abort(), waitMs || 2500);
  try {
    const r = await fetch(`http://127.0.0.1:${c.port}${path}`, {
      method: body ? "POST" : "GET",
      headers: { "Content-Type": "application/json", "X-ShadowStep-Token": c.token },
      body: body ? JSON.stringify(body) : undefined,
      signal: ctl.signal,
    });
    if (r.status === 401 || r.status === 403) return { ok: false, why: "bad-token", status: r.status };
    if (!r.ok) return { ok: false, why: "refused", status: r.status };
    let data = null;
    try { data = await r.json(); } catch (e) {}
    if (!data || typeof data !== "object") return { ok: false, why: "refused", status: r.status };
    const out = { ...data };
    out.ok = data.ok !== false;
    out.why = out.ok
      ? (typeof data.why === "string" ? data.why : "")
      : (typeof data.why === "string" && data.why ? data.why : "refused");
    return out;
  } catch (e) {
    return { ok: false, why: "no-answer" }; // ShadowStep isn't running, or did not answer in time
  } finally {
    clearTimeout(timer);
  }
}

// Cookies for one address, from the tab's own cookie store when it has one: a Firefox container / private
// tab keeps its session in its own store, and the default store's cookies would be the wrong session (or
// none). Chrome tab objects carry no cookieStoreId, so there the store is simply not passed. getAll({url})
// only ever returns the cookies that would be sent to that address, nothing wider.
async function cookieHeader(url, storeId) {
  try {
    const q = { url };
    if (storeId && IS_MV2) q.cookieStoreId = storeId;
    const list = await api.cookies.getAll(q);
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch (e) {
    return "";
  }
}
async function storeIdOfTab(tabId) {
  try {
    if (tabId == null || tabId < 0 || !api.tabs.get) return "";
    const t = await api.tabs.get(tabId);
    return (t && t.cookieStoreId) || "";
  } catch (e) {
    return "";
  }
}

// quality picked for one download: 0 best, 1 = 1080p, 2 = 720p, 3 = 480p, 4 = audio only; anything else = the setting saved in ShadowStep
function cleanVq(v) {
  return Number.isInteger(v) && v >= 0 && v <= 4 ? v : undefined;
}

function baseName(p) {
  return (p || "").split(/[\\/]/).pop() || "";
}

function badge(text) {
  try {
    const act = api.action ?? api.browserAction;
    act.setBadgeText({ text });
    act.setBadgeBackgroundColor({ color: "#4F46E5" });
    setTimeout(() => act.setBadgeText({ text: "" }), 2500);
  } catch (e) {}
}

// Browser download -> ShadowStep. Only downloads that started in the last few seconds are taken,
// so old / resumed downloads in the browser's history never pop up when the browser opens.
const inflight = new Map();
// tabs where Shift is held right now (cleared on key up and on window blur)
const shiftTabs = new Map();
// ONE pending bypass, set by a Shift+click and used up by the first download that matches it.
// No time windows: after that single download everything goes to ShadowStep again.
let pending = null; // { url, tab, domain, until }
function regDomain(h) {
  const p = (h || "").split(".").filter(Boolean);
  if (p.length <= 2) return p.join(".");
  const t2 = p.slice(-2).join(".");
  return /^(co|com|org|net|gov|edu|ac)\.[a-z]{2}$/.test(t2) ? p.slice(-3).join(".") : t2;
}
function hostOf(u) {
  try { return new URL(u).hostname; } catch (e) { return ""; }
}
// new tab -> the tab that opened it: Shift held in the opener counts for the child's downloads
const openerOf = new Map();
try {
  api.tabs.onCreated.addListener((t) => {
    if (t.id != null && t.openerTabId != null) {
      openerOf.set(t.id, t.openerTabId);
      if (openerOf.size > 200) openerOf.delete(openerOf.keys().next().value);
    }
  });
  api.tabs.onRemoved.addListener((id) => openerOf.delete(id));
} catch (e) {}
// last decisions, shown in the popup so a missed Shift is visible instead of silent
async function dbg(msg) {
  try {
    const s = await api.storage.local.get({ dbg: [] });
    const list = Array.isArray(s.dbg) ? s.dbg : [];
    list.push(new Date().toLocaleTimeString() + " " + msg);
    while (list.length > 12) list.shift();
    await api.storage.local.set({ dbg: list });
  } catch (e) {}
}

async function doIntercept(item) {
  const c = await cfg();
  if (!c.enabled || !c.token) return false;
  const url = item.finalUrl || item.url;
  if (isPaused(c.pausedHosts, item.referrer, url)) {
    dbg("paused site, browser kept it: " + (baseName(item.filename) || url).slice(0, 60));
    return false;
  }
  if (isHandedBack(url) || isHandedBack(item.url)) return false; // we already gave this one back to the browser
  if (wasTaken(url) || wasTaken(item.url)) return false; // the request was already handed to ShadowStep
  if (c.shiftBypass) {
    let bypass = peekBypass(url, item.tabId, item.referrer || "");
    // Chrome's service worker can be asleep when the download event fires, so the page's "Shift is held"
    // message may still be on its way and gets a moment. Firefox's background page is always awake and the
    // message has already arrived, so waiting there would only let Firefox show its own download.
    if (!bypass && !IS_MV2) {
      for (let i = 0; i < 5 && !bypass; i++) {
        await new Promise((r) => setTimeout(r, 100));
        bypass = peekBypass(url, item.tabId, item.referrer || "");
      }
    }
    if (bypass) {
      consumeBypass(url, item.tabId, item.referrer || ""); // one download only
      dbg("browser kept (Shift): " + (baseName(item.filename) || url).slice(0, 60));
      return false;
    }
  }
  if (!/^https?:/i.test(url || "")) return false;
  if (item.state && item.state !== "in_progress") return false;
  const age = Date.now() - new Date(item.startTime).getTime();
  if (!(age >= 0 && age < 8000)) return false;
  markTaken(url, item.id);
  markTaken(item.url, item.id);
  const res = await call(c, "/add", {
    url,
    referer: item.referrer || "",
    cookie: await cookieHeader(url, await storeIdOfTab(item.tabId)),
    filename: baseName(item.filename),
  });
  if (res.ok) {
    // cancel, delete the file Firefox may already have written, then drop the entry from its list
    try { await api.downloads.cancel(item.id); } catch (e) {}
    try { await api.downloads.removeFile(item.id); } catch (e) {}
    try { await api.downloads.erase({ id: item.id }); } catch (e) {}
    dbg("ShadowStep took: " + (baseName(item.filename) || url).slice(0, 40) + " [" + (regDomain(hostOf(url)) || "?") + ", tab " + item.tabId + "]");
    return true;
  }
  // the hand-over failed: unmark, so this download (which the browser keeps) and a later one of the same
  // address are never mistaken for a leftover of ours
  clearTaken(url, item.id);
  clearTaken(item.url, item.id);
  if (res.why === "bad-token") dbg("wrong token, browser kept it: " + (baseName(item.filename) || url).slice(0, 60));
  return false; // ShadowStep did not take it: the browser keeps downloading normally
}

function intercept(item) {
  if (!inflight.has(item.id)) inflight.set(item.id, doIntercept(item).catch(() => false));
  return inflight.get(item.id);
}

api.downloads.onCreated.addListener((item) => {
  // Handed back FIRST: this is the replacement download we started ourselves after ShadowStep refused the
  // file, so it is the user's download and is never cancelled or erased. (onDeterminingFilename may still
  // ask doIntercept about it; that checks handed-back too and leaves it alone.)
  if (isHandedBack(item.url) || isHandedBack(item.finalUrl)) return;
  // Firefox still listed a download whose request we already cancelled: erase it, it is not ours
  if (wasTaken(item.url) || wasTaken(item.finalUrl)) {
    clearTaken(item.url);
    clearTaken(item.finalUrl);
    (async () => {
      try { await api.downloads.cancel(item.id); } catch (e) {}
      try { await api.downloads.removeFile(item.id); } catch (e) {}
      try { await api.downloads.erase({ id: item.id }); } catch (e) {}
    })();
    return;
  }
  intercept(item);
});

// Chrome / Brave / Edge: hold the browser's "Save as" window until ShadowStep has taken the download,
// so the browser never shows its own download for files ShadowStep handles.
if (api.downloads.onDeterminingFilename) {
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    intercept(item).then(() => suggest(), () => suggest());
    return true;
  });
}

const MEDIA_SITE_RE = /^https?:\/\/([a-z0-9-]+\.)*(youtube\.com|youtu\.be|vimeo\.com|dailymotion\.com|twitch\.tv|tiktok\.com|twitter\.com|x\.com|facebook\.com|instagram\.com|soundcloud\.com|reddit\.com)\//i;
// The button drawn over videos is YouTube only (the content script decides that). The page-level controls, the
// "Download this page's video" menu item and the popup button, work on any site: the app reads the page itself
// and says "No video on that page" when there is nothing on it.

api.runtime.onInstalled.addListener(async () => {
  try { await api.contextMenus.removeAll(); } catch (e) {}
  api.contextMenus.create({
    id: "shadowstep-link",
    title: "Download with ShadowStep",
    contexts: ["link", "video", "audio", "image"],
  });
  api.contextMenus.create({
    id: "shadowstep-gallery",
    title: "Download this gallery with ShadowStep",
    contexts: ["page", "frame", "link"],
  });
  api.contextMenus.create({
    id: "shadowstep-video",
    title: "Download this page's video with ShadowStep",
    contexts: ["page", "frame"],
  });
});

// One place decides what to send: a direct file, a magnet link, a video site page, or the best video the page loaded.
async function pickAndSend(c, { url, page, vq, video, src, fmt, storeId }) {
  const post = async (path, body) => {
    const r = await call(c, path, Object.assign({ url: "", referer: "", cookie: "", filename: "" }, body));
    return { ok: !!r.ok, why: r.why || "" };
  };
  url = url || "";
  if (/^magnet:/i.test(url)) return post("/add", { url });
  if (/^https?:/i.test(url)) {
    // `video` = the address is a video the tool should read itself (a manifest, or a page we decided to send)
    if (video || MEDIA_SITE_RE.test(url)) {
      return post("/media", { url, vq, fmt: fmt || "", src: src || "", referer: page || "", cookie: await cookieHeader(url, storeId) });
    }
    // the quality and the element's own address travel here too: a direct address is exactly the case where the
    // window used to open on "From Settings" because the field never left the extension
    return post("/add", { url, referer: page || "", cookie: await cookieHeader(url, storeId), vq, fmt: fmt || "", src: src || "" });
  }
  // Nothing fetchable was given: the button over a video, a blob: stream inside the player, or the page-video
  // menu item. The page is then the only thing worth sending, and the app decides what is on it. YouTube used to
  // be the only page allowed here because every other site had no way to read one; the app reads pages now.
  if (/^https?:/i.test(page || "")) {
    return post("/media", { url: page, vq, fmt: fmt || "", src: src || "", referer: page, cookie: await cookieHeader(page, storeId) });
  }
  return { ok: false, why: "refused" };
}

// A media file this address really is, so it can be downloaded as itself.
const DIRECT_MEDIA = /\.(mp4|m4v|webm|mov|mkv|m4a|mp3|aac|ogg|flac|wav)(\?|#|$)/i;
// A stream manifest: the video tool reads those itself, and a plain download would only save the playlist text.
const MANIFEST = /\.(m3u8|mpd)(\?|#|$)/i;

// What a right-click should send. A link or an image is the file itself. A video or audio element is different:
// its src is usually a signed CDN address that only the player can fetch, or a blob: stream, so what goes is the
// PAGE, exactly as if the address had been pasted into ShadowStep. A src that really is a file goes as itself,
// and a manifest goes to the video tool as itself.
// The address of the page the click happened on. The tab's own address is the one that carries the path and the
// query: a page URL that is only an origin ("https://www.facebook.com/") is not the address of a video, so the
// tab's is used instead whenever it says more.
function bareAddress(u) {
  try {
    const x = new URL(u);
    return (x.pathname === "/" || x.pathname === "") && !x.search && !x.hash;
  } catch (e) {
    return true;
  }
}
function pageHref(info, tab) {
  const tabUrl = (tab && tab.url) || "";
  const page = (info && info.pageUrl) || "";
  if (!page) return tabUrl;
  if (bareAddress(page) && tabUrl && !bareAddress(tabUrl)) return tabUrl;
  return page;
}

// A page address that is only the site itself (a feed, a home page): no path, nothing that names a video.
function bareOrigin(u) {
  return /^https?:\/\/[^/?#]+(?:\/)?(?:[?#].*)?$/i.test(u || "");
}
// He has not opened the video yet: a feed preview on a site that keeps the whole feed at the bare origin, where the
// element plays from a blob: the page itself made. There is no file address in that, so this is not a download
// attempt and nothing is sent: the click says what to do instead of coming back as a failure.
const OPEN_FIRST = "Open the video first";

function sendTarget(info, tab) {
  const page = pageHref(info, tab);
  if (info.menuItemId === "shadowstep-video") {
    // the page, as a video page: but a bare site address names no video, so the request the page made is looked for
    if (bareOrigin(page)) return { sniff: true, page, fallback: null };
    return { url: "", page };
  }
  const link = info.linkUrl || "";
  if (link) return { url: link, page }; // a real link is taken as it is
  const src = info.srcUrl || "";
  const media = info.mediaType === "video" || info.mediaType === "audio";
  // a real http(s) address for the media itself: worth sending even when the page is what we try first, because on a
  // site the video tool cannot read it is the only thing that identifies the file. A blob: one is useless outside
  // the page that made it.
  const usableSrc = /^https?:/i.test(src) ? src : "";
  // a bare-origin page names no video, so the request the page itself made is offered first, whatever the element's
  // address looks like (Chrome shows a plain https CDN address where Firefox shows blob:). That address is only the
  // second choice, sent as itself when nothing was recorded; the bare page is never the link.
  if (media && bareOrigin(page)) {
    const fallback = usableSrc ? (MANIFEST.test(src) ? { url: usableSrc, page, video: true } : { url: usableSrc, page }) : null;
    return { sniff: true, page, fallback };
  }
  if (media && src) {
    if (DIRECT_MEDIA.test(src)) return { url: src, page };
    if (MANIFEST.test(src)) return { url: src, page, video: true };
    return { url: "", page, src: usableSrc }; // a CDN address or a blob: stream: the page is what gets tried first
  }
  return { url: src, page }; // an image, or anything else: the address itself
}

// The menu path has no surface of its own: the sentence is drawn on the page, and the badge is only the fallback for
// a tab that cannot take it.
async function say(tab, text) {
  try {
    if (tab && tab.id != null && tab.id >= 0) {
      const r = await api.tabs.sendMessage(tab.id, { type: "say", text });
      if (r && r.ok) return true;
    }
  } catch (e) {}
  return false;
}
// The classified reason, said on the page; the badge is only the fallback when the page cannot take it.
async function sayWhy(tab, why) {
  const text =
    why === "bad-token" ? "Wrong token — check it in the ShadowStep popup" :
    why === "no-answer" ? "ShadowStep did not answer" :
    why === "paused" ? "Paused on this site" :
    why === "no-token" ? "Add the token in the ShadowStep popup" :
    "ShadowStep could not take it";
  const shown = await say(tab, text);
  badge(shown ? "" : "!");
}

api.contextMenus.onClicked.addListener(async (info, tab) => {
  const c = await cfg();
  if (!c.token) return badge("?");
  // a manual command: enabled=false does not block it, a paused site does (see the note at isPaused)
  const storeId = (tab && tab.cookieStoreId) || "";
  // a page (or link) that holds many pictures: ShadowStep fetches them all with its gallery tool
  if (info.menuItemId === "shadowstep-gallery") {
    const gurl = info.linkUrl || info.pageUrl || (tab && tab.url) || "";
    if (!/^https?:/i.test(gurl)) return badge("!");
    if (isPaused(c.pausedHosts, pageHref(info, tab), gurl)) return sayWhy(tab, "paused");
    const r = await call(c, "/media", {
      url: gurl,
      referer: pageHref(info, tab) || gurl,
      cookie: await cookieHeader(gurl, storeId),
      filename: "",
      gallery: true,
    });
    if (r.ok) return badge("OK");
    return sayWhy(tab, r.why);
  }
  const t = sendTarget(info, tab);
  if (isPaused(c.pausedHosts, t.page, t.url, info.linkUrl)) return sayWhy(tab, "paused");
  const pick = 0; // the menu path asks nothing and sends the best the page offers
  if (t.sniff) {
    const off = await offerSniffed(c, tab, t.page, pick);
    if (off.ok) return badge("OK");
    // a wrong token or a silent app will refuse the fallback too: say which, do not send again
    if (off.why === "bad-token" || off.why === "no-answer") return sayWhy(tab, off.why);
    if (t.fallback) {
      const fb = await pickAndSend(c, Object.assign({ vq: pick, storeId }, t.fallback));
      if (fb.ok) return badge("OK");
      return sayWhy(tab, fb.why);
    }
    const shown = await say(tab, OPEN_FIRST); // nothing was recorded: say what to do instead of failing silently
    return badge(shown ? "" : "!");
  }
  const res = await pickAndSend(c, { url: t.url, page: t.page, video: t.video, src: t.src, vq: pick, storeId });
  if (res.ok) return badge("OK");
  return sayWhy(tab, res.why);
});

// popup asks us to send one of the caught files to ShadowStep
api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg && msg.type === "bypass" && /^https?:/i.test(msg.url || "")) {
    const tid = sender.tab && sender.tab.id;
    setPending(msg.url, tid, regDomain(hostOf((sender.tab && sender.tab.url) || msg.url)));
    dbg("Shift+click: " + msg.url.slice(0, 60));
    sendResponse({ ok: true });
    return;
  }
  if (msg && msg.type === "shiftstate") {
    const id = sender.tab && sender.tab.id;
    if (id != null && id >= 0) {
      // a held key is a live state, never a window: it ends the moment the key goes up
      if (msg.down) {
        shiftTabs.set(id, Date.now());
        if (shiftTabs.size > 100) shiftTabs.delete(shiftTabs.keys().next().value);
      } else {
        shiftTabs.delete(id);
      }
    }
    sendResponse({ ok: true });
    return;
  }
  // any Shift+click on the page, link or not: buttons that start a download via JS have no URL to match
  if (msg && msg.type === "shiftclick") {
    const id = sender.tab && sender.tab.id;
    const dm = regDomain(hostOf((sender.tab && sender.tab.url) || msg.host || ""));
    setPending("", id, dm);
    dbg("Shift+click (tab " + (id != null ? id : "?") + ", " + (dm || "?") + ")");
    sendResponse({ ok: true });
    return;
  }
  // a normal click (no Shift) cancels a bypass left over from an earlier Shift+click in this tab or site
  if (msg && msg.type === "plainclick") {
    const id = sender.tab && sender.tab.id;
    if (id != null && id >= 0) shiftTabs.delete(id);
    const dm = regDomain(hostOf((sender.tab && sender.tab.url) || msg.host || ""));
    const sameTab = pending && pending.tab != null && id != null && id >= 0 && pending.tab === id;
    const sameSite = pending && pending.domain && dm && (dm === pending.domain || dm.endsWith("." + pending.domain));
    if (sameTab || sameSite) {
      dbg("bypass cleared by a normal click");
      pending = null;
    }
    sendResponse({ ok: true });
    return;
  }
  if (msg && msg.type === "pickable") {
    (async () => {
      const c = await cfg();
      // no token: nothing can be asked of the app, and the pill must say that instead of claiming the video has no
      // sizes. Nothing is sent either, because a send without a token cannot succeed
      if (!c.token) return sendResponse({ pick: false, sizes: [], audio: "", why: "no-token" });
      const page = msg.page || "";
      // the pill is a manual command (enabled=false does not block it), but a paused site is never contacted
      if (isPaused(c.pausedHosts, page, sender.tab && sender.tab.url)) {
        return sendResponse({ pick: false, sizes: [], audio: "", why: "paused" });
      }
      // Cookies stay in the size probe, deliberately: a private, member-only or age-gated video can only be
      // read with the page's session, and dropping them would make the probe fail on exactly the sites where
      // the download itself (which carries them) would succeed. They are only the cookies that would be sent
      // to this page's address, from this tab's store, and they go only to the local app, behind the token.
      const r = await call(c, "/pickable", { url: page, cookie: await cookieHeader(page, sender.tab && sender.tab.cookieStoreId) }, 25000);
      sendResponse({
        pick: !!r.pick,
        sizes: Array.isArray(r.sizes) ? r.sizes : [],
        audio: typeof r.audio === "string" ? r.audio : "",
        // classified: "bad-token" (app answered 401/403) is not "no-answer" (app silent), and neither is a
        // probe the app ran and reported on in its own why
        why: typeof r.why === "string" ? r.why : "",
        // the app's own words about a failure, so the pill can say the real reason instead of a stand-in sentence
        detail: typeof r.detail === "string" ? r.detail : "",
      });
    })();
    return true;
  }
  if (!msg || !["media", "magnet", "video", "link"].includes(msg.type)) return;
  (async () => {
    const c = await cfg();
    if (!c.token) return sendResponse({ ok: false, why: "no-token" });
    // the choice made in the popup travels with every grab the page itself does not speak for; the app honours it
    // through the page and says so when it cannot
    const pick = msg.vq === undefined || msg.vq === null ? Number(c.vq) || 0 : cleanVq(msg.vq);
    // the size picked on the button over the video, exactly as the app named it when it was pressed
    const fmt = typeof msg.fmt === "string" ? msg.fmt : "";
    const pageUrl = (sender.tab && sender.tab.url) || msg.page || "";
    const storeId = (sender.tab && sender.tab.cookieStoreId) || msg.storeId || "";
    if (msg.type === "magnet") {
      // clicking a magnet link is not a ShadowStep command, it is automatic capture: a paused site and
      // enabled=false both leave it to the browser (the content script falls back when ok is false)
      if (isPaused(c.pausedHosts, pageUrl)) return sendResponse({ ok: false, why: "paused" });
      if (!c.enabled) return sendResponse({ ok: false, why: "disabled" });
      const r = await call(c, "/add", { url: msg.url, referer: "", cookie: "", filename: "" });
      return sendResponse({ ok: !!r.ok, why: r.why || "" });
    }
    if (msg.type === "link") {
      // the drop zone is an explicit manual command: enabled=false does not block it, a paused site does
      if (isPaused(c.pausedHosts, pageUrl, msg.url)) return sendResponse({ ok: false, why: "paused" });
      const res = await pickAndSend(c, { url: msg.url, page: pageUrl, storeId });
      return sendResponse(res);
    }
    if (msg.type === "video") {
      const page = pageUrl;
      if (isPaused(c.pausedHosts, page)) return sendResponse({ ok: false, why: "paused" });
      // a feed preview: the page is only the site and the element plays from a blob:, so the request the page made is
      // the only thing that can be downloaded. Everything else keeps today's behaviour untouched.
      if (bareOrigin(page)) {
        // sniffer first (Chrome exposes a plain https CDN address where Firefox shows blob:), then the element's real
        // http(s) address, then ask the person to open the video first. Never the bare page as the link.
        const off = await offerSniffed(c, sender.tab, page, pick);
        if (off.ok) return sendResponse({ ok: true });
        // a wrong token or a silent app will refuse the element's address too: report it, do not send again
        if (off.why === "bad-token" || off.why === "no-answer") return sendResponse({ ok: false, why: off.why });
        if (/^https?:/i.test(msg.src || "")) {
          const res = await pickAndSend(c, { url: msg.src, page, vq: pick, fmt, storeId });
          return sendResponse(res);
        }
        return sendResponse({ ok: false, why: "open-first" });
      }
      // the page decides, not the video's own address (YouTube plays from blob: streams)
      const res = await pickAndSend(c, { url: "", page, vq: pick, fmt, storeId });
      return sendResponse(res);
    }
    if (msg.type === "media") {
      if (!/^https?:/i.test(msg.url || "")) return sendResponse({ ok: false, why: "refused" });
      // the popup's video button is a manual command: enabled=false does not block it, a paused site does.
      // The page's own cookies and address go with it, the same as every other video send.
      if (isPaused(c.pausedHosts, msg.url, pageUrl)) return sendResponse({ ok: false, why: "paused" });
      const r = await call(c, "/media", {
        url: msg.url,
        referer: msg.page || pageUrl || msg.url,
        cookie: await cookieHeader(msg.url, storeId),
        filename: "",
        vq: cleanVq(msg.vq),
        fmt: typeof msg.fmt === "string" ? msg.fmt : "",
      });
      return sendResponse({ ok: !!r.ok, why: r.why || "" });
    }
    sendResponse({ ok: false });
  })();
  return true;
});
