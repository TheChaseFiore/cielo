// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// The routing page end to end, on this computer's loopback: three engines
// (anyway-route run, sound devices that discard and give silence), the page
// built by scripts/page.sh and served by the first, a headless Chrome
// driven over the DevTools protocol or a headless Firefox over WebDriver
// BiDi, and every connection and disconnection checked by reading the
// engines' AES70 state over a connection of its own.
//
//   CHROME=<chrome or chrome-headless-shell> | FIREFOX=<firefox> \
//   ANYWAY_ROUTE=target/debug/anyway-route \
//   PAGE=target/page \
//   [DEVICE=alsa:null] [SCREENSHOTS=<dir>] \
//   node page/tests/e2e.mjs
//
// DEVICE is the output and input device the engines open (`anyway-route
// devices` lists them): one that plays nothing, as ALSA's "null" on Linux.
// Loopback carries no DNS-SD, so the page is given the other two engines in
// its address (`?engine=`), and they are started with `--allow-page` naming
// the serving engine's page (which no DNS-SD finds for them either). Stops
// only what it started.
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import net from "node:net";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";

import { Peer, stereoSubscriptions } from "../page.mjs";

const CHROME = process.env.CHROME;
const FIREFOX = process.env.FIREFOX;
const BIN = resolve(process.env.ANYWAY_ROUTE ?? "target/debug/anyway-route");
const PAGE = resolve(process.env.PAGE ?? "target/page");
const DEVICE = process.env.DEVICE ?? "alsa:null";
const SHOTS = process.env.SCREENSHOTS ?? "";
const SHOT_NAME = FIREFOX ? "page-ui-firefox" : "page-ui";
if (!CHROME === !FIREFOX) {
  console.error("name one browser to drive: CHROME (Chrome or chrome-headless-shell) or FIREFOX");
  process.exit(2);
}
for (const f of [BIN, join(PAGE, "index.html"), join(PAGE, "anyway_control_web_bg.wasm")]) {
  if (!existsSync(f)) {
    console.error(`missing: ${f}`);
    process.exit(2);
  }
}

const started = [];
let current = null; // the Chrome being driven, for a dump when a step fails
const temp = mkdtempSync(join(tmpdir(), "route-page-e2e-"));
let failures = 0;
const ok = (cond, what) => {
  console.log(`${cond ? "ok  " : "FAIL"} ${what}`);
  if (!cond) failures += 1;
  return cond;
};

function freePort() {
  return new Promise((res, rej) => {
    const s = net.createServer();
    s.listen(0, "127.0.0.1", () => {
      const { port } = s.address();
      s.close(() => res(port));
    });
    s.on("error", rej);
  });
}

async function until(what, fn, ms = 15000) {
  const end = Date.now() + ms;
  let last;
  while (Date.now() < end) {
    try {
      last = await fn();
      if (last) return last;
    } catch (e) {
      last = e;
    }
    await sleep(200);
  }
  throw new Error(`timed out: ${what}${last instanceof Error ? ` (${last.message})` : ""}`);
}

// --- the engines

async function startEngine(label, extra = [], web = null) {
  const port = await freePort();
  web = web ?? (await freePort());
  const args = [
    "run",
    "--interface",
    "127.0.0.1",
    "--port",
    String(port),
    "--web",
    String(web),
    "--patch",
    join(temp, `${label}.toml`),
    "--name",
    `Engine ${label}`,
    "--device",
    DEVICE,
    "--input-device",
    DEVICE,
    "--send-on-wifi",
    "--send-own-clock",
    ...extra,
  ];
  const child = spawn(BIN, args, { stdio: ["ignore", "pipe", "pipe"] });
  started.push(child);
  let log = "";
  child.stdout.on("data", (d) => (log += d));
  child.stderr.on("data", (d) => (log += d));
  const e = { label, port, web, child, ws: `ws://127.0.0.1:${web}/`, log: () => log };
  await until(`engine ${label} serving`, () => log.includes(`web: http://127.0.0.1:${web}/`), 20000);
  return e;
}

// --- a checker: the page's own Peer over its own WebSocket

const glue = await import(pathToFileURL(join(PAGE, "anyway_control_web.js")).href);
await glue.default({ module_or_path: readFileSync(join(PAGE, "anyway_control_web_bg.wasm")) });

async function checker(engine) {
  const peer = new Peer({
    url: engine.ws,
    glue,
    WebSocketImpl: WebSocket,
    now: () => performance.now(),
    onChange: () => {},
  });
  peer.start();
  await until(`checker on ${engine.label}`, () => peer.reachable && peer.endpoints && peer.states !== null);
  return peer;
}

const MARKUP = 'Not on <b>air</b> <img src=x onerror="alert(1)">';

const isPlaying = (s) => s && (s.status === "playing" || s.status === "dropouts");

/** A new subscription to `name` on the given outputs. */
function subscription(name, map) {
  return {
    IDInternal: 0,
    IDExternal: [],
    Direction: 1,
    UserLabel: "",
    NetworkAssignmentIDs: [],
    StreamModeCapabilityIDs: [],
    ClockONo: 0,
    ChannelMapDynamic: true,
    ChannelMap: map,
    AlignmentLevel: 0,
    CurrentStreamMode: { FrameFormat: 0, EncodingType: "", SamplingRate: 0, ChannelCount: 0, PacketTime: 0 },
    SecurityType: 0,
    StreamCastMode: 0,
    AdaptationData: Array.from(new TextEncoder().encode(`anyway-route-stream 1\nname: ${name}\n`)),
    RedundantSetID: 0,
  };
}

/** What engine `peer` plays on outputs 1 and 2, read from its endpoints and states. */
function plays(peer) {
  return stereoSubscriptions(peer.snapshot()).map((s) => ({
    id: s.id,
    name: s.name,
    stereo: s.stereo,
    fine: s.state ? s.state.fine : null,
  }));
}

// --- Chrome over the DevTools protocol

async function startChrome() {
  const profile = join(temp, "chrome");
  const child = spawn(
    CHROME,
    [
      "--headless",
      "--remote-debugging-port=0",
      `--user-data-dir=${profile}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-gpu",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  started.push(child);
  const file = join(profile, "DevToolsActivePort");
  const port = await until("Chrome's DevTools port", () => existsSync(file) && readFileSync(file, "utf8").split("\n")[0]);
  const version = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
  const ws = new WebSocket(version.webSocketDebuggerUrl);
  await new Promise((res, rej) => {
    ws.onopen = res;
    ws.onerror = rej;
  });
  let next = 1;
  const waiting = new Map();
  const listeners = [];
  ws.onmessage = (ev) => {
    const m = JSON.parse(ev.data);
    if (m.id && waiting.has(m.id)) {
      const w = waiting.get(m.id);
      waiting.delete(m.id);
      if (m.error) w.rej(new Error(`${m.error.message}`));
      else w.res(m.result);
    } else if (m.method) {
      for (const l of listeners) l(m);
    }
  };
  const send = (method, params = {}, sessionId) =>
    new Promise((res, rej) => {
      const id = next++;
      waiting.set(id, { res, rej });
      ws.send(JSON.stringify({ id, method, params, sessionId }));
    });
  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  const page = (method, params) => send(method, params, sessionId);
  const errors = [];
  listeners.push((m) => {
    if (m.method === "Runtime.exceptionThrown") errors.push(m.params.exceptionDetails.text);
    if (m.method === "Runtime.consoleAPICalled" && m.params.type === "error") {
      errors.push(m.params.args.map((a) => a.value ?? a.description).join(" "));
    }
  });
  await page("Page.enable");
  await page("Runtime.enable");
  const evaluate = async (expression) => {
    const r = await page("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
    return r.result.value;
  };
  return {
    child,
    page,
    evaluate,
    errors,
    close: () => ws.close(),
    navigate: (url) => page("Page.navigate", { url }),
    async click({ x, y }) {
      await page("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
      await page("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", clickCount: 1 });
      await page("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", clickCount: 1 });
    },
    async drag(a, b) {
      await page("Input.dispatchMouseEvent", { type: "mouseMoved", x: a.x, y: a.y });
      await page("Input.dispatchMouseEvent", { type: "mousePressed", x: a.x, y: a.y, button: "left", clickCount: 1 });
      for (let i = 1; i <= 10; i++) {
        const x = a.x + ((b.x - a.x) * i) / 10;
        const y = a.y + ((b.y - a.y) * i) / 10;
        await page("Input.dispatchMouseEvent", { type: "mouseMoved", x, y, button: "left", buttons: 1 });
      }
      await page("Input.dispatchMouseEvent", { type: "mouseReleased", x: b.x, y: b.y, button: "left", clickCount: 1 });
    },
    async tap({ x, y }) {
      await page("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y }] });
      await page("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    },
    async key(k, code, keyCode) {
      const base = { key: k, code, windowsVirtualKeyCode: keyCode, nativeVirtualKeyCode: keyCode };
      await page("Input.dispatchKeyEvent", { type: "rawKeyDown", ...base });
      if (k === "Enter") await page("Input.dispatchKeyEvent", { type: "char", text: "\r", ...base });
      await page("Input.dispatchKeyEvent", { type: "keyUp", ...base });
    },
    async viewport(phone) {
      if (phone) {
        await page("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 2, mobile: true });
        await page("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
      } else {
        await page("Emulation.setTouchEmulationEnabled", { enabled: false });
        await page("Emulation.setDeviceMetricsOverride", { width: 1280, height: 860, deviceScaleFactor: 1, mobile: false });
      }
    },
    async screenshot() {
      const { data } = await page("Page.captureScreenshot", { format: "png", captureBeyondViewport: true });
      return data;
    },
  };
}

// --- Firefox over WebDriver BiDi

/** A BiDi RemoteValue as a plain value (what the steps read: text, numbers, arrays, objects). */
function fromRemote(v) {
  switch (v.type) {
    case "undefined":
    case "null":
      return v.type === "null" ? null : undefined;
    case "string":
    case "boolean":
      return v.value;
    case "number":
      return typeof v.value === "number" ? v.value : Number(v.value);
    case "array":
      return (v.value ?? []).map(fromRemote);
    case "object":
      return Object.fromEntries((v.value ?? []).map(([k, x]) => [typeof k === "string" ? k : fromRemote(k), fromRemote(x)]));
    default:
      return v.type; // a node or a function: its kind is enough for the steps
  }
}

async function startFirefox() {
  const port = await freePort();
  const profile = join(temp, "firefox");
  mkdirSync(profile);
  // A blank start, and nothing fetched from the internet on the way.
  writeFileSync(
    join(profile, "user.js"),
    [
      'user_pref("browser.startup.page", 0);',
      'user_pref("browser.startup.homepage", "about:blank");',
      'user_pref("browser.newtabpage.enabled", false);',
      'user_pref("app.normandy.enabled", false);',
      'user_pref("datareporting.policy.dataSubmissionEnabled", false);',
      'user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);',
      'user_pref("browser.shell.checkDefaultBrowser", false);',
      "",
    ].join("\n"),
  );
  const child = spawn(FIREFOX, ["--headless", "--no-remote", "--profile", profile, "--remote-debugging-port", String(port)], {
    stdio: ["ignore", "ignore", "pipe"],
  });
  started.push(child);
  const ws = await until("Firefox's BiDi port", async () => {
    const w = new WebSocket(`ws://127.0.0.1:${port}/session`);
    await new Promise((res, rej) => {
      w.onopen = res;
      w.onerror = rej;
    });
    return w;
  });
  let next = 1;
  const waiting = new Map();
  const errors = [];
  ws.onmessage = (ev) => {
    const m = JSON.parse(ev.data);
    if (m.id && waiting.has(m.id)) {
      const w = waiting.get(m.id);
      waiting.delete(m.id);
      if (m.type === "error") w.rej(new Error(`${m.error}: ${m.message}`));
      else w.res(m.result);
    } else if (m.method === "log.entryAdded" && m.params.level === "error") {
      // Firefox's own note when an engine the test stops drops its WebSocket: not the page's.
      if (/^The connection to ws:\S+ was interrupted while the page was loading\.$/.test(m.params.text)) return;
      errors.push(m.params.text);
    }
  };
  const send = (method, params = {}) =>
    new Promise((res, rej) => {
      const id = next++;
      waiting.set(id, { res, rej });
      ws.send(JSON.stringify({ id, method, params }));
    });
  await send("session.new", { capabilities: {} });
  await send("session.subscribe", { events: ["log.entryAdded"] });
  // A tab of its own, in the foreground: a window without focus takes key events but does not
  // act on them (Enter on a button clicks nothing).
  const { context } = await send("browsingContext.create", { type: "tab", background: false });
  const evaluate = async (expression) => {
    const r = await send("script.evaluate", { expression, target: { context }, awaitPromise: true, resultOwnership: "none" });
    if (r.type === "exception") throw new Error(r.exceptionDetails.text);
    return fromRemote(r.result);
  };
  const pointer = (type, steps) =>
    send("input.performActions", {
      context,
      actions: [{ type: "pointer", id: type, parameters: { pointerType: type }, actions: steps }],
    });
  const at = ({ x, y }) => ({ x: Math.round(x), y: Math.round(y) });
  const KEYS = { Enter: "\uE007", Tab: "\uE004", Escape: "\uE00C" };
  return {
    child,
    evaluate,
    errors,
    close: () => ws.close(),
    navigate: (url) => {
      errors.length = 0; // only the page's own count
      return send("browsingContext.navigate", { context, url, wait: "complete" });
    },
    click: (p) => pointer("mouse", [{ type: "pointerMove", ...at(p) }, { type: "pointerDown", button: 0 }, { type: "pointerUp", button: 0 }]),
    drag: (a, b) =>
      pointer("mouse", [
        { type: "pointerMove", ...at(a) },
        { type: "pointerDown", button: 0 },
        ...Array.from({ length: 10 }, (_, i) => ({
          type: "pointerMove",
          duration: 20,
          ...at({ x: a.x + ((b.x - a.x) * (i + 1)) / 10, y: a.y + ((b.y - a.y) * (i + 1)) / 10 }),
        })),
        { type: "pointerUp", button: 0 },
      ]),
    tap: (p) => pointer("touch", [{ type: "pointerMove", ...at(p) }, { type: "pointerDown", button: 0 }, { type: "pointerUp", button: 0 }]),
    key: (k) =>
      send("input.performActions", {
        context,
        actions: [{ type: "key", id: "keyboard", actions: [{ type: "keyDown", value: KEYS[k] ?? k }, { type: "keyUp", value: KEYS[k] ?? k }] }],
      }),
    viewport: (phone) =>
      send("browsingContext.setViewport", {
        context,
        viewport: phone ? { width: 390, height: 844 } : { width: 1280, height: 860 },
        devicePixelRatio: phone ? 2 : 1,
      }),
    async screenshot() {
      const { data } = await send("browsingContext.captureScreenshot", { context, origin: "document" });
      return data;
    },
  };
}

// Page-side helpers, defined in the page before each step.
const HELPERS = `
  window.__card = (list, name) => {
    const li = [...document.querySelectorAll(list)].find((l) => l.querySelector('.name').textContent === name);
    return li || null;
  };
  window.__center = (el) => {
    el.scrollIntoView({ block: 'center' });
    const r = el.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
  };
`;

async function centerOf(chrome, list, name, part = ".card") {
  await chrome.evaluate(HELPERS);
  const c = await chrome.evaluate(
    `(() => { const li = __card(${JSON.stringify(list)}, ${JSON.stringify(name)}); return li ? __center(li.querySelector(${JSON.stringify(part)})) : null; })()`,
  );
  if (!c) throw new Error(`no ${list} named ${name}`);
  return c;
}

const click = (b, p) => b.click(p);
const dragFromTo = (b, from, to) => b.drag(from, to);
const tap = (b, p) => b.tap(p);
const key = (b, k, code = k, keyCode = 0) => b.key(k, code, keyCode);

async function focus(chrome, list, name, part) {
  await chrome.evaluate(HELPERS);
  const done = await chrome.evaluate(
    `(() => { const li = __card(${JSON.stringify(list)}, ${JSON.stringify(name)}); if (!li) return false; li.querySelector(${JSON.stringify(part)}).focus(); return document.activeElement === li.querySelector(${JSON.stringify(part)}); })()`,
  );
  if (!done) throw new Error(`could not focus ${part} of ${name}`);
}

const playerStatus = (chrome, name) =>
  chrome.evaluate(
    `(() => { const li = [...document.querySelectorAll('li.player')].find((l) => l.querySelector('.name').textContent === ${JSON.stringify(name)}); return li ? { status: li.dataset.status, words: li.querySelector('.words').textContent, reason: li.querySelector('.reason').textContent } : null; })()`,
  );

async function viewport(browser, phone) {
  await browser.viewport(phone);
  await sleep(400);
}

async function screenshot(browser, file) {
  writeFileSync(file, Buffer.from(await browser.screenshot(), "base64"));
  console.log(`     screenshot: ${file}`);
}

// --- the run

async function main() {
  const aWeb = await freePort();
  const allow = ["--allow-page", `http://127.0.0.1:${aWeb}`];
  const A = await startEngine("A", ["--page", PAGE], aWeb);
  const B = await startEngine("B", allow);
  const C = await startEngine("C", allow);
  const ca = await checker(A);
  const cb = await checker(B);
  const cc = await checker(C);
  // Each engine's default send is named after the computer: give each its own name.
  await ca.call("SetEndpointUserLabel", [1, "Studio desk"]);
  await cb.call("SetEndpointUserLabel", [1, "Kitchen line"]);
  await cc.call("SetEndpointUserLabel", [1, "Lounge record"]);
  // C already plays a stream nobody sends: connected, no sound arriving.
  await cc.call("AddEndpoint", [
    {
      IDInternal: 0,
      IDExternal: [],
      Direction: 1,
      UserLabel: "",
      NetworkAssignmentIDs: [],
      StreamModeCapabilityIDs: [],
      ClockONo: 0,
      ChannelMapDynamic: true,
      ChannelMap: [
        [1, { Direction: 2, Index: 1 }],
        [2, { Direction: 2, Index: 2 }],
      ],
      AlignmentLevel: 0,
      CurrentStreamMode: { FrameFormat: 0, EncodingType: "", SamplingRate: 0, ChannelCount: 0, PacketTime: 0 },
      SecurityType: 0,
      StreamCastMode: 0,
      // A name holding markup: the page must show it as text.
      AdaptationData: Array.from(new TextEncoder().encode(`anyway-route-stream 1\nname: ${MARKUP}\n`)),
      RedundantSetID: 0,
    },
    "Running",
  ]);
  const notOnAir = await until("C's subscription", () => plays(cc).find((s) => s.name === MARKUP));

  // `chrome` is whichever browser is driven.
  const chrome = FIREFOX ? await startFirefox() : await startChrome();
  current = chrome;
  await viewport(chrome, false);
  const url = `http://127.0.0.1:${A.web}/?engine=${encodeURIComponent(B.ws)}&engine=${encodeURIComponent(C.ws)}`;
  await chrome.navigate(url);

  await until("three players and the sources on the page", () =>
    chrome.evaluate(`(() => {
      const players = [...document.querySelectorAll('li.player .name')].map((e) => e.textContent);
      const sources = [...document.querySelectorAll('li.source .name')].map((e) => e.textContent);
      return players.length === 3 && ['Studio desk', 'Kitchen line', 'Lounge record', ${JSON.stringify(MARKUP)}].every((n) => sources.includes(n));
    })()`),
  );
  ok(true, "the page shows three players and four sources");
  ok(
    await chrome.evaluate(`document.querySelector('#routing b, #routing img') === null`),
    "a name holding markup is shown as text, not made into elements",
  );
  ok((await playerStatus(chrome, "Engine A")).status === "silent", "Engine A is silent at first");
  const c0 = await until("C says no sound", async () => {
    const s = await playerStatus(chrome, "Engine C");
    return s && s.status === "nosound" ? s : null;
  });
  ok(/not seen on the network/.test(c0.reason), `Engine C: ${c0.words}, ${c0.reason}`);

  // 1. Tap a source, then a player (mouse).
  await click(chrome, await centerOf(chrome, "li.source", "Kitchen line"));
  ok(
    (await chrome.evaluate(`__card('li.source', 'Kitchen line').querySelector('.card').getAttribute('aria-pressed')`)) === "true",
    "the source tapped is chosen (aria-pressed)",
  );
  await click(chrome, await centerOf(chrome, "li.player", "Engine A"));
  const a1 = await until("A plays Kitchen line", () => {
    const p = plays(ca);
    return p.length === 1 && p[0].name === "Kitchen line" && p[0].stereo && p[0].fine === 3 ? p : null;
  });
  ok(a1, "tap: Engine A has one stereo subscription to Kitchen line, receiving (AES70)");
  ok((await until("page says A plays", async () => isPlaying(await playerStatus(chrome, "Engine A")))), "the page says Engine A is playing");

  // 2. Drag with the mouse. First let A's card settle: on loopback it soon says "Playing with
  // dropouts" and grows, which would move the players under a drag in flight.
  await until("A's state settled", async () => (await playerStatus(chrome, "Engine A")).status === "dropouts", 6000).catch(() => {});
  await sleep(300);
  await dragFromTo(chrome, await centerOf(chrome, "li.source", "Studio desk"), await centerOf(chrome, "li.player", "Engine B"));
  ok(
    await until("B plays Studio desk", () => {
      const p = plays(cb);
      return p.length === 1 && p[0].name === "Studio desk" && p[0].fine === 3;
    }),
    "drag: Engine B has one subscription to Studio desk, receiving (AES70)",
  );
  await until("page says B plays", async () => isPlaying(await playerStatus(chrome, "Engine B")));
  await sleep(600);
  const wires = await chrome.evaluate(`[...document.querySelectorAll('path.wire')].map((p) => p.getAttribute('class'))`);
  ok(
    wires.filter((w) => w === "wire playing" || w === "wire dropouts").length === 2 &&
      wires.filter((w) => w === "wire nosound").length === 1,
    `two playing wires and one with no sound arriving (${wires.join(", ")})`,
  );

  // 2b. Playing with dropouts. Two engines on one computer, each on its own clock and a sound
  // device that plays nothing, resync again and again: the page reads the counts and says so.
  const dropping = await until(
    "a player with dropouts",
    async () => {
      for (const name of ["Engine A", "Engine B"]) {
        const s = await playerStatus(chrome, name);
        if (s && s.status === "dropouts") return { name, ...s };
      }
      return null;
    },
    20000,
  );
  ok(
    /^Playing with dropouts · \d+ in the last (minute|\d+ s)$/.test(dropping.words) && /resync|lost|dropout/.test(dropping.reason),
    `${dropping.name}: ${dropping.words}; ${dropping.reason}`,
  );
  const own = dropping.name === "Engine A" ? ca : cb;
  const rises = await until("the checker's own counts", () => {
    const r = own.snapshot().rises;
    return r && r.size ? [...r.values()][0] : null;
  });
  const m = rises.minute ?? rises;
  ok(m.resyncs + m.lost + m.dropouts > 0, `its engine's GetCounters agree: ${m.resyncs} resyncs, ${m.lost} lost or late, ${m.dropouts} dropouts in ${Math.round(m.ms)} ms`);
  const dash = await chrome.evaluate(`(() => {
    const key = __card('li.player', ${JSON.stringify(dropping.name)}).dataset.key;
    const w = [...document.querySelectorAll('path.wire')].find((p) => p.dataset.player === key);
    return w ? w.getAttribute('class') + ' / ' + getComputedStyle(w).strokeDasharray : '';
  })()`);
  ok(/^wire dropouts \/ 10(px)?,? 5/.test(dash), `its wire is drawn dash-dot, not as a clean one (${dash})`);
  if (SHOTS) {
    await screenshot(chrome, join(SHOTS, `${SHOT_NAME}-laptop.png`));
    await viewport(chrome, true);
    await sleep(500);
    await screenshot(chrome, join(SHOTS, `${SHOT_NAME}-phone.png`));
  } else {
    await viewport(chrome, true);
  }

  // 3. On a phone: touch taps, replacing what C played.
  await tap(chrome, await centerOf(chrome, "li.source", "Kitchen line"));
  await tap(chrome, await centerOf(chrome, "li.player", "Engine C"));
  const c3 = await until("C plays Kitchen line", () => {
    const p = plays(cc);
    return p.length === 1 && p[0].name === "Kitchen line" && p[0].fine === 3 ? p : null;
  });
  ok(c3 && c3[0].id === notOnAir.id, "touch: Engine C's one subscription now plays Kitchen line, replacing the one it had (AES70)");
  await viewport(chrome, false);

  // 4. Tap the line to Engine A; the page asks first.
  await chrome.evaluate(HELPERS);
  const mid = await chrome.evaluate(`(() => {
    const key = __card('li.player', 'Engine A').dataset.key;
    const hit = [...document.querySelectorAll('path.wire-hit')].find((p) => p.dataset.player === key);
    hit.scrollIntoView({ block: 'center' });
    const len = hit.getTotalLength();
    const pt = hit.getPointAtLength(len / 2);
    const m = hit.getScreenCTM();
    return { x: pt.x * m.a + m.e, y: pt.y * m.d + m.f };
  })()`);
  await click(chrome, mid);
  ok(await until("the question", () => chrome.evaluate(`document.getElementById('confirm').open`)), "tapping a line asks first");
  ok(plays(ca).length === 1, "nothing removed before the answer");
  const remove = await chrome.evaluate(
    `(() => { const b = document.querySelector('#confirm button[value=remove]'); const r = b.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()`,
  );
  await click(chrome, remove);
  ok(await until("A has no subscription", () => plays(ca).length === 0), "line tap: Engine A's subscription is removed (AES70)");
  ok(await until("page says A silent", async () => (await playerStatus(chrome, "Engine A")).status === "silent"), "the page says Engine A is silent");

  // 5. The keyboard: Enter on a source, then on a player.
  await focus(chrome, "li.source", "Lounge record", ".card");
  await key(chrome, "Enter", "Enter", 13);
  await focus(chrome, "li.player", "Engine A", ".card");
  await key(chrome, "Enter", "Enter", 13);
  ok(
    await until("A plays Lounge record", () => {
      const p = plays(ca);
      return p.length === 1 && p[0].name === "Lounge record" && p[0].fine === 3;
    }),
    "keyboard: Engine A plays Lounge record (AES70)",
  );

  // 6. The keyboard: a player's Disconnect button, then the question's Disconnect.
  await focus(chrome, "li.player", "Engine B", ".disconnect");
  await key(chrome, "Enter", "Enter", 13);
  await until("the question", () => chrome.evaluate(`document.getElementById('confirm').open`));
  await key(chrome, "Tab", "Tab", 9);
  ok(
    (await chrome.evaluate(`document.activeElement && document.activeElement.value`)) === "remove",
    "the question's Disconnect button is reached by Tab",
  );
  await key(chrome, "Enter", "Enter", 13);
  ok(await until("B has no subscription", () => plays(cb).length === 0), "keyboard: Engine B's subscription is removed (AES70)");

  // 6b. A player with two sources, one on each output: a Disconnect for each, by name.
  const [aSub] = plays(ca);
  await ca.call("SetEndpointChannelMap", [aSub.id, [[1, { Direction: 2, Index: 1 }]]]);
  await ca.call("AddEndpoint", [subscription("Studio desk", [[1, { Direction: 2, Index: 2 }]]), "Running"]);
  const labels = await until("two Disconnect buttons", async () => {
    await chrome.evaluate(HELPERS);
    const l = await chrome.evaluate(
      `[...__card('li.player', 'Engine A').querySelectorAll('.disconnect')].map((b) => b.getAttribute('aria-label'))`,
    );
    return l.length === 2 ? l : null;
  });
  ok(
    labels.includes("Disconnect Lounge record from Engine A") && labels.includes("Disconnect Studio desk from Engine A"),
    `one Disconnect per source played (${labels.join("; ")})`,
  );
  await chrome.evaluate(
    `[...__card('li.player', 'Engine A').querySelectorAll('.disconnect')].find((b) => b.dataset.name === 'Studio desk').focus()`,
  );
  await key(chrome, "Enter", "Enter", 13);
  await until("the question", () => chrome.evaluate(`document.getElementById('confirm').open`));
  await key(chrome, "Tab", "Tab", 9);
  await key(chrome, "Enter", "Enter", 13);
  ok(
    await until("A plays only Lounge record", () => {
      const p = plays(ca);
      return p.length === 1 && p[0].name === "Lounge record";
    }),
    "keyboard: the second source's Disconnect removes that one only (AES70)",
  );

  // 6c. A subscription on no output (another controller's add, before its map): the page says
  // so and removes it only when asked, and then only it.
  await ca.call("AddEndpoint", [subscription("Not mapped yet", []), "Running"]);
  const note = await until("the note on Engine A", async () => {
    await chrome.evaluate(HELPERS);
    const t = await chrome.evaluate(
      `(() => { const o = __card('li.player', 'Engine A').querySelector('.orphans'); return o && !o.hidden ? o.textContent.trim() : ''; })()`,
    );
    return t || null;
  });
  ok(/^1 subscription here plays on no output\./.test(note), `the player says it: "${note}"`);
  const inputsBefore = () => ca.snapshot().endpoints.filter((e) => e.Direction === 1).length;
  ok(inputsBefore() === 2, "nothing removed before the person asks (AES70)");
  await click(chrome, await centerOf(chrome, "li.player", "Engine A", ".remove-orphans"));
  await until("the question", () => chrome.evaluate(`document.getElementById('confirm').open`));
  ok(
    (await chrome.evaluate(`document.querySelector('#confirm button[value=remove]').textContent`)) === "Remove",
    "the question asks first, its button says Remove",
  );
  const yes = await chrome.evaluate(
    `(() => { const b = document.querySelector('#confirm button[value=remove]'); const r = b.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()`,
  );
  await click(chrome, yes);
  ok(
    await until("only the unmapped one removed", () => {
      const eps = ca.snapshot().endpoints.filter((e) => e.Direction === 1);
      const p = plays(ca);
      return eps.length === 1 && p.length === 1 && p[0].name === "Lounge record";
    }),
    "Remove takes away the one on no output only; Lounge record still plays (AES70)",
  );

  // 7. An engine that goes away: its player says unknown and its wire never looks playing.
  cc.close();
  C.child.kill("SIGINT");
  const gone = await until(
    "page says C unknown",
    async () => {
      const s = await playerStatus(chrome, "Engine C");
      return s && s.status === "unknown" ? s : null;
    },
    20000,
  );
  ok(gone, `an engine gone: ${gone.words}, ${gone.reason}`);
  const toC = await chrome.evaluate(`(() => {
    const key = __card('li.player', 'Engine C').dataset.key;
    return [...document.querySelectorAll('path.wire')].filter((p) => p.dataset.player === key).map((p) => p.getAttribute('class'));
  })()`);
  ok(toC.length > 0 && toC.every((c) => c === "wire unknown"), `its wire is drawn unknown (${toC.join(", ")})`);
  await focus(chrome, "li.player", "Engine C", ".card");
  ok(
    (await chrome.evaluate(`document.activeElement.getAttribute('aria-disabled')`)) === "true",
    "a player the page cannot reach still takes focus, marked aria-disabled",
  );

  ok(chrome.errors.length === 0, `no script errors in the page${chrome.errors.length ? `: ${chrome.errors.join("; ")}` : ""}`);
  chrome.close();
  ca.close();
  cb.close();
}

try {
  await main();
} catch (e) {
  failures += 1;
  console.log(`FAIL ${e && e.message}`);
  if (current) {
    try {
      console.log("--- the page as it was:");
      console.log(await current.evaluate("document.body.innerText"));
      if (current.errors.length) console.log(`--- script errors: ${current.errors.join("; ")}`);
    } catch {
      // the page is gone too
    }
  }
} finally {
  for (const c of started) if (c.exitCode === null) c.kill("SIGINT");
  await sleep(1500);
  for (const c of started) if (c.exitCode === null) c.kill("SIGKILL");
  rmSync(temp, { recursive: true, force: true });
}
console.log(failures === 0 ? "e2e: all passed" : `e2e: ${failures} failed`);
process.exit(failures === 0 ? 0 : 1);
