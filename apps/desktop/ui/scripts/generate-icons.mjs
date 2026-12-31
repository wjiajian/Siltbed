#!/usr/bin/env node
/**
 * Extracts only the used 20px regular SVG paths from `@fluentui/svg-icons` (MIT)
 * into `src/icons/fluentIcons.ts`, and writes the third-party license notice into
 * `../src-tauri/resources/THIRD_PARTY_LICENSES.txt` so it is bundled into Siltbed.app.
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const uiDir = path.resolve(__dirname, "..");
const pkgDir = path.resolve(uiDir, "node_modules/@fluentui/svg-icons");
const iconsDir = path.join(pkgDir, "icons");

const ICON_NAMES = [
  "archive",
  "arrow_down",
  "arrow_download",
  "arrow_left",
  "arrow_right",
  "arrow_sync",
  "arrow_undo",
  "arrow_up",
  "book",
  "branch_fork",
  "chat",
  "checkmark",
  "checkmark_circle",
  "chevron_down",
  "chevron_right",
  "chevron_up",
  "clipboard_checkmark",
  "cloud",
  "database",
  "delete",
  "dismiss",
  "document_text",
  "edit",
  "error_circle",
  "eye",
  "fingerprint",
  "flowchart",
  "folder",
  "heart",
  "info",
  "lightbulb",
  "lock_closed",
  "lock_open",
  "open",
  "plug_disconnected",
  "prohibited",
  "pulse",
  "search",
  "settings",
  "shield_checkmark",
  "shield_lock",
  "sparkle",
  "target",
  "warning",
  "weather_moon",
  "weather_sunny",
];

const pkgJson = JSON.parse(fs.readFileSync(path.join(pkgDir, "package.json"), "utf8"));
const extracted = {};

for (const name of ICON_NAMES) {
  const filePath = path.join(iconsDir, `${name}_20_regular.svg`);
  const svg = fs.readFileSync(filePath, "utf8");
  const paths = [];
  const regex = /<path\s+[^>]*d="([^"]+)"/g;
  let match;
  while ((match = regex.exec(svg)) !== null) {
    paths.push(match[1]);
  }
  if (paths.length === 0) {
    throw new Error(`No <path> found in ${filePath}`);
  }
  extracted[name] = paths;
}

const outTs = `// Auto-generated from @fluentui/svg-icons@${pkgJson.version} (MIT License).
// Run \`pnpm generate:icons\` to regenerate. Do not hand-edit.

export const FLUENT_ICON_PATHS = ${JSON.stringify(extracted, null, 2)} as const;

export type FluentIconName = keyof typeof FLUENT_ICON_PATHS;
`;

const iconsOutDir = path.join(uiDir, "src/icons");
fs.mkdirSync(iconsOutDir, { recursive: true });
fs.writeFileSync(path.join(iconsOutDir, "fluentIcons.ts"), outTs, "utf8");

const licenseText = `Siltbed Desktop — Third-Party Notices
=====================================

1. Fluent System Icons (@fluentui/svg-icons ${pkgJson.version})
   Source: https://github.com/microsoft/fluentui-system-icons
   License: MIT

   MIT License

   Copyright (c) 2020 Microsoft Corporation

   Permission is hereby granted, free of charge, to any person obtaining a copy
   of this software and associated documentation files (the "Software"), to deal
   in the Software without restriction, including without limitation the rights
   to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
   copies of the Software, and to permit persons to whom the Software is
   furnished to do so, subject to the following conditions:

   The above copyright notice and this permission notice shall be included in all
   copies or substantial portions of the Software.

   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
   IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
   FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
   AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
   LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
   OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
   SOFTWARE.
`;

const noticePath = path.resolve(uiDir, "../src-tauri/resources/THIRD_PARTY_LICENSES.txt");
fs.mkdirSync(path.dirname(noticePath), { recursive: true });
// Only section 1 (Fluent icons) is generated here; keep the notices that follow it.
const SECTION_SEPARATOR = `\n${"-".repeat(80)}\n`;
const existingNotice = fs.existsSync(noticePath) ? fs.readFileSync(noticePath, "utf8") : "";
const separatorAt = existingNotice.indexOf(SECTION_SEPARATOR);
const otherNotices = separatorAt >= 0 ? existingNotice.slice(separatorAt) : "";
fs.writeFileSync(noticePath, licenseText + otherNotices, "utf8");

console.log(`Generated ${ICON_NAMES.length} icons from @fluentui/svg-icons@${pkgJson.version}`);
