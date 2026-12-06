# Third-party notices

ShadowStep is built with the components below. This file lists what each one is licensed under and
what that means for a copy of ShadowStep you download or redistribute.

## Bundled in the app

| Component | Licence | Notes |
| --- | --- | --- |
| [Slint](https://slint.dev) 1.19 (UI toolkit) | GPL-3.0-only, **or** Slint Royalty-free Desktop, Mobile and Web Applications License 2.0, **or** the paid Slint Software License | This app uses the royalty-free option: closed source is allowed, and the attribution it asks for is shown by the `AboutSlint` widget in **Tools -> About ShadowStep** inside the application. |
| [Manrope](https://github.com/sharanda/manrope) (font) | SIL Open Font License 1.1 | The full licence text ships in `licenses/OFL-Manrope.txt` and next to the app. |
| Rust crates listed in `Cargo.lock` | MIT and/or Apache-2.0 (a few BSD, ISC, Zlib, MPL-2.0, Unicode-3.0) | None of them is copyleft beyond file level. |
| SQLite (through `rusqlite`, `bundled` feature) | Public domain | |

## Downloaded at first use, not shipped

These are fetched by ShadowStep into `%APPDATA%\ShadowStep\tools` on the user's own machine, so they are
not part of the distributed files:

| Tool | Licence |
| --- | --- |
| [aria2](https://aria2.github.io) (torrents and segmented downloads) | GPL-2.0-or-later |
| [yt-dlp](https://github.com/yt-dlp/yt-dlp) (video sites) | Unlicense |
| [gallery-dl](https://github.com/mikf/gallery-dl) (image galleries) | GPL-2.0 |
| [ffmpeg](https://ffmpeg.org) (audio conversion, only when asked) | LGPL-2.1-or-later or GPL-2.0-or-later, depending on the build |

If you ever bundle any of these tools inside an installer instead of downloading them at first use,
check that tool's licence again: aria2 and gallery-dl are GPL, and redistributing them means offering
their source too.
