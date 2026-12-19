# Anyway Route engine, first build: receive, with patching over AES70 (piece 2a)

Written 2026-12-13. Parent design (approved): [open-patch-engine-design.md](open-patch-engine-design.md); read it first, including its last section (what the review of piece 1 says the engine
must handle). The maintainer chose this size on 2026-12-13: "receive only, patch remembered, and
subscribing over AES70", with sending as the build after it. This build is done and merged;
what it left open is in [../engine-receive-open-items.md](../engine-receive-open-items.md).

## Intent

The first running thing that behaves like a Dante device's receive side, in the open: a
program on a machine that is told over AES70 "take that stream onto these outputs", plays it
on a sound device, remembers it, and gets it back by itself after anything that breaks.
The maintainer's test for it is AES70 Explorer on the bench: connect to the engine, see its outputs,
add a subscription to the AVIO's stream, hear it; quit and restart the engine, pull and
replace the cable, power-cycle the sender, and each time the audio returns with no one
touching anything.

## Goals

- Subscriptions made, changed and removed over AES70 by any AES70 controller, using the
  standard's stream-connection class as written wherever it fits.
- Patching by channel: any channel of a stream to any output of the engine's sound device;
  several streams feeding different outputs at once. (the maintainer: both a per-channel grid and
  whole-stream patching "as an option": the engine works by channel map, so a controller can
  offer either.)
- The patch lives in a readable file the engine keeps current, and is restored at start.
- The resolution rules and failure behaviour of the parent design, for a single path.
- Every state change is a line in an event history that can be read over AES70 and in a file.
- Works over a wire (PTP) and over Wi-Fi (the stream's own clock), chosen as Paradiso does.

## Not in this build

Sending (since added); merging two redundant paths (the stored subscription and the AES70 model
carried two paths from the start; this build ran the first only, and both are now played as one
stream: [aes70.md](../aes70.md), "A second path");
audio without multicast; the engine announcing itself for controllers to find (connect by
address, as AES70 Explorer did with Primo Mobile's virtual amp); installing as a system
service (so "the system restarts a crashed engine" waits; the engine is a program run in a
terminal); authenticated control; our own sound card drivers; any GUI.

## Anti-goals

- Changing AES70's standard classes. The maintainer asked whether, owning Primo Mobile, we should add
  name and identity to AES70 itself: no, the standard is the AES's; we use its own fields
  where they fit, add the rest as a documented extension under the standard's mechanism for
  that, and propose it to the OCA Alliance once it works.
- Running audio that depends on the control connection, discovery or the patch file being
  writable.
- A state the engine shows that it has not observed (never "receiving" on hope).

## Approaches considered (control model)

1. **The standard class, plus a small extension (chosen).** A subscription is a receiving
   endpoint of OcaMediaTransportApplication: the machine's outputs are its ports, the channel
   map says which stream channel feeds which output, the standard commands connect and
   disconnect, the standard state and counters report. What the standard has no place for
   (finer states, event history) is one extension class. Any AES70 controller can then patch
   the engine without knowing Anyway Route.
2. Classes all of our own. Simpler to write; no other controller could use it, and nothing
   to propose to the standard later.
3. No AES70 for patching, a file or HTTP. Decided against in the parent design.

## How a subscription sits in AES70 (from Primo Mobile's generated model; to be checked
against the standard's text and its AES67 adaptation part before class numbers are fixed)

| Ours | AES70 |
|---|---|
| The sound device's outputs | Ports (output direction), named after the device's channels |
| A subscription | An endpoint, direction input (it takes audio from the network) |
| Stream channel to output | The endpoint's channel map (dynamic) |
| The stream it names | Adaptation data: the stream's name, and its last known description |
| The unit's identity | The endpoint's external ID |
| A second path | A second endpoint with the same redundant set ID |
| Subscribe / unsubscribe | AddEndpoint / DeleteEndpoint |
| Enable / disable without forgetting | ApplyEndpointCommand (ConnectAndStart / StopAndDisconnect) |
| Coarse state | OcaMediaStreamEndpointState: NotReady = disabled; Ready = looking (missing); Connected = found, not yet playing (clock settling, or waiting); Running = audio playing; ErrorHalt = needs a person (format mismatch, name conflict) |
| Lost, late, gaps | Endpoint counter sets |
| Finer state, event history | Extension class (below) |

Extension (one agent class, proprietary class ID): per endpoint, the fine state (receiving,
one path down, missing, unit replaced, renamed, conflict, format mismatch, clock holdover,
clock changed), the stream name and identity as text, when it was last heard, the delay it
is playing at; and the event history (newest N events, each a time, an endpoint and a line
of text), with an event raised when a line is added. Class numbers need an organisation ID
registered with the IEEE (unverified: rule and price; a placeholder until the maintainer decides).

## Parts

1. **Patch store.** One text file (TOML), versioned, written whole to a temporary file and
   renamed, with the previous copy kept. Holds: the engine's name, the sound device it
   drives, and the subscriptions (name, identity if known, last description per path,
   channel map, enabled). A file that cannot be read is never overwritten: the engine starts
   with no subscriptions and says so loudly. (Since superseded: a damaged file is now read from
   its previous copy and set aside; see [patch-file.md](../patch-file.md).) Default place per system (macOS Application
   Support, XDG config on Linux, AppData on Windows), or given on the command line.
2. **Resolver.** Pure logic, no I/O, tested by simulation: takes what discovery reports
   (a stream appeared, changed, went) and the passing of time, and says what each
   subscription should do (join this description, leave, fade) and what state it is in.
   Implements the parent design's table. At start it joins each subscription's last known
   description at once, without waiting for discovery, so a restart is heard in about the
   time the clock takes; discovery then confirms or corrects it.
   Identity in this build: no sender yet tells us one that survives readdressing (a
   Paradiso sender's session number is derived from its address; a Dante device gives
   none). So every source is followed by name alone for now; the identity rows of the
   table are built and tested in the resolver with made-up identities, and come alive when
   the sending build gives engines an identity to announce.
   Two announcements with one name from different origins: stay with the one whose
   description matches the stored one; if neither does, silence and "conflict".
3. **Discovery feed.** Paradiso's SAP directory and RAVENNA browser, and its DNS lookup
   when the network has no multicast, as one stream of events. The loop that drives them is
   still in Paradiso's command-line tool (it was not part of piece 1) and moves into the
   library first.
4. **Stream runner.** One Paradiso ReceiveSession per running subscription; one PTP service
   per PTP domain in use, shared, started when the first stream needs it. It watches each
   session's health and restarts it (with a fade) when: no packets for a while and
   discovery says the description changed; the interface went and came back; a PTP lock
   arrived for a stream that started on its own clock, or was lost for good. Paradiso's
   sessions get what the piece 1 review found missing for this: a way to see that the
   receive thread died or its socket is failing, no panic on a poisoned lock, and timing
   reasons that are not the tool's words.
5. **Output.** One sound device, opened once, fed by every running subscription through its
   channel map; an output with no subscription plays silence; a subscription starting or
   stopping fades (never a click, never noise). anyway-stream-audio today plays one stream to
   one device in channel order, so it gains an output that mixes several feeds by channel
   map in one callback. One subscription per output: patching a second stream channel to
   an output replaces the first.
6. **AES70 face.** Primo Mobile's device core over TCP (anyway-control-device 0.1.0-alpha.2, its
   tokio adapter): device manager with the engine's name, the stream-connection object,
   the extension object. Every change made over AES70 is written to the patch store before
   it is answered. Subscriptions over AES70 raise the standard change events.
   Listens on the interface the engine uses, on a fixed port given on the command line
   (default 65000, as the virtual amp); no login: anyone on that network can patch, as with
   Dante Controller. Said plainly in the documentation; authenticated control is later.
7. **Event history.** Newest 1000 events in memory for AES70, and appended to a log file
   beside the patch.
8. **The program.** `anyway-route run` with the interface, the sound device and the patch file as
   options; prints each state change as it happens. Ctrl-C fades out and leaves.

## Where the code goes

- Paradiso (its own pull requests, before the engine): the discovery loop into the library;
  the multi-feed output in anyway-stream-audio; session health. Each keeps the command-line tool
  working as before.
- Primo Mobile: nothing required. A ready-made stream-connection object that any device
  author could reuse is wanted there eventually (the maintainer agreed in outline); this build
  writes it inside Anyway Route and it moves when it has proved itself.
- Anyway Route (new repository): everything else, as a library (store, resolver, runner, AES70
  face) and the program. Depends on Paradiso from GitHub until Paradiso's next alpha, and
  on Primo Mobile from crates.io.

## How it is proved

- Resolver: simulation tests for every row of the resolution and failure tables that one
  path can show, with times (how long until "missing", that a restart joins at once).
- Store: round trip; a damaged file is not overwritten; an interrupted write leaves the old
  file whole.
- AES70 face: tests through Primo Mobile's test peer: add, map, command, delete, read state
  and counters, events raised, and each change found in the file afterwards.
- Whole engine without hardware: a Paradiso SendSession sends a tone on the machine, the
  engine is patched over AES70, and the output (a test output in place of a sound device)
  carries the tone on the mapped channel and silence elsewhere; the sender stops and starts;
  the engine is stopped and started.
- On the bench with the maintainer, the test in "Intent", over the wire and over Wi-Fi, with AES70
  Explorer. Results into hardware-test-results.md.

## Left to the builder

The patch file's exact fields; fade lengths and how long without packets is "missing"
(seconds, not minutes; state the values chosen); the layout of the extension class and its
adaptation-data format, after reading the standard's AES67 adaptation part (use its format
if it can carry a stream name and description; otherwise a documented one of our own);
crate layout; what the program prints.

## Calls made after the builder check (2026-12-13), for the maintainer to check

- **Making a subscription in the bench test.** AES70 Explorer has only been tried on gain,
  mute and meters; adding an endpoint means composing a structure with two raw blobs, which
  it may not be able to do. So the test uses Explorer for what it can do (see the ports,
  the endpoints, their states, send the connect and disconnect commands) and a short script
  with AES70py (already used for Primo Mobile's interop checks) to add, map and delete. The
  patch file can also be edited by hand; it is read at start only.
- **Without the standard's text** (Primo Mobile's notes say it is not bought), the build
  goes from Primo Mobile's generated model with a documented adaptation-data format of our
  own, marked provisional, and is rechecked when the text is in hand.
- **Clock at start: what worked last time.** Each subscription remembers whether it was
  last timed by PTP. If it was, a restart waits up to 5 s for a lock before playing; if
  none comes it starts on the stream's own clock and switches, with a fade, when the lock
  arrives. If it was last on the stream's clock it plays at once.
- **The name** is the stream's session name (the SDP s= line), matched exactly. One stream
  seen through SAP and through RAVENNA is one source when the address and port it is sent
  to agree. "Matches the stored description" means the same destination address and port.
- **macOS and Linux** in this build. Windows waits: there two streams on one port would
  cross until Paradiso's sockets are changed.
- **The sound device missing or changed at start:** the engine runs, keeps the patch,
  shows "no output device" on every subscription and retries. Ports are the outputs listed
  in the patch file when the device was first chosen, so channel maps stay valid. The
  engine runs at 48 kHz; a device at another rate is resampled, as Paradiso does today.
- **Before the repository exists,** work is in a local folder with path dependencies on
  Paradiso branches; Paradiso's pull requests are opened and merged only when the maintainer says.

## Open, for the maintainer

- Creating the repository: its name (anyway-route) and whether it is public from the first push.
- The IEEE organisation ID for the extension class (placeholder until decided).


## Carried from the groundwork review (2026-12-13)

The groundwork branch (Paradiso, engine-groundwork) was built and reviewed. What it gives the engine: anyway_stream::browse (Browser, StreamEvent with Found and Lost { name, from, via }, SAP sessions now expire), session Health and last_packet_ns, Sent.failed, Why; anyway_stream_audio::mixer (FeedConfig with a map indexed by output channel, FeedId, Mixer) and Output (open, channels, rate, add, remove, failed).

Things the engine plan must take up, from that review:

- A new feed takes an output only when its first audio plays; until then the earlier feed keeps it. The engine must not show a new subscription as holding an output until it has seen audio.
- An output taken by a later feed stays off for the earlier feed after the later one is removed: the engine re-adds the earlier feed if it wants the output back.
- A feed whose every output has been taken runs for ever unheard: the engine removes it.
- Output has no public way to collect retired feeds (they wait for the next add or remove): add collect().
- Output::add errors are strings: make an enum (map refused, full, busy) before the engine matches on them.
- Sent.failed, Health::Failing and panic-to-Stopped have no tests: the engine piece must cover them.
- No test holds "render allocates nothing": add a counting-allocator test before the engine leans on it.
- PtpService::status() unwraps a poisoned lock; the engine will call it.
- RAVENNA sessions are keyed by name alone, so two devices listing one name overwrite each other in the Browser.
- Browser::poll returns at once on a persistent SAP socket error, so a caller looping on it can spin.
- The link offset is learned per feed, so two streams on one device can play a block's jitter apart; consider one learned card delay per Output.
- A stream that stops and starts again under a feed that stays gets only Playout's 1 ms edge fade; a feed added to a stream already flowing is muted for about the link offset before it fades in.
- Declare rust-version (1.88 at least) before the next crates.io release.
