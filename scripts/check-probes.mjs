#!/usr/bin/env node
// Probe-page regression helper.
//
// Usage (with `npm run dev` already running on port 1420):
//   node scripts/check-probes.mjs [--base http://localhost:1420] [--out dist-probes]
//
// 1. Verifies every probe page responds with HTTP 200.
// 2. If the Playwright CLI is available (`playwright screenshot`), captures a
//    PNG per page into the output directory for visual diffing; otherwise
//    reports that screenshots were skipped (no hard dependency).

import { mkdirSync, existsSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { join } from "node:path";

const base = (() => {
  const i = process.argv.indexOf("--base");
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : "http://localhost:1420";
})();
const out = (() => {
  const i = process.argv.indexOf("--out");
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : "dist-probes";
})();

const PAGES = [
  "popover-probe.html",
  "preset-probe.html",
  "drawer-probe.html",
  "sidebar-probe.html",
  "debug-shell.html",
];

let failed = false;
mkdirSync(out, { recursive: true });

for (const page of PAGES) {
  const url = `${base.replace(/\/$/, "")}/${page}`;
  try {
    const res = await fetch(url);
    if (!res.ok) {
      console.error(`FAIL ${page}: HTTP ${res.status}`);
      failed = true;
      continue;
    }
    console.log(`ok   ${page}: HTTP ${res.status}`);
  } catch (e) {
    console.error(`FAIL ${page}: ${e}`);
    failed = true;
    continue;
  }
  const shot = join(out, page.replace(/\.html$/, ".png"));
  const hasPlaywright = spawnSync("playwright", ["--version"], { shell: true, stdio: "ignore" }).status === 0;
  if (!hasPlaywright) continue;
  const shotRes = spawnSync(
    "playwright",
    ["screenshot", "--channel", "msedge", "--wait-for-timeout", "1500", url, shot],
    { shell: true, stdio: "inherit" },
  );
  if (shotRes.status !== 0 && !existsSync(shot)) {
    console.error(`FAIL screenshot ${page}`);
    failed = true;
  }
}

if (failed) {
  console.error("probe check failed");
  process.exit(1);
}
console.log(`probe check passed (base=${base}, out=${out})`);
