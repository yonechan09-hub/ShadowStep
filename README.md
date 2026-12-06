# ShadowStep (stage 2.5)

Black / red download manager written in Rust. One exe, no external tools.

## Build (Windows)
1. Visual Studio Build Tools -> workload "Desktop development with C++"
2. Rust from https://rustup.rs (default options)
3. In this folder:   cargo build --release
4. Run:              target\release\shadowstep.exe

## Browser extension
Chrome / Brave / Edge:
  1. open chrome://extensions  (brave://extensions)  and turn on Developer mode
  2. "Load unpacked" -> choose the folder  extension\chrome
Firefox:
  1. open about:debugging#/runtime/this-firefox
  2. "Load Temporary Add-on" -> choose  extension\firefox\manifest.json

Pairing (once):
  1. run shadowstep.exe
  2. right-click its tray icon -> "Copy browser-extension token"
  3. click the extension icon in the browser, paste the token, Save
  The dot turns red-lit and says "Connected to ShadowStep".

Now browser downloads go to ShadowStep. Right-click any link -> "Download with ShadowStep".
If ShadowStep isn't running, the browser downloads normally.

## Data
%APPDATA%\ShadowStep\  (shadowstep.db, token.txt, tmp\)    Downloads: Downloads\ShadowStep

## Settings (button "Settings" in the app)
Download folder and connections per download (4 / 8 / 16). Saved in %APPDATA%\\ShadowStep\\settings.json.

## Video catcher (browser extension 0.2.0)
Open a page with a video, click the extension icon: "VIDEOS ON THIS PAGE" lists the real media files
the page loaded (mp4 / webm / mp3 ...). Press Download to send one to ShadowStep.
Not supported yet: YouTube (split audio/video streams) and m3u8 / mpd playlists. Torrent: next stage.
After updating, reload the extension in brave://extensions (the refresh icon).

## Stage 3 (final features)
- Sidebar: All / Active / Completed / Paused, tools, speed graph and totals at the bottom.
- Grab Link (sidebar): paste many links, load a .txt file, or paste a page link and press "Scan page"
  to pull every download link (rar parts, zip, mp4 ...) out of it. "Download all" adds them together.
- YouTube, Vimeo, TikTok, X, Instagram ...: paste the link (or use the extension button / right-click menu).
  A helper tool (yt-dlp) is downloaded once into %APPDATA%\\ShadowStep\\tools. "YouTube HD" in Settings
  also downloads ffmpeg once (about 100 MB) so 1080p and above can be merged.
- Settings: folder, proxy, connections, speed limit, sort by type, ask before adding browser downloads,
  clipboard watcher, start with Windows, action when all downloads finish.
- Tray: running downloads, Show, Pause all, Resume all, token, Exit.
Not included yet: torrents.

## Stage 4
- New logo: app, window/taskbar icon, tray icon, exe icon and the browser extension icons.
- The extension now takes the download before the browser's own "Save as" window (Chrome/Brave/Edge).
  If ShadowStep isn't running the browser downloads normally.
- ShadowStep starts hidden with Windows (tray only) and opens its window by itself when a download arrives.
  Starting a second copy just brings the running window forward.

## Stage 5
- Torrents: magnet links and .torrent files (paste, Grab Link, "Torrent file" button, browser magnet clicks,
  optional "Open magnet links with ShadowStep"). Uses aria2, downloaded once into %APPDATA%\ShadowStep\tools.
- Extension 0.5.0: IDM-style "ShadowStep" button over videos, right-click on a video/link/page, magnet links.
- Same link twice is not added twice. "Clear completed" in the sidebar. Sound when a download finishes.
- Problems are written to %APPDATA%\ShadowStep\crash.log.

## Stage 6
- Right-click menu on a download (Open file, Open containing folder, Copy link(s), Copy SHA-256, Pause, Resume,
  Priority +/-, Move to queue, Re-download, Move to Trash, Delete with files). Trash has its own list in the sidebar.
- Queues: sidebar panel (switch / Start / Stop / + / Edit). Each queue has its own "running at the same time" limit,
  and a download with higher priority starts first inside its queue.
- Drop files on the window: .torrent, .url link files, text files with links.
- Dragging a link in the browser shows a drop zone (extension 0.6.0).

## Stage 7
- Video quality (Best / 1080p / 720p / 480p / Audio) in Settings. YouTube needs ffmpeg for most videos now:
  ShadowStep fetches it by itself when a video says "Requested format is not available", and updates yt-dlp when it is old.
- Confirmation before "Delete with files", "Remove from list" and "Clear completed".
- The window comes to the front when a browser download arrives (Settings: "Open ShadowStep when a browser download arrives").
- Extension 0.7.0: switch the video button off everywhere or per site from the extension popup.

## Stage 8
- The window is drawn by the GPU (OpenGL) now, which stops the blank window after hiding/showing it and the flicker.
  If OpenGL is not available on a PC, run with the environment variable SLINT_BACKEND=winit-software.
- New look: icons, glow, shadows, animated progress, round action buttons, search in the list (type in the top bar).

## Stage 9 (light on memory)
- CPU renderer again (no OpenGL driver memory). The main window is destroyed completely when closed and
  rebuilt when opened, so the tray-only memory is tiny and the blank-window problem can't happen.
- Windows is asked to take back unused memory while the window is closed or minimized.
- Download buffers: 4 MB x connections -> 256 KB, merge buffers 16 MB -> 2 MB.
- A newer ShadowStep.exe replaces an older running one by itself.

## Stage 10
- Speed is shared: every running download gets the same number of connections (the "Connections per download"
  value divided by the number of running downloads), so one download can't take all the speed. Connections step aside
  and come back by themselves when downloads start or finish. New installs run 5 downloads at once in the main queue
  (existing installs: sidebar -> Edit).
- "Download complete" window (like IDM): Open file / Open folder location / Close. One at a time; Settings has a switch.
- Torrents: Seeds and Peers are shown in the list row and in the progress window. Settings -> "Torrent: max peers"
  (25 / 55 / 100 / 200), also applied to torrents that are already running.
- Language: Settings -> Language (English / العربية). Only the interface text changes. Saved in settings.json ("lang").
- Flicker / blank window: the main window is redrawn completely when it comes back from minimized or covered; the
  progress window no longer repaints itself every 0.5 s; the speed graph and the tray tooltip/menu update less often;
  nothing is drawn while the window is minimized.

## Stage 6
- Delete with files now removes parts, video temp files, torrent data and its .aria2 file. Pause/Resume is safe for direct links, torrents and videos.
- Torrents with several files: a "Choose files" window opens once the torrent info is known (Settings: "Ask which files..."). Closing it downloads everything. The choice is kept for Resume.
- Daily schedule (Settings): resume everything at HH:MM, pause everything at HH:MM. Empty = off.
- Expired links (HTTP 401/403/404/410): ShadowStep looks for the same file on the page it came from. If the browser sends the same file again, the old download continues with the new link.
- Lighter: waiting downloads sleep until a slot is free (no polling), the torrent helper (aria2) closes after 2 minutes without torrents, smaller write buffers, the tray-only refresh runs every 2 s.

## Stage 11 (torrent file choice, Open folder)
- Torrents with several files: the "Choose files" window now opens BEFORE the torrent is added. Nothing is in the list
  and nothing is downloaded until you press "Start download"; closing the window adds nothing. A .torrent file shows its
  files at once; a magnet link first reads the torrent info (no file is downloaded, up to 4 minutes if few peers).
  Single-file torrents are added straight away. Settings: "Ask which files..." turns this off (everything downloads).
- Only the ticked files are downloaded: the choice is handed to aria2 when the download is created (select-file), and
  the torrent info that was read is reused, so there is no second search. Resume keeps the same files.
- "Open containing folder" on a torrent: a finished torrent opens its own folder, the real folder/file name made by
  aria2 is stored when it finishes, and Explorer gets a correctly quoted path (names with spaces/brackets used to open
  Documents).

## Stage 12 (select several downloads)
- Every download has a check box on its left. Above the list: "Select all" / "Deselect all" (they work on the rows
  you can see now: the current filter / queue / search) and, once something is ticked, the number selected with
  Pause, Resume, Remove (from the list, files stay) and Delete (from the list AND the disk, asks first).
- The ticks stay while the list refreshes; rows that leave the view (filter change) lose their tick.
- Delete (selected): asks once and offers "Remove from list only" (files stay) or "Delete with files".
- Torrents: aria2 no longer leaves a "<hash>.torrent" copy in the download folder, and "Delete with files" also removes
  such a copy left by earlier versions.

## Stage 13 (torrent file choice, checked)
- A torrent with a partial file choice is now added to the torrent tool PAUSED, the tool's own file list is checked
  against your choice (it tries once to correct it), and only then it is started. If the tool ignores the choice the
  download stops with a message instead of fetching everything.
- Size, progress and speed of such a torrent count only the ticked files (before, the size of the whole torrent was shown).
- "Delete with files" removes the .torrent file first (the file you picked / dropped, ShadowStep's own copy, and a copy
  in the download folder or in your Downloads folder with the same content), without waiting for the torrent to stop.
- Partial choice: the torrent downloads inside a hidden work folder (.shadowstep-bt-<id> next to the download) and only
  the ticked files are moved into the real folder when they finish. Unticked files (and the empty placeholders the
  torrent tool makes for them) never appear in your folder. Remove / Delete cleans the work folder.
- The unticked files in the work folder are deleted every ~2 s while the torrent runs (not only at the end); the move
  of the ticked files into the real folder is a rename on the same drive, so it takes no extra space.
- Torrent speed: the full integrity check of aria2 is off (it re-read the whole torrent, disk 100%, speed 0, peers lost).
  It runs only for a torrent whose data is on disk but whose .aria2 control file is missing. aria2 now has a 64 MB disk
  cache and presents itself as qBittorrent (peer id / agent), which more peers accept.
- Torrent disk load: the torrent's files are created first and marked sparse (NTFS), so a piece written far from the start
  of a big file no longer makes Windows write gigabytes of zeros (disk 30 MB/s, no network, tool frozen). The local tool
  has a 30 s answer limit; Pause / Resume no longer wait forever for a busy tool, and a slow answer is not a failure.
- Torrent peers: public torrents get a list of public trackers; aria2 keeps looking for peers until ~20 MB/s total
  (default 50 KB/s), prefers encrypted connections, keeps up to 500 files open, and the default peer limit is 100.

## Stage 14 (video quality per download)
- Extension 0.8.0: the quality can be picked for one download. The red button over a video has a small arrow:
  click the label to use the quality saved in Settings, click the arrow to pick Best / 1080p / 720p / 480p / Audio only
  for that download. The extension popup has the same choice next to "Download this page's video".
- Nothing picked = the quality saved in Settings, exactly as before. The choice is stored with the download, so Pause / Resume and a restart keep it.
- Audio only: an m4a audio stream is taken as it is; if ffmpeg is already installed, other audio is converted so the file is always .m4a.
  (Audio only never downloads ffmpeg by itself.)


## Stage 15
- New logo (shadow arrow): app, tray, exe icon and the browser extension icons. Vector copy: assets/logo.svg.
- Command line: `shadowstep.exe https://host/file.zip` (or a magnet link) adds the download to the running ShadowStep.
- Finished files get the server's "last modified" date.
- Portable mode: put an empty file named portable.txt next to shadowstep.exe. The database, settings and tools then live in
  the `data` folder beside the exe and downloads go to `Downloads\ShadowStep` beside it. A portable copy does not add
  itself to Windows start-up. (If you use another drive letter on another PC, set the download folder again in Settings.)
- Extension 0.9.0: drag the button over a video where you like; it stays there on every video (the extension popup has
  "Reset the button position"). New logo in the extension icons.
- Image galleries (extension 0.10.0 + app): right-click a page or link -> "Download this gallery with ShadowStep", or paste a
  Flickr / DeviantArt / Pixiv / ArtStation / Imgur album / Wikimedia Commons category link. gallery-dl is downloaded once
  into the tools folder (like yt-dlp); all pictures go into one folder under Galleries (a folder named from the link).
  Pause / Resume skips pictures that are already there. "Delete with files" removes the gallery folder.

## Stage 16
- Dragging a magnet link (or a .torrent, a .url shortcut, or a text file with links) onto the window works again:
  the dropped file is read as UTF-8, UTF-16 or Latin-1, and magnet:/http(s) links are found anywhere in it
  (URL= lines, href="magnet:...", quoted or bracketed links), not only as whole whitespace-separated words.
  A .torrent is recognised by its own first bytes as well as by the extension, a dropped torrent falls back to a
  plain add if its file chooser cannot open, and every drop now writes what arrived to shadowstep-debug.log when
  debug.txt sits next to shadowstep.exe.
- GitHub Actions: .github/workflows/build.yml builds on windows-latest on every push to main (and on demand),
  caches cargo, and uploads one artifact with shadowstep.exe plus the extension folders.
