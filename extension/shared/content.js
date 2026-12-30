// ShadowStep content script: magnet links + the "download this video" button over videos.
(() => {
  const api = typeof browser !== "undefined" ? browser : chrome;

  // popup options: the video button can be switched off everywhere, or only on some sites
// @if chrome
  const cfg = { videoButton: true, hiddenSites: [], btnPos: null, pausedHosts: [], enabled: true, hasToken: false }; // btnPos: where the user dragged the button, as fractions of the video (0..1)
// @endif
// @if firefox
  const cfg = { videoButton: true, hiddenSites: [], btnPos: null, pausedHosts: [], enabled: true, hasToken: false }; // btnPos: where the user dragged the button, as fractions of the video (fx 0..1, fy -1..1 so it can sit above the video)
// @endif
  function loadCfg() {
    try {
      api.storage.local
// @if chrome
        .get({ videoButton: true, hiddenSites: [], btnPos: null, pausedHosts: [], enabled: true, token: "" })
// @endif
// @if firefox
        .get({ videoButton: true, hiddenSites: [], btnPos: null, btnPosV: 0, pausedHosts: [], enabled: true, token: "" })
// @endif
        .then((r) => {
          cfg.videoButton = r.videoButton !== false;
          cfg.hiddenSites = Array.isArray(r.hiddenSites) ? r.hiddenSites : [];
          cfg.pausedHosts = Array.isArray(r.pausedHosts) ? r.pausedHosts : [];
          cfg.enabled = r.enabled !== false;
          cfg.hasToken = !!r.token; // only whether a token exists; the token itself never lives in the page
          const bp = r.btnPos;
// @if chrome
          cfg.btnPos = bp && typeof bp.fx === "number" && typeof bp.fy === "number" ? bp : null;
// @endif
// @if firefox
          // positions saved before the button moved above the video were fractions inside it; honouring one would
          // keep the button inside for anyone who ever dragged it, so only positions saved by this version count
          cfg.btnPos = r.btnPosV === 2 && bp && typeof bp.fx === "number" && typeof bp.fy === "number" ? bp : null;
// @endif
        })
        .catch(() => {});
    } catch (e) {}
  }
  loadCfg();
  try { api.storage.onChanged.addListener(loadCfg); } catch (e) {}
  // Pause vs enabled (the background documents the full rule): a paused site blocks everything here too,
  // including manual commands; enabled=false only stops automatic capture (magnet hijacking), while the
  // video button and the drop zone are explicit commands and still work.
  // the whole site is paused in the popup: no button here, whatever the other settings say
  function hostPaused() {
    const h = location.hostname.toLowerCase().replace(/^www\./, "");
    return (cfg.pausedHosts || []).some((k) => {
      const s = String(k || "").toLowerCase().replace(/^www\./, "");
      return !!s && (h === s || h.endsWith("." + s));
    });
  }

  function buttonAllowed() {
    if (!cfg.videoButton) return false;
    if (hostPaused()) return false;
    const h = location.hostname.replace(/^www\./, "");
    return !cfg.hiddenSites.some((s) => h === s || h.endsWith("." + s));
  }

  // Shift held in this tab: the background keeps any download it starts in the browser.
  // (keydown reaches the worker before the click's download event does.)
  let shiftDown = false;
  const sendShift = (down) => {
    if (down === shiftDown) return;
    shiftDown = down;
    try { api.runtime.sendMessage({ type: "shiftstate", down }); } catch (err) {}
  };
  // Only real user events count anywhere below: a page must not be able to fake Shift, a magnet click, a
  // press on the video button, or a drop, with synthetic (untrusted) events.
  window.addEventListener("keydown", (e) => { if (e.isTrusted && e.key === "Shift") sendShift(true); }, true);
  window.addEventListener("keyup", (e) => { if (e.isTrusted && e.key === "Shift") sendShift(false); }, true);
  window.addEventListener("blur", (e) => { if (e.isTrusted) sendShift(false); }, true);

  // ANY Shift+click on the page (buttons that start downloads via JS have no link): tell the background.
  // A click WITHOUT Shift is reported too, so a bypass left over from an earlier Shift+click is cleared
  // instead of quietly sending the next download to the browser.
  const reportShift = (e) => {
    if (!e.isTrusted) return;
    try {
      if (e.shiftKey) api.runtime.sendMessage({ type: "shiftclick", host: location.hostname });
      else api.runtime.sendMessage({ type: "plainclick", host: location.hostname });
    } catch (err) {}
  };
  document.addEventListener("mousedown", reportShift, true);
  document.addEventListener("click", reportShift, true);

  // Shift+click a link: the browser downloads it, ShadowStep stays out of this one
  const bypassClick = (e) => {
    if (!e.isTrusted || !e.shiftKey) return;
    const t = e.target;
    const a = t && t.closest ? t.closest("a[href]") : null;
    if (!a || !/^https?:/i.test(a.href)) return;
    try { api.runtime.sendMessage({ type: "bypass", url: a.href }); } catch (err) {}
  };
  document.addEventListener("mousedown", bypassClick, true); // earlier than click: wins the race
  document.addEventListener("click", bypassClick, true);

  // magnet: links go to ShadowStep (if it isn't running, the browser handles the link as usual)
  document.addEventListener(
    "click",
    (e) => {
      if (!e.isTrusted) return; // a page cannot send itself a magnet link
      if (e.shiftKey) return; // Shift: the browser handles the magnet link itself
      if (hostPaused() || !cfg.enabled) return; // paused site / automatic capture off: the browser handles it
      const t = e.target;
      const a = t && t.closest ? t.closest("a[href]") : null;
      if (!a || !/^magnet:/i.test(a.href)) return;
      e.preventDefault();
      e.stopPropagation();
      const href = a.href;
      try {
        api.runtime
          .sendMessage({ type: "magnet", url: href })
          .then((r) => { if (!(r && r.ok)) location.href = href; })
          .catch(() => { location.href = href; });
      } catch (err) {
        location.href = href;
      }
    },
    true
  );

// @if chrome
  // a small red button on top of any big video, like IDM.
// @endif
// @if firefox
  // a small button above any big video, outside its picture, like IDM.
// @endif
  // Click the label = download with the quality saved in ShadowStep. Click the arrow = pick the quality for this one download.
  let btn = null;
  let lab = null;
  let menu = null;
  let hideT = null;
  let cur = null;
  let last = 0;
  let dragging = false; // the button is being dragged right now
  let justDragged = false; // the click that ends a drag must not send anything
  // the site can be paused while the button is on screen: take it away at once instead of waiting for a reload
  try {
    api.storage.onChanged.addListener(() => {
      if (btn && !buttonAllowed()) {
        btn.style.display = "none";
        closeMenu();
      }
    });
  } catch (e) {}

  const LABEL = "\u2193 ShadowStep";
  // what the pill says when this video offers no size to choose: it belongs where the list would have opened, so it is
  // read at the moment the choice was going to be made
  const STREAM_ONLY = "Only the streaming quality is available. Change it in the player and it will change.";
  const OPEN_FIRST = "Open the video first";

  const press = (el, fn) =>
    el.addEventListener(
      "click",
      (e) => {
        if (!e.isTrusted) return; // a page cannot press the button or pick a size for itself
        e.preventDefault();
        e.stopPropagation();
        if (justDragged) return;
        fn();
      },
      true
    );

  function closeMenu() {
    if (menu) menu.style.display = "none";
  }

  // The address that names THIS video. A feed's own URL names nothing, so no size could ever be honoured from it; the
  // post around the video usually carries a link to the video's own page, and that is what gets sent instead.
  const VIDEO_PATH = /(\/watch\/?(\?|$)|[?&]v=|^\/shorts\/|^\/reel\/|^\/reels\/|^\/videos?\/|^\/status\/|^\/p\/|\/video\/)/i;
  function permalink(v) {
    try {
      const here = location.hostname.replace(/^www\./, "");
      const same = (a) => {
        try {
          const u = new URL(a.href, location.href);
          if (!/^https?:$/.test(u.protocol)) return "";
          if (u.hostname.replace(/^www\./, "") !== here) return "";
          return VIDEO_PATH.test(u.pathname + u.search) ? u.href : "";
        } catch (e) {
          return "";
        }
      };
      // the anchor the video itself sits in, then any link to a single video inside the post that holds it
      const near = v && v.closest ? v.closest("a[href]") : null;
      if (near) {
        const got = same(near);
        if (got) return got;
      }
      let box = v && v.closest ? v.closest("article, [role=article], [data-pagelet], div") : null;
      for (let i = 0; i < 4 && box; i++) {
        for (const a of box.querySelectorAll("a[href]")) {
          const got = same(a);
          if (got) return got;
        }
        box = box.parentElement ? box.parentElement.closest("article, [role=article], [data-pagelet], div") : null;
      }
    } catch (e) {}
    return "";
  }

  // Pressing the pill offers the sizes THIS video really offers. The app runs the same probe a download runs, on this
  // page, at the moment of the press, and answers with the heights it found: the list is that video's own, never a
  // fixed ladder and never another video's. The probe takes seconds, so the pill says it is reading instead of sitting
  // there looking frozen. Nothing is kept between presses.
  let asking = false;
  // how long the pill keeps asking while the app fetches the video tool for the first time: a 15 MB download on a slow
  // line is minutes, and giving up early would say "no sizes" about a video that has them
  const TOOL_WAIT = 180000;
  function noteMenu(text) {
    while (menu.firstChild) menu.removeChild(menu.firstChild);
    const n = document.createElement("div");
    n.textContent = text;
    n.className = "ss-note";
    menu.appendChild(n);
    menu.style.display = "block";
  }

  function fillMenu(sizes, audio) {
    while (menu.firstChild) menu.removeChild(menu.firstChild);
    for (const sz of sizes) {
      const it = document.createElement("div");
      it.textContent = sz.label;
      it.className = "ss-item";
      press(it, () => sendVideo(0, sz.fmt));
      menu.appendChild(it);
    }
    // the sound on its own is not a size, so it sits under them and is never mixed in with the heights
    if (audio) {
      const it = document.createElement("div");
      it.textContent = "Audio only";
      it.className = "ss-item";
      press(it, () => sendVideo(4, audio));
      menu.appendChild(it);
    }
  }

  function openSizes() {
    if (!cur || asking) return;
    const page = permalink(cur) || location.href;
    asking = true;
    const started = Date.now();
    lab.textContent = "Reading the sizes\u2026";
    const ask = () => {
      let done = false;
      const answer = (r) => {
        if (done) return;
        done = true;
        if (!asking) return;
        const why = r && typeof r.why === "string" ? r.why : "";
        if (why === "tool" && Date.now() - started < TOOL_WAIT) {
          // the app is fetching the video tool for the first time: say what it is doing and ask again in a moment
          lab.textContent = "Getting the video tool\u2026";
          setTimeout(ask, 2500);
          return;
        }
        asking = false;
        lab.textContent = LABEL;
        if (why === "no-token") {
          // the token is missing, so the app was never asked anything: say that, and send nothing
          noteMenu("Add the token in the popup");
          setTimeout(closeMenu, 7000);
          return;
        }
        if (why === "bad-token") {
          // the app answered and refused the token: sending the video anyway would only be refused again
          noteMenu("Wrong token — check it in the popup");
          setTimeout(closeMenu, 7000);
          return;
        }
        if (why === "paused") {
          noteMenu("Paused on this site");
          setTimeout(closeMenu, 7000);
          return;
        }
        if (why === "no-answer") {
          // nothing came back from the app: say that, because "no sizes" and "no app" are not the same thing
          sendVideo(undefined);
          noteMenu("ShadowStep did not answer");
          setTimeout(closeMenu, 7000);
          return;
        }
        if (why === "probe") {
          // the app read the page and could not: say what it said, and send nothing. A failed probe is not a video
          // without sizes, and it is not something to quietly turn into a download of the played stream either
          const detail = r && typeof r.detail === "string" ? r.detail.trim() : "";
          noteMenu(detail || "This page could not be read, so there is no size to pick");
          setTimeout(closeMenu, 7000);
          return;
        }
        if (why === "tool-failed") {
          sendVideo(undefined);
          noteMenu("The video tool could not be downloaded");
          setTimeout(closeMenu, 7000);
          return;
        }
        const sizes = r && Array.isArray(r.sizes) ? r.sizes.filter((x) => x && x.fmt && x.label) : [];
        const audio = r && typeof r.audio === "string" ? r.audio : "";
        if (sizes.length || audio) {
          fillMenu(sizes, audio);
          menu.style.display = "block";
          return;
        }
        if (r) {
          // the app read the page and found nothing to choose: say it in the list's own place, then send the file as
          // the page plays it. The note stays long enough to read and then goes.
          sendVideo(undefined);
          noteMenu(STREAM_ONLY);
          setTimeout(closeMenu, 7000);
        } else {
          // no answer at all: send it, and the send itself reports why nothing came back
          sendVideo(undefined);
        }
      };
      try {
        api.runtime
          .sendMessage({ type: "pickable", page })
          .then((r) => answer(r || null))
          .catch(() => answer(null));
        // one ask covers the probe in the app; a tool fetch is reported back as "tool" long before this
        setTimeout(() => answer(null), 30000);
      } catch (e) {
        answer(null);
      }
    };
    ask();
  }

  function sendVideo(vq, fmt) {
    if (!cur) return;
    const v = cur;
    closeMenu();
    const reset = (txt) => {
      lab.textContent = txt;
      setTimeout(() => { lab.textContent = LABEL; }, 1800);
    };
    lab.textContent = "Sending...";
    // the page names one video when the post has a permalink; otherwise it is the address we are on, as before
    const msg = { type: "video", src: v.currentSrc || v.src || "", page: permalink(v) || location.href };
    if (vq !== undefined) msg.vq = vq; // nothing picked: the saved setting decides
    if (fmt) msg.fmt = fmt; // the size picked on the pill, as the probe named it for this video
    try {
      api.runtime
        .sendMessage(msg)
        .then((r) => {
          if (r && r.ok) return reset("Sent \u2713");
          // one word for four different states is how a real reason got lost: say which one it is
          if (!r) return reset("No answer from ShadowStep");
          if (r.why === "open-first") return reset(OPEN_FIRST);
          if (r.why === "no-token") return reset("Add the token in the popup");
          if (r.why === "bad-token") return reset("Wrong token in the popup");
          if (r.why === "paused") return reset("Paused on this site");
          if (r.why === "no-answer") return reset("ShadowStep did not answer");
          return reset("Failed"); // the app answered and refused
        })
        .catch((e) => {
          // a tab that kept a content script from an older version of the extension: only a reload reconnects it
          const m = String((e && e.message) || e || "");
          reset(/context invalidated|message port closed|Receiving end does not exist/i.test(m) ? "Reload the page" : "No answer from ShadowStep");
        });
    } catch (err) {
      const m = String((err && err.message) || err || "");
      reset(/context invalidated|Receiving end does not exist/i.test(m) ? "Reload the page" : "No answer from ShadowStep");
    }
  }

  // A page address that is only the site itself (a feed, a home page): the same rule the background uses.
  function bareOrigin(u) {
    return /^https?:\/\/[^/?#]+(?:\/)?(?:[?#].*)?$/i.test(u || "");
  }

  // One short sentence drawn on the page: the right-click path has no surface of its own, and a badge alone explains
  // nothing. Only the page itself answers, so the sentence never lands inside a frame where it would not be read.
  let toastT = 0;
  function toast(text) {
    ensureStyle();
    let t = document.getElementById("ss-toast");
    if (!t) {
      t = document.createElement("div");
      t.id = "ss-toast";
      t.className = "ss-toast";
      (document.documentElement || document.body).appendChild(t);
    }
    t.textContent = text;
    t.style.display = "block";
    clearTimeout(toastT);
    toastT = setTimeout(() => {
      t.style.display = "none";
    }, 4000);
  }
  try {
    api.runtime.onMessage.addListener((m, sender, respond) => {
      if (window.top !== window) return; // the sentence belongs to the page, not to a frame inside it
      if (m && m.type === "say" && typeof m.text === "string") {
        toast(m.text);
        if (respond) respond({ ok: true });
      }
    });
  } catch (e) {}

  // The button and its menu follow the popup's design: indigo, pill radius, Manrope. The colours
  // live in one style sheet so they can follow the browser's light/dark setting like the popup does.
  function ensureStyle() {
    if (document.getElementById("ss-overlay-style")) return;
    const st = document.createElement("style");
    st.id = "ss-overlay-style";
    st.textContent =
      ".ss-btn{position:fixed;z-index:2147483647;display:none;border-radius:17px;white-space:nowrap;user-select:none;" +
      "background:#4F46E5;color:#FFFFFF;border:0;box-shadow:0 8px 22px rgba(79,70,229,.32),0 2px 6px rgba(17,17,19,.18);" +
      "font:700 12.5px Manrope,system-ui,sans-serif}" +
      ".ss-lab{display:inline-block;padding:8px 10px 8px 13px;cursor:pointer;letter-spacing:.1px}" +
      ".ss-arrow{display:inline-block;padding:8px 11px;cursor:pointer;color:rgba(255,255,255,.82);border-left:1px solid rgba(255,255,255,.28)}" +
      ".ss-menu{display:none;position:absolute;right:0;top:100%;margin-top:6px;min-width:132px;padding:5px;border-radius:12px;" +
      "background:#FFFFFF;border:1px solid #DCD9D2;box-shadow:0 14px 34px rgba(17,17,19,.18)}" +
      ".ss-item{padding:7px 11px;border-radius:8px;cursor:pointer;color:#141416;font:600 12px Manrope,system-ui,sans-serif}" +
      ".ss-item:hover{background:rgba(79,70,229,.10);color:#4F46E5}" +
      ".ss-note{padding:9px 12px;max-width:240px;color:#141416;line-height:1.4;white-space:normal;" +
      "font:600 12px Manrope,system-ui,sans-serif}" +
      ".ss-toast{position:fixed;z-index:2147483647;right:16px;bottom:16px;max-width:300px;padding:9px 13px;border-radius:12px;" +
      "background:#4F46E5;color:#FFFFFF;box-shadow:0 8px 22px rgba(79,70,229,.32),0 2px 6px rgba(17,17,19,.18);" +
      "font:700 12.5px Manrope,system-ui,sans-serif;display:none}" +
      "@media (prefers-color-scheme: dark){" +
      ".ss-btn{background:#5D5FF0;box-shadow:0 8px 22px rgba(93,95,240,.35),0 2px 6px rgba(0,0,0,.4)}" +
      ".ss-menu{background:#222227;border-color:#2E2E35;box-shadow:0 14px 34px rgba(0,0,0,.5)}" +
      ".ss-item{color:#F3F3F5}" +
      ".ss-item:hover{background:rgba(93,95,240,.22);color:#FFFFFF}" +
      ".ss-note{color:#F3F3F5}" +
      ".ss-toast{background:#5D5FF0;box-shadow:0 8px 22px rgba(93,95,240,.35),0 2px 6px rgba(0,0,0,.4)}}";
    (document.head || document.documentElement).appendChild(st);
  }

  function ensureBtn() {
    if (btn) return btn;
    ensureStyle();
    btn = document.createElement("div");
    btn.className = "ss-btn";
    lab = document.createElement("span");
    lab.textContent = LABEL;
    lab.className = "ss-lab";
    press(lab, () => openSizes());
    const arrow = document.createElement("span");
    arrow.textContent = "\u25BE";
    arrow.title = "Choose the quality for this download";
    arrow.className = "ss-arrow";
    press(arrow, () => openSizes());
    menu = document.createElement("div");
    menu.className = "ss-menu";
    btn.appendChild(lab);
    btn.appendChild(arrow);
    btn.appendChild(menu);
    btn.addEventListener("mouseenter", () => clearTimeout(hideT));
    btn.addEventListener("mouseleave", () => schedHide());
    // drag the button where you like; it stays there (relative to the video) on every video and every visit
    btn.addEventListener(
      "mousedown",
      (e) => {
        if (!e.isTrusted || e.button !== 0) return;
        const sx = e.clientX, sy = e.clientY;
        const sl = parseFloat(btn.style.left) || 0, st = parseFloat(btn.style.top) || 0;
        let moved = false;
        const move = (ev) => {
          if (!ev.isTrusted) return;
          if (!moved && Math.abs(ev.clientX - sx) + Math.abs(ev.clientY - sy) < 5) return;
          moved = true;
          dragging = true;
          clearTimeout(hideT);
          ev.preventDefault();
          const w = btn.offsetWidth, h = btn.offsetHeight;
          btn.style.left = Math.max(0, Math.min(sl + ev.clientX - sx, window.innerWidth - w)) + "px";
          btn.style.top = Math.max(0, Math.min(st + ev.clientY - sy, window.innerHeight - h)) + "px";
        };
        const up = (ev) => {
          if (ev && !ev.isTrusted) return;
          document.removeEventListener("mousemove", move, true);
          document.removeEventListener("mouseup", up, true);
          if (!moved) return;
          closeMenu();
          justDragged = true;
          setTimeout(() => { justDragged = false; }, 60);
          if (cur) {
            const r = cur.getBoundingClientRect();
            const fx = (parseFloat(btn.style.left) - r.left) / Math.max(r.width - btn.offsetWidth, 1);
            const fy = (parseFloat(btn.style.top) - r.top) / Math.max(r.height - btn.offsetHeight, 1);
// @if chrome
            cfg.btnPos = { fx: Math.min(Math.max(fx, 0), 1), fy: Math.min(Math.max(fy, 0), 1) };
            try { api.storage.local.set({ btnPos: cfg.btnPos }); } catch (err) {}
// @endif
// @if firefox
            cfg.btnPos = { fx: Math.min(Math.max(fx, 0), 1), fy: Math.min(Math.max(fy, -1), 1) };
            try { api.storage.local.set({ btnPos: cfg.btnPos, btnPosV: 2 }); } catch (err) {}
// @endif
          }
          dragging = false;
          schedHide();
        };
        document.addEventListener("mousemove", move, true);
        document.addEventListener("mouseup", up, true);
      },
      true
    );
    (document.documentElement || document.body).appendChild(btn);
    return btn;
  }

  function schedHide() {
    clearTimeout(hideT);
    hideT = setTimeout(() => { if (btn) { btn.style.display = "none"; closeMenu(); } }, 1500);
  }

  function hideBtn() {
    if (btn) {
      btn.style.display = "none";
      closeMenu();
    }
  }

  // The largest video actually on screen. A row of recommendations, a sidebar player or a thumbnail strip never
  // wins, so only the one the page is really playing gets a button.
  function largestVideo() {
    let best = null;
    let area = 0;
    for (const v of document.querySelectorAll("video")) {
      const r = v.getBoundingClientRect();
      if (r.width < 2 || r.height < 2) continue;
      if (r.bottom <= 0 || r.right <= 0 || r.top >= window.innerHeight || r.left >= window.innerWidth) continue;
      const a = r.width * r.height;
      if (a > area) {
        area = a;
        best = v;
      }
    }
    return best;
  }

  // What a video has done since the page opened: played while the pointer was somewhere else, been unmuted, and
  // whether it has looped. A hover preview is muted, loops, and only exists while the pointer is over it, so it
  // never collects any of these. A real video collects them as soon as it is watched, and pausing or muting it
  // afterwards does not take them away, which is why neither makes the button disappear.
  // The record belongs to the video being played, not to the element that plays it. A player that swaps the video in
  // place reuses one element, and YouTube does exactly that on every navigation, so a different address or a different
  // length starts a fresh record. Without that the new video inherited the old one's "the time went backwards, so it
  // loops" and the button never came back on that element again.
  const vstate = new WeakMap();
  function vst(v) {
    const src = v.currentSrc || v.src || "";
    let s = vstate.get(v);
    if (!s || s.src !== src) {
      s = { away: false, sound: false, looped: false, t: 0, src, dur: v.duration };
      vstate.set(v, s);
      return s;
    }
    if (Number.isFinite(v.duration) && s.dur !== v.duration) {
      // the same element, a different video: the last one's loop is not this one's
      s.looped = false;
      s.t = v.currentTime;
      s.dur = v.duration;
    }
    return s;
  }
  function sample(v, pointerOnIt) {
    const s = vst(v);
    if (!v.muted && v.volume > 0) s.sound = true;
    if (!v.paused && v.currentTime > 0 && !pointerOnIt) s.away = true;
    // a loop comes back to the start of the clip; going back to an earlier point of the same video is someone
    // rewinding it, and that must not take the button away for the rest of the visit
    if (s.t > 0 && v.currentTime + 0.5 < s.t && v.currentTime < 1.5) s.looped = true;
    s.t = v.currentTime;
  }
  // A new address is a new video: nothing the last one did says anything about this one, whatever the player did with
  // the element underneath.
  function forgetLoops() {
    for (const v of document.querySelectorAll("video")) {
      const s = vstate.get(v);
      if (!s) continue;
      s.looped = false;
      s.t = v.currentTime;
      s.away = false;
      s.sound = !v.muted && v.volume > 0;
    }
  }
  // A hover preview never qualifies: it sits inside a link, it loops, and it has never played with the pointer
  // elsewhere or with sound on.
  function isPreview(v) {
    const s = vst(v);
    // A real video inside a post is not a hover preview: Facebook's feed wraps every post's video in its own link, and
    // that is exactly where he wants the button. A thumbnail strip, a recommendation rail or a hover preview is not a
    // video of its own inside a post, so the three signals below still keep those out.
    const post = !!v.closest('article, [role="article"]');
    const real = isFinite(v.duration) && v.duration > 60;
    if (post && real) return false;
    // A video that has been heard has been watched: it is never a hover preview, whatever its clock did. Only a clip
    // that has never had sound can be condemned by having looped, which is the one thing a preview always does.
    return !!(v.loop || (s.looped && !s.sound) || v.closest("a[href]") || !(s.away || s.sound));
  }

  // The page can change under us without a reload (YouTube and every other player that swaps the video in place):
  // the content script is not re-run, so the button has to be re-evaluated when the address changes or a video
  // becomes ready. No polling: every one of these is an event the browser already fires.
  let lastX = 0;
  let lastY = 0;
  let hasPointer = false;
  let lastUrl = location.href;
  function reevaluate() {
    dwellEl = null;
    clearTimeout(dwellTimer);
    if (!hasPointer) {
      hideBtn();
      return;
    }
    let v = null;
    try {
      v = document.elementsFromPoint(lastX, lastY).find((el) => el.tagName === "VIDEO") || null;
    } catch (e) {}
    if (v) place(v);
    else hideBtn();
  }
  function urlChanged() {
    if (location.href === lastUrl) return;
    lastUrl = location.href;
    cur = null; // the element that was playing belongs to the page we left
    forgetLoops();
    reevaluate();
  }
  for (const m of ["pushState", "replaceState"]) {
    try {
      const orig = history[m];
      if (typeof orig === "function") {
        history[m] = function (...a) {
          const r = orig.apply(this, a);
          urlChanged();
          return r;
        };
      }
    } catch (e) {}
  }
  try {
    window.addEventListener("popstate", urlChanged, true);
    window.addEventListener("hashchange", urlChanged, true);
  } catch (e) {}
  for (const ev of ["loadedmetadata", "durationchange", "playing", "seeked"]) {
    try {
      document.addEventListener(ev, (e) => { if (e.target && e.target.tagName === "VIDEO") reevaluate(); }, true);
    } catch (e) {}
  }

  let dwellEl = null;
  let dwellAt = 0;
  let dwellTimer = null;

  function place(v) {
    sample(v, true);
    if (!buttonAllowed()) {
      hideBtn();
      return;
    }
    if (v !== largestVideo()) {
      hideBtn();
      return;
    }
    if (isPreview(v)) {
      hideBtn();
      return;
    }
    // A pre-roll plays inside the same element, so size cannot tell it apart from the video: a real one reports a
    // duration over a minute, and the button waits for the pointer to rest before it appears.
    if (!isFinite(v.duration) || v.duration <= 60) {
      hideBtn();
      return;
    }
    const now = Date.now();
    if (dwellEl !== v) {
      dwellEl = v;
      cur = v; // the video the button belongs to while the pointer rests on it
      dwellAt = now;
      clearTimeout(dwellTimer);
      dwellTimer = setTimeout(() => { if (cur === v) place(v); }, 420);
      hideBtn();
      return;
    }
    if (now - dwellAt < 400) {
      hideBtn();
      return;
    }
    const r = v.getBoundingClientRect();
    // the size gate: at least 320x180, and at least 40% of the viewport's smaller side, so thumbnails, sidebar
    // players and small ad units never qualify
    const minW = Math.max(320, Math.round(Math.min(window.innerWidth, window.innerHeight) * 0.4));
    if (r.width < minW || r.height < 180) {
      hideBtn();
      return;
    }
    const b = ensureBtn();
    if (cur !== v) closeMenu();
    cur = v;
    b.style.display = "block";
    positionBtn(v);
  }

// @if chrome
  // Where the button sits over its video: in the corner by default, or wherever it was dragged to, kept inside the
  // viewport either way.
// @endif
// @if firefox
  // Where the button sits by its video: above the top edge by default, outside the picture like IDM, or wherever it
  // was dragged to, kept inside the viewport either way. When there is no room above (the video touches the top of
  // the window, or fills the screen) it falls back to inside the top corner rather than being clipped away.
// @endif
  function positionBtn(v) {
    const b = ensureBtn();
    const r = v.getBoundingClientRect();
    if (cfg.btnPos) {
      const left = r.left + cfg.btnPos.fx * Math.max(r.width - b.offsetWidth, 0);
      const top = r.top + cfg.btnPos.fy * Math.max(r.height - b.offsetHeight, 0);
      b.style.left = Math.max(0, Math.min(left, window.innerWidth - b.offsetWidth)) + "px";
      b.style.top = Math.max(0, Math.min(top, window.innerHeight - b.offsetHeight)) + "px";
    } else {
// @if chrome
      b.style.top = Math.max(r.top + 10, 4) + "px";
      b.style.left = Math.max(Math.min(r.right - b.offsetWidth - 10, window.innerWidth - b.offsetWidth - 4), 4) + "px";
// @endif
// @if firefox
      const above = r.top - b.offsetHeight - 8;
      b.style.top = (above >= 4 ? above : Math.max(r.top + 10, 4)) + "px";
      b.style.left = Math.max(Math.min(r.right - b.offsetWidth, window.innerWidth - b.offsetWidth - 4), 4) + "px";
// @endif
    }
  }

  // A fixed button does not move with the page: the feed scrolls under it and it hangs over whatever is there now.
  // It follows its own video, and it goes the moment that video leaves the screen.
  let followT = 0;
  function follow() {
    if (!cur || !btn || btn.style.display !== "block") return;
    const now = Date.now();
    if (now - followT < 50) return;
    followT = now;
    const r = cur.getBoundingClientRect();
    if (r.bottom <= 4 || r.top >= window.innerHeight - 4 || r.right <= 4 || r.left >= window.innerWidth - 4) {
      hideBtn();
      return;
    }
    positionBtn(cur);
  }
  document.addEventListener("scroll", follow, true);
  window.addEventListener("resize", follow);

// @if firefox
  // The strip between the button above the video and the video's top edge: the pointer crosses it on the way to
  // the button, and that crossing is neither on the video nor on the button.
  function inButtonGap(x, y) {
    const br = btn.getBoundingClientRect();
    const vr = cur.getBoundingClientRect();
    return (
      x >= Math.min(br.left, vr.left) - 8 &&
      x <= Math.max(br.right, vr.right) + 8 &&
      y >= br.top - 8 &&
      y <= vr.top + 8
    );
  }

// @endif
  document.addEventListener(
    "mousemove",
    (e) => {
      if (!e.isTrusted || dragging) return;
      const now = Date.now();
      lastX = e.clientX;
      lastY = e.clientY;
      hasPointer = true;
      if (now - last < 150) return;
      last = now;
      try {
        const els = document.elementsFromPoint(e.clientX, e.clientY);
        const v = els.find((el) => el.tagName === "VIDEO");
        for (const other of document.querySelectorAll("video")) sample(other, other === v);
        const onBtn = !!(btn && els.some((el) => el === btn || btn.contains(el)));
        if (v) {
          clearTimeout(hideT); // resting on the video is not a reason to take the button away
          place(v);
        } else if (onBtn) {
          clearTimeout(hideT);
// @if firefox
        } else if (btn && cur && btn.style.display === "block" && inButtonGap(e.clientX, e.clientY)) {
          clearTimeout(hideT); // crossing the gap between the video and the button above it must not lose the button
// @endif
        } else if (!(menu && menu.style.display === "block")) {
          hideBtn(); // the pointer left the video and is not on the button: it belongs to the video, so it goes
        }
      } catch (err) {}
    },
    true
  );

  // dragging a link: a drop zone appears in the corner, drop the link on it to send it to ShadowStep
  let zone = null;
  function ensureZone() {
    if (zone) return zone;
    zone = document.createElement("div");
    zone.textContent = "\u2193 Drop here to download with ShadowStep";
    zone.style.cssText =
      "position:fixed;right:16px;top:16px;z-index:2147483647;display:none;width:260px;padding:22px 14px;border-radius:14px;" +
      "border:2px dashed #5D5FF0;background:rgba(20,20,22,.92);color:#F3F3F5;font:600 13px Manrope,system-ui,sans-serif;text-align:center;" +
      "box-shadow:0 14px 34px rgba(0,0,0,.5)";
    zone.addEventListener("dragover", (e) => {
      if (!e.isTrusted) return;
      e.preventDefault();
      try { e.dataTransfer.dropEffect = "copy"; } catch (err) {}
      zone.style.background = "rgba(93,95,240,.22)";
    });
    zone.addEventListener("dragleave", () => { zone.style.background = "rgba(20,20,22,.92)"; });
    zone.addEventListener(
      "drop",
      (e) => {
        if (!e.isTrusted) return; // a page cannot drop a link on the zone for itself
        e.preventDefault();
        e.stopPropagation();
        zone.style.display = "none";
        if (hostPaused()) return; // paused while dragging: nothing is sent from this site
        const raw = e.dataTransfer.getData("text/uri-list") || e.dataTransfer.getData("text/plain") || "";
        const url = raw.split(/\s+/).find((x) => /^(https?:|magnet:)/i.test(x)) || "";
        if (!url) return;
        try {
          api.runtime
            .sendMessage({ type: "link", url, page: location.href })
            .then((r) => {
              if (r && r.ok) return;
              toast(
                r && r.why === "bad-token" ? "Wrong token — check it in the ShadowStep popup" :
                r && r.why === "paused" ? "Paused on this site" :
                r && r.why === "no-token" ? "Add the token in the ShadowStep popup" :
                "ShadowStep did not answer"
              );
            })
            .catch(() => toast("ShadowStep did not answer"));
        } catch (err) {}
      },
      true
    );
    (document.documentElement || document.body).appendChild(zone);
    return zone;
  }
  document.addEventListener(
    "dragstart",
    (e) => {
      if (!e.isTrusted) return;
      // the drop zone is a manual command, so enabled=false still shows it; a paused site, or no token to
      // send with, never does
      if (hostPaused() || !cfg.hasToken) return;
      const a = e.target && e.target.closest ? e.target.closest("a[href]") : null;
      if (a) {
        const z = ensureZone();
        z.style.display = "block";
        z.style.background = "rgba(20,20,22,.92)";
      }
    },
    true
  );
  document.addEventListener("dragend", (e) => { if (e.isTrusted && zone) zone.style.display = "none"; }, true);
})();
