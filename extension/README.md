# Browser extension

One shared source for both browsers, so a fix is written once:

- `shared/` — the source of truth: `background.js`, `popup.js`, `popup.html`
  and `content.js`. Edit these.
- `chrome/` and `firefox/` — generated copies, committed so the release
  workflow and manual loading work with no build step. Do not edit them by
  hand; the next generation would overwrite the change.
- `manifest.json`, `icons/` and `fonts/` inside each browser folder are
  per-browser (different manifest versions, permissions and version numbers)
  and are edited directly.

Both browsers run exactly the same code, including the video button sitting
above the video, outside its picture, like IDM. If a browser-specific part is
ever needed again, it can sit between `// @if chrome` / `// @if firefox` and
`// @endif` markers in `shared/content.js`; the generator keeps each block
only in that browser's copy.

After editing anything in `shared/`, regenerate both folders:

```sh
node extension/build.mjs
```

`node extension/build.mjs --check` fails if a generated folder no longer
matches `shared/`, which is how a hand edit to a generated copy is caught.
The script uses only Node's standard library; there is nothing to install.
