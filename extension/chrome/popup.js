const api = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);

async function check(port, token) {
  const dot = $("dot"), st = $("status");
  if (!token) { dot.className = "dot"; st.textContent = "Paste the token to connect"; return; }
  try {
    const r = await fetch(`http://127.0.0.1:${port}/ping`, { headers: { "X-ShadowStep-Token": token } });
    if (r.ok) { dot.className = "dot ok"; st.textContent = "Connected to ShadowStep"; }
    else { dot.className = "dot"; st.textContent = "Wrong token"; }
  } catch (e) {
    dot.className = "dot"; st.textContent = "ShadowStep isn't running";
  }
}

(async () => {
  const c = await api.storage.local.get({ port: 6819, token: "", enabled: true, shiftBypass: true });
  $("token").value = c.token; $("port").value = c.port; $("enabled").checked = c.enabled;
  $("shiftb").checked = c.shiftBypass !== false;
  $("shiftb").onchange = () => api.storage.local.set({ shiftBypass: $("shiftb").checked });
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
    vb.onclick = async () => {
      vb.disabled = true;
      let r = null;
      const pick = $("vq").value; // "" = nothing chosen: the saved setting decides
      const msg = { type: "media", url: tab.url };
      if (pick !== "") msg.vq = Number(pick);
      try { r = await api.runtime.sendMessage(msg); } catch (e) {}
      vb.textContent = r && r.ok ? "Sent to ShadowStep" : "Failed: is ShadowStep running?";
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
  if (!(host === "youtube.com" || host.endsWith(".youtube.com") || host === "youtu.be")) return;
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
