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

The only code difference between the browsers is the Firefox video button
sitting above the video. In `shared/content.js` those parts sit between
`// @if firefox` and `// @endif` markers (and the Chrome wording between
`// @if chrome` and `// @endif`); everything else is shared.

After editing anything in `shared/`, regenerate both folders:

```sh
node extension/build.mjs
```

`node extension/build.mjs --check` fails if a generated folder no longer
matches `shared/`, which is how a hand edit to a generated copy is caught.
The script uses only Node's standard library; there is nothing to install.
