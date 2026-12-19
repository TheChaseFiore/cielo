// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// The routing page's Peer and Network, over a stand-in for anyway-control-web's Engine:
// node --test page/tests/
import test, { after } from "node:test";
import assert from "node:assert/strict";

import { EXTENSION_ROLE, MAX_PEERS, Network, Peer, ROUTE_MODEL, STREAMS_ROLE } from "../page.mjs";

const STREAMS = 4096;
const EXT = 4097;

/**
 * A stand-in for anyway-control-web's Engine: what the page calls is recorded, and the test
 * (or `serve`, an engine's patch kept in memory) says what comes back, as changes.
 */
class FakeEngine {
  constructor() {
    this.queue = [];
    this.next = 1;
    this.calls = [];
    this.raw = [];
    this.kick = () => {};
    this.serve = null;
    FakeEngine.last = this;
  }
  transport() {
    return undefined;
  }
  transmit() {
    return new Uint8Array(0);
  }
  takeChanges() {
    const out = this.queue;
    this.queue = [];
    return out;
  }
  nextDeadline() {
    return undefined;
  }
  handleTimeout() {}
  retryNow() {}
  close() {}
  state() {
    return { state: "live" };
  }
  identity() {
    return this.who ?? { name: "Engine", model: ROUTE_MODEL };
  }
  find(role) {
    if (role === STREAMS_ROLE) return STREAMS;
    if (role === EXTENSION_ROLE) return EXT;
    throw new Error("no such role");
  }
  object() {
    return { watched: false };
  }
  watch() {}
  value() {
    throw new Error("not watched yet");
  }
  subscribe() {}
  callRaw(ono, level, index) {
    const id = this.next++;
    this.raw.push({ id, index });
    return id;
  }
  call(ono, method, args) {
    const id = this.next++;
    this.calls.push({ id, method, args });
    if (this.serve) this.serve(id, method, args);
    return id;
  }
  push(...changes) {
    this.queue.push(...changes);
  }
}

const glue = { Engine: FakeEngine };

// Every peer and network made, closed when the file is done, so that a failed step leaves no
// clock timer running.
const made = [];
after(() => {
  for (const m of made) for (const p of m.peers ? m.peers.values() : [m]) p.close();
});
const port = (dir, i) => ({ Owner: STREAMS, ID: { Direction: dir, Index: i }, Role: `${dir === 2 ? "Out" : "In"} ${i}` });
const PORTS = [port(2, 1), port(2, 2), port(1, 1), port(1, 2)];
const prop = (id, value, state = "current") => ({ type: "property", ono: STREAMS, id, state, value });
const enc = (s) => Array.from(new TextEncoder().encode(s));
const adaptation = (name) => enc(`anyway-route-stream 1\nname: ${name}\n`);

// OCP.1 values, written as an engine writes them.
const u16 = (v) => [(v >> 8) & 0xff, v & 0xff];
const u32 = (v) => [...u16(Math.floor(v / 65536)), ...u16(v % 65536)];
const u64 = (v) => {
  const b = BigInt(v);
  const out = [];
  for (let s = 56n; s >= 0n; s -= 8n) out.push(Number((b >> s) & 0xffn));
  return out;
};
const str = (s) => [...u16(Array.from(s).length), ...enc(s)];
const state = (id, fine, name) => [...u32(id), fine, ...u16(0), ...str(name), ...str(""), ...u64(0), 0, 0, 0, 0];
const states = (list) => [...u16(list.length), ...list.flat()];
// A PropertyChanged of the extension's States (3.1).
const statesChanged = (list) => ({
  type: "notification",
  ono: EXT,
  event: "1.1",
  data: [...u16(3), ...u16(1), ...states(list), 1],
});
const counts = (c) => [c.received ?? 0, c.lost ?? 0, c.late ?? 0, c.reordered ?? 0, c.resyncs ?? 0, c.dropouts ?? 0, c.dropoutMs ?? 0].flatMap(u64);
const counters = (list) => [
  ...u16(list.length),
  ...list.flatMap((c) => [...u32(c.id), ...u64(c.since ?? 1), ...counts({}), ...counts(c)]),
];

function livePeer(clock) {
  const peer = new Peer({
    url: "ws://127.0.0.1:1/",
    glue,
    WebSocketImpl: class {},
    now: clock ?? (() => 0),
    onChange: () => {},
  });
  const fake = FakeEngine.last;
  made.push(peer);
  peer.start();
  fake.push({ type: "state", state: "live" });
  peer.drive();
  return { peer, fake };
}

// The extension's method indexes, as the page calls them.
const EXTENSION = { states: 1, counters: 6 };
const rawOf = (fake, index) => fake.raw.filter((r) => r.index === index);

test("an older GetStates answer never overwrites a newer States change in the same batch", () => {
  const { peer, fake } = livePeer();
  const [ask] = rawOf(fake, EXTENSION.states);
  // One message holds the answer (read before the change) and then the change.
  fake.push(
    { type: "answer", request: ask.id, ok: true, bytes: states([state(2, 1, "Desk")]) },
    statesChanged([state(2, 3, "Desk")]),
  );
  peer.drive();
  assert.equal(peer.states[0].fine, 3);
  // The other way round, the answer is the newer: it is kept.
  peer.readExt("states");
  const again = rawOf(fake, EXTENSION.states).at(-1);
  fake.push(statesChanged([state(2, 3, "Desk")]), { type: "answer", request: again.id, ok: true, bytes: states([state(2, 7, "Desk")]) });
  peer.drive();
  assert.equal(peer.states[0].fine, 7);
  peer.close();
});

test("a watched value that goes away reads as unknown, not as it was", () => {
  const { peer, fake } = livePeer();
  fake.push(prop("3.10", []));
  peer.drive();
  assert.deepEqual(peer.endpoints, []);
  fake.push(prop("3.10", null, "failed"));
  peer.drive();
  assert.equal(peer.endpoints, null);
  peer.close();
});

test("counters are read while a subscription receives, and the last read and the minute are kept", () => {
  let t = 0;
  const { peer, fake } = livePeer(() => t);
  peer.tick();
  assert.equal(rawOf(fake, EXTENSION.counters).length, 0, "nothing receives: no counters read");
  fake.push(statesChanged([state(2, 3, "Desk")]));
  peer.drive();
  const answer = (c) => {
    peer.tick();
    const ask = rawOf(fake, EXTENSION.counters).at(-1);
    fake.push({ type: "answer", request: ask.id, ok: true, bytes: counters([{ id: 2, ...c }]) });
    peer.drive();
  };
  answer({ received: 1000 });
  assert.equal(peer.snapshot().rises.size, 0, "one read: nothing to compare");
  t = 2000;
  answer({ received: 3000, resyncs: 4 });
  let r = peer.snapshot().rises.get(2);
  assert.equal(r.dropping, true);
  assert.equal(r.resyncs, 4);
  assert.equal(r.minute.resyncs, 4);
  // Steady for a while: the last read is clean, the minute still holds the 4.
  for (t = 4000; t <= 50000; t += 2000) answer({ received: 3000 + t, resyncs: 4 });
  r = peer.snapshot().rises.get(2);
  assert.equal(r.dropping, false);
  assert.equal(r.minute.resyncs, 4);
  // A minute on, they are out of it.
  for (; t <= 70000; t += 2000) answer({ received: 3000 + t, resyncs: 4 });
  r = peer.snapshot().rises.get(2);
  assert.equal(r.minute.resyncs, 0);
  assert.ok(r.minute.ms <= 60000 && r.minute.ms >= 58000, String(r.minute.ms));
  // When nothing receives any more, the counts are dropped.
  fake.push(statesChanged([state(2, 1, "Desk")]));
  peer.drive();
  peer.tick();
  assert.equal(peer.snapshot().rises, null);
  peer.close();
});

// --- the network

function liveNetwork(more = {}) {
  const net = new Network({ homeUrl: "ws://127.0.0.1:1/", glue, WebSocketImpl: class {}, now: () => 0, onChange: () => {}, ...more });
  made.push(net);
  const peer = net.peer("ws://127.0.0.1:1/");
  const fake = FakeEngine.last;
  fake.push({ type: "state", state: "live" });
  peer.drive();
  return { net, peer, fake };
}

/** An engine's patch in memory: endpoints changed by the calls, raised just after each answer. */
/**
 * An engine's patch in memory: endpoints changed by the calls, raised just after each answer,
 * as they were just after that call. With `late`, each answer takes 5 ms (a round trip) and the
 * endpoints come 2 ms after it, so one call's change can arrive while the plan's next call waits.
 */
function servePatch(peer, fake, endpoints, { refuse = "", late = false, early = false, silent = false } = {}) {
  let nextId = 10;
  const later = (ms, fn) =>
    setTimeout(() => {
      fn();
      peer.drive();
    }, ms);
  // `early`: the change comes 2 ms before its answer. `silent`: the change never comes (lost).
  const answer = (change) => (late || early ? later(5, () => fake.push(change)) : fake.push(change));
  const control = { silent };
  const raise = () => {
    if (control.silent) return;
    const now = structuredClone(endpoints);
    later(late ? 7 : early ? 3 : 5, () => fake.push(prop("3.10", now)));
  };
  fake.serve = (id, method, args) => {
    if (method === refuse) {
      answer({ type: "answer", request: id, ok: false, error: "the device answered BufferOverflow" });
      return;
    }
    if (method === "AddEndpoint") {
      const ep = { ...args[0], IDInternal: nextId++ };
      // Mapping outputs in one takes them away from the one that had them.
      for (const e of endpoints) {
        e.ChannelMap = e.ChannelMap.filter(([, p]) => !ep.ChannelMap.some(([, q]) => q.Direction === p.Direction && q.Index === p.Index));
      }
      endpoints.push(ep);
    } else if (method === "DeleteEndpoint") {
      const at = endpoints.findIndex((e) => e.IDInternal === args[0]);
      if (at >= 0) endpoints.splice(at, 1);
    } else if (method === "SetEndpointAdaptationData") {
      endpoints.find((e) => e.IDInternal === args[0]).AdaptationData = args[1];
    }
    answer({ type: "answer", request: id, ok: true, outputs: [] });
    if (method !== "ApplyEndpointCommand") raise();
  };
  fake.push(prop("3.1", PORTS), prop("3.10", structuredClone(endpoints)), prop("3.11", []));
  peer.drive();
  return control;
}

test("two quick taps on one player run one after the other, and leave one subscription", async () => {
  const { net, peer, fake } = liveNetwork();
  const endpoints = [];
  servePatch(peer, fake, endpoints);
  const first = net.connect(peer.key, "Studio desk");
  const second = net.connect(peer.key, "Kitchen line");
  await Promise.all([first, second]);
  assert.deepEqual(
    fake.calls.map((c) => c.method),
    ["AddEndpoint", "SetEndpointAdaptationData", "ApplyEndpointCommand"],
  );
  const inputs = endpoints.filter((e) => e.Direction === 1);
  assert.equal(inputs.length, 1);
  assert.match(new TextDecoder().decode(new Uint8Array(inputs[0].AdaptationData)), /name: Kitchen line/);
  assert.equal(peer.pending, "");
  peer.close();
});

test("the next plan waits for the endpoints raised after the last call, not after the first", async () => {
  // Remove two, then add: the first removal's change arrives while the add is still waiting.
  const { net, peer, fake } = liveNetwork();
  const sub = (id, name, map) => ({ IDInternal: id, Direction: 1, ChannelMap: map, AdaptationData: adaptation(name), RedundantSetID: 0 });
  const endpoints = [sub(2, "L", [[1, { Direction: 2, Index: 1 }]]), sub(3, "R", [[1, { Direction: 2, Index: 2 }]])];
  servePatch(peer, fake, endpoints, { late: true });
  await Promise.all([net.connect(peer.key, "Studio desk"), net.connect(peer.key, "Kitchen line")]);
  assert.deepEqual(
    fake.calls.map((c) => c.method),
    ["DeleteEndpoint", "DeleteEndpoint", "AddEndpoint", "SetEndpointAdaptationData", "ApplyEndpointCommand"],
  );
  const inputs = endpoints.filter((e) => e.Direction === 1);
  assert.equal(inputs.length, 1);
  assert.match(new TextDecoder().decode(new Uint8Array(inputs[0].AdaptationData)), /name: Kitchen line/);
});

test("a change that comes before its own answer ends the wait at once", async () => {
  const { net, peer, fake } = liveNetwork({ settleMs: 1000 });
  const endpoints = [];
  servePatch(peer, fake, endpoints, { early: true });
  const t0 = Date.now();
  await Promise.all([net.connect(peer.key, "Studio desk"), net.connect(peer.key, "Kitchen line")]);
  assert.ok(Date.now() - t0 < 500, `took ${Date.now() - t0} ms: it waited for the cap`);
  assert.deepEqual(
    fake.calls.map((c) => c.method),
    ["AddEndpoint", "SetEndpointAdaptationData", "ApplyEndpointCommand"],
  );
  assert.equal(endpoints.filter((e) => e.Direction === 1).length, 1);
});

test("when the engine does not say what it did in time, the next tap is not planned, and a later one is", async () => {
  const { net, peer, fake } = liveNetwork({ settleMs: 50 });
  const endpoints = [];
  const control = servePatch(peer, fake, endpoints, { silent: true });
  const first = net.connect(peer.key, "Studio desk");
  const second = net.connect(peer.key, "Kitchen line");
  await first;
  await assert.rejects(second, /still waiting for the engine/);
  assert.match(peer.error, /still waiting for the engine/);
  assert.deepEqual(
    fake.calls.map((c) => c.method),
    ["AddEndpoint"],
  );
  // The engine's change comes at last; the person taps again: planned from it.
  control.silent = false;
  fake.push(prop("3.10", structuredClone(endpoints)));
  peer.drive();
  await net.connect(peer.key, "Kitchen line");
  assert.deepEqual(
    fake.calls.map((c) => c.method),
    ["AddEndpoint", "SetEndpointAdaptationData", "ApplyEndpointCommand"],
  );
  assert.equal(peer.error, "");
});

test("endpoints raised as stale are not planned from", async () => {
  const { net, peer, fake } = liveNetwork();
  servePatch(peer, fake, []);
  fake.push(prop("3.10", [], "stale"));
  peer.drive();
  assert.equal(peer.snapshot().endpointsStale, true);
  await assert.rejects(net.connect(peer.key, "Studio desk"), /being read again/);
  assert.equal(fake.calls.length, 0);
  fake.push(prop("3.10", []));
  peer.drive();
  assert.equal(peer.snapshot().endpointsStale, false);
});

test("the subscriptions on no output are removed when the person asks, those only", async () => {
  const { net, peer, fake } = liveNetwork();
  const sub = (id, name, map) => ({ IDInternal: id, Direction: 1, ChannelMap: map, AdaptationData: adaptation(name), RedundantSetID: 0 });
  const endpoints = [sub(2, "Desk", [[1, { Direction: 2, Index: 1 }]]), sub(5, "Stray", []), sub(6, "Stray 2", [])];
  servePatch(peer, fake, endpoints);
  await net.removeOrphans(peer.key, [5, 6]);
  assert.deepEqual(
    endpoints.map((e) => e.IDInternal),
    [2],
  );
});

test("no plan is made while the player's endpoints are not read yet", async () => {
  const { net, peer, fake } = liveNetwork();
  fake.push(prop("3.1", PORTS));
  peer.drive();
  await assert.rejects(net.connect(peer.key, "Studio desk"), /not been read yet/);
  assert.equal(fake.calls.length, 0);
  peer.close();
});

test("a connection refused after the old route was removed says that it was removed", async () => {
  const { net, peer, fake } = liveNetwork();
  const sub = (id, name, map) => ({ IDInternal: id, Direction: 1, ChannelMap: map, AdaptationData: adaptation(name), RedundantSetID: 0 });
  servePatch(
    peer,
    fake,
    [sub(2, "L", [[1, { Direction: 2, Index: 1 }]]), sub(3, "R", [[1, { Direction: 2, Index: 2 }]])],
    { refuse: "AddEndpoint" },
  );
  await assert.rejects(net.connect(peer.key, "New"));
  assert.match(peer.error, /no room for another subscription/);
  assert.match(peer.error, /the old route was removed/);
  peer.close();
});

test("engines found are opened and closed as the served engine's list changes, local ones only", () => {
  const { net, peer } = liveNetwork();
  net.follow([
    { name: "B", wsUrl: "ws://127.0.0.2:8080/", address: "" },
    { name: "C", wsUrl: "ws://[::1]:8080/", address: "" },
    { name: "Far", wsUrl: "ws://203.0.113.9:8080/", address: "" },
  ]);
  assert.deepEqual([...net.peers.keys()].sort(), ["ws://127.0.0.1:1/", "ws://127.0.0.2:8080/", "ws://[::1]:8080/"]);
  assert.deepEqual(net.notes().ignored, ["ws://203.0.113.9:8080/"]);
  net.follow([{ name: "C", wsUrl: "ws://[::1]:8080/", address: "" }]);
  assert.deepEqual([...net.peers.keys()].sort(), ["ws://127.0.0.1:1/", "ws://[::1]:8080/"]);
  assert.deepEqual(net.notes().ignored, []);
  for (const p of net.peers.values()) p.close();
  assert.equal(peer.closedForGood, true);
});

test("past the limit, devices are counted as not opened; closed devices that are not engines do not count", () => {
  const { net } = liveNetwork();
  const found = Array.from({ length: 70 }, (_, i) => ({ name: `E${i}`, wsUrl: `ws://127.0.1.${i + 1}:8080/`, address: "" }));
  net.follow(found);
  assert.equal(net.peers.size, MAX_PEERS);
  assert.equal(net.notes().notOpened, 70 + 1 - MAX_PEERS);
  // Ten turn out not to be engines: they are closed, and make room.
  let n = 0;
  for (const p of net.peers.values()) {
    if (p.served || n >= 10) continue;
    p.isEngine = false;
    p.close();
    n += 1;
  }
  net.follow(found);
  assert.equal(net.notes().notOpened, 0);
  assert.equal(net.peers.size, 71);
  for (const p of net.peers.values()) p.close();
});

test("an address that names an engine off the local network is not opened", () => {
  const net = new Network({
    homeUrl: "ws://127.0.0.1:1/",
    extraUrls: ["ws://127.0.0.2:1/"],
    ignoredUrls: ["ws://203.0.113.9:1/"],
    glue,
    WebSocketImpl: class {},
    now: () => 0,
    onChange: () => {},
  });
  assert.deepEqual([...net.peers.keys()].sort(), ["ws://127.0.0.1:1/", "ws://127.0.0.2:1/"]);
  assert.deepEqual(net.notes().ignored, ["ws://203.0.113.9:1/"]);
  for (const p of net.peers.values()) p.close();
});

test("a page opened as anyway.local talks to the engine that answers to that name, and opens the rest", () => {
  const net = new Network({ homeUrl: "ws://anyway.local:8080/", glue, WebSocketImpl: class {}, now: () => 0, onChange: () => {} });
  made.push(net);
  const home = net.peer("ws://anyway.local:8080/");
  assert.ok(home, "the engine that served it, under the name");
  assert.equal(home.served, true);
  // That engine lists the others by address (never itself): each opened once.
  net.follow([
    { name: "B", wsUrl: "ws://127.0.0.2:8080/", address: "" },
    { name: "C", wsUrl: "ws://127.0.0.3:8080/", address: "" },
  ]);
  assert.deepEqual([...net.peers.keys()].sort(), ["ws://127.0.0.2:8080/", "ws://127.0.0.3:8080/", "ws://anyway.local:8080/"]);
  assert.equal([...net.peers.values()].filter((p) => p.served).length, 1);
  for (const p of net.peers.values()) p.close();
});

test("an older engine's BadMethod for alerts, health and events stops their reads until it reconnects", () => {
  const { peer, fake } = livePeer();
  for (const index of [11, 12, 14]) {
    const [ask] = rawOf(fake, index);
    assert.ok(ask, `method ${index} asked at start`);
    fake.push({ type: "answer", request: ask.id, ok: false, error: "the device answered BadMethod" });
  }
  peer.drive();
  assert.deepEqual(peer.snapshot().unsupported.sort(), ["alerts", "events", "health"]);
  const before = fake.raw.length;
  peer.tick();
  peer.readExt("alerts");
  assert.ok(
    fake.raw.slice(before).every((r) => ![11, 12, 14].includes(r.index)),
    "not asked again",
  );
  // Another refusal (a timeout, say) is not taken for a missing member.
  const [clock] = rawOf(fake, 10).slice(-1);
  fake.push({ type: "answer", request: clock.id, ok: false, error: "the device answered BadMethod" });
  peer.drive();
  assert.ok(!peer.snapshot().unsupported.includes("clock"));
  // A new connection asks again.
  fake.push({ type: "state", state: "connecting" }, { type: "state", state: "live" });
  peer.drive();
  assert.deepEqual(peer.snapshot().unsupported, []);
  assert.ok(fake.raw.slice(before).some((r) => r.index === 11));
  peer.close();
});
