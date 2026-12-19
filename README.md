# Anyway Route

An open way to patch audio between AES67 devices and have the patch stay put.

It is one of three open projects that fit together:

- [Anyway Stream](https://github.com/Anyway-Audio/anyway-stream): AES67, the audio.
- [Anyway Control](https://github.com/Anyway-Audio/anyway-control): AES70 (OCA), the control.
- **Anyway Route** (this one): patching, built on both.

AES67 says how audio is carried over a network. It does not say how a receiver is told what to listen to, or that it should remember. In practice that part comes from a closed product. Anyway Route is the open version of it:

- **An engine** that runs in every endpoint. It holds that endpoint's subscriptions, stores them, and gets each stream back by itself after a power cut, a pulled cable or a readdressed network, with no controller running. Following a stream to a replaced unit, by the sender's identity, is designed but not yet live: today the engine follows a stream by its name, and a replacement that announces the same name is taken.
- **A controller app** (working name Limoncielo) that shows the streams and devices on a network and edits subscriptions.
- **A written definition of the behaviour, with a conformance test,** so that hardware from anyone could implement it.

Control is [AES70](https://www.aes.org/standards/) throughout, using the standard's own stream-connection classes wherever they fit, so any AES70 controller can patch an Anyway Route engine.

## State

**The engine runs; the controller app does not exist yet, but its first form, the routing page (below), does.** The program `anyway-route` receives AES67 streams and plays them on one sound device, sends streams from one sound input device, is patched over AES70, remembers the patch in a file and gets each stream back by itself after a restart. What it does not do yet:

- It sends only from a sound device's input; sending from the Mac sound card comes later. A send is refused on Wi-Fi, and on a link whose kind the system does not say, unless the engine is started with `--send-on-wifi` (then it is sent on the engine's own clock and marked high latency). On a wired link it is timed by PTP, in domain 0 unless started with `--domain <n>` (0 to 255, as Anyway Stream's own flag).
- **When it sends and is alone, it serves a PTP clock.** With a send enabled, on a wired link, and no other PTP clock heard in the chosen domain, Anyway Route serves a PTP clock in that domain at the lowest priority (priority1 and priority2 255) and yields to any other clock that appears. `--no-serve` turns that off (the engine then only follows, and its sends wait for another clock); `--send-own-clock` sends on the engine's own clock and serves none. An engine with no send enabled only follows.
- A send enabled while a stream of the same PTP domain is being received does not serve until that stream is no longer joined (it is left, or the engine restarts): the clock the receive started only follows.
- Sending has not been run against hardware yet ([docs/hardware-test-results.md](docs/hardware-test-results.md), "Sending: not yet run on hardware"). In particular no test has used the real thing for the refusal on a real Wi-Fi link, a send timed by a real PTP lock, or a real sound input device.
- A patch file saved by this version (version 2) cannot be read by an Anyway Route that only knows version 1; `patch.toml.v1`, kept at the first save, is the way back ([docs/patch-file.md](docs/patch-file.md)). One engine runs on a patch file at a time.
- **A subscription can have a second path** (SMPTE ST 2022-7, a stream sent twice): the engine receives both and plays them as one stream, so either can fail without a gap, and says when one is down. Both paths come in on `--interface` unless `--second-interface <address>` names the interface of the second network. Tested on loopback only, against Anyway Stream's own sender; not yet against a hardware sender or on two real networks.
- It runs on macOS and Linux (its core builds on Windows, iOS and Android too, but the program has not been run there).
- Some AES70 details are Anyway Route's own choices and may change (see [docs/aes70.md](docs/aes70.md), "Provisional").
- Its author has run it against one hardware sender on a small network, for an hour at the longest ([docs/hardware-test-results.md](docs/hardware-test-results.md)), not yet on a larger network or for long.

**Trust: nothing on the network is checked.** There is no login, so anyone on the network can patch the engine over AES70. Announcements and audio are not checked either: anyone on the network can announce a stream and send one. The engine does not move a stream it is receiving to a second source that announces the same name (it says there is a conflict), but while the real sender is silent, a source announcing its name is followed. Run it only on a network you trust.

### Try it

Building needs Rust 1.88 or later, a C compiler and, on Linux, the ALSA development files (Fedora: `sudo dnf install gcc pkgconf-pkg-config alsa-lib-devel git`; Debian and Ubuntu: `libasound2-dev` in place of `alsa-lib-devel`, not tried). On macOS, Xcode's command line tools.

```sh
cargo build --release -p anyway-route-cli        # makes target/release/anyway-route

anyway-route devices                             # the output and input devices
anyway-route run --interface <interface address or name> [--device <part of its name>] [--input-device <part of its name>] [--send-on-wifi] [--send-own-clock] [--second-interface <interface address>] [--patch <file>]
```

Where the `anyway` command is installed, `anyway route devices` and `anyway route run ...` run the same program (`anyway` hands any command it does not know to the program `anyway-<command>`).

Upgrading from Cielo (this program's earlier name): see the CHANGELOG, under "Renamed".

`anyway-route run` names the outputs of a new patch from the sound device ("Out 1", "Out 2", ...) and its inputs from the input device ("In 1", "In 2", ...), gives a new patch one send of inputs 1 and 2 named after the computer, says where its patch file is and where AES70 listens (port 65000 unless `--port` says otherwise), and prints each line of its history as it happens, until Ctrl-C. `--device` and `--input-device` are saved to the patch when they differ from it. `--send-on-wifi`, `--send-own-clock` and `--second-interface` are for this run only, never saved. At Ctrl-C every send is withdrawn, so receivers are told at once that it went. Add `--dns-server <ip:port> --dns-domain <domain>` to find streams without multicast. It serves the routing page and AES70 over WebSocket on port 8080 of the `--interface` address, to the local network only (`--web <port>` for another port, `--no-web` for none, `--page <dir>` to serve a folder of the page's files in place of the page built in; see [docs/aes70.md](docs/aes70.md), "Connecting"). The engine announces itself by DNS-SD (multicast DNS: `_oca._tcp`, and `_ocaws._tcp` unless `--no-web`) under its device name, and says the other AES70 devices it finds; `--no-announce` turns that off. The patch file is described in [docs/patch-file.md](docs/patch-file.md). With `--metrics <port>` it also serves its metrics in the Prometheus text format at `/metrics` on that port, read-only and to the local network only; the alerts it raises and its event log are read over AES70 and shown on the routing page (see [docs/aes70.md](docs/aes70.md), "Health and alerts" and "Metrics").

**As a service.** `--interface` takes an interface's name as well as an address (`--interface eth0`): the engine then waits for its address at start (`--wait-interface`, 60 s), and follows it when DHCP or a link-local fallback changes it, starting again on the new address. A watchdog ends the program (status 70) if the engine hangs (`--watchdog`, 30 s), so a supervisor starts it again with the patch restored; a damaged or missing patch file is read from its previous copy and said. `--state-dir` and `--log-dir` say where its files go, and `--read-only` (changes kept in memory only) and `--pinned` (the patch file decides; changes refused) write nothing. A systemd unit (system and user), a launchd plist and how to use them, in place of `setcap`, are in [docs/service.md](docs/service.md) and [dist/](dist).

Any AES70 controller can patch it. `scripts/bench.py` does it from a terminal with AES70py, a Python AES70 controller library (Python 3.12 or newer; the `promise` package; `AES70PY` may name a source tree):

```sh
scripts/bench.py <interface address> list
scripts/bench.py <interface address> add "Stage box" 1:1 2:2     # stream channel : output
scripts/bench.py <interface address> states
scripts/bench.py <interface address> counters    # received, lost, dropouts
scripts/bench.py <interface address> history 20
```

`map`, `enable`, `disable` and `delete` take a subscription's number. Stop the sender and the line `[1] missing` appears within a few seconds; start it and the stream is back. Restart `anyway-route run` and it plays again with no further command.

### The routing page

A web page, served by the engine, that shows every source and every player on the network and connects them: sources (the streams the engines see announced, and each engine's own send of its inputs) on the left, players (Anyway Route engines, playing on their outputs 1 and 2) on the right, and a line from each source to every player it feeds. It is plain HTML, CSS and one JavaScript module beside [anyway-control-web](https://github.com/Anyway-Audio/anyway-control)'s WebAssembly module; it loads nothing from the internet and works over plain HTTP.

The page is built into the program: `anyway-route run` serves it on port 8080 of the `--interface` address, and prints its link at start, by the computer's name and by address:

```
web: http://<computer name>.local:8080/ (the routing page, by this computer's name)
web: http://192.0.2.10:8080/ (the routing page by address; AES70 over WebSocket at ws://192.0.2.10:8080/)
```

`--web <port>` serves it on another port, `--no-web` not at all. When port 8080 is taken (and `--web` did not ask for it), the engine says so and goes on without the page; a port asked for with `--web` that is taken stops it, as the AES70 port does. The name form works where the computer answers to its name by multicast DNS (see "Opening the page by name" below).

**The page in the program is checked in.** Building the WebAssembly module needs the `wasm32-unknown-unknown` target and the `wasm-bindgen` command-line tool, which `cargo install` cannot run, so the built page is kept in `tools/anyway-route-cli/page` and included in the binary (`include_bytes!`). CI builds it again from the source (`scripts/page.sh --check`) and fails when one byte differs. The build is reproducible: a pinned toolchain (the workspace's rust-version, 1.88), the `wasm-bindgen` CLI of the version in `Cargo.lock`, source paths remapped, and `gzip -n`. After a change to `page/` or to the module's crates, build it again and commit it:

```sh
rustup toolchain install 1.88 --profile minimal --target wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version <the wasm-bindgen version in Cargo.lock>
scripts/page.sh --embed                          # writes tools/anyway-route-cli/page
scripts/page.sh --check                          # what CI runs
```

`scripts/page.sh [DIR]` builds it into a folder instead (by default `target/page`), and `--page <dir>` serves a folder in place of the page built in: `anyway-route run --interface <interface address> --page target/page`.

### Opening the page by name

Two names reach the page besides the address:

- **`http://<computer name>.local:8080/`**, printed at start. The computer's own multicast DNS responder answers for that name (Avahi on Linux, mDNSResponder on macOS, Windows' own), not the engine: on a computer without one, use the address.
- **`http://anyway.local:8080/`**, which always reaches some engine. Each engine that serves its page on port 8080 of one address stands (it announces an `_http._tcp` service with `anyway-route=1`), and one of them also answers as `anyway.local`: the one whose name is lowest, once it has been so for 3 s, and only while no other engine says it holds the name. The holder keeps it when a lower engine comes, so the name does not move back and forth; it moves when the holder stops (its goodbye: the next claims about 5 s later, 5.6 s measured) or vanishes (its records expire within 2 minutes). The claim follows multicast DNS's rules: the name is probed before it is answered and a conflict gives it up (RFC 6762 §8, §9). The engine says `answers as anyway.local too` in its history when it holds it. The rule is in [docs/aes70.md](docs/aes70.md), "anyway.local" (provisional).

Which devices find `.local` names (the computer's and `anyway.local`):

| Device | `.local` names | Checked |
|---|---|---|
| Linux with Avahi and nss-mdns (`mdns4_minimal` in `/etc/nsswitch.conf`; Fedora and Ubuntu desktops have both) | yes | Fedora 45: `getent hosts anyway.local`, `curl http://anyway.local:8080/` |
| Linux without nss-mdns | no: use the address | not checked |
| macOS, iOS, iPadOS (Bonjour) | yes | not checked here (unverified) |
| Windows 10 and 11 (the system's own multicast DNS resolver) | yes, in browsers | not checked here (unverified) |
| Android 12 and later | reported to, in the system resolver | not checked (unverified) |
| Android 11 and earlier | no: use the address | not checked (unverified) |

Open `http://<interface address>:8080/` in a browser on a laptop or a phone on the same network (the engine lets in peers from its own subnet only). Control comes only from pages served by engines: the engine's own page, and the pages of the engines it finds by DNS-SD; a router's or any other local page is refused. DNS-SD is not authenticated, so this keeps out pages nobody announced, not a host on the network that announces itself as an engine (see [docs/aes70.md](docs/aes70.md), "Connecting"). Any engine's address gives the whole network: the page opens a live connection to the engine that served it and to each engine that one finds by DNS-SD. Where DNS-SD does not reach, name more engines in the address: `http://<address>:8080/?engine=ws://<other address>:<its --web port>/` (repeat `engine=` for each). The page opens only engines on the local network, as the engine itself lets in only pages from it: a loopback, private (10/8, 172.16/12, 192.168/16, IPv6 fc00::/7) or link-local (169.254/16, fe80::/10) address, or a `.local` name. Any other, named in the address or announced on the network, is not opened, and the page says so. An engine opened that way lets the page in only if it found the serving engine by DNS-SD; where it cannot (engines on loopback, `--no-announce`, a network that drops multicast), start it with `--allow-page http://<serving engine's address>:<its --web port>` (repeatable; for this run only). It opens at most 64 devices, and says how many more it did not.

- **Connect:** tap a source, then the player that should play it (with a mouse, dragging the source onto the player also works). The player then plays that source on its outputs 1 and 2, in place of what it played there. The page changes only the subscriptions on those outputs: one that plays on no output at all (one just made with `anyway-route add`, before its `map`, say) is left alone, whoever made it, since the engine does not record who made a subscription. The player says how many it has ("2 subscriptions here play on no output"), with a Remove button that asks first and removes those only. A change waits until the engine says what it did; if it has not within 1.5 s, a tap made meanwhile is not carried out ("still waiting for the engine ...; tap again"). Sources and players are stereo pairs only (channels 1 and 2) in this version; a mono source is shown and cannot be chosen.
- **Disconnect:** tap the line (or the player's Disconnect button: one per source it plays); the page asks before it removes it.
- **Keyboard:** Tab to a source and press Enter, then to a player and press Enter; Escape forgets the source chosen.
- **Each player says what it is doing,** in words, a mark and a colour, and its line's dash: playing (and what); playing with dropouts, with the count beside it ("Playing with dropouts · 12 in the last minute") and each counter in words below ("4 resyncs, 8 packets lost"), when the engine's counts (GetCounters, read every 2 s while it receives) rose in the last 2 s by a resync, a dropout, or ten packets lost or too late, and while the last minute held a resync or a dropout (so it does not flicker); no sound arriving (connected, with the engine's reason: the stream is not seen on the network, a format it cannot play, no sound device, ...), silent (nothing connected), or state unknown (the page cannot reach that engine; its lines are drawn dotted, never as playing).
- **Each computer's clock:** whether it leads or follows PTP, who it follows, its offset and jitter, its steadiness and whether it timestamps in hardware or software; what its engine does not know says "unknown".
- Not yet: a level meter (the player reports no level yet), single-channel patching, starting a source from the page.

Tests: `node --test page/tests/*.test.mjs` (Node 18 or later; CI runs Node 22) tests how the page reads the engines' answers and what it shows and does from them, and how it keeps them (answers and changes in the order they come, one change at a time per player). `page/tests/e2e.mjs` runs three engines on loopback, serves the page from one, drives it in a headless Chrome or Firefox (taps, a drag, touch, the keyboard, a line tapped, a stream with dropouts) and checks every change in the engines' AES70 state; see its first lines for how to run it.

Anyway Route is built on two libraries:

- [Anyway Stream](https://github.com/Anyway-Audio/anyway-stream): AES67 in Rust (PTP, RTP, discovery, sound devices).
- [Anyway Control](https://github.com/Anyway-Audio/anyway-control): AES70 in Rust.

The designs the project is built from are in [docs/design](docs/design): the whole (engine, controller, written definition) and the engine's first build. What that build decided and left open is in [docs/engine-receive-open-items.md](docs/engine-receive-open-items.md).

## Help wanted

The engine has been run against one hardware sender on one small network, on a Mac, and nowhere else ([docs/hardware-test-results.md](docs/hardware-test-results.md)). A report of any of the following, working or not, is the most useful thing you can send:

- **Linux, on hardware.** The engine has never been run on Linux against a real device (CI runs its tests there, on loopback only). Receive a stream from a hardware sender and play it; say the distribution, the kernel and the sound device.
- **Controllers other than AES70py.** Every patch so far was made with `scripts/bench.py` (AES70py) and one hand-written OCP.1 command. No other AES70 controller has patched the engine. If yours cannot see its endpoints, or a command is refused, that is the report.
- **Devices not tried.** The only sender tried is one Dante AVIO adapter in AES67 mode, which was also the PTP grandmaster. Other makers' AES67 devices and senders, other grandmasters, other switches (with and without IGMP snooping), and sample rates other than 48 kHz are untried. A hardware receiver of an engine's send has never been tried either.
- **A long run.** The longest was one hour, wired, and it held a gap of about 1.3 s that was never explained. An 8-hour soak with the dropout counts read at the end (`scripts/bench.py <interface address> counters`) has not been done.

## What it will and will not do

- It will route audio between endpoints that run the engine, and receive from any AES67 sender, Dante devices in AES67 mode included.
- It will not control Dante devices: pointing a Dante receiver at a stream still needs Dante Controller.
- It is not a replacement for an installed Dante system. It is a way to add open endpoints beside one.

## Sponsoring

The Sponsor button at the top of this page supports the maintainer. The
money goes to three things: hardware to test against (AES67 and AES70
devices from more makers than the few on the bench today), the
certificate and accounts needed to sign a Windows driver, and the
development tools the project is built with.

## Licence

Copyright (C) 2026 Chase Fiore.

**From its first release on** (`0.1.0-alpha.1`, as `Cargo.toml` has it now,
and every release after it), this project is licensed under the GNU Affero
General Public License, version 3, or (at your option) any later version:
AGPL-3.0-or-later. The text is in [LICENSE](LICENSE).

**Releases already published keep the licence they were published under.**
Anyway Route has published no release. Its source as published in this repository
before the change (up to commit `b3767e5`) was under the Mozilla Public
License 2.0, and stays so. This change does not alter or withdraw that
licence: anyone may keep using, changing and shipping that source under it.

In short, and not as a replacement for the licence (nor legal advice), what
AGPL-3.0-or-later asks of you:

- **Running it** for any purpose, commercial included, asks nothing of you;
  neither does changing it for your own private use.
- **If you ship it**, changed or not, on its own or inside a product (an
  application, a device's firmware), you pass on the same freedoms: the
  people you give it to get the licence text and the complete source code
  of the work based on this project, your changes included, under the same
  licence. A program built with these crates is usually such a work. On a
  device sold to consumers, that includes what they need to install a
  changed version.
- **If you change it and let people use it over a network** (a device's
  AES70 control or web page, a hosted service), you offer those people the
  source code of your changed version as well, even if you never ship a
  copy to them.

What the AGPL does **not** require: it does not make a product's AES70
control open (a licensee may restrict or remove it), and outside consumer
products it does not require that the owner can install a changed firmware.
That openness comes only from the conditions of a commercial licence
([COMMERCIAL.md](COMMERCIAL.md)) and of the "compatible" label
([TRADEMARKS.md](TRADEMARKS.md)).

Anyway Route's control is AES70, and the routing page built on it. Its offer
of the source (AGPL section 13) is a notice, and the page's "Source (AGPL)"
link at its foot (in `page/index.html`): `anyway-route run` prints
`source (AGPL-3.0-or-later): <address>` among its start lines, and
`anyway-route --help` ends with it; both come from `SOURCE` in
`tools/anyway-route-cli/src/main.rs`. Someone who changes Anyway Route and lets others
control it over a network points both at the source of the changed version,
and must still offer it prominently to everyone controlling it remotely, for
example in the product's own user interface or a web page it serves. A
source address that the AES70 interface itself reports is a planned
follow-up; the `anyway-control-device` crate Anyway Route is built on has no field for it
yet.

If your product cannot meet these terms, a commercial licence may be
available, under conditions that keep the network open: see
[COMMERCIAL.md](COMMERCIAL.md). The project's names are covered by
[TRADEMARKS.md](TRADEMARKS.md).

Why this licence: Anyway Route exists so that patching audio between devices does not
belong to one company. The AGPL keeps the engine, and every improvement made
to it, open to everyone who receives it or uses it over a network, including
inside products.

The written definition of the behaviour and its conformance test, when they
exist, will be free for anyone to implement.

Contributions are accepted under the [Contributor Licence Agreement](CLA.md)
and the Developer Certificate of Origin; see
[CONTRIBUTING.md](CONTRIBUTING.md).
