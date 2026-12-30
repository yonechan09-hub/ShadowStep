// Generate the Chrome and Firefox extension folders from the single shared source.
//
//   node extension/build.mjs           rewrite chrome/ and firefox/ from shared/
//   node extension/build.mjs --check   fail if chrome/ or firefox/ differ from shared/
//
// No dependencies, Node's standard library only. The generated folders stay committed
// so the release workflow and manual loading keep working with no build step.
//
// background.js, popup.js and popup.html are copied as they are. content.js is a
// template: blocks between "// @if chrome" / "// @if firefox" and "// @endif" are
// kept only in that browser's copy, should a browser-specific part ever be
// needed again; today both browsers run identical code. manifest.json, icons
// and fonts are per-browser and are not touched here.

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const check = process.argv.includes("--check");
const targets = ["chrome", "firefox"];
const copied = ["background.js", "popup.js", "popup.html"];

function renderContent(source, target) {
  const out = [];
  let active = null; // null outside a block, otherwise the block's target
  for (const line of source.split("\n")) {
    const open = line.match(/^\/\/ @if (chrome|firefox)$/);
    if (open) {
      if (active !== null) throw new Error(`nested @if ${open[1]} inside @if ${active}`);
      active = open[1];
      continue;
    }
    if (line === "// @endif") {
      if (active === null) throw new Error("@endif without @if");
      active = null;
      continue;
    }
    if (line.startsWith("// @")) throw new Error(`unknown marker: ${line}`);
    if (active === null || active === target) out.push(line);
  }
  if (active !== null) throw new Error(`@if ${active} without @endif`);
  return out.join("\n");
}

let stale = 0;
for (const target of targets) {
  const files = new Map();
  for (const name of copied) files.set(name, readFileSync(join(here, "shared", name), "utf8"));
  const template = readFileSync(join(here, "shared", "content.js"), "utf8");
  files.set("content.js", renderContent(template, target));

  for (const [name, content] of files) {
    const path = join(here, target, name);
    const current = readFileSync(path, "utf8");
    if (current === content) continue;
    stale++;
    if (check) {
      console.error(`stale: extension/${target}/${name} differs from extension/shared/`);
    } else {
      writeFileSync(path, content);
      console.log(`wrote extension/${target}/${name}`);
    }
  }
}

if (check && stale > 0) {
  console.error("run: node extension/build.mjs");
  process.exit(1);
}
console.log(check ? "extension folders match extension/shared/" : "extension folders are up to date");
