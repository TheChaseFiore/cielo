// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

// Which hosts the routing page opens: node --test page/tests/
// The cases are the ranges' own edges (private, unique local, link-local), no one's network.
import test from "node:test";
import assert from "node:assert/strict";

import { localEngineUrl } from "../page.mjs";

test("a local host is loopback, private, unique local, link-local or .local, nothing else", () => {
  const yes = [
    "ws://127.0.0.1:1/",
    "ws://127.9.9.9/",
    "ws://localhost/",
    "ws://10.0.0.1/",
    "ws://172.16.0.1/",
    "ws://172.31.255.255/",
    "ws://192.168.0.2/",
    "ws://169.254.10.20/",
    "ws://[::1]/",
    "ws://[fd12:3456::1]/",
    "ws://[fc00::1]/",
    "ws://[fe80::1]/",
    "ws://[febf::1]/",
    "ws://[::ffff:192.168.0.2]/",
    "ws://studio.local/",
    "ws://anyway.local:8080/",
    "ws://Studio.LOCAL./",
  ];
  const no = [
    "ws://172.15.0.1/",
    "ws://172.32.0.1/",
    "ws://192.169.0.1/",
    "ws://8.8.8.8/",
    "ws://203.0.113.9/",
    "ws://[2001:db8::1]/",
    "ws://[fec0::1]/",
    "ws://[::ffff:8.8.8.8]/",
    "ws://example.com/",
    "ws://local/",
    "ws://notlocal/",
    // Only the name localhost itself: names under it, or it written with a trailing dot, may go
    // to DNS in some browsers and resolvers.
    "ws://evil.localhost/",
    "ws://a.b.localhost/",
    "ws://localhost./",
    "ws://evil.local.example.com/",
    "wss://10.0.0.1/",
    "http://10.0.0.1/",
    "not a url",
  ];
  for (const u of yes) assert.ok(localEngineUrl(u), u);
  for (const u of no) assert.equal(localEngineUrl(u), "", u);
});

