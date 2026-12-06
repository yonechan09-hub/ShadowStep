// ShadowStep browser extension (Chrome / Brave / Edge / Firefox)
const api = globalThis.browser ?? globalThis.chrome;
const DEFAULTS = { port: 6819, token: "", enabled: true, shiftBypass: true };
const handled = new Set();

async function cfg() {
  const s = await api.storage.local.get(DEFAULTS);
  return { ...DEFAULTS, ...s };
}

async function call(c, path, body) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 2500);
  try {
    const r = await fetch(`http://127.0.0.1:${c.port}${path}`, {
      method: body ? "POST" : "GET",
      headers: { "Content-Type": "application/json", "X-ShadowStep-Token": c.token },
      body: body ? JSON.stringify(body) : undefined,
      signal: ctl.signal,
    });
    if (!r.ok) return null;
    return await r.json();
  } catch (e) {
    return null; // ShadowStep isn't running
  } finally {
    clearTimeout(timer);
  }
}

async function cookieHeader(url) {
  try {
    const list = await api.cookies.getAll({ url });
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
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
    act.setBadgeBackgroundColor({ color: "#e11d2e" });
    setTimeout(() => act.setBadgeText({ text: "" }), 2500);
  } catch (e) {}
}

// Browser download -> ShadowStep. Only downloads that started in the last few seconds are taken,
// so old / resumed downloads in the browser's history never pop up when the browser opens.
const inflight = new Map();
// links the user Shift+clicked: the browser downloads them, ShadowStep stays out (a bypass lasts 15 s)
const bypassed = new Map();
// tabs where Shift was pressed in the last few seconds (covers redirect URLs we never saw)
const shiftTabs = new Map();
// Shift pressed anywhere: a download that starts in a NEW tab doesn't carry the tab Shift was
// held in, so a short global window is the fallback (10 s after a Shift+click, 3 s after a key press)
let shiftGlobalUntil = 0;
// Shift+click on a site: that site (and its subdomains, e.g. dl.fuckingfast.co) stays bypassed
// for 30 s, covering countdown pages that start the download long after the click
const domainShiftUntil = new Map();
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
  if (c.shiftBypass) {
    const hit = () => {
      const now = Date.now();
      const t = bypassed.get(item.url) || bypassed.get(url);
      if (t && now - t < 15000) return true;
      if (now < shiftGlobalUntil) return true;
      const d = regDomain(hostOf(url)) || regDomain(hostOf(item.referrer));
      if (d && (domainShiftUntil.get(d) || 0) > now) return true;
      if (item.tabId >= 0) {
        const st = shiftTabs.get(item.tabId) || shiftTabs.get(openerOf.get(item.tabId));
        if (st && now - st < 3000) return true;
      }
      return false;
    };
    // the download event and the page's "Shift is held" message race each other
    // (the service worker may be asleep): give the message a moment to arrive
    let bypass = hit();
    for (let i = 0; i < 10 && !bypass; i++) {
      await new Promise((r) => setTimeout(r, 100));
      bypass = hit();
    }
    if (bypass) {
      bypassed.delete(item.url);
      bypassed.delete(url);
      dbg("browser kept (Shift): " + (baseName(item.filename) || url).slice(0, 60));
      return false;
    }
  }
  if (!/^https?:/i.test(url || "")) return false;
  if (item.state && item.state !== "in_progress") return false;
  const age = Date.now() - new Date(item.startTime).getTime();
  if (!(age >= 0 && age < 8000)) return false;
  const res = await call(c, "/add", {
    url,
    referer: item.referrer || "",
    cookie: await cookieHeader(url),
    filename: baseName(item.filename),
  });
  if (res && res.ok) {
    try {
      await api.downloads.cancel(item.id);
      await api.downloads.erase({ id: item.id });
    } catch (e) {}
    dbg("ShadowStep took: " + (baseName(item.filename) || url).slice(0, 40) + " [" + (regDomain(hostOf(url)) || "?") + ", tab " + item.tabId + "]");
    return true;
  }
  return false; // ShadowStep isn't running: the browser keeps downloading normally
}

function intercept(item) {
  if (!inflight.has(item.id)) inflight.set(item.id, doIntercept(item).catch(() => false));
  return inflight.get(item.id);
}

api.downloads.onCreated.addListener((item) => {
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
// Video catching (the button over videos, the page-video menu item and the popup button) works on YouTube only.
const YT_RE = /^https?:\/\/([a-z0-9-]+\.)*(youtube\.com|youtu\.be)\//i;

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
async function pickAndSend(c, { url, page, vq }) {
  const post = async (path, body) => {
    const r = await call(c, path, Object.assign({ url: "", referer: "", cookie: "", filename: "" }, body));
    return !!(r && r.ok);
  };
  url = url || "";
  if (/^magnet:/i.test(url)) return post("/add", { url });
  if (/^https?:/i.test(url)) {
    if (MEDIA_SITE_RE.test(url)) return post("/media", { url, vq });
    return post("/add", { url, referer: page || "", cookie: await cookieHeader(url) });
  }
  // no link given (the button over a video, the page-video menu item): only a YouTube page is taken
  if (YT_RE.test(page || "")) return post("/media", { url: page, vq });
  return false;
}

api.contextMenus.onClicked.addListener(async (info, tab) => {
  const c = await cfg();
  if (!c.token) return badge("?");
  // a page (or link) that holds many pictures: ShadowStep fetches them all with its gallery tool
  if (info.menuItemId === "shadowstep-gallery") {
    const gurl = info.linkUrl || info.pageUrl || (tab && tab.url) || "";
    if (!/^https?:/i.test(gurl)) return badge("!");
    const r = await call(c, "/media", { url: gurl, referer: "", cookie: "", filename: "", gallery: true });
    return badge(r && r.ok ? "OK" : "!");
  }
  // "Download this page's video" is for YouTube pages only; the link menu item still takes any link
  if (info.menuItemId === "shadowstep-video" && !YT_RE.test(info.pageUrl || (tab && tab.url) || "")) return badge("!");
  const ok = await pickAndSend(c, {
    url: info.menuItemId === "shadowstep-video" ? "" : info.linkUrl || info.srcUrl || "",
    page: info.pageUrl || (tab && tab.url) || "",
  });
  badge(ok ? "OK" : "!");
});

// popup asks us to send one of the caught files to ShadowStep
api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg && msg.type === "bypass" && /^https?:/i.test(msg.url || "")) {
    bypassed.set(msg.url, Date.now());
    if (bypassed.size > 50) bypassed.delete(bypassed.keys().next().value);
    dbg("Shift+click: " + msg.url.slice(0, 60));
    sendResponse({ ok: true });
    return;
  }
  if (msg && msg.type === "shiftstate") {
    const id = sender.tab && sender.tab.id;
    if (id != null && id >= 0) {
      if (msg.down) {
        shiftTabs.set(id, Date.now());
        if (shiftTabs.size > 100) shiftTabs.delete(shiftTabs.keys().next().value);
        shiftGlobalUntil = Math.max(shiftGlobalUntil, Date.now() + 3000);
        dbg("Shift down (tab " + id + ")");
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
    shiftGlobalUntil = Math.max(shiftGlobalUntil, Date.now() + 10000);
    if (id != null && id >= 0) shiftTabs.set(id, Date.now());
    const dm = regDomain(hostOf((sender.tab && sender.tab.url) || msg.host || ""));
    if (dm) {
      domainShiftUntil.set(dm, Date.now() + 30000);
      if (domainShiftUntil.size > 50) domainShiftUntil.delete(domainShiftUntil.keys().next().value);
    }
    dbg("Shift+click (tab " + (id != null ? id : "?") + ", " + (dm || "?") + ")");
    sendResponse({ ok: true });
    return;
  }
  if (!msg || !["media", "magnet", "video", "link"].includes(msg.type)) return;
  (async () => {
    const c = await cfg();
    if (!c.token) return sendResponse({ ok: false });
    if (msg.type === "magnet") {
      const r = await call(c, "/add", { url: msg.url, referer: "", cookie: "", filename: "" });
      return sendResponse({ ok: !!(r && r.ok) });
    }
    if (msg.type === "link") {
      const ok = await pickAndSend(c, { url: msg.url, page: (sender.tab && sender.tab.url) || msg.page });
      return sendResponse({ ok });
    }
    if (msg.type === "video") {
      // the page decides, not the video's own address (YouTube plays from blob: streams)
      const ok = await pickAndSend(c, { url: "", page: (sender.tab && sender.tab.url) || msg.page, vq: cleanVq(msg.vq) });
      return sendResponse({ ok });
    }
    if (msg.type === "media") {
      if (!YT_RE.test(msg.url || "")) return sendResponse({ ok: false });
      const r = await call(c, "/media", { url: msg.url, referer: "", cookie: "", filename: "", vq: cleanVq(msg.vq) });
      return sendResponse({ ok: !!(r && r.ok) });
    }
    sendResponse({ ok: false });
  })();
  return true;
});
