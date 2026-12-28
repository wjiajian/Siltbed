#!/usr/bin/env node
// Deterministic source & production bundle security auditor for Siltbed Desktop (§3.2, §12.2, §12.5).
//
// Exit codes:
//   0 = scanned cleanly, zero violations
//   1 = scanned cleanly, one or more policy violations found
//   2 = scanner error (missing path, unreadable file, empty target, bad invocation)
//
// Never swallows I/O or walk errors: distinguishing "zero matches" (0) from "scan error" (2).

import fs from "node:fs";
import path from "node:path";

const ALLOWED_JS_URLS = new Set([
  "http://www.w3.org/1998/Math/MathML",
  "http://www.w3.org/1999/xlink",
  "http://www.w3.org/2000/svg",
  "http://www.w3.org/XML/1998/namespace",
  "https://react.dev/errors/",
  // Scheme-prefix template literals inside linkify-it@6.1.2 (normalize) and
  // markdown-it@15.2.1 (rules_core/linkify.ts); linkify is disabled at runtime.
  "http://${e.url}",
  "http://${i}",
]);

function failScanError(message) {
  console.error(`[SCAN ERROR] ${message}`);
  process.exit(2);
}

function readUtf8OrError(filePath) {
  try {
    return fs.readFileSync(filePath, "utf8");
  } catch (err) {
    failScanError(`Failed to read ${filePath}: ${err instanceof Error ? err.message : String(err)}`);
  }
}

function walkFiles(dir, predicate) {
  let entries;
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch (err) {
    failScanError(`Failed to list directory ${dir}: ${err instanceof Error ? err.message : String(err)}`);
  }

  const results = [];
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...walkFiles(full, predicate));
    } else if (entry.isFile()) {
      if (predicate(full)) {
        results.push(full);
      }
    } else if (entry.isSymbolicLink()) {
      let stat;
      try {
        stat = fs.statSync(full);
      } catch (err) {
        failScanError(`Broken symlink ${full}: ${err instanceof Error ? err.message : String(err)}`);
      }
      if (stat.isDirectory()) {
        results.push(...walkFiles(full, predicate));
      } else if (stat.isFile() && predicate(full)) {
        results.push(full);
      }
    }
  }
  return results;
}

function findLineMatches(content, regex) {
  const lines = content.split(/\r?\n/);
  const hits = [];
  for (let i = 0; i < lines.length; i++) {
    if (regex.test(lines[i])) {
      hits.push({ line: i + 1, text: lines[i].trim() });
    }
  }
  return hits;
}

function auditSource(uiDir, tauriConfPath) {
  const srcRoot = path.join(uiDir, "src");
  const excludedPrefixes = [
    path.join(srcRoot, "__tests__") + path.sep,
    path.join(srcRoot, "mock") + path.sep,
    path.join(srcRoot, "bindings") + path.sep,
  ];

  const srcFiles = walkFiles(srcRoot, (filePath) => {
    if (!/\.(ts|tsx|css)$/.test(filePath)) return false;
    return !excludedPrefixes.some((prefix) => filePath.startsWith(prefix));
  });

  if (srcFiles.length === 0) {
    failScanError(`No production UI source files found under ${srcRoot}`);
  }

  const violations = [];
  const forbiddenCodeRe =
    /dangerouslySetInnerHTML|\.innerHTML\b|\.outerHTML\b|\beval\s*\(|new Function\b|unsafe-inline/;
  const remoteUrlRe = /https?:\/\//;
  const mockImportRe = /from\s+["']\.\.?\/.*mock\//;

  for (const file of srcFiles) {
    const content = readUtf8OrError(file);
    for (const hit of findLineMatches(content, forbiddenCodeRe)) {
      violations.push(`${file}:${hit.line}: forbidden insecure pattern: ${hit.text}`);
    }
    for (const hit of findLineMatches(content, remoteUrlRe)) {
      violations.push(`${file}:${hit.line}: remote URL in production source: ${hit.text}`);
    }
    for (const hit of findLineMatches(content, mockImportRe)) {
      violations.push(`${file}:${hit.line}: production source imports mock module: ${hit.text}`);
    }
  }

  const tauriConf = readUtf8OrError(tauriConfPath);
  for (const hit of findLineMatches(tauriConf, /unsafe-inline/)) {
    violations.push(`${tauriConfPath}:${hit.line}: CSP must not contain unsafe-inline`);
  }

  if (violations.length > 0) {
    for (const v of violations) {
      console.error(v);
    }
    process.exit(1);
  }
}

function auditDist(distDir) {
  const indexHtmlPath = path.join(distDir, "index.html");
  const html = readUtf8OrError(indexHtmlPath);

  const violations = [];

  // 1. Strict CSP hygiene on dist/index.html.
  if (/<style\b/i.test(html)) {
    violations.push(`${indexHtmlPath}: inline <style> found`);
  }
  for (const m of html.matchAll(/<script\b([^>]*)>/gi)) {
    if (!/\bsrc\s*=/i.test(m[1])) {
      violations.push(`${indexHtmlPath}: inline <script> without src found: ${m[0]}`);
    }
  }
  if (/\bstyle\s*=/i.test(html)) {
    violations.push(`${indexHtmlPath}: inline style= attribute found`);
  }
  if (/https?:\/\//i.test(html)) {
    violations.push(`${indexHtmlPath}: remote URL found`);
  }

  // 2. Walk every file in dist/ (must contain at least 1 JS and 1 CSS file).
  const allFiles = walkFiles(distDir, () => true);
  if (allFiles.length === 0) {
    failScanError(`No built files found under ${distDir}`);
  }

  const mockSentinelRe = /__SILTBED_MOCK_ONLY_SENTINEL__|晨间报表|手工复制图片|proj-morning-report/;
  const evalRe = /\beval\s*\(|new Function\s*\(/;
  const urlExtractRe = /https?:\/\/[^"'` )\\>]+/g;

  let jsCount = 0;
  let cssCount = 0;

  for (const file of allFiles) {
    const ext = path.extname(file).toLowerCase();
    // Only scan text bundle assets (html, js, mjs, css, json, map, svg).
    if (![".html", ".js", ".mjs", ".css", ".json", ".map", ".svg"].includes(ext)) {
      continue;
    }
    const content = readUtf8OrError(file);

    if (mockSentinelRe.test(content)) {
      violations.push(`${file}: mock fixture data leaked into production dist/`);
    }

    if (ext === ".css") {
      cssCount += 1;
      for (const hit of findLineMatches(content, /https?:\/\//i)) {
        violations.push(`${file}:${hit.line}: remote URL found in production CSS`);
      }
    }

    if (ext === ".js" || ext === ".mjs") {
      jsCount += 1;
      for (const hit of findLineMatches(content, evalRe)) {
        violations.push(`${file}:${hit.line}: forbidden eval/new Function found in production JS`);
      }
      const urls = new Set();
      for (const m of content.matchAll(urlExtractRe)) {
        urls.add(m[0]);
      }
      for (const url of urls) {
        if (!ALLOWED_JS_URLS.has(url)) {
          violations.push(`${file}: unexpected remote URL in production JS: ${url}`);
        }
      }
    }
  }

  if (jsCount === 0 || cssCount === 0) {
    failScanError(
      `Expected both JS and CSS assets under ${distDir}, found js=${jsCount}, css=${cssCount}`,
    );
  }

  if (violations.length > 0) {
    for (const v of violations) {
      console.error(v);
    }
    process.exit(1);
  }
}

const [mode, arg1, arg2] = process.argv.slice(2);
if (mode === "source" && arg1 && arg2) {
  auditSource(arg1, arg2);
} else if (mode === "dist" && arg1) {
  auditDist(arg1);
} else {
  failScanError("Usage: audit-security.mjs source <ui_dir> <tauri_conf> | dist <dist_dir>");
}
