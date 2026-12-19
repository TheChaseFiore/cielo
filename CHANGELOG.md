# Changelog

What a user of Anyway Route (called Cielo until this release; entries below
that name it Cielo) will notice, release by release. Anyway Route is in alpha:
any release may change how it behaves on the network and over AES70, and
each change of that kind is marked **Changed** or **Breaking**. The rules
of the AES70 face are in `docs/aes70.md`; those still provisional are
listed at its end.

## Unreleased

### Added (self-healing: supervision, watchdog, address, storage)

- **Service units**, in `dist/`: a systemd system unit (restarted always, its own user, the
  capabilities for PTP's ports and real-time priority set in the unit in place of `setcap`, the
  state in `/var/lib/anyway-route`, the log in RAM in `/run/anyway-route`, kept across
  restarts), a systemd user unit, and a launchd plist.
  How to install each, and the interim way on Windows, in `docs/service.md`.
- **A watchdog**: the program ends with status 70 when the engine's pass has not been done, or
  the main loop has not gone round, for `--watchdog` seconds (30; 0 for none), when the engine
  thread has ended, or when no engine has run for that long between two (an address changed),
  so that its supervisor starts it again. Under systemd (`Type=notify`) it says `READY=1`,
  `STATUS=`, `STOPPING=1`, and `WATCHDOG=1` only while healthy by half systemd's period (with
  `--watchdog 0` too, so systemd ends a hung program within one `WatchdogSec`), with no new dependency.
- **`--interface` takes a name** (`--interface eth0`) as well as an address. **Changed:** at
  start the engine waits up to `--wait-interface` seconds (60; 0 not to wait) for the address,
  saying so, where it used to fail at once. By name it follows the interface's address (a DHCP
  renewal, a link-local fallback) and starts the engine again on the new one.
- **`--state-dir`**, **`--log-dir`**, **`--read-only`** (changes kept in memory only, said as an
  alert) and **`--pinned`** (the patch file decides; changes answer Locked). See
  `docs/service.md`.
- **Five alerts about the patch file**, kinds 7 to 11: patch recovered, patch unreadable
  (fail), changes not kept, pinned (level 0, **info**, new: not a fault, and grades nothing),
  patch edited. They stand from the start; the routing page shows them as about the patch file.

### Changed (the patch file)

- **A damaged patch file is read from `patch.toml.previous`**, where it used to start empty and
  refuse every change: the damaged file is moved aside to `patch.toml.damaged` (never over an
  earlier one), the patch is saved again, and all of it is said on stderr, in the history and
  as an alert. **A missing `patch.toml`** beside a readable previous copy is read from it the
  same way (a recovery cut short, or a pinned image). An empty start never replaces a previous
  copy until a person changes the patch. A file from a newer Anyway Route is still never
  replaced. See `docs/patch-file.md`, "A damaged file" and "A missing file".
- **A checksum line** ends each saved file (`# crc32 ...`, a TOML comment that older versions
  read past). A file that does not match it but still reads whole is read as it is, with a
  warning (edited by hand with the line left in); one that does not read is damage, as before.
- **Each save** gives the old file the name `patch.toml.previous` by a hard link renamed into
  place (no bytes written; a synced copy where links cannot be made), so the previous copy is
  whole at every moment, and syncs the folder after the rename: two syncs a save. A temporary
  left by a failed save is removed.

### Added (network health, alerts, events and metrics)

- **Network health.** The engine keeps a short history, a point a second for the last 5
  minutes, of its PTP clock (role, lock, offset, path delay, jitter, the leader) and of each
  subscription (lost, late, resyncs, missing, its tightest headroom), in rings allocated once;
  nothing is kept per packet.
- **Alerts with hysteresis**: clock unlocked, leader changed, silence on a subscription, sync
  lost, resyncing, and margin low (headroom under 1 ms). Each is said in the history and raised
  over AES70 (the extension's new GetAlerts and Alerts). The times and thresholds are in
  `docs/aes70.md`, "Health and alerts", and are provisional.
- **An event log**: the newest 256 typed events (engine started and stopping, route changes
  with who made them, `aes70` or `patch-file`, leader changes, alerts raised and cleared), with
  a versioned numbering of kinds, read with GetEvents and raised as EventAdded. See
  `docs/aes70.md`, "The event log".
- The extension is **class version 4**: GetAlerts (3.11) and Alerts (3.9), GetHealth (3.12)
  and Health (3.10), GetClockHistory (3.13), GetEvents (3.14) and EventAdded (event 3.2), all
  provisional.
- **The routing page** shows, under each player, each link's health as OK, WARN or FAIL with
  its losses and headroom; under each clock, the path delay, the jitter's range and the
  leader's changes; and lists the alerts (fail first) and the newest events.
- **`--metrics <port>`** serves the engine's metrics in the Prometheus text format at
  `/metrics` on that port of the `--interface` address: read-only, to the local network only,
  with the web listener's Host rule, and refusing browser pages (an `Origin`). Off unless asked
  for. Labels carry endpoint numbers, not stream names or clock identities;
  `--metrics-names` adds those. The names are in `docs/aes70.md`, "Metrics".

### Renamed

- **Cielo is now Anyway Route**, a part of Anyway Audio. The repository is
  Anyway-Audio/anyway-route (the old address redirects). The crates are
  renamed, and none was ever published: `cielo` is `anyway-route`,
  `cielo-core` is `anyway-route-core`, `cielo-cli` is `anyway-route-cli`
  (the program `cielo` is now `anyway-route`, and `anyway route ...` runs it
  once the `anyway` command is installed), and the fuzz package `cielo-fuzz`
  is `anyway-route-fuzz`. Rust code names them `anyway_route` and
  `anyway_route_core`. The AES70 extension classes are renamed to match
  (`CieloState` is `AnywayRouteState`, and so on). `face-on-loopback` keeps
  its name.

### Publishing

- **First publish to crates.io, `0.1.0-alpha.1`**: `anyway-route-core`,
  `anyway-route` and `anyway-route-cli` (the program `anyway-route`;
  install with `cargo install anyway-route-cli --version 0.1.0-alpha.1`).
  `face-on-loopback` stays unpublished. How it is made, and how later
  releases are published by trusted publishing, is in `docs/RELEASING.md`.

### Changed (dependencies)

- `anyway-control-device`, `anyway-control-net` and
  `anyway-control-client` move to `=0.1.0-alpha.8` (no change to their API),
  the release that publishes `anyway-control-discovery`;
  `anyway-control-net` now with its feature `web`, which brings
  `tokio-tungstenite` 0.30.0 and `httparse`. `anyway-route-cli` depends on
  `anyway-control-net` itself, for the web listener's options.

- The dependencies move to the new names: `paradiso` is `anyway-stream`,
  `paradiso-audio` is `anyway-stream-audio` and `paradiso-proto` is
  `anyway-stream-proto`, all `=0.1.0-beta.3` (from beta.2); `aes70-device`,
  `aes70-net` and `aes70-controller` are `anyway-control-device`,
  `anyway-control-net` and `anyway-control-client`, `=0.1.0-alpha.7` (from
  alpha.6). Rust code names them `anyway_stream`, `anyway_stream_audio`,
  `anyway_stream_proto`, `anyway_control_device`, `anyway_control_net` and
  `anyway_control_client`. Anyway Stream 0.1.0-beta.3 marks more types
  `#[non_exhaustive]` and widens its resampler to 96 taps, so a feed's
  resampler reach is now read from the player's own resampler
  (`Playout::reach_ahead`) for the stream and device rates, so a stream
  that is halved to be played (96 kHz to 48 kHz, say) no longer counts a
  late margin the resampler could still cover as a dropout.

### Changed (names a user or a script sees)

Each old name below is still accepted for one release; the new one is what
is written or looked for first.

- **Patch file place.** The default moves from `Cielo/patch.toml` to
  `Anyway Route/patch.toml` (macOS Application Support, Windows `%APPDATA%`)
  and from `cielo/` to `anyway-route/` (Linux, under `$XDG_CONFIG_HOME` or
  `~/.config`). With no `--patch`, a file only at the old place is copied to
  the new place at the first start, said once in the start lines, and the old
  file is left where it was. A patch file saved by an earlier build loads
  unchanged: its contents carry no name.
- **Adaptation data.** The first lines `cielo-stream 1` and `cielo-send 1`
  become `anyway-route-stream 1` and `anyway-route-send 1`. The engine writes
  the new ones and reads both. Controller scripts may keep the old lines; the
  change is only visible to one that compares what it reads back.
- **Environment variables.** `ANYWAY_ROUTE_REQUIRE_MULTICAST` and
  `ANYWAY_ROUTE_PRIVACY_DENYLIST` replace `CIELO_REQUIRE_MULTICAST` and
  `CIELO_PRIVACY_DENYLIST`. The old ones are read when the new is not set,
  with a warning on stderr.
- **AES70 identity.** The device's model is "Anyway Route engine" (was
  "Cielo engine"), its manufacturer "Anyway Audio" (was "Cielo"), and the
  extension's role and label "Anyway Route" (was "Cielo"). A controller that
  finds the extension by role must look for the new one. The class ID on the
  wire is unchanged.
- **Names shown.** The default engine name of `run` is "Anyway Route engine",
  and the name of a send on a computer with no host name is "Anyway Route".
  The engine thread is `route-engine` and each send's `route-send-N` (a Linux
  thread name holds 15 characters).
- **The program** is `anyway-route`; `anyway route ...` runs it where the
  `anyway` command is installed (git-style dispatch). No program named
  `cielo` is installed any more.

### Changed (licence)

- **Cielo is licensed under AGPL-3.0-or-later** (the GNU Affero General
  Public License, version 3 or later) from its first release on, not
  MPL-2.0. Its source as published in this repository before the change
  stays under MPL-2.0. What the AGPL asks of someone who ships Cielo or
  serves a changed version over a network: the README's "Licence".
  Commercial licences, under conditions that keep AES70 control open:
  `COMMERCIAL.md`. New: `CLA.md` (a contributor licence agreement, signed
  by adding a GitHub login to `CLA-SIGNATURES`, checked by a new CI job,
  "CLA signatures"), `TRADEMARKS.md` (what "Cielo compatible" requires).
  Every source file's header is now `SPDX-License-Identifier:
  AGPL-3.0-or-later` and a copyright line; `scripts/check-mpl-notice.sh` is
  now `scripts/check-licence-notice.sh`. `cielo run` prints a line
  `source (AGPL-3.0-or-later): <address>` after the AES70 address, and
  `cielo --help` ends with the same offer of the source.

### Fixed

- `cielo devices | head` ends quietly; it panicked about a broken pipe.
- **Windows**: `anyway-route-core` builds on Windows (`libc` is now a
  Unix-only dependency).
- **Windows**: the patch file saved under the old name and place
  (`%APPDATA%\Cielo\patch.toml`) is brought forward to
  `%APPDATA%\Anyway Route\patch.toml` on first run. It failed with "Access
  is denied" (os error 5): the copy was synced to disk through a handle
  opened for reading only, which Windows refuses. Linux and macOS are
  unchanged.
- **Windows**: a second engine on one patch file is refused, as on Linux
  and macOS; on Windows there was no lock and both ran. The lock is the
  `.lock` file beside the patch file, held open with no sharing.
- A new CI job, "Windows (not required)", runs the workspace's tests on
  Windows.
- A stream whose sender falls silent for more than 2 s while another
  announcement carries its name (a spare that does not send, say) is played
  again about 2 s after the other is found silent, once the sender is back.
  The engine tries the other address, and now goes back to the first at
  once; it waited 30 s before. After that first return, two silent
  addresses are still tried in turn at most every 30 s. The history says
  "back to" and the address for the return.
- A newer session from the same announcer and name that goes away gives
  back the session it replaced, when that one is still announced. Before,
  the replaced session was forgotten until its sender changed its
  description, so one announcement with a forged origin could hide a real
  stream from the engine for good; now only while the forged one lasts
  (300 s after its last packet). A new version of a replaced session no
  longer replaces the newer one.

### Changed

- **A new port is open by default: TCP 8080, the routing page and its
  WebSocket.** `anyway-route run` now serves them on port 8080 of the
  `--interface` address unless `--no-web` is given (before, only with
  `--web <port>`). An existing install opens this port at upgrade: a
  firewall that allows the engine by port needs 8080 too, or `--no-web`.
  The page is answered only to peers of the interface's subnet and
  loopback, under the Host and origin rules below.

- **Control comes only from pages served by engines.** The web listener
  lets in its own page and the pages of the engines it finds by DNS-SD
  (anyway-control-net 0.1.0-alpha.9's `OriginPolicy::Listed` on an
  `OriginList` of at most 256, set again in one `set_lossy` at each change
  of the engines found: each engine's page by address, by its SRV host and
  by the computer's `.local` name; and `anyway.local:8080` while this
  engine holds that name or an engine found announces that it does), on
  the port the listener is bound to. Only hosts of the local network are
  listed, by the same rule as the Host check less loopback (private and
  link-local addresses, `.local` names): an engine announced with a
  public, loopback or `localhost` address or SRV host is left out and
  said once in the history. Before, any page of the local network could open it
  (`OriginPolicy::LocalNetwork`): a router's page now gets 403. Origins
  left out (the list full, a name that is not ASCII) are said in the
  history. DNS-SD is not authenticated:
  a host that announces itself as an engine is let in. Every
  anyway-control pin is now `=0.1.0-alpha.9`, and the page built in is
  rebuilt with it.

- Cielo is built on Primo Mobile 0.1.0-alpha.6 (`aes70-device`, `aes70-net`, and for
  the tests `aes70-controller`, each pinned at `=0.1.0-alpha.6`; it was on alpha.5). No
  source change was needed. On the wire, the four OCP.1 encodings the release corrects
  (variants, 2D arrays and lists, unsized arrays) are not used by Cielo's face. What a
  controller sees: the root block (object 100) has an empty role, not "Root"; a
  subscriber context over 4 bytes is refused; a PDU with no messages is refused. Find the
  face's objects by role in the root block, as before. What a controller can lock is
  unchanged: aes70-device now makes the device manager, the subscription manager and the
  root block lockable, and Cielo keeps them not lockable, as before, so no controller can
  lock the whole device; the engine's own objects lock as before.
- `cielo run` prints the lines naming the devices, the patch file and the AES70 address
  before the history made while opening the patch (it printed the history first). A
  message that the patch file could not be read still goes to stderr, first.
- Cielo is built on Paradiso 0.1.0-beta.2 (`paradiso`, `paradiso-audio`
  and `paradiso-proto`, each pinned at `=0.1.0-beta.2`; it was on
  0.1.0-beta.1). Nothing in Cielo's own API changed with it. What the
  move changes on the network is in the next two entries; Paradiso's
  CHANGELOG, under 0.1.0-beta.2, has the rest.
- **On the wire: PTP version 2.1.** Every PTP message Cielo's clock sends
  now has 0x12 as the header's second octet (IEEE 1588-2019,
  minorVersionPTP 1): Delay_Req while it follows a master, and Announce,
  Sync, Follow_Up and Delay_Resp while it serves as the master of last
  resort. It was
  2.0 before. This is Paradiso's default from beta.2, and Cielo keeps it:
  Paradiso tried 2.1 with Dante AVIO adapters on Linux and macOS (an
  AVIO's grandmaster answered its 2.1 Delay_Reqs, and AVIOs followed
  Paradiso serving at 2.1). Other makers' gear at 2.1 is untested; gear
  that drops 2.1 messages would not lock to Cielo's clock or answer it.
  2.0 and 2.1 messages are both taken. Two kinds of incoming PTP message
  are now dropped, by the follower and by the serving clock alike: any
  message whose majorSdoId (the high nibble of the first octet) is not 0
  (IEEE 1588-2019 7.1.3.1), and an Announce, Sync, Follow_Up or
  Delay_Resp marked as from an alternate master (flagField bit
  alternateMasterFlag; 1588 9.3.2.2 e). Before, both were used.
- **On the wire: a source filter in each send's description.** A send's
  SDP, and so its SAP announcement, carries
  `a=source-filter: incl IN IP4 <group> <sender address>` (RFC 4570;
  ST 2110-10 clause 8.4), added by Paradiso beta.2. A receiver that
  honours it takes the stream from Cielo's address only.

### Added

- **`http://anyway.local:8080/` reaches some engine** (provisional;
  `docs/aes70.md`, "anyway.local"). Each engine serving its page on port
  8080 stands (an `_http._tcp` service with `anyway-route=1`); the one
  with the lowest name claims `anyway.local` after 3 s, while no other
  announces that it holds it, through a multicast DNS responder of its
  own on its interface (probing and conflicts as RFC 6762 §8 and §9). A
  holder keeps the name until it stops; then the next claims (5.6 s
  measured on two engines on one laptop). A claim lost to holders that
  were announced then or in the 5 s before is tried again as soon as they
  have all gone (two halves of a network rejoining), not after 5 minutes.
  An engine stands under its DNS-SD instance name (clipped to 63 bytes as
  `_oca._tcp`'s); a name the responder refuses is said once, and tried
  again every 60 s. Any host on the network can
  answer `anyway.local` or announce itself its holder, and so take or
  block the name (see `docs/aes70.md`). anyway-dns needed no change.

- **`--allow-page <origin>`** (`anyway-route run`, repeatable, for this
  run only) lets a page DNS-SD does not find open the engine's WebSocket:
  the origin (`http://host[:port]`, checked as well formed) is kept on the
  web listener's list whatever DNS-SD finds. For engines on loopback, with
  `--no-announce`, or on a network that drops multicast. Each one is said
  at start, in the history, with a warning when its host is not of the
  local network by the Host rule. `page/tests/e2e.mjs` passes the serving
  engine's origin to the others.

- **The routing page is built into the program, and on by default.**
  `anyway-route run` serves it on port 8080 of the `--interface` address
  (`--web <port>` for another, `--no-web` for none; `--page <dir>` still
  serves a folder in its place) and prints its link at start, by the
  computer's `.local` name and by address. Port 8080 taken, and not asked
  for, the engine says so and goes on without the page. The built page is
  checked in (`tools/anyway-route-cli/page`, included with
  `include_bytes!`), since `cargo install` cannot build WebAssembly with
  wasm-bindgen; `scripts/page.sh --embed` writes it and `--check`, a new CI
  job, builds it again from the source and fails when a byte differs. The
  build is reproducible (toolchain 1.88, the wasm-bindgen CLI of the
  version in Cargo.lock, source paths remapped, `gzip -n`). Before, the
  page needed `--web <port> --page <dir>` and a page built by hand.

- **The routing page** (`page/`, built by `scripts/page.sh` into
  `target/page`, served by `anyway-route run --web <port> --page <dir>`;
  README, "The routing page"). Sources (the streams the engines see
  announced and each engine's send of its inputs) on the left, players
  (Anyway Route engines, by their device manager's model) on the right, a
  line from each source to every player it feeds. Tap a source, then a
  player, to make that player play it on its outputs 1 and 2 in place of
  what it played there (its one subscription there is pointed at the new
  stream; with none, one is added); drag with a mouse; tap a line, or a
  player's Disconnect button, and confirm to remove it. Stereo pairs only.
  Each player says playing; playing with dropouts, with their count over
  the last minute and each counter in words (GetCounters, read every 2 s
  while a subscription receives: a resync, a dropout, or ten packets lost
  or late in the last 2 s, held while the minute had a resync or dropout); no sound arriving (with the engine's reason);
  silent; or state unknown (an engine the page cannot reach, its lines
  dotted: never shown as playing); each computer shows its PTP clock, each
  field it does not know as "unknown". One live AES70 connection per
  engine (anyway-control-web's `Engine`, over WebSocket), opened from the
  serving engine's GetEngines list, plus any named in the page's address
  (`?engine=ws://...`); only local hosts (loopback, private, link-local,
  `.local`) are opened, any other said and left. Changes run one at a time
  per player, each from endpoints that show what the last one did (none
  from stale ones; if the engine has not said within 1.5 s, a tap made
  meanwhile is not carried out); a subscription that plays on no output
  is left alone, whoever made it, and counted on its player, with a Remove
  button that asks first. Plain HTML, CSS and one module beside the
  WebAssembly module; nothing loaded from the internet; no secure-context
  feature. No level meter yet. New crate `anyway-route-page` (not
  published): the module, anyway-control-web `=0.1.0-alpha.8` with feature
  `wasm`, so that `Cargo.lock` fixes it and wasm-bindgen; new profile
  `wasm-release`. Tests: `node --test page/tests/*.test.mjs` (CI, Linux
  job) and `page/tests/e2e.mjs` (three engines on loopback and a headless
  Chrome or Firefox, checked by the engines' AES70 state; run by hand).

- **A subscription that resyncs says so** (Provisional; `docs/aes70.md`,
  "Resyncing"): flag 512 of a subscription's state, set while it is
  receiving when its playout jumped 3 times or more in the last 10 s (a
  window of 10 to 11 s, as sampled), with the history line `resyncing: N
  resyncs in the last 10 s`. It is held until no jump is left in the window
  (`no longer resyncing: no resyncs in the last 10 s`), so a playout that
  jumps every few seconds does not flap, and cleared when it stops
  receiving. A new session while receiving is counted on top of the old
  one's jumps still in the window. The endpoint state stays Running. States
  is raised both ways, so a controller sees a stream that is received but
  broken up without polling GetCounters. Found on ALSA's `null` device,
  which has no clock: thousands of resyncs a minute with every packet
  received, while the state said only receiving. In the core, resolver
  rule 18 and `Flags::resyncing`.

- **The engine announces itself by DNS-SD** (gate C-B-05), with
  `anyway-control-discovery` `=0.1.0-alpha.8` (feature `server-web`, over
  `anyway-dns`'s own responder beside the system's): OCP.1 over TCP as
  `_oca._tcp` and, with `--web`, the WebSocket as `_ocaws._tcp`, on the
  `--interface` address, under the device name, followed when it is
  renamed, withdrawn when the program stops (multicast DNS is stopped on
  every way out once started, an error included, so the goodbyes go out
  before it ends). It browses for the other AES70
  devices on the network and says in the history who is found (with the
  WebSocket URL and TCP address) and who goes; it lists nothing until its
  own announced name is known (so it never lists itself), and empties the
  list when the browse ends. `--no-announce` turns both off; when
  multicast DNS cannot start, a start line says why and the engine runs
  on. Tested by unit tests of the list, its lines, and the announcement's
  and the browse's tasks over a fake browse.

- **`anyway-route run --web <port>`** serves a web listener on that port
  of the `--interface` address (anyway-control-net's, feature `web`): the
  routing page's files from `--page <dir>` (read once at start, from
  memory after; `.gz` files served gzipped; symbolic links left out, not
  followed; without `--page`, a page that says how to get the real one) and AES70 over WebSocket at `/`, one more
  session of the same device. Peers: loopback and the local subnet
  (anyway-control-net's default). The WebSocket opens for any `http://`
  page of the local network (`OriginPolicy::LocalNetwork`), so that a page
  served by one engine reaches the others: anyway-control-net takes a list
  of allowed origins only once, at start, while engines come and go
  (Provisional). A start line gives the page's address. In the core,
  `control::serve_on` serves the face on a `control::Listen` (TCP and an
  optional web listener) and answers a `control::Served`, with the device's
  handle.

- **What the routing page needs, on the extension** (class version 3,
  Provisional; `docs/aes70.md`, "What the engine sees on the network"):
  GetStreamsSeen and StreamsSeen (every stream the engine sees announced,
  its own sends marked, raised when the list changes), GetEngines and
  Engines (the other AES70 devices found by DNS-SD, with their WebSocket
  URL and TCP address, raised when the list changes), GetWebURL (the
  engine's own page) and GetClock and Clock (the engine's PTP clock: role,
  leader, own dataset, offset, jitter, steadiness, timestamping, each
  marked known or unknown). The engine fills them from what discovery and the
  DNS-SD browse report, from the web listener's address, and, at each pass,
  from the status of the PTP clock running in its domain (role, lock,
  leader identity and quality, own identity, jitter; timestamping is
  software; the own dataset, the offset and the steadiness read unknown
  until Anyway Stream gives them); in the core,
  `Core::seen_announced`, `seen_withdrawn`, `streams_seen`, `set_engines`,
  `set_web_url` and `set_clock` (module `network`), and `Host` gains
  `streams_seen`, `engines`, `web_url` and `clock`, with defaults that say
  nothing. A host that matches every `Notice` must add `StreamsSeen`,
  `Engines` and `Clock`.

- **A second path is played** (SMPTE ST 2022-7). A subscription with two
  paths (two endpoints with one redundant set ID) is received on both and
  played as one stream, whichever copy of each packet comes first, so one
  path failing is neither heard nor counted as loss. Until now only the
  first path was played. The second path comes in on `--interface`, or on
  the new `anyway-route run --second-interface <address>` (for this run
  only; 0.0.0.0 and the --interface address are refused, an address the
  machine does not have yet is said at start and tried until it has). The
  second path follows the sender: the second section of an `a=group:DUP`
  announcement when there is one (stored once it brings the stream), else
  the stored address with the format of the first path as announced now.
  A second path that cannot be taken at the join is tried again (5 s,
  doubling to 60 s) while one path plays; when the first path's interface
  cannot be used, the second plays alone. On the extension, flag 32 now
  means "second path not played" (its description cannot be read, or
  Anyway Stream refuses the two as one stream; the history says why), and
  flags 128 and 256 say "first path down" and "second path down" (nothing
  from it for 1 s while the other brings the stream; the history says when
  it brings packets that disagree). Each path's endpoint reads as the
  subscription's while that path brings the stream and Ready while it is
  down; the second path's reads NotReady only while it is not played. Tested on loopback only, against
  Anyway Stream's own two-leg sender. `docs/aes70.md`, "A second path".

- The patch file, version 2, is frozen from the first beta (`docs/patch-file.md`, "Frozen"):
  what never changes, what may be added without a new version, and how a version 3 would be
  introduced. Tests hold it: golden files pin the bytes a save writes, every fixture of every
  version (`crates/cielo-core/tests/fixtures/`) must keep loading, and the parser
  (`Patch::parse_file`, now the one door for a patch file's text) is tested with hostile input
  and has a fuzz target (`fuzz/`, with a 60 s CI job). Nothing in the format changed.

- The AES70 face is shared: the transport object, the extension and the
  device name are served to a `cielo_core::control::Host`, a trait Cielo's
  engine (its `Core`) implements, so that Paradiso's sound card service
  can serve the same rules and one controller patches both alike. With
  it, in `cielo_core::control`: `Access`, asked with the session before
  every call that changes what a controller sees (`Open`, which allows
  everything, is what Cielo's engine uses; `build_with` takes another);
  `sending`, the output-endpoint rules in one place; and
  `adaptation::parse_send`, which reads `anyway-route-send 1` adaptation data
  (optional group, port and session) for a host that lets a controller
  name a send's address. Cielo's engine does not read it, as before.
  Nothing a controller sees from Cielo's engine changed: `scripts/bench.py`
  answers the same, command for command.
- A send's states gain two values, both the sound card's: flag 16 (another
  origin announces a stream of the send's name; the send goes on) and
  fine state 11 (the send halted for that, on a host asked for strict
  names), shown by the endpoint as ErrorHalt with error code 5. Cielo's
  engine never sets them. A controller that does not know them should show
  them as unknown.
- `tools/face-on-loopback`: serves the AES70 face over a bare core on
  127.0.0.1 (no engine, no sound device, no streams), so
  `scripts/bench.py` can be run against it anywhere.
