#!/usr/bin/env node
// Real headless Chrome verification for Siltbed Desktop D2 (§14.7):
// 1. Measures anchor message screen-Y drift (<= 2px requirement) across:
//    - Prepending older messages (往上补内容)
//    - Expanding a long 110k-char message (展开长消息)
//    - Expanding a card that grows taller (卡片变高)
//    - Toggling "只看我说的" (only_human OFF->ON and ON->OFF)
// 2. Captures all §14.7 screenshots (light & dark, 1440x900 & 960x640) into <repo>/shots/.
//
// Uses only Node.js built-ins + system Chrome; never reads/writes user home dotfiles.

import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const uiDir = path.resolve(__dirname, "..");
const repoDir = path.resolve(uiDir, "..", "..", "..");
const shotsDir = path.join(repoDir, "shots");
const ownWordsShotsDir = path.join(shotsDir, "own-words");

const CHROME_CANDIDATES = [
  process.env.CHROME_BIN,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
].filter(Boolean);

function findChrome() {
  for (const p of CHROME_CANDIDATES) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error("Could not find Chrome/Chromium binary");
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close(() => resolve(port));
    });
  });
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function waitForHttp(url, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(url);
      if (res.ok) return;
    } catch {
      // keep waiting
    }
    await sleep(120);
  }
  throw new Error(`Timed out waiting for ${url}`);
}

class CdpClient {
  constructor(wsUrl) {
    this.wsUrl = wsUrl;
    this.ws = null;
    this.nextId = 1;
    this.pending = new Map();
  }

  connect() {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(this.wsUrl);
      this.ws = ws;
      ws.addEventListener("open", () => resolve());
      ws.addEventListener("error", (err) => reject(err));
      ws.addEventListener("message", (evt) => {
        const msg = JSON.parse(String(evt.data));
        if (msg.id && this.pending.has(msg.id)) {
          const { resolve: res, reject: rej } = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          if (msg.error) {
            rej(new Error(`CDP error ${msg.error.code}: ${msg.error.message}`));
          } else {
            res(msg.result);
          }
        }
      });
    });
  }

  send(method, params = {}, sessionId = undefined) {
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      this.pending.set(id, { resolve, reject });
      const payload = { id, method, params };
      if (sessionId) payload.sessionId = sessionId;
      this.ws.send(JSON.stringify(payload));
    });
  }

  close() {
    try {
      this.ws?.close();
    } catch {
      // ignore
    }
  }
}

async function launchChrome(chromeBin, userDataDir) {
  const proc = spawn(
    chromeBin,
    [
      "--headless=new",
      "--disable-gpu",
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-background-networking",
      "--disable-sync",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "--window-size=1440,900",
      "about:blank",
    ],
    { stdio: ["ignore", "pipe", "pipe"] },
  );

  const wsUrl = await new Promise((resolve, reject) => {
    let stderrBuf = "";
    const timer = setTimeout(() => {
      reject(new Error(`Timed out waiting for Chrome DevTools WS URL. stderr:\n${stderrBuf}`));
    }, 15000);

    proc.stderr.on("data", (chunk) => {
      stderrBuf += chunk.toString("utf8");
      const m = stderrBuf.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (m) {
        clearTimeout(timer);
        resolve(m[1]);
      }
    });
    proc.on("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early with code ${code}. stderr:\n${stderrBuf}`));
    });
  });

  return { proc, wsUrl };
}

async function evalInPage(cdp, sessionId, expression) {
  const res = await cdp.send(
    "Runtime.evaluate",
    {
      expression,
      awaitPromise: true,
      returnByValue: true,
    },
    sessionId,
  );
  if (res.exceptionDetails) {
    throw new Error(
      `Page eval error: ${res.exceptionDetails.text ?? ""} ${
        res.exceptionDetails.exception?.description ?? ""
      }`,
    );
  }
  return res.result?.value;
}

async function waitForSelector(cdp, sessionId, selector, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const found = await evalInPage(
      cdp,
      sessionId,
      `Boolean(document.querySelector(${JSON.stringify(selector)}))`,
    );
    if (found) return;
    await sleep(60);
  }
  throw new Error(`Timed out waiting for selector: ${selector}`);
}

async function waitForPredicate(cdp, sessionId, jsExpr, label, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const ok = await evalInPage(cdp, sessionId, jsExpr);
    if (ok) return;
    await sleep(60);
  }
  throw new Error(`Timed out waiting for condition: ${label}`);
}

async function settleFrames(cdp, sessionId, extraMs = 280) {
  await evalInPage(
    cdp,
    sessionId,
    `new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))`,
  );
  if (extraMs > 0) await sleep(extraMs);
  await evalInPage(
    cdp,
    sessionId,
    `new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))`,
  );
}

async function setViewportAndTheme(cdp, sessionId, { width, height, theme }) {
  await cdp.send(
    "Emulation.setDeviceMetricsOverride",
    {
      width,
      height,
      deviceScaleFactor: 2,
      mobile: false,
    },
    sessionId,
  );
  await cdp.send(
    "Emulation.setEmulatedMedia",
    {
      features: [{ name: "prefers-color-scheme", value: theme }],
    },
    sessionId,
  );
}

async function navigateAndWait(cdp, sessionId, url, readyExpr, readyLabel) {
  await cdp.send("Page.navigate", { url }, sessionId);
  await waitForPredicate(cdp, sessionId, readyExpr, readyLabel, 10000);
  await settleFrames(cdp, sessionId, 320);
}

async function takeShot(cdp, sessionId, filename, dir = shotsDir) {
  const { data } = await cdp.send(
    "Page.captureScreenshot",
    { format: "png", fromSurface: true },
    sessionId,
  );
  const outPath = path.join(dir, filename);
  fs.writeFileSync(outPath, Buffer.from(data, "base64"));
  return outPath;
}

// Helper injected into page to find the currently viewed anchor message (same definition as user view)
const FIND_ANCHOR_JS = `(() => {
  const scroller = document.querySelector(".conv-scroll");
  if (!scroller) return null;
  const sRect = scroller.getBoundingClientRect();
  const rows = Array.from(document.querySelectorAll(".conv-msg-slot[data-msg-id]"));
  const visible = rows
    .map((el) => {
      const r = el.getBoundingClientRect();
      return {
        eventId: el.getAttribute("data-msg-id"),
        top: r.top,
        bottom: r.bottom,
        relTop: r.top - sRect.top,
        isHuman: Boolean(el.querySelector(".conv-msg-human")),
      };
    })
    .filter((x) => x.bottom > sRect.top + 8 && x.top < sRect.bottom)
    .sort((a, b) => a.top - b.top);
  if (visible.length === 0) return null;
  let pick = visible[0];
  if (pick.relTop < -2 && visible.length > 1 && visible[1].relTop < sRect.height * 0.45) {
    pick = visible[1];
  }
  return pick;
})()`;

const FIND_HUMAN_ANCHOR_JS = `(() => {
  const scroller = document.querySelector(".conv-scroll");
  if (!scroller) return null;
  const sRect = scroller.getBoundingClientRect();
  const rows = Array.from(document.querySelectorAll(".conv-msg-slot[data-msg-id]"));
  const visible = rows
    .map((el) => {
      const r = el.getBoundingClientRect();
      return {
        eventId: el.getAttribute("data-msg-id"),
        top: r.top,
        bottom: r.bottom,
        relTop: r.top - sRect.top,
        isHuman: Boolean(el.querySelector(".conv-msg-human")),
      };
    })
    .filter((x) => x.bottom > sRect.top + 8 && x.top < sRect.bottom && x.isHuman)
    .sort((a, b) => a.top - b.top);
  if (visible.length === 0) return null;
  const inside = visible.find((x) => x.relTop >= -2);
  return inside ?? visible[0];
})()`;

async function measureEventTop(cdp, sessionId, eventId) {
  return evalInPage(
    cdp,
    sessionId,
    `(() => {
      const el = document.querySelector('.conv-msg-slot[data-msg-id="' + ${JSON.stringify(eventId)} + '"]');
      if (!el) return null;
      return el.getBoundingClientRect().top;
    })()`,
  );
}

async function runStabilityMeasurements(cdp, sessionId, baseUrl) {
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 900, theme: "light" });
  const results = [];

  // -------------------------------------------------------------------------
  // 1. Prepend older messages (往上补内容) on conv-300
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-300&theme=light`,
    `document.querySelectorAll(".conv-msg-slot").length >= 10 && Boolean(document.querySelector(".conv-pager-bar button"))`,
    "conv-300 loaded",
  );
  // Scroll near top (340px so auto-scroll threshold 260px doesn't fire prematurely), settle.
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      scroller.scrollTop = 340;
    })()`,
  );
  await settleFrames(cdp, sessionId, 380);
  const prependAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (!prependAnchor) throw new Error("Prepend test: could not find anchor message");
  const prependBeforeCount = await evalInPage(
    cdp,
    sessionId,
    `document.querySelectorAll(".conv-msg-slot").length`,
  );
  // Click "加载更早的消息" button
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("加载更早的消息"),
      );
      if (!btn) throw new Error("Missing load-before button");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("正在加载更早的消息"),
      );
      return !btn;
    })()`,
    "prepend load finished",
  );
  await settleFrames(cdp, sessionId, 450);
  const prependAfterTop = await measureEventTop(cdp, sessionId, prependAnchor.eventId);
  const prependAfterCount = await evalInPage(
    cdp,
    sessionId,
    `document.querySelectorAll(".conv-msg-slot").length`,
  );
  if (prependAfterTop === null) {
    throw new Error(`Prepend test: anchor ${prependAnchor.eventId} disappeared from DOM`);
  }
  const prependDrift = Math.abs(prependAfterTop - prependAnchor.top);
  results.push({
    name: "往上补内容 (prepend older messages)",
    anchorEventId: prependAnchor.eventId,
    beforeTop: prependAnchor.top,
    afterTop: prependAfterTop,
    driftPx: prependDrift,
    extra: `DOM rows ${prependBeforeCount} -> ${prependAfterCount}`,
  });

  // -------------------------------------------------------------------------
  // 2. Expand long message (展开长消息) on conv-longmsg
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-longmsg&theme=light`,
    `Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("继续显示"))`,
    "conv-longmsg loaded",
  );
  await settleFrames(cdp, sessionId, 380);
  const longAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (!longAnchor) throw new Error("Long message test: could not find anchor");
  const longBeforeHeight = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const msg = document.querySelector('.conv-msg-slot[data-msg-id="evt-longmsg-1"]');
      const h = msg ? msg.getBoundingClientRect().height : 0;
      const btn = Array.from(document.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("继续显示"),
      );
      if (!btn) throw new Error("Missing continue-reading button");
      btn.click();
      return h;
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("正在读取后续"))`,
    "long message continuation settled",
  );
  await settleFrames(cdp, sessionId, 420);
  const longAfterHeight = await evalInPage(
    cdp,
    sessionId,
    `document.querySelector('.conv-msg-slot[data-msg-id="evt-longmsg-1"]')?.getBoundingClientRect().height ?? 0`,
  );
  if (longAfterHeight <= longBeforeHeight + 200) {
    throw new Error(
      `Long message did not actually expand: ${longBeforeHeight}px -> ${longAfterHeight}px`,
    );
  }
  const longAfterTop = await measureEventTop(cdp, sessionId, longAnchor.eventId);
  if (longAfterTop === null) {
    throw new Error(`Long message test: anchor ${longAnchor.eventId} disappeared`);
  }
  const longDrift = Math.abs(longAfterTop - longAnchor.top);
  results.push({
    name: "展开长消息 (expand 110k message)",
    anchorEventId: longAnchor.eventId,
    beforeTop: longAnchor.top,
    afterTop: longAfterTop,
    driftPx: longDrift,
    extra: `msg height ${Math.round(longBeforeHeight)}px -> ${Math.round(longAfterHeight)}px`,
  });

  // Also test expanding long message when the viewed anchor is the message BELOW it!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const lastMsg = document.querySelector('.conv-msg-slot[data-msg-id="evt-longmsg-2"]');
      if (scroller && lastMsg) {
        const sRect = scroller.getBoundingClientRect();
        const r = lastMsg.getBoundingClientRect();
        scroller.scrollTop += r.top - sRect.top - 140;
      }
    })()`,
  );
  await settleFrames(cdp, sessionId, 380);
  const longBelowAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (longBelowAnchor && longBelowAnchor.eventId === "evt-longmsg-2") {
    await evalInPage(
      cdp,
      sessionId,
      `(() => {
        const btn = Array.from(document.querySelectorAll("button")).find((b) =>
          b.textContent?.includes("继续显示"),
        );
        if (btn) btn.click();
      })()`,
    );
    await waitForPredicate(
      cdp,
      sessionId,
      `!Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("正在读取后续"))`,
      "long message below-anchor settled",
    );
    await settleFrames(cdp, sessionId, 420);
    const longBelowAfterTop = await measureEventTop(cdp, sessionId, longBelowAnchor.eventId);
    if (longBelowAfterTop !== null) {
      results.push({
        name: "展开长消息-下方消息视角 (expand long msg above viewed msg)",
        anchorEventId: longBelowAnchor.eventId,
        beforeTop: longBelowAnchor.top,
        afterTop: longBelowAfterTop,
        driftPx: Math.abs(longBelowAfterTop - longBelowAnchor.top),
      });
    }
  }

  // -------------------------------------------------------------------------
  // 3. Card grows taller (卡片变高) on conv-300
  //    Scroll so the tall collapsible card (mem-300-6 at ordinal 270) is visible AND
  //    a message right below it (pushed down when card grows!) is also checked.
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-300&theme=light`,
    `document.querySelectorAll(".conv-card").length > 0`,
    "conv-300 cards loaded",
  );
  // First scroll up into the loaded window so ordinal 270 & its card mem-300-6 mount in DOM.
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      scroller.scrollTop = Math.max(400, Math.round(scroller.scrollHeight * 0.42));
    })()`,
  );
  await settleFrames(cdp, sessionId, 380);
  // Position evt-300-270 near the top (120px) so mem-300-6 is clearly visible right beside it.
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const msg = document.querySelector('.conv-msg-slot[data-msg-id="evt-300-270"]');
      if (scroller && msg) {
        const sRect = scroller.getBoundingClientRect();
        const r = msg.getBoundingClientRect();
        scroller.scrollTop += r.top - sRect.top - 120;
      }
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);
  const cardAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (!cardAnchor) throw new Error("Card expand test: could not find anchor");
  const cardBeforeHeight = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-card button")).find((b) =>
        b.textContent?.trim() === "展开全文",
      );
      if (!btn) throw new Error("Missing 展开全文 button on card");
      const card = btn.closest(".conv-card");
      const h = card.getBoundingClientRect().height;
      btn.click();
      return h;
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);
  const cardAfterHeight = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-card button")).find((b) =>
        b.textContent?.trim() === "收起正文",
      );
      return btn ? btn.closest(".conv-card").getBoundingClientRect().height : 0;
    })()`,
  );
  const cardAfterTop = await measureEventTop(cdp, sessionId, cardAnchor.eventId);
  if (cardAfterTop === null) {
    throw new Error(`Card expand test: anchor ${cardAnchor.eventId} disappeared`);
  }
  if (cardAfterHeight <= cardBeforeHeight + 30) {
    throw new Error(
      `Two-column card expand did not actually grow: ${cardBeforeHeight}px -> ${cardAfterHeight}px`,
    );
  }
  results.push({
    name: "卡片变高-双栏 (card grows taller, two-column)",
    anchorEventId: cardAnchor.eventId,
    beforeTop: cardAnchor.top,
    afterTop: cardAfterTop,
    driftPx: Math.abs(cardAfterTop - cardAnchor.top),
    extra: `card height ${Math.round(cardBeforeHeight)}px -> ${Math.round(cardAfterHeight)}px`,
  });

  // 3b. Card grows taller in single-column mode (directly pushes messages below downward!)
  await setViewportAndTheme(cdp, sessionId, { width: 960, height: 640, theme: "light" });
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-300&theme=light`,
    `document.querySelector(".conv-stage")?.getAttribute("data-layout-mode") === "single-column" && document.querySelectorAll(".conv-card").length > 0`,
    "conv-300 single-column loaded",
  );
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      scroller.scrollTop = Math.max(400, Math.round(scroller.scrollHeight * 0.42));
    })()`,
  );
  await settleFrames(cdp, sessionId, 380);
  // Position so the tall card mem-300-6's button is near the top of the viewport, and evt-300-271 (below it!) is our anchor!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const btn = Array.from(document.querySelectorAll(".conv-card button")).find((b) =>
        b.textContent?.trim() === "展开全文",
      );
      if (scroller && btn) {
        const sRect = scroller.getBoundingClientRect();
        const bRect = btn.getBoundingClientRect();
        scroller.scrollTop += bRect.top - sRect.top - 40;
      }
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);
  const singleCardAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (!singleCardAnchor) throw new Error("Single-col card expand test: could not find anchor");
  const singleBeforeH = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-card button")).find((b) =>
        b.textContent?.trim() === "展开全文",
      );
      if (!btn) throw new Error("Missing single-col 展开全文 button");
      const h = btn.closest(".conv-card").getBoundingClientRect().height;
      btn.click();
      return h;
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);
  const singleAfterH = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-card button")).find((b) =>
        b.textContent?.trim() === "收起正文",
      );
      return btn ? btn.closest(".conv-card").getBoundingClientRect().height : 0;
    })()`,
  );
  const singleCardAfterTop = await measureEventTop(cdp, sessionId, singleCardAnchor.eventId);
  if (singleCardAfterTop === null) {
    throw new Error(`Single-col card expand test: anchor ${singleCardAnchor.eventId} disappeared`);
  }
  if (singleAfterH <= singleBeforeH + 30) {
    throw new Error(
      `Single-column card expand did not actually grow: ${singleBeforeH}px -> ${singleAfterH}px`,
    );
  }
  results.push({
    name: "卡片变高-单栏推动下方消息 (card grows taller above viewed msg)",
    anchorEventId: singleCardAnchor.eventId,
    beforeTop: singleCardAnchor.top,
    afterTop: singleCardAfterTop,
    driftPx: Math.abs(singleCardAfterTop - singleCardAnchor.top),
    extra: `card height ${Math.round(singleBeforeH)}px -> ${Math.round(singleAfterH)}px`,
  });
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 900, theme: "light" });

  // -------------------------------------------------------------------------
  // 4. Toggle "只看我说的" (only_human OFF -> ON and ON -> OFF) on conv-300
  //    Scroll to the middle of the loaded window so there is ample human content
  //    both above and below the viewed message (avoiding bottom maxScroll clamp).
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-300&theme=light`,
    `document.querySelectorAll(".conv-msg-slot").length >= 10`,
    "conv-300 loaded for only_human",
  );
  // Load one older page first so we have plenty of human messages above & below!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("加载更早的消息"),
      );
      if (btn) btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("正在加载更早的消息"))`,
    "older page loaded for only_human",
  );
  await settleFrames(cdp, sessionId, 380);
  // Scroll squarely into the middle (~40% of total height) so ample human messages exist above & below
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      scroller.scrollTop = Math.round(scroller.scrollHeight * 0.4);
    })()`,
  );
  await settleFrames(cdp, sessionId, 450);
  const humanAnchor1 = await evalInPage(cdp, sessionId, FIND_HUMAN_ANCHOR_JS);
  if (!humanAnchor1) throw new Error("only_human test: could not find human anchor");
  // Toggle ON
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const cb = document.querySelector('.conv-only-human-toggle input[type="checkbox"]');
      if (!cb) throw new Error("Missing 只看我说的 checkbox");
      cb.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelector('.conv-only-human-toggle input[type="checkbox"]')?.checked === true && !document.querySelector(".conv-msg-agent")`,
    "only_human ON settled",
  );
  await settleFrames(cdp, sessionId, 480);
  const humanAfterOnTop = await measureEventTop(cdp, sessionId, humanAnchor1.eventId);
  if (humanAfterOnTop === null) {
    throw new Error(`only_human ON: anchor ${humanAnchor1.eventId} disappeared`);
  }
  results.push({
    name: "切换「只看我说的」(OFF -> ON)",
    anchorEventId: humanAnchor1.eventId,
    beforeTop: humanAnchor1.top,
    afterTop: humanAfterOnTop,
    driftPx: Math.abs(humanAfterOnTop - humanAnchor1.top),
  });

  // Toggle back OFF
  const humanAnchor2 = await evalInPage(cdp, sessionId, FIND_HUMAN_ANCHOR_JS);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const cb = document.querySelector('.conv-only-human-toggle input[type="checkbox"]');
      cb.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelector('.conv-only-human-toggle input[type="checkbox"]')?.checked === false && Boolean(document.querySelector(".conv-msg-agent"))`,
    "only_human OFF settled",
  );
  await settleFrames(cdp, sessionId, 480);
  const humanAfterOffTop = await measureEventTop(cdp, sessionId, humanAnchor2.eventId);
  if (humanAfterOffTop === null) {
    throw new Error(`only_human OFF: anchor ${humanAnchor2.eventId} disappeared`);
  }
  results.push({
    name: "切换「只看我说的」(ON -> OFF)",
    anchorEventId: humanAnchor2.eventId,
    beforeTop: humanAnchor2.top,
    afterTop: humanAfterOffTop,
    driftPx: Math.abs(humanAfterOffTop - humanAnchor2.top),
  });

  // Verify virtualization DOM count cap (< 200) on 300-message session!
  const domMsgCount = await evalInPage(
    cdp,
    sessionId,
    `document.querySelectorAll(".conv-msg-slot").length`,
  );

  return { results, domMsgCount };
}

async function captureAllScreenshots(cdp, sessionId, baseUrl) {
  fs.mkdirSync(shotsDir, { recursive: true });
  const captured = [];

  const shots = [
    // Conversations: card statuses (two-column, 1440x900, light & dark)
    {
      file: "conv-cards-light-1440.png",
      url: `${baseUrl}/?scenario=conv-main`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelectorAll(".conv-card").length >= 2 && Boolean(document.querySelector(".conv-dock"))`,
    },
    {
      file: "conv-cards-dark-1440.png",
      url: `${baseUrl}/?scenario=conv-main`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.querySelectorAll(".conv-card").length >= 2 && Boolean(document.querySelector(".conv-dock"))`,
    },
    // Conversations: all 6 evidence states + approved/dismissed/archived/pending cards
    {
      file: "conv-ev6-light-1440.png",
      url: `${baseUrl}/?scenario=conv-ev6`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelectorAll(".conv-card").length >= 3`,
    },
    {
      file: "conv-ev6-dark-1440.png",
      url: `${baseUrl}/?scenario=conv-ev6`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.querySelectorAll(".conv-card").length >= 3`,
    },
    {
      file: "conv-ev6-bottom-light-1440.png",
      url: `${baseUrl}/?scenario=conv-ev6`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelectorAll(".conv-card").length >= 3`,
      afterLoad: `(() => {
        const s = document.querySelector(".conv-scroll");
        if (s) s.scrollTop = s.scrollHeight;
      })()`,
    },
    // Conversations: single-column (960x640, light & dark)
    {
      file: "conv-single-light-960.png",
      url: `${baseUrl}/?scenario=conv-main`,
      width: 960,
      height: 640,
      theme: "light",
      ready: `document.querySelector(".conv-stage")?.getAttribute("data-layout-mode") === "single-column"`,
    },
    {
      file: "conv-single-dark-960.png",
      url: `${baseUrl}/?scenario=conv-main`,
      width: 960,
      height: 640,
      theme: "dark",
      ready: `document.querySelector(".conv-stage")?.getAttribute("data-layout-mode") === "single-column"`,
    },
    // Conversations: "只看我说的" (1440x900, light & dark, plus 960x640)
    {
      file: "conv-only-human-light-1440.png",
      url: `${baseUrl}/?scenario=conv-main`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelectorAll(".conv-msg-slot").length >= 3`,
      afterLoad: `(() => {
        const cb = document.querySelector('.conv-only-human-toggle input[type="checkbox"]');
        if (cb && !cb.checked) cb.click();
      })()`,
      afterReady: `document.querySelector('.conv-only-human-toggle input[type="checkbox"]')?.checked === true && !document.querySelector(".conv-msg-agent")`,
    },
    {
      file: "conv-only-human-dark-1440.png",
      url: `${baseUrl}/?scenario=conv-main`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.querySelectorAll(".conv-msg-slot").length >= 3`,
      afterLoad: `(() => {
        const cb = document.querySelector('.conv-only-human-toggle input[type="checkbox"]');
        if (cb && !cb.checked) cb.click();
      })()`,
      afterReady: `document.querySelector('.conv-only-human-toggle input[type="checkbox"]')?.checked === true && !document.querySelector(".conv-msg-agent")`,
    },
    // Conversations: long message (110k chars) — light & dark, 1440 & 960
    {
      file: "conv-longmsg-light-1440.png",
      url: `${baseUrl}/?scenario=conv-longmsg`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("继续显示"))`,
    },
    {
      file: "conv-longmsg-dark-1440.png",
      url: `${baseUrl}/?scenario=conv-longmsg`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("继续显示"))`,
    },
    {
      file: "conv-longmsg-quote-light-1440.png",
      url: `${baseUrl}/?scenario=conv-longmsg`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `Boolean(document.querySelector(".conv-gap-bar")) && Boolean(document.querySelector("mark.quote-mark"))`,
      afterLoad: `(() => {
        const scroller = document.querySelector(".conv-scroll");
        const gap = document.querySelector(".conv-gap-bar");
        if (scroller && gap) {
          const sRect = scroller.getBoundingClientRect();
          const gRect = gap.getBoundingClientRect();
          scroller.scrollTop += gRect.top - sRect.top - 120;
        }
      })()`,
    },
    {
      file: "conv-longmsg-light-960.png",
      url: `${baseUrl}/?scenario=conv-longmsg`,
      width: 960,
      height: 640,
      theme: "light",
      ready: `Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("继续显示"))`,
    },
    // Conversations: empty session — light & dark
    {
      file: "conv-empty-light-1440.png",
      url: `${baseUrl}/?scenario=conv-empty`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.body.textContent?.includes("这段对话里还没有消息")`,
    },
    {
      file: "conv-empty-dark-1440.png",
      url: `${baseUrl}/?scenario=conv-empty`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.body.textContent?.includes("这段对话里还没有消息")`,
    },
    // Search: with results — light & dark, 1440 & 960
    {
      file: "search-results-light-1440.png",
      url: `${baseUrl}/?scenario=search-results`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelectorAll(".search-hit-row").length >= 2`,
    },
    {
      file: "search-results-dark-1440.png",
      url: `${baseUrl}/?scenario=search-results`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.querySelectorAll(".search-hit-row").length >= 2`,
    },
    {
      file: "search-results-light-960.png",
      url: `${baseUrl}/?scenario=search-results`,
      width: 960,
      height: 640,
      theme: "light",
      ready: `document.querySelectorAll(".search-hit-row").length >= 2`,
    },
    {
      file: "search-results-dark-960.png",
      url: `${baseUrl}/?scenario=search-results`,
      width: 960,
      height: 640,
      theme: "dark",
      ready: `document.querySelectorAll(".search-hit-row").length >= 2`,
    },
    // Search: empty results — light & dark
    {
      file: "search-empty-light-1440.png",
      url: `${baseUrl}/?scenario=search-empty`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.body.textContent?.includes("没有找到匹配的内容")`,
    },
    {
      file: "search-empty-dark-1440.png",
      url: `${baseUrl}/?scenario=search-empty`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.body.textContent?.includes("没有找到匹配的内容")`,
    },
    // Search: keyword-only mode — light & dark, plus 960
    {
      file: "search-keyword-only-light-1440.png",
      url: `${baseUrl}/?scenario=search-keyword-only`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.body.textContent?.includes("这次只用了关键词")`,
    },
    {
      file: "search-keyword-only-dark-1440.png",
      url: `${baseUrl}/?scenario=search-keyword-only`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.body.textContent?.includes("这次只用了关键词")`,
    },
    {
      file: "search-keyword-only-light-960.png",
      url: `${baseUrl}/?scenario=search-keyword-only`,
      width: 960,
      height: 640,
      theme: "light",
      ready: `document.body.textContent?.includes("这次只用了关键词")`,
    },
  ];

  for (const shot of shots) {
    await setViewportAndTheme(cdp, sessionId, {
      width: shot.width,
      height: shot.height,
      theme: shot.theme,
    });
    const sep = shot.url.includes("?") ? "&" : "?";
    await navigateAndWait(cdp, sessionId, `${shot.url}${sep}theme=${shot.theme}`, shot.ready, shot.file);
    if (shot.afterLoad) {
      await evalInPage(cdp, sessionId, shot.afterLoad);
      if (shot.afterReady) {
        await waitForPredicate(cdp, sessionId, shot.afterReady, `${shot.file} post-action`);
      }
      await settleFrames(cdp, sessionId, 320);
    }
    const outPath = await takeShot(cdp, sessionId, shot.file);
    captured.push(outPath);
  }
  return captured;
}

async function runReviewFixBrowserChecks(cdp, sessionId, baseUrl) {
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 900, theme: "light" });
  const checks = [];

  // -------------------------------------------------------------------------
  // Round 3 Blocking #1a: 60-message session with a SHORT pending card on
  // message 0 opens scrolled to the bottom; pre-scroll layout at scrollTop=0
  // MUST NOT mark the short card as seen -> Approve/Edit/Dismiss stay disabled
  // until clicking "看这条记忆" scrolls to the card!
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-top-short&theme=light`,
    `Boolean(document.querySelector(".conv-dock")) && Boolean(document.querySelector('[data-testid="conv-card-mem-top-short"]'))`,
    "Blocking #1a conv-top-short loaded at bottom",
  );
  await settleFrames(cdp, sessionId, 380);
  const r3_1aInitial = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const sent = document.querySelector('[data-testid="conv-card-mem-top-short"] .body-end-sentinel');
      const dock = document.querySelector(".conv-dock");
      const buttons = Array.from(dock?.querySelectorAll("button") ?? []);
      const approveBtn = buttons.find((b) => b.textContent?.trim() === "批准");
      const editBtn = buttons.find((b) => b.textContent?.trim() === "改后批准");
      const dismissBtn = buttons.find((b) => b.textContent?.trim() === "驳回");
      const jumpBtn = buttons.find((b) => b.textContent?.trim() === "看这条记忆");
      return {
        scrollTop: scroller?.scrollTop ?? 0,
        sentinelBottom: sent?.getBoundingClientRect().bottom ?? 9999,
        approveDisabled: Boolean(approveBtn?.disabled),
        editDisabled: Boolean(editBtn?.disabled),
        dismissDisabled: Boolean(dismissBtn?.disabled),
        hasJumpBtn: Boolean(jumpBtn && !jumpBtn.disabled),
      };
    })()`,
  );
  if (
    r3_1aInitial.scrollTop <= 1000 ||
    r3_1aInitial.sentinelBottom >= 0 ||
    !r3_1aInitial.approveDisabled ||
    !r3_1aInitial.editDisabled ||
    !r3_1aInitial.dismissDisabled ||
    !r3_1aInitial.hasJumpBtn
  ) {
    throw new Error(`Blocking #1a failed initial bottom check: ${JSON.stringify(r3_1aInitial)}`);
  }

  // Click "看这条记忆" -> scrolls to message 0's short card -> Approve unlocks!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "看这条记忆",
      );
      if (!btn) throw new Error("Blocking #1a: missing 看这条记忆 button");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `(() => {
      const approveBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      return Boolean(approveBtn && !approveBtn.disabled);
    })()`,
    "Blocking #1a Approve unlocked after jumping to top short card",
  );
  await settleFrames(cdp, sessionId, 240);
  // Approving now succeeds and clears the dock!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      btn?.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!document.querySelector(".conv-dock")`,
    "Blocking #1a Approve succeeded after jump",
  );
  checks.push({
    name: "Blocking #1a: 60 条会话首条短卡片打开在末尾时不误记看过，点「看这条记忆」后解锁批准",
    ok: true,
    detail: `initial scrollTop=${Math.round(r3_1aInitial.scrollTop)}px sentinelBottom=${Math.round(r3_1aInitial.sentinelBottom)}px -> disabled -> jump -> enabled & approved`,
  });

  // -------------------------------------------------------------------------
  // Round 4 Blocking #1 (S1): 120-message session with a SHORT pending card on
  // message 0 opens at bottom ([60..119]). Scrolling up triggers prepend of
  // [0..59]; while card 0 is still above the viewport after scroll compensation,
  // Approve/Edit/Dismiss MUST stay disabled! Only after scrolling up so card 0
  // enters the visible area above the dock does Approve become enabled.
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-prepend-short&theme=light`,
    `Boolean(document.querySelector(".conv-dock")) && Boolean(document.querySelector(".conv-pager-bar button"))`,
    "Round 4 Blocking #1 conv-prepend-short loaded at bottom",
  );
  await settleFrames(cdp, sessionId, 380);
  const r4_1Initial = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const buttons = Array.from(document.querySelectorAll(".conv-dock button"));
      const approveBtn = buttons.find((b) => b.textContent?.trim() === "批准");
      return {
        scrollTop: scroller?.scrollTop ?? 0,
        cardMounted: Boolean(document.querySelector('[data-testid="conv-card-mem-prepend-short"]')),
        approveDisabled: Boolean(approveBtn?.disabled),
      };
    })()`,
  );
  if (r4_1Initial.scrollTop <= 1000 || r4_1Initial.cardMounted || !r4_1Initial.approveDisabled) {
    throw new Error(`Round 4 Blocking #1 failed initial bottom check: ${JSON.stringify(r4_1Initial)}`);
  }

  // Scroll up near top to trigger auto-prepend of [0..59] (below 260px threshold).
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      if (!scroller) throw new Error("Missing scroller");
      scroller.scrollTop = 100;
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Boolean(document.querySelector('[data-testid="conv-card-mem-prepend-short"]')) && !Array.from(document.querySelectorAll(".conv-pager-bar button")).some((b) => b.textContent?.includes("更早"))`,
    "Round 4 Blocking #1 prepend [0..59] mounted card 0",
  );
  await settleFrames(cdp, sessionId, 420);
  const r4_1AfterPrepend = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const sent = document.querySelector('[data-testid="conv-card-mem-prepend-short"] .body-end-sentinel');
      const buttons = Array.from(document.querySelectorAll(".conv-dock button"));
      const approveBtn = buttons.find((b) => b.textContent?.trim() === "批准");
      const editBtn = buttons.find((b) => b.textContent?.trim() === "改后批准");
      const dismissBtn = buttons.find((b) => b.textContent?.trim() === "驳回");
      return {
        scrollTop: scroller?.scrollTop ?? 0,
        sentinelBottom: sent?.getBoundingClientRect().bottom ?? 9999,
        approveDisabled: Boolean(approveBtn?.disabled),
        editDisabled: Boolean(editBtn?.disabled),
        dismissDisabled: Boolean(dismissBtn?.disabled),
      };
    })()`,
  );
  if (
    r4_1AfterPrepend.scrollTop <= 1000 ||
    r4_1AfterPrepend.sentinelBottom >= 0 ||
    !r4_1AfterPrepend.approveDisabled ||
    !r4_1AfterPrepend.editDisabled ||
    !r4_1AfterPrepend.dismissDisabled
  ) {
    throw new Error(
      `Round 4 Blocking #1 failed post-prepend off-screen check: ${JSON.stringify(r4_1AfterPrepend)}`,
    );
  }

  // Now scroll all the way up to message 0 so card 0 enters visible area above dock -> Approve unlocks!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      if (scroller) scroller.scrollTop = 0;
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `(() => {
      const approveBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      return Boolean(approveBtn && !approveBtn.disabled);
    })()`,
    "Round 4 Blocking #1 Approve unlocked after scrolling up to card 0",
  );
  await settleFrames(cdp, sessionId, 200);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      btn?.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!document.querySelector(".conv-dock")`,
    "Round 4 Blocking #1 Approve succeeded after scrolling to card 0",
  );
  checks.push({
    name: "Round 4 Blocking #1: 120 条会话上滚触发补页后，屏幕上方首条短卡片不误解锁批准，滚到可见后才可用",
    ok: true,
    detail: `after prepend scrollTop=${Math.round(r4_1AfterPrepend.scrollTop)}px sentinelBottom=${Math.round(r4_1AfterPrepend.sentinelBottom)}px -> disabled -> scrollTop=0 -> enabled & approved`,
  });

  // -------------------------------------------------------------------------
  // A1 + A3: Off-screen / collapsed / dock-obscured card blocks Approve, Edit,
  //          Dismiss, Enter & Backspace; dock offers "看这条记忆"; entering edit
  //          requires editor visible for Save & blocks unchanged-body save when
  //          body end unseen; Approve unlocks once body end enters above dock.
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-300&theme=light`,
    `Boolean(document.querySelector(".conv-dock")) && document.querySelectorAll(".conv-msg-slot").length >= 10`,
    "A1/A3 conv-300 loaded at bottom",
  );
  await settleFrames(cdp, sessionId, 320);
  const a3Initial = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const dock = document.querySelector(".conv-dock");
      const buttons = Array.from(dock?.querySelectorAll("button") ?? []);
      const approveBtn = buttons.find((b) => b.textContent?.trim() === "批准");
      const editBtn = buttons.find((b) => b.textContent?.trim() === "改后批准");
      const dismissBtn = buttons.find((b) => b.textContent?.trim() === "驳回");
      const jumpBtn = buttons.find((b) => b.textContent?.trim() === "看这条记忆");
      return {
        approveDisabled: Boolean(approveBtn?.disabled),
        editDisabled: Boolean(editBtn?.disabled),
        dismissDisabled: Boolean(dismissBtn?.disabled),
        hasJumpBtn: Boolean(jumpBtn && !jumpBtn.disabled),
        dockText: dock?.textContent ?? "",
      };
    })()`,
  );
  if (
    !a3Initial.approveDisabled ||
    !a3Initial.editDisabled ||
    !a3Initial.dismissDisabled ||
    !a3Initial.hasJumpBtn
  ) {
    throw new Error(`A1/A3 failed initial off-screen check: ${JSON.stringify(a3Initial)}`);
  }

  // Pressing Enter or Backspace while off-screen MUST NOT approve or dismiss!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Backspace", bubbles: true }));
    })()`,
  );
  await settleFrames(cdp, sessionId, 200);
  const a3StillTwo = await evalInPage(
    cdp,
    sessionId,
    `document.querySelector(".conv-dock")?.textContent?.includes("共 2 条") ?? false`,
  );
  if (!a3StillTwo) {
    throw new Error("A1/A3 failed: Enter or Backspace acted on an off-screen card!");
  }

  // Click "看这条记忆" -> scrolls to mem-300-6 (still collapsed -> Approve disabled, Edit & Dismiss unlocked!)
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find((b) =>
        b.textContent?.trim() === "看这条记忆",
      );
      if (!btn) throw new Error("Missing 看这条记忆 button");
      btn.click();
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);
  const a3AfterJump = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const card = document.querySelector('[data-testid="conv-card-mem-300-6"]');
      const scroller = document.querySelector(".conv-scroll");
      const buttons = Array.from(document.querySelectorAll(".conv-dock button"));
      const approveBtn = buttons.find((b) => b.textContent?.trim() === "批准");
      const editBtn = buttons.find((b) => b.textContent?.trim() === "改后批准");
      const dismissBtn = buttons.find((b) => b.textContent?.trim() === "驳回");
      if (!card || !scroller) {
        return { cardInView: false, approveDisabled: false, editDisabled: true, dismissDisabled: true };
      }
      const cRect = card.getBoundingClientRect();
      const sRect = scroller.getBoundingClientRect();
      return {
        cardInView: cRect.top >= sRect.top - 10 && cRect.top < sRect.bottom,
        approveDisabled: Boolean(approveBtn?.disabled),
        editDisabled: Boolean(editBtn?.disabled),
        dismissDisabled: Boolean(dismissBtn?.disabled),
      };
    })()`,
  );
  if (
    !a3AfterJump.cardInView ||
    !a3AfterJump.approveDisabled ||
    a3AfterJump.editDisabled ||
    a3AfterJump.dismissDisabled
  ) {
    throw new Error(`A1/A3 failed collapsed check after jump: ${JSON.stringify(a3AfterJump)}`);
  }

  // A1: Enter edit mode while card is collapsed -> unchanged body save must be blocked, and
  // scrolling the editor out of viewport must disable "保存并批准"!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "改后批准",
      );
      if (!btn || btn.disabled) throw new Error("A1: 改后批准 unexpectedly disabled after jump");
      btn.click();
    })()`,
  );
  await settleFrames(cdp, sessionId, 320);
  const a1EditorCheck = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const saveBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "保存并批准",
      );
      if (!saveBtn) throw new Error("A1: missing 保存并批准");
      // Try saving unchanged body without having seen body end -> must stay in edit mode!
      saveBtn.click();
      return { saveEnabledWhenVisible: !saveBtn.disabled };
    })()`,
  );
  await settleFrames(cdp, sessionId, 200);
  const a1StillEditingAfterUnchanged = await evalInPage(
    cdp,
    sessionId,
    `Boolean(document.querySelector('[data-testid="conv-card-mem-300-6"] textarea'))`,
  );
  if (!a1EditorCheck.saveEnabledWhenVisible || !a1StillEditingAfterUnchanged) {
    throw new Error(
      `A1 failed unchanged-body save guard: ${JSON.stringify({ a1EditorCheck, a1StillEditingAfterUnchanged })}`,
    );
  }
  // Scroll far to the bottom so editor leaves viewport -> Save MUST become disabled!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      if (scroller) scroller.scrollTop = scroller.scrollHeight;
    })()`,
  );
  await settleFrames(cdp, sessionId, 320);
  const a1SaveDisabledOffscreen = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const saveBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "保存并批准",
      );
      return Boolean(saveBtn?.disabled);
    })()`,
  );
  if (!a1SaveDisabledOffscreen) {
    throw new Error("A1 failed: 保存并批准 remained enabled when editor scrolled out of view!");
  }
  // Exit edit & jump back to mem-300-6 for the expand-and-approve check
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const cancelBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "取消修改",
      );
      cancelBtn?.click();
    })()`,
  );
  await settleFrames(cdp, sessionId, 240);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const jumpBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "看这条记忆",
      );
      jumpBtn?.click();
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);

  // Expand "展开全文" and ensure body-end sentinel enters above dock -> Approve MUST unlock!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const card = document.querySelector('[data-testid="conv-card-mem-300-6"]');
      const expandBtn = Array.from(card?.querySelectorAll("button") ?? []).find(
        (b) => b.textContent?.trim() === "展开全文",
      );
      if (!expandBtn) throw new Error("Missing 展开全文 on mem-300-6");
      expandBtn.click();
    })()`,
  );
  await settleFrames(cdp, sessionId, 380);
  // Scroll down slightly if the expanded sentinel happens to fall behind the dock.
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const sent = document.querySelector('[data-testid="conv-card-mem-300-6"] .body-end-sentinel');
      const dock = document.querySelector(".conv-dock");
      if (scroller && sent && dock) {
        const dTop = dock.getBoundingClientRect().top;
        const sBot = sent.getBoundingClientRect().bottom;
        if (sBot > dTop - 20) {
          scroller.scrollTop += sBot - dTop + 40;
        }
      }
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `(() => {
      const approveBtn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      return Boolean(approveBtn && !approveBtn.disabled);
    })()`,
    "A3 Approve unlocked after expanding and scrolling above dock",
  );
  checks.push({
    name: "A1/A3: 屏幕外禁批准/编辑/驳回与键位 + 编辑框离屏禁保存 + 未改禁原样提交 + 展开后解锁",
    ok: true,
    detail:
      "off-screen all blocked -> jump -> edit/dismiss unlocked (approve still blocked) -> unchanged save blocked & off-screen editor disables Save -> expanded above dock unlocks Approve",
  });

  // -------------------------------------------------------------------------
  // A4: Approving item 1 auto-advances to item 2 (scrolls into view), and
  //     approving the last item hides dock with <= 2px scroll drift!
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-main&theme=light`,
    `Boolean(document.querySelector(".conv-dock")) && document.querySelectorAll(".conv-card").length >= 2`,
    "A4 conv-main loaded",
  );
  await settleFrames(cdp, sessionId, 360);
  // Item 1 ("导出文件统一用 UTF-8") is visible at top -> Approve it!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      if (!btn || btn.disabled) throw new Error("A4: item 1 approve unexpectedly disabled");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelector(".conv-dock")?.textContent?.includes("重试最多三次") ?? false`,
    "A4 auto-advanced to item 2",
  );
  await settleFrames(cdp, sessionId, 420);
  // Verify item 2 (update diff card!) scrolled into view above the dock and unlocked Approve!
  const a4Item2State = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const card = document.querySelector('[data-testid="conv-card-mem-pending-update"]');
      const dock = document.querySelector(".conv-dock");
      const approveBtn = Array.from(dock?.querySelectorAll("button") ?? []).find(
        (b) => b.textContent?.trim() === "批准",
      );
      return {
        cardMounted: Boolean(card),
        cardTop: card?.getBoundingClientRect().top ?? -999,
        approveDisabled: Boolean(approveBtn?.disabled),
      };
    })()`,
  );
  if (!a4Item2State.cardMounted || a4Item2State.approveDisabled) {
    throw new Error(`A4 item 2 did not scroll into view / unlock: ${JSON.stringify(a4Item2State)}`);
  }
  const a4BeforeLastAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  // Approve the last pending item -> dock disappears & scroll position MUST stay put (<= 2px)!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll(".conv-dock button")).find(
        (b) => b.textContent?.trim() === "批准",
      );
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!document.querySelector(".conv-dock")`,
    "A4 dock disappeared after last item",
  );
  await settleFrames(cdp, sessionId, 380);
  const a4AfterLastTop = await measureEventTop(cdp, sessionId, a4BeforeLastAnchor.eventId);
  const a4Drift = a4AfterLastTop === null ? 999 : Math.abs(a4AfterLastTop - a4BeforeLastAnchor.top);
  checks.push({
    name: "A4: 批完自动进下一条并滚过去，最后一条批完操作栏消失且位置不动",
    ok: a4Drift <= 2.0,
    detail: `last-item anchor=${a4BeforeLastAnchor.eventId} drift=${a4Drift.toFixed(2)}px`,
  });

  // -------------------------------------------------------------------------
  // A10: Returning via "返回" after paginating upward restores exact anchor
  //      message within <= 2.00px (instead of applying stale raw scrollTop)!
  // -------------------------------------------------------------------------
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-300&theme=light`,
    `Boolean(document.querySelector(".conv-pager-bar button")) && document.querySelectorAll(".conv-msg-slot").length >= 10`,
    "A10 conv-300 loaded",
  );
  // Load two older pages so total loaded events = 180 and scrollTop is deep!
  for (let p = 0; p < 2; p++) {
    await evalInPage(
      cdp,
      sessionId,
      `(() => {
        const btn = Array.from(document.querySelectorAll("button")).find((b) =>
          b.textContent?.includes("加载更早的消息"),
        );
        if (btn) btn.click();
      })()`,
    );
    await waitForPredicate(
      cdp,
      sessionId,
      `!Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.includes("正在加载更早的消息"))`,
      `A10 older page ${p + 1} loaded`,
    );
    await settleFrames(cdp, sessionId, 320);
  }
  // Scroll deep into the 180-event transcript right where mem-300-5 (at evt-300-240) has "查看记忆详情".
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      scroller.scrollTop = Math.round(scroller.scrollHeight * 0.65);
    })()`,
  );
  await settleFrames(cdp, sessionId, 420);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const card = document.querySelector('[data-testid="conv-card-mem-300-5"]');
      if (scroller && card) {
        const sRect = scroller.getBoundingClientRect();
        const cRect = card.getBoundingClientRect();
        scroller.scrollTop += cRect.top - sRect.top - 120;
      }
    })()`,
  );
  await settleFrames(cdp, sessionId, 450);
  const a10BeforeAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  const a10BeforeScrollTop = await evalInPage(
    cdp,
    sessionId,
    `document.querySelector(".conv-scroll")?.scrollTop ?? 0`,
  );
  if (!a10BeforeAnchor) throw new Error("A10: could not find anchor before leaving");

  // Click "查看记忆详情" on mem-300-5 to leave ConversationsPage!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const card = document.querySelector('[data-testid="conv-card-mem-300-5"]');
      const btn = Array.from(card?.querySelectorAll("button") ?? []).find(
        (b) => b.textContent?.trim() === "查看记忆详情",
      );
      if (!btn) throw new Error("A10: missing 查看记忆详情 button on mem-300-5");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Array.from(document.querySelectorAll("button")).some((b) => b.textContent?.trim() === "返回")`,
    "A10 navigated to MemoriesPage with 返回 button",
  );
  await settleFrames(cdp, sessionId, 200);

  // Click "返回" -> ConversationsPage reloads a smaller 60-event window centered on anchor!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll("button")).find(
        (b) => b.textContent?.trim() === "返回",
      );
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Boolean(document.querySelector('.conv-msg-slot[data-msg-id="' + ${JSON.stringify(a10BeforeAnchor.eventId)} + '"]'))`,
    "A10 anchor message restored after Back",
  );
  await settleFrames(cdp, sessionId, 500);
  const a10AfterTop = await measureEventTop(cdp, sessionId, a10BeforeAnchor.eventId);
  const a10AfterScrollTop = await evalInPage(
    cdp,
    sessionId,
    `document.querySelector(".conv-scroll")?.scrollTop ?? 0`,
  );
  const a10Drift = a10AfterTop === null ? 999 : Math.abs(a10AfterTop - a10BeforeAnchor.top);
  checks.push({
    name: "A10: 往上翻页后离开再「返回」按锚点精准对齐",
    ok: a10Drift <= 2.0,
    detail: `anchor=${a10BeforeAnchor.eventId} before=${a10BeforeAnchor.top.toFixed(2)}px after=${(a10AfterTop ?? -1).toFixed(2)}px drift=${a10Drift.toFixed(2)}px (scrollTop ${Math.round(a10BeforeScrollTop)} -> ${Math.round(a10AfterScrollTop)})`,
  });

  return checks;
}

async function runSection15BrowserChecks(cdp, sessionId, baseUrl) {
  const checks = [];

  // -------------------------------------------------------------------------
  // §15.1 & §15.4: Toggling own words <-> full raw keeps anchor drift <= 2px
  // (tested both when expanding the viewed message itself AND when expanding
  // a T3-wrapped message above the currently viewed anchor message).
  // -------------------------------------------------------------------------
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 900, theme: "light" });
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=conv-own-words&theme=light`,
    `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn')) && Boolean(document.querySelector('[data-msg-id="evt-ow-slash"]'))`,
    "§15.1 conv-own-words loaded",
  );
  await settleFrames(cdp, sessionId, 380);

  // Case 1: Viewed message is evt-ow-t3-wrap at top of scroll container
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      if (scroller) scroller.scrollTop = 0;
    })()`,
  );
  await settleFrames(cdp, sessionId, 320);
  const owTopAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (!owTopAnchor) throw new Error("§15.1: could not find top anchor on conv-own-words");
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn');
      if (!btn) throw new Error("§15.1: missing T3 collapse bar on evt-ow-t3-wrap");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Array.from(document.querySelectorAll('[data-msg-id="evt-ow-t3-wrap"] button')).some((b) => b.textContent?.trim() === "只看原话")`,
    "§15.1 evt-ow-t3-wrap expanded to full raw",
  );
  await settleFrames(cdp, sessionId, 420);
  const owTopAfterExpand = await measureEventTop(cdp, sessionId, owTopAnchor.eventId);
  const owTopExpandDrift =
    owTopAfterExpand === null ? 999 : Math.abs(owTopAfterExpand - owTopAnchor.top);
  checks.push({
    name: "§15.1: 切换完整原文（展开当前条）位置变化 <= 2px",
    ok: owTopExpandDrift <= 2.0,
    detail: `anchor=${owTopAnchor.eventId} before=${owTopAnchor.top.toFixed(2)}px after=${(owTopAfterExpand ?? -1).toFixed(2)}px drift=${owTopExpandDrift.toFixed(2)}px`,
  });

  // Collapse back to "只看原话"
  const owBackAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('[data-msg-id="evt-ow-t3-wrap"] button')).find(
        (b) => b.textContent?.trim() === "只看原话",
      );
      if (!btn) throw new Error("§15.1: missing 只看原话 button");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn'))`,
    "§15.1 evt-ow-t3-wrap collapsed back to own words",
  );
  await settleFrames(cdp, sessionId, 420);
  const owBackAfter = await measureEventTop(cdp, sessionId, owBackAnchor.eventId);
  const owBackDrift = owBackAfter === null ? 999 : Math.abs(owBackAfter - owBackAnchor.top);
  checks.push({
    name: "§15.1: 切换「只看原话」（收起当前条）位置变化 <= 2px",
    ok: owBackDrift <= 2.0,
    detail: `anchor=${owBackAnchor.eventId} before=${owBackAnchor.top.toFixed(2)}px after=${(owBackAfter ?? -1).toFixed(2)}px drift=${owBackDrift.toFixed(2)}px`,
  });

  // Case 2: Scroll down so a lower message (below evt-ow-t3-wrap) is the viewed anchor,
  // then toggle evt-ow-t3-wrap above it -> viewed anchor MUST NOT jump (> 2px)!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector(".conv-scroll");
      const slash = document.querySelector('[data-msg-id="evt-ow-slash"]');
      if (scroller && slash) {
        const sRect = scroller.getBoundingClientRect();
        const mRect = slash.getBoundingClientRect();
        scroller.scrollTop += mRect.top - sRect.top - 40;
      }
    })()`,
  );
  await settleFrames(cdp, sessionId, 380);
  const owBelowAnchor = await evalInPage(cdp, sessionId, FIND_ANCHOR_JS);
  if (!owBelowAnchor || owBelowAnchor.eventId === "evt-ow-t3-wrap") {
    throw new Error(`§15.1: expected lower anchor below evt-ow-t3-wrap, got ${JSON.stringify(owBelowAnchor)}`);
  }
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn');
      if (!btn) throw new Error("§15.1: missing T3 collapse bar for above-anchor test");
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Array.from(document.querySelectorAll('[data-msg-id="evt-ow-t3-wrap"] button')).some((b) => b.textContent?.trim() === "只看原话")`,
    "§15.1 above-anchor evt-ow-t3-wrap expanded",
  );
  await settleFrames(cdp, sessionId, 420);
  const owBelowAfterExpand = await measureEventTop(cdp, sessionId, owBelowAnchor.eventId);
  const owBelowExpandDrift =
    owBelowAfterExpand === null ? 999 : Math.abs(owBelowAfterExpand - owBelowAnchor.top);
  checks.push({
    name: "§15.1: 展开上方消息完整原文时，正在看的那条位置变化 <= 2px",
    ok: owBelowExpandDrift <= 2.0,
    detail: `anchor=${owBelowAnchor.eventId} before=${owBelowAnchor.top.toFixed(2)}px after=${(owBelowAfterExpand ?? -1).toFixed(2)}px drift=${owBelowExpandDrift.toFixed(2)}px`,
  });

  // Collapse back evt-ow-t3-wrap above the anchor
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('[data-msg-id="evt-ow-t3-wrap"] button')).find(
        (b) => b.textContent?.trim() === "只看原话",
      );
      btn?.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn'))`,
    "§15.1 above-anchor evt-ow-t3-wrap collapsed",
  );
  await settleFrames(cdp, sessionId, 420);
  const owBelowAfterCollapse = await measureEventTop(cdp, sessionId, owBelowAnchor.eventId);
  const owBelowCollapseDrift =
    owBelowAfterCollapse === null ? 999 : Math.abs(owBelowAfterCollapse - owBelowAnchor.top);
  checks.push({
    name: "§15.1: 收起上方消息回到原话时，正在看的那条位置变化 <= 2px",
    ok: owBelowCollapseDrift <= 2.0,
    detail: `anchor=${owBelowAnchor.eventId} before=${owBelowAnchor.top.toFixed(2)}px after=${(owBelowAfterCollapse ?? -1).toFixed(2)}px drift=${owBelowCollapseDrift.toFixed(2)}px`,
  });

  // -------------------------------------------------------------------------
  // §15.2: Highlight strictly on human messages, transparent on non-human,
  // no left vertical bar / gradient / shadow.
  // -------------------------------------------------------------------------
  const highlightAudit = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const inspect = (id) => {
        const msg = document.querySelector('[data-msg-id="' + id + '"] .conv-msg-box');
        if (!msg) return null;
        const st = getComputedStyle(msg);
        return {
          bg: st.backgroundColor,
          bgImage: st.backgroundImage,
          boxShadow: st.boxShadow,
          borderLeftWidth: st.borderLeftWidth,
          borderTopWidth: st.borderTopWidth,
          classes: msg.className,
        };
      };
      return {
        humanTiedActive: inspect("evt-ow-t3-wrap"),
        humanFocused: inspect("evt-ow-slash"),
        humanPlain: inspect("evt-ow-plain-human"),
        agent: inspect("evt-ow-agent-1"),
        unknown: inspect("evt-ow-unknown-t3"),
        otherAgent: inspect("evt-ow-other-agent-t3"),
      };
    })()`,
  );
  const isTransparent = (bg) => bg === "rgba(0, 0, 0, 0)" || bg === "transparent";
  const highlightOk =
    Boolean(highlightAudit.humanPlain) &&
    !isTransparent(highlightAudit.humanPlain.bg) &&
    !isTransparent(highlightAudit.humanTiedActive.bg) &&
    !isTransparent(highlightAudit.humanFocused.bg) &&
    highlightAudit.humanPlain.bg === highlightAudit.humanTiedActive.bg &&
    highlightAudit.humanPlain.bg === highlightAudit.humanFocused.bg &&
    highlightAudit.humanPlain.bgImage === "none" &&
    highlightAudit.humanPlain.boxShadow === "none" &&
    highlightAudit.humanPlain.borderLeftWidth === highlightAudit.humanPlain.borderTopWidth &&
    isTransparent(highlightAudit.agent.bg) &&
    isTransparent(highlightAudit.unknown.bg) &&
    isTransparent(highlightAudit.otherAgent.bg);
  checks.push({
    name: "§15.2: 仅「你」有淡蓝底与同色细边，无竖条/渐变/阴影，叠加状态保留底色，非本人全透明",
    ok: highlightOk,
    detail: `humanBg=${highlightAudit.humanPlain?.bg} agentBg=${highlightAudit.agent?.bg} unknownBg=${highlightAudit.unknown?.bg} otherAgentBg=${highlightAudit.otherAgent?.bg}`,
  });

  // -------------------------------------------------------------------------
  // §15.3 & §15.4: Side-by-side diff at 1440x900 (default split, exact row
  // top & height alignment including wrapped lines, no horizontal scroll)
  // and at 960x640 (auto unified, disabled split button, zero horizontal scroll,
  // auto-restore when widened back to 1440x900).
  // -------------------------------------------------------------------------
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 900, theme: "light" });
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=review-long-update&theme=light`,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'split' && document.querySelectorAll('.diff-sbs-row').length > 0`,
    "§15.3 review-long-update loaded in split mode at 1440x900",
  );
  await settleFrames(cdp, sessionId, 320);

  // Expand all folded unchanged sections so we check EVERY line including wrapped long lines (§15.5)!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('.diff-card button')).find(
        (b) => b.textContent?.trim() === '全部展开',
      );
      if (!btn) {
        throw new Error("§15.5: missing '全部展开' button on review-long-update");
      }
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelectorAll('.diff-card .diff-fold-row').length === 0`,
    "§15.5 all fold bars removed after clicking 全部展开",
  );
  await settleFrames(cdp, sessionId, 360);

  const splitAudit1440 = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const card = document.querySelector('.diff-card');
      const scroller = document.querySelector('.detail-scroll');
      const splitBtn = Array.from(card?.querySelectorAll('button') ?? []).find(
        (b) => b.textContent?.trim() === '左右对照',
      );
      const headLeft = card?.querySelector('.diff-sbs-head-left')?.textContent?.trim() ?? '';
      const headRight = card?.querySelector('.diff-sbs-head-right')?.textContent?.trim() ?? '';
      const rows = Array.from(card?.querySelectorAll('.diff-sbs-row') ?? []);
      const remainingFolds = card?.querySelectorAll('.diff-fold-row').length ?? -1;
      let maxTopDiff = 0;
      let maxHeightDiff = 0;
      let wrappedRows = 0;
      for (const row of rows) {
        const left = row.querySelector('.diff-sbs-cell-left');
        const right = row.querySelector('.diff-sbs-cell-right');
        if (!left || !right) {
          return { ok: false, reason: 'missing left/right cell' };
        }
        const lr = left.getBoundingClientRect();
        const rr = right.getBoundingClientRect();
        maxTopDiff = Math.max(maxTopDiff, Math.abs(lr.top - rr.top));
        maxHeightDiff = Math.max(maxHeightDiff, Math.abs(lr.height - rr.height));
        if (lr.height > 32) wrappedRows++;
      }
      return {
        mode: card?.getAttribute('data-diff-mode'),
        splitPressed: splitBtn?.getAttribute('aria-pressed'),
        headLeft,
        headRight,
        remainingFolds,
        rowCount: rows.length,
        wrappedRows,
        maxTopDiff,
        maxHeightDiff,
        docOverflow: document.documentElement.scrollWidth - document.documentElement.clientWidth,
        cardOverflow: card ? card.scrollWidth - card.clientWidth : 999,
        scrollerOverflow: scroller ? scroller.scrollWidth - scroller.clientWidth : 999,
        cardWidth: card ? Math.round(card.getBoundingClientRect().width) : 0,
      };
    })()`,
  );
  const split1440Ok =
    splitAudit1440.mode === "split" &&
    splitAudit1440.splitPressed === "true" &&
    splitAudit1440.headLeft === "改前" &&
    splitAudit1440.headRight === "改后" &&
    splitAudit1440.remainingFolds === 0 &&
    splitAudit1440.rowCount >= 100 &&
    splitAudit1440.wrappedRows >= 1 &&
    splitAudit1440.maxTopDiff <= 0.5 &&
    splitAudit1440.maxHeightDiff <= 0.5 &&
    splitAudit1440.docOverflow <= 0 &&
    splitAudit1440.cardOverflow <= 1 &&
    splitAudit1440.scrollerOverflow <= 1;
  checks.push({
    name: "§15.3/§15.5: 1440×900 默认左右对照，「全部展开」清零折叠条后全部行（含长行折行）顶边与高度对齐",
    ok: split1440Ok,
    detail: `rows=${splitAudit1440.rowCount} folds=${splitAudit1440.remainingFolds} wrapped=${splitAudit1440.wrappedRows} cardW=${splitAudit1440.cardWidth}px maxTopDiff=${splitAudit1440.maxTopDiff?.toFixed(2)}px maxHeightDiff=${splitAudit1440.maxHeightDiff?.toFixed(2)}px overflow=${splitAudit1440.docOverflow}/${splitAudit1440.cardOverflow}`,
  });

  // Shrink SAME page to 960x640 -> MUST auto-switch to unified, disable 左右对照, ZERO horizontal scroll!
  await setViewportAndTheme(cdp, sessionId, { width: 960, height: 640, theme: "light" });
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'unified'`,
    "§15.3 auto-switched to unified at 960x640",
  );
  await settleFrames(cdp, sessionId, 320);

  const narrowAudit960 = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const card = document.querySelector('.diff-card');
      const scroller = document.querySelector('.detail-scroll');
      const splitBtn = Array.from(card?.querySelectorAll('button') ?? []).find(
        (b) => b.textContent?.trim() === '左右对照',
      );
      const unifiedBtn = Array.from(card?.querySelectorAll('button') ?? []).find(
        (b) => b.textContent?.trim() === '上下对照',
      );
      return {
        mode: card?.getAttribute('data-diff-mode'),
        splitDisabled: Boolean(splitBtn?.disabled),
        unifiedPressed: unifiedBtn?.getAttribute('aria-pressed'),
        hasNarrowHint: Boolean(card?.textContent?.includes('窗口太窄')),
        hasSbsHead: Boolean(card?.querySelector('.diff-sbs-head')),
        unifiedRowCount: card?.querySelectorAll('.diff-row').length ?? 0,
        cardWidth: card ? Math.round(card.getBoundingClientRect().width) : 0,
        docOverflow: document.documentElement.scrollWidth - document.documentElement.clientWidth,
        bodyOverflow: document.body.scrollWidth - document.body.clientWidth,
        scrollerOverflow: scroller ? scroller.scrollWidth - scroller.clientWidth : 999,
        cardOverflow: card ? card.scrollWidth - card.clientWidth : 999,
      };
    })()`,
  );
  const narrow960Ok =
    narrowAudit960.mode === "unified" &&
    narrowAudit960.splitDisabled &&
    narrowAudit960.unifiedPressed === "true" &&
    narrowAudit960.hasNarrowHint &&
    !narrowAudit960.hasSbsHead &&
    narrowAudit960.unifiedRowCount > 0 &&
    narrowAudit960.cardWidth < 640 &&
    narrowAudit960.docOverflow <= 0 &&
    narrowAudit960.bodyOverflow <= 0 &&
    narrowAudit960.scrollerOverflow <= 1 &&
    narrowAudit960.cardOverflow <= 1;
  checks.push({
    name: "§15.3: 960×640 自动退回上下对照、禁用左右对照并提示窗口太窄，且无横向滚动",
    ok: narrow960Ok,
    detail: `cardW=${narrowAudit960.cardWidth}px docOverflow=${narrowAudit960.docOverflow}px scrollerOverflow=${narrowAudit960.scrollerOverflow}px cardOverflow=${narrowAudit960.cardOverflow}px`,
  });

  // Widen back to 1440x900 on same page -> MUST automatically restore split mode!
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 900, theme: "light" });
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'split'`,
    "§15.3 restored split mode after widening to 1440x900",
  );
  await settleFrames(cdp, sessionId, 240);
  const restoredMode = await evalInPage(
    cdp,
    sessionId,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode')`,
  );
  checks.push({
    name: "§15.3: 窗口拉宽回 1440×900 后自动恢复用户选择的左右对照",
    ok: restoredMode === "split",
    detail: `restored mode=${restoredMode}`,
  });

  // -------------------------------------------------------------------------
  // §15.5 Blocker 1 (Real Browser):
  // (a) Narrow initial open (960x900, cardW < 640) of a "fits in split,
  //     overflows in unified" update MUST NOT allow Approve until scrolled to end.
  // (b) Wide-to-narrow resize (1440x640 -> 960x900) on the SAME update MUST NOT
  //     mark seen during the transient frame before unified paints.
  // -------------------------------------------------------------------------
  await setViewportAndTheme(cdp, sessionId, { width: 960, height: 900, theme: "light" });
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=review-narrow-fit&theme=light`,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'unified' && document.body.textContent?.includes('窄屏放不下的阈值清单')`,
    "§15.5 Blocker 1a narrow direct open loaded",
  );
  await settleFrames(cdp, sessionId, 320);

  const b1aGeom = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector('.detail-scroll');
      const sent = document.querySelector('.body-end-sentinel');
      const card = document.querySelector('.diff-card');
      const sr = scroller?.getBoundingClientRect();
      const er = sent?.getBoundingClientRect();
      return {
        cardW: card ? Math.round(card.getBoundingClientRect().width) : 0,
        scrollerBottom: sr ? Math.round(sr.bottom) : 0,
        sentinelBottom: er ? Math.round(er.bottom) : 0,
      };
    })()`,
  );
  if (b1aGeom.cardW >= 640 || b1aGeom.sentinelBottom <= b1aGeom.scrollerBottom) {
    throw new Error(`§15.5 Blocker 1a geometry invalid: ${JSON.stringify(b1aGeom)}`);
  }

  // Attempt Approve before scrolling -> MUST be blocked with unseen toast!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('.action-bar button')).find(
        (b) => b.textContent?.trim() === '批准',
      );
      if (!btn) throw new Error('Blocker 1a: missing 批准 button');
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `document.body.textContent?.includes('请先看完正文末尾后再批准。')`,
    "§15.5 Blocker 1a blocked unseen Approve",
  );
  const b1aStillPending = await evalInPage(
    cdp,
    sessionId,
    `Boolean(document.querySelector('h2')?.textContent?.includes('窄屏放不下的阈值清单'))`,
  );
  if (!b1aStillPending) {
    throw new Error("§15.5 Blocker 1a: item was approved without scrolling to bottom!");
  }

  // Scroll to bottom -> Approve MUST now succeed!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const s = document.querySelector('.detail-scroll');
      if (s) s.scrollTop = s.scrollHeight;
    })()`,
  );
  await settleFrames(cdp, sessionId, 280);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('.action-bar button')).find(
        (b) => b.textContent?.trim() === '批准',
      );
      btn?.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!document.querySelector('h2')?.textContent?.includes('窄屏放不下的阈值清单')`,
    "§15.5 Blocker 1a approved after scrolling to bottom",
  );
  checks.push({
    name: "§15.5 阻塞 1a: 960×900 窄屏直接打开「左右放得下、上下放不下」的更新不误记看过，滚到底后才可批准",
    ok: true,
    detail: `cardW=${b1aGeom.cardW}px sentinelBottom=${b1aGeom.sentinelBottom}px > scrollerBottom=${b1aGeom.scrollerBottom}px -> blocked -> scrolled -> approved`,
  });

  // (b) Wide-to-narrow resize on the SAME update (1440x640 split unseen -> 960x900 unified unseen)
  await setViewportAndTheme(cdp, sessionId, { width: 1440, height: 640, theme: "light" });
  await navigateAndWait(
    cdp,
    sessionId,
    `${baseUrl}/?scenario=review-narrow-fit&theme=light`,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'split' && document.body.textContent?.includes('窄屏放不下的阈值清单')`,
    "§15.5 Blocker 1b wide-short open loaded in split mode",
  );
  await settleFrames(cdp, sessionId, 320);

  const b1bWideGeom = await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const scroller = document.querySelector('.detail-scroll');
      const sent = document.querySelector('.body-end-sentinel');
      const card = document.querySelector('.diff-card');
      const sr = scroller?.getBoundingClientRect();
      const er = sent?.getBoundingClientRect();
      return {
        cardW: card ? Math.round(card.getBoundingClientRect().width) : 0,
        scrollerBottom: sr ? Math.round(sr.bottom) : 0,
        sentinelBottom: er ? Math.round(er.bottom) : 0,
      };
    })()`,
  );
  if (b1bWideGeom.cardW < 640 || b1bWideGeom.sentinelBottom <= b1bWideGeom.scrollerBottom) {
    throw new Error(`§15.5 Blocker 1b wide geometry invalid: ${JSON.stringify(b1bWideGeom)}`);
  }

  // Drag window from wide-short (1440x640) to narrow-tall (960x900):
  await setViewportAndTheme(cdp, sessionId, { width: 960, height: 900, theme: "light" });
  await waitForPredicate(
    cdp,
    sessionId,
    `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'unified'`,
    "§15.5 Blocker 1b settled to unified after wide->narrow resize",
  );
  await settleFrames(cdp, sessionId, 320);

  // Attempt Approve before scrolling -> MUST STILL be blocked!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('.action-bar button')).find(
        (b) => b.textContent?.trim() === '批准',
      );
      if (!btn) throw new Error('Blocker 1b: missing 批准 button');
      btn.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `document.body.textContent?.includes('请先看完正文末尾后再批准。')`,
    "§15.5 Blocker 1b blocked unseen Approve after wide->narrow resize",
  );
  const b1bStillPending = await evalInPage(
    cdp,
    sessionId,
    `Boolean(document.querySelector('h2')?.textContent?.includes('窄屏放不下的阈值清单'))`,
  );
  if (!b1bStillPending) {
    throw new Error("§15.5 Blocker 1b: item was approved without scrolling after wide->narrow resize!");
  }

  // Scroll to bottom -> Approve MUST succeed!
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const s = document.querySelector('.detail-scroll');
      if (s) s.scrollTop = s.scrollHeight;
    })()`,
  );
  await settleFrames(cdp, sessionId, 280);
  await evalInPage(
    cdp,
    sessionId,
    `(() => {
      const btn = Array.from(document.querySelectorAll('.action-bar button')).find(
        (b) => b.textContent?.trim() === '批准',
      );
      btn?.click();
    })()`,
  );
  await waitForPredicate(
    cdp,
    sessionId,
    `!document.querySelector('h2')?.textContent?.includes('窄屏放不下的阈值清单')`,
    "§15.5 Blocker 1b approved after scrolling to bottom",
  );
  checks.push({
    name: "§15.5 阻塞 1b: 同一条目从宽拖到窄（1440×640 -> 960×900）不误记看过，滚到底后才可批准",
    ok: true,
    detail: `wide cardW=${b1bWideGeom.cardW}px sentinelBottom=${b1bWideGeom.sentinelBottom}px > ${b1bWideGeom.scrollerBottom}px -> narrow unified blocked -> scrolled -> approved`,
  });

  return checks;
}

async function captureOwnWordsScreenshots(cdp, sessionId, baseUrl) {
  fs.mkdirSync(ownWordsShotsDir, { recursive: true });
  const captured = [];

  const shots = [
    // Conversations page (light & dark, 1440x900): 你 + Agent + 有依据 + 正在看的 + 定位到的
    {
      file: "conv-states-light-1440.png",
      url: `${baseUrl}/?scenario=conv-own-words`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn')) && Boolean(document.querySelector('[data-msg-id="evt-ow-slash"] .conv-msg-focused'))`,
      afterLoad: `(() => {
        const s = document.querySelector('.conv-scroll');
        if (s) s.scrollTop = 0;
      })()`,
    },
    {
      file: "conv-states-dark-1440.png",
      url: `${baseUrl}/?scenario=conv-own-words`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn')) && Boolean(document.querySelector('[data-msg-id="evt-ow-slash"] .conv-msg-focused'))`,
      afterLoad: `(() => {
        const s = document.querySelector('.conv-scroll');
        if (s) s.scrollTop = 0;
      })()`,
    },
    // Same message collapsed vs expanded (evt-ow-t3-wrap)
    {
      file: "conv-toggle-collapsed-light-1440.png",
      url: `${baseUrl}/?scenario=conv-own-words`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn'))`,
      afterLoad: `(() => {
        const s = document.querySelector('.conv-scroll');
        if (s) s.scrollTop = 0;
      })()`,
    },
    {
      file: "conv-toggle-expanded-light-1440.png",
      url: `${baseUrl}/?scenario=conv-own-words`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `Boolean(document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn'))`,
      afterLoad: `(() => {
        const s = document.querySelector('.conv-scroll');
        if (s) s.scrollTop = 0;
        const btn = document.querySelector('[data-msg-id="evt-ow-t3-wrap"] .conv-own-t3-btn');
        btn?.click();
      })()`,
      afterReady: `Array.from(document.querySelectorAll('[data-msg-id="evt-ow-t3-wrap"] button')).some((b) => b.textContent?.trim() === '只看原话')`,
    },
    // Pending reviews side-by-side diff (light 1440, dark 1440, narrow 960x640) & unified (light 1440)
    {
      file: "review-diff-split-light-1440.png",
      url: `${baseUrl}/?scenario=review-long-update`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'split' && document.querySelectorAll('.diff-sbs-row').length > 0`,
    },
    {
      file: "review-diff-split-dark-1440.png",
      url: `${baseUrl}/?scenario=review-long-update`,
      width: 1440,
      height: 900,
      theme: "dark",
      ready: `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'split' && document.querySelectorAll('.diff-sbs-row').length > 0`,
    },
    {
      file: "review-diff-narrow-960.png",
      url: `${baseUrl}/?scenario=review-long-update`,
      width: 960,
      height: 640,
      theme: "light",
      ready: `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'unified' && Boolean(document.querySelector('.diff-card')?.textContent?.includes('窗口太窄'))`,
    },
    {
      file: "review-diff-unified-light-1440.png",
      url: `${baseUrl}/?scenario=review-long-update`,
      width: 1440,
      height: 900,
      theme: "light",
      ready: `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'split'`,
      afterLoad: `(() => {
        const btn = Array.from(document.querySelectorAll('.diff-card button')).find(
          (b) => b.textContent?.trim() === '上下对照',
        );
        btn?.click();
      })()`,
      afterReady: `document.querySelector('.diff-card')?.getAttribute('data-diff-mode') === 'unified'`,
    },
  ];

  for (const shot of shots) {
    await setViewportAndTheme(cdp, sessionId, {
      width: shot.width,
      height: shot.height,
      theme: shot.theme,
    });
    const sep = shot.url.includes("?") ? "&" : "?";
    await navigateAndWait(
      cdp,
      sessionId,
      `${shot.url}${sep}theme=${shot.theme}`,
      shot.ready,
      shot.file,
    );
    if (shot.afterLoad) {
      await evalInPage(cdp, sessionId, shot.afterLoad);
      if (shot.afterReady) {
        await waitForPredicate(cdp, sessionId, shot.afterReady, `${shot.file} post-action`);
      }
      await settleFrames(cdp, sessionId, 320);
    }
    const outPath = await takeShot(cdp, sessionId, shot.file, ownWordsShotsDir);
    captured.push(outPath);
  }
  return captured;
}

async function main() {
  const t0 = Date.now();
  const chromeBin = findChrome();
  const vitePort = await getFreePort();
  const baseUrl = `http://127.0.0.1:${vitePort}`;
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "siltbed-d2-chrome-"));

  let viteProc = null;
  let chromeProc = null;
  let cdp = null;

  try {
    viteProc = spawn(
      "pnpm",
      ["exec", "vite", "--mode", "mock", "--host", "127.0.0.1", "--port", String(vitePort), "--strictPort"],
      {
        cwd: uiDir,
        stdio: ["ignore", "pipe", "pipe"],
      },
    );

    await waitForHttp(baseUrl, 15000);
    const chrome = await launchChrome(chromeBin, userDataDir);
    chromeProc = chrome.proc;

    cdp = new CdpClient(chrome.wsUrl);
    await cdp.connect();

    const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
    const { sessionId } = await cdp.send("Target.attachToTarget", {
      targetId,
      flatten: true,
    });
    await cdp.send("Page.enable", {}, sessionId);
    await cdp.send("Runtime.enable", {}, sessionId);

    console.log("Running §14.7 real-browser scroll stability checks...");
    const { results, domMsgCount } = await runStabilityMeasurements(cdp, sessionId, baseUrl);
    let maxDrift = 0;
    let failed = false;
    for (const r of results) {
      maxDrift = Math.max(maxDrift, r.driftPx);
      const ok = r.driftPx <= 2.0;
      if (!ok) failed = true;
      console.log(
        `  [${ok ? "PASS" : "FAIL"}] ${r.name}: anchor=${r.anchorEventId} before=${r.beforeTop.toFixed(2)}px after=${r.afterTop.toFixed(2)}px drift=${r.driftPx.toFixed(2)}px${r.extra ? ` (${r.extra})` : ""}`,
      );
    }
    console.log(`  Max measured drift: ${maxDrift.toFixed(2)}px (threshold <= 2.00px)`);
    console.log(`  Rendered message DOM rows on 300-msg session: ${domMsgCount} (threshold < 200)`);
    if (domMsgCount >= 200) {
      failed = true;
      console.error(`  [FAIL] DOM message count ${domMsgCount} >= 200`);
    }

    console.log("Running real-browser review-fix checks (A3, A4, A10)...");
    const fixChecks = await runReviewFixBrowserChecks(cdp, sessionId, baseUrl);
    for (const c of fixChecks) {
      if (!c.ok) failed = true;
      console.log(`  [${c.ok ? "PASS" : "FAIL"}] ${c.name}: ${c.detail}`);
    }

    console.log("Running §15.4 real-browser checks (own words toggle drift, highlight, side-by-side alignment & narrow fallback)...");
    const sec15Checks = await runSection15BrowserChecks(cdp, sessionId, baseUrl);
    for (const c of sec15Checks) {
      if (!c.ok) failed = true;
      console.log(`  [${c.ok ? "PASS" : "FAIL"}] ${c.name}: ${c.detail}`);
    }

    console.log("Capturing §14.7 screenshots into shots/...");
    const captured = await captureAllScreenshots(cdp, sessionId, baseUrl);
    console.log("Capturing §15.4 screenshots into shots/own-words/...");
    const capturedOwnWords = await captureOwnWordsScreenshots(cdp, sessionId, baseUrl);
    const elapsedSec = ((Date.now() - t0) / 1000).toFixed(1);
    console.log(
      `Captured ${captured.length} §14.7 screenshots -> ${shotsDir} and ${capturedOwnWords.length} §15.4 screenshots -> ${ownWordsShotsDir} in ${elapsedSec}s`,
    );

    if (failed) {
      process.exitCode = 1;
    }
  } finally {
    cdp?.close();
    if (chromeProc && !chromeProc.killed) {
      chromeProc.kill("SIGTERM");
    }
    if (viteProc && !viteProc.killed) {
      viteProc.kill("SIGTERM");
    }
    try {
      fs.rmSync(userDataDir, { recursive: true, force: true });
    } catch {
      // ignore cleanup errors
    }
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
