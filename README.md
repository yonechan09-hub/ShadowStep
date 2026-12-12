<div align="center">

<img src="assets/logo.png" width="96" alt="ShadowStep">

# ShadowStep

**A small, fast download manager for Windows.** HTTP downloads, torrents, video sites and image galleries in one quiet window.

<img src="docs/screenshots/main.png" width="860" alt="ShadowStep main window">

<img src="docs/screenshots/main-dark.png" width="860" alt="ShadowStep main window in dark mode">

</div>

## Install

Take the newest file from [Releases](../../releases).

- `ShadowStep-portable-win64.zip` - unzip anywhere and run `shadowstep.exe`. Nothing is installed.
- `ShadowStep-setup-win64.exe` - a normal per-user installer: Start menu entry, optional desktop shortcut, uninstaller.

Both carry the browser extension in an `extension` folder, the same build as the signed Firefox file on the release. Firefox adds the signed build in one press (**Extension installation** in the app, or the box at the end of the installer); Chrome loads that folder once, and the same window gives the steps.

**Installing the extension from the app.** The sidebar's **Extension installation** opens **How to install the extension**, with a section for each browser. In the Firefox section, **Get the extension** downloads the signed file from the release page and opens it, so Firefox shows its own Add prompt: that prompt is the install, and nothing is added behind your back. In the Chrome section the numbered steps sit next to **Copy the address**, which copies `chrome://extensions` for the address bar, and **Open the folder**, which opens the extension folder this install carries.

**Requirements.** Windows 10 or newer, 64-bit. The installer checks this and will not run on anything older. The portable zip is not checked, but it needs Windows 10 or newer in practice because it relies on `tar.exe`. The first time a feature needs a helper tool (aria2, yt-dlp, gallery-dl, ffmpeg) ShadowStep downloads it, so that moment needs an internet connection.

**Windows will warn on first run.** Neither `ShadowStep-setup-win64.exe` nor `shadowstep.exe` is code-signed, so Windows SmartScreen shows "Windows protected your PC" the first time you open a downloaded copy. Choose **More info**, then **Run anyway**. The warning is about the missing signature, not about anything found in the file.

**Updates.** **Check for updates** in the sidebar looks for a newer app and a newer extension in one press and says plainly when there is nothing new. Only the newest release is kept on the Releases page.

## Features

### Downloads
HTTP and HTTPS with resume, several connections per file, queues, a global or per-download speed limit, start and stop schedules, and a Completed column that keeps the day and time each file finished.

### Torrents
Magnet links and `.torrent` files through aria2. Choose the files before the download starts, and watch seeds, peers, upload speed, total uploaded and ratio. A torrent with no peers shows Finding peers, then Stalled, and returns to Downloading on its own when data arrives.

<img src="docs/screenshots/extension-overlay.png" width="820" alt="The ↓ ShadowStep button on the player of a video page">

### Video sites
YouTube and other yt-dlp sites. The size is chosen on the button over the video, from the sizes that video really offers: the list is read again on every press, highest first, with **Audio only** at the end. Picking one downloads that size. The right-click menu sends the best available and offers no choice, and the download window has no quality choice either. The quality in Settings (Best available, 1080p, 720p, 480p or Audio only) is the default used when no size was picked. The video tool is fetched the first time a size list is asked for, and the button says so while that happens.

### Galleries
Flickr, DeviantArt, Pixiv, ArtStation, Imgur albums and Wikimedia Commons categories, through gallery-dl. All pictures of a gallery land in one folder.

### Batch links
Paste a list of links, load a `.txt`, or scan a page for its files, then queue them all at once.

### Browser extension
Firefox and Chrome (the Chrome build ships in the `extension` folder and loads as an unpacked extension, see below). Browser downloads go to ShadowStep, magnet links are caught on the page, and holding **Shift** keeps one in the browser. Over a video the extension puts a **↓ ShadowStep** button on the player.

<img src="docs/screenshots/extension-popup.png" width="340" alt="The extension popup">

### Look and feel
Light and dark, Manrope for text, JetBrains Mono for the numbers, hairline borders, and six accent presets (Emerald, Indigo, Amber, Rose, Cyan and Slate), the last one monochrome.

<img src="docs/screenshots/settings.png" width="720" alt="Settings in dark mode with the accent presets">

### Also
Right-click any download for pause, speed limit, schedule and "delete with files". A progress window per download and a completed window when a file finishes. Lives in the tray and keeps downloading with no window open. Portable mode, start with Windows, and `shadowstep.exe <url or magnet>` from the command line.

## Browser extension

**The size of a video.** Press the **↓ ShadowStep** button over a video and it reads the sizes that video offers, then lists them, highest first, with **Audio only** as the last entry; picking one sends that size. The list is that video's own, read again on every press, so a video whose best is 480 shows 480 and nothing else. It keeps working after the video changes: open another video in the same tab and the button comes back on it.

Where the list cannot be offered, the button says why, in the place the list would have opened, instead of sending quietly. "This page could not be read, so there is no size to pick" when the app could not read the page, or the tool's own sentence in its place when the app has one to give, and nothing is sent. "Add the token in the popup" when the extension has no token yet, and nothing is sent. "ShadowStep did not answer" when the app is not running, "The video tool could not be downloaded" when the tool could not be fetched, and "Only the streaming quality is available. Change it in the player and it will change." when the page really has no size to choose - in those three the file is sent as the page plays it. If the site's own session cookies get in the way of reading the sizes, the read is tried once without them.

The right-click menu sends the best available and never offers a choice.

**Videos in a feed.** On a feed or home page (an address that is only the site, such as `facebook.com`) the page itself does not name the video, so the **↓ ShadowStep** button and the right-click menu send the video request the page made while it played. If none has been seen yet, they say "Open the video first": play the video for a moment, or open it on its own page, and press the button again. This works the same in Firefox and Chrome.

**Firefox**
1. Download [shadowstep-firefox.xpi](https://github.com/yonechan09-hub/ShadowStep/releases/latest/download/shadowstep-firefox.xpi) and open it, or drag it into a Firefox window.
2. Firefox asks "Add ShadowStep?" - click **Add**. It stays installed across restarts.
3. Click the ShadowStep button, paste the token from the tray menu ("Copy browser-extension token") and press Save.

**Chrome / Brave / Edge**
The Chrome build ships with ShadowStep, in the `extension\chrome` folder next to the program. Chrome takes it as an unpacked folder, once:
1. Open `chrome://extensions` and turn on Developer mode.
2. Press "Load unpacked" and choose that folder (**Extension installation** in the app opens it for you).
3. Paste the token from the tray menu ("Copy browser-extension token") into the popup and press Save.

It is not in the Chrome Web Store, so Chrome shows a "Disable developer mode extensions" prompt when it starts; that is normal for an unpacked extension, and keeping developer mode on keeps it loaded.

**Running the Firefox extension unsigned** (developers, or a browser that allows it). This one does not survive a restart:
1. Use Firefox ESR, Developer Edition or Nightly, and set `xpinstall.signatures.required` to `false` in `about:config`.
2. Open `about:debugging#/runtime/this-firefox`, "Load Temporary Add-on", choose `extension/firefox/manifest.json`. Firefox removes it when it closes.
3. Paste the token the same way.

## Build it yourself

Windows with the Visual Studio Build Tools ("Desktop development with C++") and Rust from [rustup](https://rustup.rs):

```
cargo build --release
target\release\shadowstep.exe
```

The helper tools (aria2, yt-dlp, gallery-dl, ffmpeg when you ask for it) are downloaded on first use, not shipped.

## Where the data lives

| | Normal | Portable (`portable.txt` next to the exe) |
| --- | --- | --- |
| Database, settings, tools | `%APPDATA%\ShadowStep` | `data\` beside the exe |

## Licence

ShadowStep is proprietary software: © 2026 yonechan09-hub, all rights reserved. See [LICENSE](LICENSE).

Third-party components and their licences are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). The interface is built with Slint under its Royalty-free Desktop, Mobile and Web Applications License 2.0; the attribution it asks for is in the app's About dialog.
