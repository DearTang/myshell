#!/usr/bin/env node
// Generate Homebrew cask / Scoop manifests for a MyShell release.
//
// Usage:
//   node scripts/gen-package-manifests.mjs --version 2.27.4 \
//     --win-sha256 <sha256-of-nsis-exe> --out dist-manifests
//
// Reads package.json for the version when --version is omitted. Outputs
// `<out>/scoop/myshell.json` and `<out>/homebrew/myshell.rb`. Hashes are
// required for the Windows installer; missing hashes are emitted as
// `REPLACE_WITH_SHA256` with a warning so a release script can fill them.

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

function arg(name, fallback = "") {
  const i = process.argv.indexOf(`--${name}`);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
}

const version = arg("version") || JSON.parse(readFileSync("package.json", "utf8")).version;
const winHash = arg("win-sha256", "REPLACE_WITH_SHA256");
const outDir = arg("out", "dist-manifests");
const giteeBase = `https://gitee.com/argustang/myshell/releases/download/v${version}`;
const githubBase = `https://github.com/DearTang/myshell/releases/download/v${version}`;

mkdirSync(join(outDir, "scoop"), { recursive: true });
mkdirSync(join(outDir, "homebrew"), { recursive: true });

const scoop = {
  version,
  description: "MyShell — SSH/SFTP desktop client with AI/MCP integration (Tauri)",
  homepage: "https://gitee.com/argustang/myshell",
  license: "MIT",
  architecture: {
    "64bit": {
      url: `${giteeBase}/MyShell_${version}_x64-setup.exe#/dl.7z`,
      hash: winHash,
    },
  },
  bin: "myshell.exe",
  shortcut: ["MyShell", "myshell.exe"],
  checkver: { github: "DearTang/myshell" },
  autoupdate: {
    architecture: {
      "64bit": { url: `${githubBase}/MyShell_$version_x64-setup.exe#/dl.7z` },
    },
  },
};
writeFileSync(join(outDir, "scoop", "myshell.json"), JSON.stringify(scoop, null, 2) + "\n");

const cask = `cask "myshell" do
  version "${version}"
  sha256 :no_check

  url "https://github.com/DearTang/myshell/releases/download/v#{version}/MyShell_#{version}_x64.dmg",
      verified: "github.com/DearTang/myshell/"
  name "MyShell"
  desc "SSH/SFTP desktop client with AI/MCP integration"
  homepage "https://gitee.com/argustang/myshell"

  app "MyShell.app"
end
`;
writeFileSync(join(outDir, "homebrew", "myshell.rb"), cask);

console.log(`manifests written to ${outDir}`);
if (winHash === "REPLACE_WITH_SHA256") {
  console.warn("warning: --win-sha256 not supplied; scoop manifest contains a placeholder hash");
}
