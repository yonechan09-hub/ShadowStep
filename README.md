<div align="center">

<img src="assets/logo.png" width="110" alt="ShadowStep logo">

# ShadowStep

**Every download. One quiet window. Nothing you didn't ask for.**

A lightweight download manager for Windows that handles HTTP files, torrents, video sites and image galleries — with a browser extension that puts the download button *above* the video, where it belongs.

[![Latest release](https://img.shields.io/github/v/release/yonechan09-hub/ShadowStep?label=release&color=5D5FF0)](https://github.com/yonechan09-hub/ShadowStep/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2B%2064--bit-5D5FF0)](https://github.com/yonechan09-hub/ShadowStep/releases/latest)
[![Extension](https://img.shields.io/badge/extension-1.0.21-5D5FF0)](#browser-extension)
[![Licence](https://img.shields.io/badge/licence-proprietary-5D5FF0)](LICENSE)

<img src="docs/screenshots/main.png" width="880" alt="ShadowStep main window in dark mode, with HTTP, torrent, video and gallery downloads in one list">

*Dark mode, indigo accent. One list for everything: files, torrents, videos, galleries.*

</div>

---

## Why ShadowStep

Most download managers are either a browser tab that forgets, or a bloated suite that wants your account, your telemetry and half your RAM. ShadowStep is neither.

- **Light by design.** A single native Windows app written in Rust with a Slint interface. It lives in the tray, keeps downloading with no window open, and stays out of your way.
- **Everything in one list.** An ISO over HTTP, a torrent, a YouTube video and a Pixiv gallery sit side by side, each with its real status, speed and ETA.
- **Honest states.** A torrent with no peers says *Finding peers*, then *Stalled*, and goes back to *Downloading* on its own when data arrives. A failed gallery fails loudly instead of pretending it finished.
- **No account, no cloud, no ads.** Your downloads, settings and history live on your machine. The browser extension talks to the app over `127.0.0.1` with a token only you hold.

---

## Features

### ⬇️ HTTP & HTTPS downloads

- Resume that actually verifies: if the file on the server changed since you paused (ETag / Last-Modified / `Content-Range`), the stale parts are discarded instead of silently stitching two different files together.
- Several connections per file (4 / 8 / 16 / 24), shared fairly between running downloads.
- Queues with priorities, a **Completed** column that remembers the day and time each file finished, and a paste bar at the bottom: drop an address or magnet link, press Enter, done.

<img src="docs/screenshots/new-download.png" width="880" alt="The New download dialog in light mode: link, file name, folder, size, schedule, Download later or Start download">

*Check the link, name and folder before it starts — or send it to Download later.*

### 🧲 Torrents

- Magnet links and `.torrent` files through aria2.
- Pick which files to download before anything starts (optional; can be turned off).
- Live seeds, peers, upload speed, total uploaded and ratio in the list.
- Public trackers are added to public torrents only; private torrents are left exactly as their tracker expects.

### 🎬 Video sites

- YouTube and the many other sites yt-dlp understands.
- The size is chosen on the **↓ ShadowStep** button above the video, from the sizes that video *really* offers — if the best is 480p, the list shows 480p and nothing else. **Audio only** is always the last entry.
- The quality in Settings (Best available, 1080p, 720p, 480p, Audio only) is only the default for when no size was picked.
- Optional YouTube HD support fetches ffmpeg once, when you ask for it.

<div align="center">
<img src="docs/screenshots/video-button.png" width="880" alt="The ↓ ShadowStep button above the video, outside the picture, with the size list open: 1440p down to 144p, Audio only at the end">

*The button sits above the video, outside the picture, and the size list is read fresh from that video on every press.*
</div>

### 🖼️ Image galleries

Flickr, DeviantArt, Pixiv, ArtStation, Imgur albums and Wikimedia Commons categories through gallery-dl — every picture of a gallery lands in one folder, and a partial failure keeps what arrived so a retry resumes instead of restarting.

### 🔗 Batch links & Grab links

Paste a list of links, load a `.txt` file, or let **Grab links** scan a page for its files — then queue them all at once.

### 🚦 A speed limit that means it

- A **global limit** that caps the *sum* of everything — HTTP, torrents, videos and galleries together — not each download separately.
- A per-download limit on top; the lower of the two wins.
- Units are decimal and consistent everywhere: 1 MB/s means the same thing in the header, in Settings and in the engine.

### 🕐 Schedules & queues

- Start and stop times per download, plus a daily schedule (for example, download from 02:00 to 08:00 and stay quiet the rest of the day).
- Named queues — *"Night downloads"* — each with its own parallelism (1 / 2 / 3 / 5 at a time) and priority order.
- When everything finishes: do nothing, exit, sleep, or shut down. Your call, set once.

<div align="center">
<img src="docs/screenshots/completed.png" width="520" alt="Editing a queue named Night downloads, choosing how many downloads run at the same time">

*Queues run in order; priority moves a download up or down the line.*
</div>

### 🎨 Look & feel

- Light and dark, hairline borders, Manrope for text and JetBrains Mono for the numbers.
- Six accent presets — Emerald, Indigo, Amber, Rose, Cyan and Slate (monochrome).
- Sort new downloads into folders by type, watch the clipboard for links, start with Windows, sound and/or notification when a download finishes — all optional, all off or on exactly as you left them.

<img src="docs/screenshots/settings.png" width="880" alt="Settings in dark mode: folders, proxy, connections, speed limit, video quality, schedule, appearance and behaviour toggles">

*Everything lives in one Settings window. No account page, no upsell.*

<img src="docs/screenshots/main-dark.png" width="880" alt="ShadowStep main window in light mode with the same download list">

*The same window in light mode.*

### 🛡️ Privacy & safety

- The extension bridge listens on **`127.0.0.1` only** and requires your personal token; a wrong token is reported as a wrong token, not as "app not running".
- Helper tools (aria2, yt-dlp, gallery-dl, ffmpeg) are **pinned to exact versions and verified by SHA-256** before they ever run — never "latest", never unverified.
- Torrent file paths are confined to the download folder, and cleanup only ever touches folders ShadowStep itself owns.
- Settings are written atomically, so a crash mid-save cannot corrupt them.

### …and the small things

Right-click any download for pause, speed limit, schedule and *delete with files*. A progress window per download and a completed window when a file finishes. Portable mode with a `portable.txt` next to the exe. `shadowstep.exe <url or magnet>` from the command line. **Check for updates** looks for a newer app *and* a newer extension in one press.

---

## Browser extension

One shared source, two builds — **Firefox and Chrome both at version 1.0.21**, behaving the same way:

- Browser downloads are handed to ShadowStep; holding **Shift** keeps one in the browser.
- Magnet links are caught on the page.
- Over a video, a **↓ ShadowStep** button sits **above the player, outside the picture** — like the classic download managers — in both browsers. Drag it where you like; it remembers, and fullscreen keeps it within reach.
- Pausing a site takes it fully out: no capture, no button, no contact with the app. Turning off *"Send browser downloads"* stops automatic capture while manual sends keep working.
- Cookies come from the tab's own cookie store (Firefox containers and private windows included) and go only to the local app, behind your token.

<div align="center">
<img src="docs/screenshots/extension-popup.png" width="320" alt="The extension popup: connected status, token and port, download toggles, this page's video">
&nbsp;&nbsp;
<img src="docs/screenshots/extension-install.png" width="380" alt="The How to install the extension window, with a section for Firefox and one for Chrome">
</div>

**The size of a video.** Press the button and it reads the sizes that video offers, highest first, **Audio only** last. It keeps working after the video changes in the same tab. Where no list can be offered, the button says why, in the place the list would have opened, instead of sending quietly — *"Add the token in the popup"*, *"ShadowStep did not answer"*, *"Only the streaming quality is available…"*. The right-click menu sends the best available and never offers a choice.

**Videos in a feed.** On a feed or home page the page itself doesn't name the video, so the button sends the video request the page made while it played. If none has been seen yet it says *"Open the video first"* — play it for a moment and press again. Same in Firefox and Chrome.

### Install the extension — from inside the app

You don't need this page to install it: the app guides you. In ShadowStep's sidebar, **Extension installation** opens the **How to install the extension** window (pictured above), with a section and step-by-step explanation for each browser:

- **Firefox:** press **Get the extension** in that window — it downloads the Mozilla-signed file from the release and opens it, so Firefox shows its own "Add ShadowStep?" prompt. Click **Add**; that prompt *is* the install, and nothing is added behind your back. It stays installed across restarts.
- **Chrome / Brave / Edge:** the window's numbered steps sit next to **Copy the address**, which copies `chrome://extensions` for the address bar, and **Open the folder**, which opens the `extension\chrome` folder this install carries. Paste the address, turn on Developer mode, press "Load unpacked" and choose that folder — once.

Then click the ShadowStep button in the browser, paste the token from the tray menu (*"Copy browser-extension token"*) and press Save.

Manually, without the app window: Firefox takes the signed [shadowstep-firefox.xpi](https://github.com/yonechan09-hub/ShadowStep/releases/latest/download/shadowstep-firefox.xpi) opened or dragged into a Firefox window; Chrome takes the shipped `extension\chrome` folder as an unpacked extension, as above.

It is not in the Chrome Web Store, so Chrome shows a "Disable developer mode extensions" prompt when it starts; that is normal for an unpacked extension, and keeping developer mode on keeps it loaded.

<details>
<summary><b>Running the Firefox extension unsigned</b> (developers, or a browser that allows it)</summary>

This one does not survive a restart:
1. Use Firefox ESR, Developer Edition or Nightly, and set `xpinstall.signatures.required` to `false` in `about:config`.
2. Open `about:debugging#/runtime/this-firefox`, "Load Temporary Add-on", choose `extension/firefox/manifest.json`. Firefox removes it when it closes.
3. Paste the token the same way.

</details>

---

## Install ShadowStep

Take the newest file from [Releases](../../releases):

| File | What it is |
| --- | --- |
| `ShadowStep-portable-win64.zip` | Unzip anywhere and run `shadowstep.exe`. Nothing is installed. |
| `ShadowStep-setup-win64.exe` | A normal per-user installer: Start menu entry, optional desktop shortcut, uninstaller. |
| `shadowstep-firefox.xpi` | The Mozilla-signed Firefox extension, version 1.0.21. |

Both app packages carry the browser extension in an `extension` folder — the same build as the signed Firefox file on the release — and the installer also offers it as a checkbox at the end.

**Requirements.** Windows 10 or newer, 64-bit. The installer checks this and will not run on anything older. The portable zip is not checked, but needs Windows 10 or newer in practice because it relies on `tar.exe`. The first time a feature needs a helper tool (aria2, yt-dlp, gallery-dl, ffmpeg), ShadowStep downloads that pinned, hash-verified tool, so that moment needs an internet connection.

**Windows will warn on first run.** Neither `ShadowStep-setup-win64.exe` nor `shadowstep.exe` is code-signed, so Windows SmartScreen shows "Windows protected your PC" the first time you open a downloaded copy. Choose **More info**, then **Run anyway**. The warning is about the missing signature, not about anything found in the file.

**Updates.** **Check for updates** in the sidebar looks for a newer app and a newer extension in one press and says plainly when there is nothing new. Only the newest release is kept on the Releases page.

---

## Build it yourself

Windows with the Visual Studio Build Tools ("Desktop development with C++") and Rust from [rustup](https://rustup.rs):

```
cargo build --release
target\release\shadowstep.exe
```

The helper tools (aria2, yt-dlp, gallery-dl, ffmpeg when you ask for it) are downloaded on first use, not shipped. Every pull request is checked on Windows (`cargo test` plus extension-source sync) before it can merge.

### Project layout

```
src/main.rs        the app: window, tray, settings, queues, schedules
src/engine.rs      download engines: HTTP, torrents, video, galleries, limits
src/api.rs         the local extension bridge (127.0.0.1, token-guarded)
src/update.rs      update checks for the app and the extension
ui/app.slint       the whole interface
extension/shared/  one source for the browser extension…
extension/build.mjs …which generates extension/chrome/ and extension/firefox/
installer/         the Inno Setup script
```

Editing the extension? Change `extension/shared/`, run `node extension/build.mjs`, and commit the generated folders with it — see [extension/README.md](extension/README.md).

## Where the data lives

| | Normal | Portable (`portable.txt` next to the exe) |
| --- | --- | --- |
| Database, settings, tools | `%APPDATA%\ShadowStep` | `data\` beside the exe |

---

## Licence & thanks

ShadowStep is proprietary software: © 2026 yonechan09-hub, all rights reserved. See [LICENSE](LICENSE).

It stands on excellent open-source tools — [aria2](https://aria2.github.io/) for torrents, [yt-dlp](https://github.com/yt-dlp/yt-dlp) for video sites, [gallery-dl](https://github.com/mikf/gallery-dl) for galleries and [ffmpeg](https://ffmpeg.org/) for merging — each fetched on first use, pinned and hash-verified. Third-party components and their licences are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). The interface is built with Slint under its Royalty-free Desktop, Mobile and Web Applications License 2.0; the attribution it asks for is in the app's About dialog.

<div align="center">

**ShadowStep — set it downloading, then forget about it.**

</div>
