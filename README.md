<div align="center">

<img src="assets/logo.png" width="96" alt="ShadowStep">

# ShadowStep

**A small, fast download manager for Windows.** HTTP downloads, torrents, video sites and image galleries in one quiet window, with a browser extension that takes over the browser's downloads.

<img src="docs/screenshots/main.png" width="860" alt="ShadowStep main window">

<img src="docs/screenshots/main-dark.png" width="860" alt="ShadowStep main window in dark mode">

</div>

## Downloads

Every push to `main` is built on a Windows runner by GitHub Actions and published as a **Release**.
Open [Releases](../../releases) and take the newest one:

| Build | What you get |
| --- | --- |
| `ShadowStep-portable-win64.zip` | Unzip anywhere and run `shadowstep.exe`. Nothing is installed. Add an empty file named `portable.txt` next to the exe to keep the database, settings and helper tools in a `data` folder beside it. |
| `ShadowStep-setup-win64.exe` | A normal Windows installer: Start menu entry, optional desktop shortcut, uninstaller. Installs per user by default (no admin prompt) and keeps its data in `%APPDATA%\ShadowStep`. |

Both include the browser extension in an `extension` folder. The same files are also attached to every
Actions run as artifacts. The repository is public: the Releases, the artifacts and the source are there
for anyone to read or download.

## Updates

ShadowStep looks at the newest [Release](../../releases) when it starts and every few hours, and shows a bar in
the window when there is a newer version. **Download & install** fetches the installer, checks its SHA-256
against the digest GitHub publishes for that file, and runs it silently over the old copy; settings and the
download list live in `%APPDATA%\ShadowStep` and are not touched. A portable copy is not replaced under itself:
it downloads the new zip and opens its folder. **Never** turns the check off. The check is one unauthenticated
request to the public GitHub API, so the app needs to be able to reach `api.github.com`.

## Features

### Downloads
HTTP/HTTPS downloads with resume, several connections per file, queues, a global or per-download speed limit, and start/stop schedules.

<img src="docs/screenshots/new-download.png" width="820" alt="New download window">

### Torrents
Magnet links and `.torrent` files through aria2. Pick the files before the download starts, watch seeds, peers, upload speed, total uploaded and ratio, and add your own tracker URLs to a torrent.

<img src="docs/screenshots/torrent-files.png" width="700" alt="Choosing the files of a torrent">

A torrent that finds no peers first shows **Finding peers**, then **Stalled** when nothing is flowing. A stalled torrent keeps re-announcing in the background, gives its download slot to others, and returns to **Downloading** by itself when data arrives.

<img src="docs/screenshots/progress.png" width="700" alt="Progress window of a torrent">

### Video sites
YouTube and other yt-dlp sites, at the quality saved in Settings or picked for one download (Best, 1080p, 720p, 480p, audio only). The extension puts a small button over videos, and the right-click menu has "Download this page's video".

### Image galleries
Flickr, DeviantArt, Pixiv, ArtStation, Imgur albums and Wikimedia Commons categories, through gallery-dl. All pictures of a gallery land in one folder.

### Browser extension
Chrome, Brave, Edge and Firefox. Browser downloads go to ShadowStep instead of the browser's own download bar; magnet links are caught on the page; there is a drop zone for dragging links. Hold **Shift** while clicking a download and the browser keeps that one, so you never have to quit ShadowStep to download something in the browser.

On Firefox the extension stops the request before Firefox starts a download of its own, so nothing appears in Firefox's download panel: the file goes straight to ShadowStep. If ShadowStep isn't running, nothing is stopped and Firefox downloads the file as usual.

<img src="docs/screenshots/extension-overlay.png" width="820" alt="The ShadowStep button over a video, with the quality picker open">

### Look and feel
One flat, quiet design in light and dark: Manrope for text, JetBrains Mono for the numbers, hairline borders, and six accent presets including a monochrome Onyx. Everything follows the accent colour you pick.

<img src="docs/screenshots/settings.png" width="720" alt="Settings in dark mode with the accent presets">

<img src="docs/screenshots/main-onyx.png" width="860" alt="Onyx accent">

### Small things that matter
- Right-click any download for pause, speed limit, schedule and "delete with files".
- A progress window per download, and a completed window when a file finishes.
- Lives in the tray: with no window open it keeps downloading and uses a few MB of memory.
- Portable mode, "start with Windows", and `shadowstep.exe <url or magnet>` from the command line.

<img src="docs/screenshots/context-menu.png" width="860" alt="Right-click menu">

## Browser extension

**Chrome / Brave / Edge**
1. Open `chrome://extensions` and turn on Developer mode.
2. "Load unpacked" and choose the `extension/chrome` folder.
3. Open the extension popup, paste the token from the ShadowStep tray menu ("Copy browser-extension token") and press Save.

**Firefox**
1. Open `about:debugging#/runtime/this-firefox`.
2. "Load Temporary Add-on" and choose `extension/firefox/manifest.json`.
3. Paste the token the same way.

<img src="docs/screenshots/extension-popup.png" width="340" alt="The extension popup">

Over a video the extension puts a small **↓ ShadowStep** button on the player. Click the label to send the video with the quality saved in Settings, or click the arrow to pick a quality for that one download (Best, 1080p, 720p, 480p, audio only); the label turns into **Sent ✓** when ShadowStep has taken it. Drag the button anywhere on the video and it stays there on every video and every visit; "Reset the button position" in the popup puts it back. The button only appears on YouTube, and the "Show the ↓ ShadowStep button over videos" switch turns it off.

## Build it yourself

Windows with the Visual Studio Build Tools ("Desktop development with C++") and Rust from [rustup](https://rustup.rs):

```
cargo build --release
target\release\shadowstep.exe
```

The helper tools (aria2, yt-dlp, gallery-dl, and ffmpeg when you ask for it) are downloaded once on first use into `%APPDATA%\ShadowStep\tools`, not shipped with the app.

## Where the data lives

| | Normal | Portable (`portable.txt` next to the exe) |
| --- | --- | --- |
| Database, settings, tools | `%APPDATA%\ShadowStep` | `data\` beside the exe |
| Default download folder | your `Downloads` folder | `Downloads\ShadowStep` beside the exe |

An installed copy never writes into its own program folder.

## About the screenshots

The images in `docs/screenshots` are rendered from the app's own Slint interface by a headless render harness. The harness compiles the same `ui/app.slint` and embeds the same font files the exe ships (`assets/fonts/Manrope-*.ttf` and `JetBrainsMono-*.ttf`, imported at the top of `ui/app.slint`), so the type, layout and colours are the real ones, but they are not screenshots of a Windows desktop. Every file name in these images is made up for the demo. The two `extension-*.png` images are renders as well: the extension's popup and its video button, rendered in a headless Chrome against a demo page, not captures from an installed Chrome with a real video site open.

## Licence

ShadowStep is proprietary software: © 2026 yonechan09-hub, all rights reserved. See [LICENSE](LICENSE).

Third-party components and their licences (Slint, the Manrope font, aria2, yt-dlp, ffmpeg, gallery-dl
and the Rust crates) are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). The interface is
built with Slint under its Royalty-free Desktop, Mobile and Web Applications License 2.0; the
attribution that licence asks for is the About dialog in the app (**Tools -> About ShadowStep**).

<img src="docs/screenshots/about.png" width="460" alt="About ShadowStep, with the Slint attribution">
