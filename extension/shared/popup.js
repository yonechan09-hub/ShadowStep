const api = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);

async function check(port, token) {
  const dot = $("dot"), st = $("status");
  if (!token) { dot.className = "dot"; st.textContent = "Paste the token to connect"; return; }
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 2500);
  try {
    const r = await fetch(`http://127.0.0.1:${port}/ping`, { headers: { "X-ShadowStep-Token": token }, signal: ctl.signal });
    if (r.ok) { dot.className = "dot ok"; st.textContent = "Connected to ShadowStep"; }
    // 401/403: the app answered and the token is wrong. Anything else is the app answering with an error,
    // and a timeout / refused connection below is the app not answering at all: three different fixes.
    else if (r.status === 401 || r.status === 403) { dot.className = "dot"; st.textContent = "Wrong token"; }
    else { dot.className = "dot"; st.textContent = "ShadowStep answered with an error (" + r.status + ")"; }
  } catch (e) {
    dot.className = "dot"; st.textContent = "ShadowStep isn't running";
  } finally {
    clearTimeout(timer);
  }
}

// Cookies for one address, from the tab's own cookie store when it has one (a Firefox container / private
// tab). Chrome tab objects carry no cookieStoreId, so there the store is simply not passed.
async function cookieHeader(url, storeId) {
  try {
    const q = { url };
    let mv2 = false;
    try { mv2 = api.runtime.getManifest().manifest_version === 2; } catch (e) {}
    if (storeId && mv2) q.cookieStoreId = storeId;
    const list = await api.cookies.getAll(q);
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch (e) {
    return "";
  }
}

(async () => {
  const c = await api.storage.local.get({ port: 6819, token: "", enabled: true, shiftBypass: true, vq: 0 });
  $("token").value = c.token; $("port").value = c.port; $("enabled").checked = c.enabled;
  $("shiftb").checked = c.shiftBypass !== false;
  $("shiftb").onchange = () => api.storage.local.set({ shiftBypass: $("shiftb").checked });
  // the choice for videos sent from this browser: remembered, so pressing the pill never asks again
  $("qvq").value = String(c.vq == null ? 0 : c.vq);
  $("qvq").onchange = () => api.storage.local.set({ vq: Number($("qvq").value) || 0 });
  check(c.port, c.token);
  $("save").onclick = async () => {
    const v = { port: Number($("port").value) || 6819, token: $("token").value.trim(), enabled: $("enabled").checked };
    await api.storage.local.set(v);
    check(v.port, v.token);
  };
})();

// "Download this page's video": on any page, the app reads the page and says so when there is nothing on it
async function loadMedia() {
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  if (!tab) return;
  if (/^https?:/i.test(tab.url || "")) {
    const vb = $("vid");
    vb.style.display = "block";
    $("vqcard").style.display = "flex";
    // the card is shown either way; the picker is live only where the app can honour it, and it is the app that says
    // so, so the two can never disagree. A paused site is never even probed, and nothing is sent from it.
    (async () => {
      let pick = false;
      let whyText = "";
      try {
        const c = await api.storage.local.get({ port: 6819, token: "", pausedHosts: [] });
        const host = new URL(tab.url).hostname.toLowerCase().replace(/^www\./, "");
        const paused = (Array.isArray(c.pausedHosts) ? c.pausedHosts : []).some((k) => {
          const s = String(k || "").toLowerCase().replace(/^www\./, "");
          return !!s && (host === s || host.endsWith("." + s));
        });
        if (paused) {
          whyText = "Paused on this site — nothing is sent from here.";
          vb.disabled = true;
          vb.textContent = "Paused on this site";
        } else if (!c.token) {
          whyText = "Add the token above to choose a size.";
        } else {
          // Cookies stay in the size probe, deliberately (the background documents why): a login-only video
          // can only be read with the page's session, from this tab's cookie store.
          const r = await fetch(`http://127.0.0.1:${c.port}/pickable`, {
            method: "POST",
            headers: { "Content-Type": "application/json", "X-ShadowStep-Token": c.token },
            body: JSON.stringify({ url: tab.url, cookie: await cookieHeader(tab.url, tab.cookieStoreId) }),
          });
          if (r.ok) pick = !!(await r.json()).pick;
          else if (r.status === 401 || r.status === 403) whyText = "Wrong token — check it above.";
          else whyText = "ShadowStep answered with an error (" + r.status + ").";
        }
      } catch (e) {
        whyText = "ShadowStep did not answer.";
      }
      $("vq").disabled = !pick;
      if (whyText) $("vqwhy").textContent = whyText;
      $("vqwhy").style.display = pick ? "none" : "block";
    })();
    vb.onclick = async () => {
      vb.disabled = true;
      let r = null;
      const pick = $("vq").value; // "" = nothing chosen: the saved setting decides
      const msg = { type: "media", url: tab.url, page: tab.url, storeId: tab.cookieStoreId || "" };
      if (pick !== "") msg.vq = Number(pick);
      try { r = await api.runtime.sendMessage(msg); } catch (e) {}
      vb.textContent =
        r && r.ok ? "Sent to ShadowStep" :
        r && r.why === "bad-token" ? "Wrong token — check it above" :
        r && r.why === "no-token" ? "Add the token above first" :
        r && r.why === "paused" ? "Paused on this site" :
        r && r.why === "no-answer" ? "Failed: ShadowStep did not answer" :
        "Failed";
      vb.disabled = !!(r && r.ok); // a failure can be retried after fixing its cause, without reopening the popup
    };
  }
}
loadMedia();

// the button over videos: on/off for everything, and on/off for the site you are on
(async () => {
  const st = await api.storage.local.get({ videoButton: true, hiddenSites: [] });
  $("vbtn").checked = st.videoButton !== false;
  $("vbtn").onchange = () => api.storage.local.set({ videoButton: $("vbtn").checked });
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  let host = "";
  try { host = new URL(tab.url).hostname.replace(/^www\./, ""); } catch (e) {}
  if (!host) return;
  $("siterow").style.display = "flex";
  $("sitename").textContent = host;
  const hidden = (list) => list.some((s) => host === s || host.endsWith("." + s));
  $("sitebtn").checked = !hidden(st.hiddenSites);
  $("sitebtn").onchange = async () => {
    const cur = (await api.storage.local.get({ hiddenSites: [] })).hiddenSites;
    const rest = cur.filter((s) => s !== host);
    if (!$("sitebtn").checked) rest.push(host);
    await api.storage.local.set({ hiddenSites: rest });
  };
})();

// Pause on this site: nothing is taken there and the video button stays away. The list is shared with the
// background and the content script through storage.local, the one storage API Firefox MV2 and Chrome MV3 agree on.
(async () => {
  const key = (h) => String(h || "").toLowerCase().replace(/^www\./, "");
  const listOf = async () => {
    const s = await api.storage.local.get({ pausedHosts: [] });
    return Array.isArray(s.pausedHosts) ? s.pausedHosts.map(key).filter(Boolean) : [];
  };
  let host = "";
  try {
    const [tab] = await api.tabs.query({ active: true, currentWindow: true });
    host = key(new URL(tab.url).hostname);
  } catch (e) {}
  const covers = (list) => !!host && list.some((s) => host === s || host.endsWith("." + s));
  const draw = async () => {
    const hosts = await listOf();
    $("pausesite").checked = covers(hosts);
    const list = $("pauselist");
    list.textContent = "";
    $("pauselistwrap").style.display = hosts.length ? "flex" : "none";
    for (const h of hosts) {
      const row = document.createElement("div");
      row.className = "prow";
      const name = document.createElement("span");
      name.textContent = h;
      const rm = document.createElement("button");
      rm.textContent = "Remove";
      rm.onclick = async () => {
        const cur = await listOf();
        await api.storage.local.set({ pausedHosts: cur.filter((x) => x !== h) });
        draw();
      };
      row.appendChild(name);
      row.appendChild(rm);
      list.appendChild(row);
    }
  };
  $("pausehost").textContent = host || "this site";
  if (!host) {
    $("pausesite").disabled = true;
  } else {
    $("pausesite").onchange = async () => {
      const cur = await listOf();
      const rest = cur.filter((s) => !(host === s || host.endsWith("." + s)));
      if ($("pausesite").checked) rest.push(host);
      await api.storage.local.set({ pausedHosts: rest });
      draw();
    };
  }
  draw();
})();

// the button over videos can be dragged; this puts it back in the top-right corner
$("resetpos").onclick = async () => {
  await api.storage.local.remove("btnPos");
  $("resetpos").textContent = "Position reset";
};

// extension version + last events, so a stale extension or a missed Shift is visible
(async () => {
  try { $("ver").textContent = "Extension v" + api.runtime.getManifest().version; } catch (e) {}
  try {
    const s = await api.storage.local.get({ dbg: [] });
    if (Array.isArray(s.dbg) && s.dbg.length) {
      $("dbgwrap").style.display = "block";
      $("dbg").textContent = s.dbg.slice(-12).join("\n");
    }
  } catch (e) {}
})();
