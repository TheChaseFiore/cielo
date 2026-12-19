# Anyway Route over AES70

Anyway Route is patched over AES70 (OCA): a controller connects to the engine, sees its outputs and
inputs, adds, changes and removes the streams it receives, and makes, changes and removes the
streams it sends. Every change is saved in the patch file
(see [patch-file.md](patch-file.md)) before the controller is answered, so the engine gets the
same patch back after a restart without being told again.

## Connecting

The engine serves OCP.1 over TCP, on port **65000** unless it is started with another, on the
`--interface` address.

Unless started with `--no-web`, it also serves a web listener on that address, on port 8080 or
the port `--web <port>` gives (anyway-control-net's, feature `web`): the routing page's files
(the page built into the program, or with `--page <dir>` a folder's) and, at `/`, AES70 over
WebSocket (OCP.1 in binary
messages, subprotocol `AES70-OCP.1`), as one more session of the same device. A page reaches
this engine at `ws://` + `location.host` + `/`, and any other engine at the WebSocket URL
GetEngines gives (below). Who may connect:

- peers on loopback and on the subnet of the `--interface` address only (anyway-control-net's
  `PeerFilter::LocalSubnets`), on both ports;
- every request's `Host` must be a private, link-local or loopback address, a `.local` name or
  `localhost` (anyway-control-net's rule, against DNS rebinding);
- the WebSocket is opened only by pages served by engines (anyway-control-net's
  `OriginPolicy::Listed`, on an `OriginList` of at most 256): the engine's own page (its origin
  is the request's `Host`), and the pages of the engines it finds by DNS-SD. The list is built
  again, in one `set_lossy`, each time the engines found, the port the listener is bound to
  or the holding of `anyway.local` change: first this engine's own page by address and by the
  computer's `.local` name, on the port bound; `http://anyway.local:8080` while that name is
  held by this engine or by an engine found that announces itself its holder (below), and not
  otherwise; then for each engine found, at each of its `_ocaws._tcp` ways,
  `http://<address>:<port>`, `http://<its SRV host>:<port>`, and
  `http://<computer>.local:<port>` when that host is anyway-dns's `<computer>-mdns.local`
  (the name the engine prints for its page; inferred, not announced). Only an address or host
  that passes the Host rule above, loopback aside, is listed (private or link-local, a `.local`
  name): one off the local network, or loopback or `localhost` (the browser's own computer,
  which no announcer serves), is left out and said once in the history.
  A name that is not ASCII is left out and said (no IDNA conversion yet); so is an origin left
  out because the list is full. An engine that goes
  is taken off the list: its page is refused from the next upgrade on (a session already open
  stays open until it ends). Each origin given to `--allow-page <origin>` (repeatable; a
  well-formed `http://host[:port]`, nothing else checked, since the operator chose it) is
  listed too, after this engine's own, and stays whatever DNS-SD finds: for a page DNS-SD does
  not find, such as another engine's on loopback or with `--no-announce`. Each is said at
  start, in the history (`web: also letting in pages from <origin> (--allow-page)`), with a
  warning when its host is not of the local network by the Host rule above. A router's or a NAS's
  page, or any page no engine announced and no `--allow-page` names, is refused (403). A
  program (no `Origin`) is let in, as over TCP;
- **how far that holds:** DNS-SD is not authenticated. Any host on the local network can
  announce itself as an engine, and its page's origin is then let in. What the list keeps out
  is a page that no one announced (a web site's, a router's, a printer's) opened in a browser on
  the network; it does not keep out a host of the local network, which can connect without a
  browser at all. The same holds for `anyway.local` (below). With `--no-announce` nothing is
  found and the engine does not stand, so only this engine's own page, or an `--allow-page`
  origin, is let in; `?engine=` in the page's address reaches only engines that found the
  serving engine by DNS-SD, or that name its page with `--allow-page`.

The engine announces itself by DNS-SD (multicast DNS), with anyway-control-discovery: OCP.1 over
TCP as `_oca._tcp` and, unless `--no-web`, the WebSocket as `_ocaws._tcp` (path `/`), under its device
name, followed when the name changes. It also browses for the other AES70 devices on the network
(GetEngines, below). `--no-announce` turns both off.

### anyway.local

So that `http://anyway.local:8080/` always reaches some engine's page, one engine on the
network also answers to the name `anyway.local`. By this rule, which is **provisional**:

- An engine **stands** when it announces itself by DNS-SD and serves its page on port 8080 of
  one address (not `--interface 0.0.0.0`, not `--no-web`, not another `--web` port). It then
  announces an `_http._tcp` service under its DNS-SD instance name (the device name, clipped
  to 63 bytes as for `_oca._tcp`; the model's name when it is empty), port 8080, with the TXT
  keys `path=/` and `anyway-route=1`, and browses `_http._tcp` for the others. A name the
  responder refuses is said once in the history, and tried again every 60 s while the name
  is the same (even a name refused as bad: "already registered" may be an old registration
  of it not yet withdrawn). An engine that announces itself but serves its page otherwise does not stand; it only watches
  for a holder, for its list of the pages let in.
- The engine whose instance name is **lowest** (ASCII case aside) **claims** the name once it
  has been lowest, with the same candidates, for 3 s, and only while no engine announces that it
  holds it.
- The holder answers `anyway.local` with the address it serves on (an A record, from a
  multicast DNS responder of its own on that interface; IPv4 only, no AAAA, as anyway-dns
  0.1.0-beta.2), and announces, under that host name, the `_http._tcp` service "Anyway Route" on
  port 8080 with `path=/`, `anyway-route=holder` and `by=<its candidate name>`.
- The name is probed before it is answered, simultaneous probes are settled by the tiebreak,
  and it is announced (RFC 6762 §8). A probe that meets another holder's answer is a conflict
  (RFC 6762 §9): the engine gives the claim up, says so, and notes the holders announced then
  or in the 5 s before (one whose goodbye came just before the loss counts).
  It tries again (after the 3 s and its probes, as above) as soon as those holders have all
  gone (two halves of a network that each elected a holder and rejoined), or when a candidate
  it knew has gone, or else after 5 minutes. Of two holders that come to hear each other, the one
  whose candidate name is higher gives the name up.
- A holder keeps the name while it stands, even when a lower engine comes. When it stops it
  says goodbye (RFC 6762 §10.1) for the name and its services; the next lowest claims 3 s later
  and after its probes. One that vanishes is found gone when its records expire (120 s).
- The history says `answers as anyway.local too: http://anyway.local:8080/ (...)` when the name
  is won, and when it is lost or given up.

Every Host check and origin rule above already takes `anyway.local:8080`: it is a `.local`
name. The page's own origin under that name is the same host as its WebSocket
(`ws://anyway.local:8080/`), and other engines, reached by address, let it in because
`http://anyway.local:8080` is on their list while an engine holds the name (above).

**Who else can take the name.** Multicast DNS and DNS-SD are not authenticated, so any host on
the network can take or block `anyway.local`. A host that answers `anyway.local` itself (a
computer named `anyway`, say) defeats every engine's probe, so no engine claims the name, and
`http://anyway.local:8080/` reaches that host. A host that announces an `_http._tcp` service
with `anyway-route=holder` stops every engine from claiming; and with `by=` naming a candidate
found, engines also list `http://anyway.local:8080` as an engine's page, so a page served there
by that host may open them. This is the same trust as the rest of the list: a host that
announces itself as an engine is taken as one.

**There is no login.** Anyone who can reach that port on the network can see and change the
patch, as with Dante Controller. Keep the engine on a network you trust. Authenticated control
is planned for later. Announcements and audio are not checked either: anyone on the network can
announce a stream and send one (see the README).

## The objects

| Object | Role | Class | What it holds |
|---|---|---|---|
| 1 | DeviceManager | OcaDeviceManager | The engine's name (the patch's `name`), model "Anyway Route engine", manufacturer "Anyway Audio", version; the operational state (below) |
| 4 | SubscriptionManager | OcaSubscriptionManager | Subscriptions to change notifications |
| 100 | (empty) | OcaBlock | The two objects below |
| 4096 | Streams | OcaMediaTransportApplication | The subscriptions, as input endpoints; the sends, as output endpoints; the outputs and inputs, as ports |
| 4097 | Anyway Route | AnywayRouteSubscriptions (an extension, below) | Fine states of subscriptions and sends, device states, the re-pick of a send's address, receive counts and the event history |

The object numbers of the last two are those a new engine gives them; a controller should find
them by role in the root block (object 100, whose own role is empty: anyway-control-device 0.1.0-alpha.6 leaves it so).

**The device name is the patch's `name`, and SetDeviceName saves it.** A name set over AES70 is
written to the patch file before it is answered, with a line in the history; subscribed
controllers are told of the change. It is refused, and nothing changes, when it is empty or only
spaces or holds a control character (**ParameterError**), when it is longer than 255 bytes
(**ParameterOutOfRange**), or when the patch file cannot be written (**DeviceError**). The other
Sets on object 1 (role, user inventory code, message and the rest) answer **NotImplemented**.
A patch name longer than 255 bytes (255 characters outside ASCII can be) reads cut, at a
character boundary, over AES70; the patch file keeps it whole. A send's name does not follow the
device name: renaming the engine leaves every send as it was.

**The operational state (property 3.17, GetOperationalState) follows the device states** (see
"Anyway Route: the extension"): with none, NormalOperation and no details; with any, Fault, its details
the device state codes as big-endian 16-bit numbers, in code order (needs a wired network and no
input device together: `00 01 00 02`). A device state exists only while a send is enabled, so the
engine reads Fault exactly while some send is enabled and cannot be sent for a device-wide reason
(no wired network, no input device). It may be receiving normally all that time: Fault says
nothing about subscriptions. Subscribed controllers are told when it changes. A
controller that knows the extension reads the same states, with text, there.

## Streams: the standard class

A **subscription** (one stream the engine receives) is an **input endpoint**; a **send** (one
stream the engine sends, see "Sends", below) is an **output endpoint**. The sound device's
outputs are **output ports**, and the input device's inputs are **input ports**. The channel map of an endpoint says which stream channel goes to
which output: one stream channel may feed several outputs, and an output takes one channel. An
output belongs to one subscription at a time: mapping it in one takes it away from the one that
had it.

**Channel numbers and output numbers start at 1.**

| Method | What it does |
|---|---|
| GetPorts, GetPortName | One port per output: direction Output, index = the output's number, name = the output's name; then one per input of the input device: direction Input, index = the input's number, name = the input's name. |
| GetMaxEndpointCounts | 16 output endpoints (sends), 32 input endpoints (subscriptions), in the model's order: MaxOutputCount, then MaxInputCount. |
| GetMaxPortsPerChannel | 1. |
| GetMaxChannelsPerEndpoint | 64, what a subscription takes: one number for both directions. A send takes at most 8 channels; a ninth channel in a send's map is refused with ParameterOutOfRange. |
| GetEndpoints, GetEndpoint | One endpoint per stored path, then one per send (below). ID = the subscription's ID (or its second path's); external ID = the sender's identity as UTF-8 text, or empty; direction Input; user label; channel map (dynamic); adaptation data (below); redundant set ID; the stream mode holds the sample rate and channel count of the last known description, when there is one. Other fields are empty or zero. |
| AddEndpoint | Adds a subscription and answers it as stored, with its new ID; an endpoint with direction Output adds a send (below). The adaptation data must name a stream (else ParameterError); a description in it must carry at most 64 channels (else ParameterOutOfRange: such a stream is never received); every port in the map must exist and every channel be 1 to 64 (else ParameterOutOfRange); the text must fit the limits below. An initial status of NotReady stores it disabled; any other, enabled. A non-zero redundant set ID that a subscription with one path already has adds that subscription's second path instead. |
| DeleteEndpoint | Removes the subscription or the send, or, given a second path's ID, only that path. |
| ApplyEndpointCommand | ConnectAndStart, Connect, Start, SetReady: enable. StopAndDisconnect, Disconnect, Stop: disable (the subscription or send is kept). None: nothing. |
| SetEndpointUserLabel | Changes the label; a send's label is its name, so this renames it. |
| SetEndpointChannelMap | Replaces the map (a send's pick of inputs), with the same checks as AddEndpoint. |
| SetEndpointAdaptationData | Points the subscription at another stream (first path's ID only), with the same 64-channel check on a description as AddEndpoint. An `identity:` line in it is ignored: the identity stored is the one the engine learns from the stream. The same name with no description keeps the description stored. On a send: ParameterError. |
| GetEndpointStatuses, GetEndpointStatus | The state (below). |
| GetEndpointCounterSets, GetEndpointCounterSet, GetEndpointCounter | Four counters per endpoint: 1 "Lost packets", 2 "Late packets", 3 "Gaps played", 4 "Resyncs". They are the current session's and feed's, and count from zero again when the engine joins the stream again; the extension's GetCounters (below) keeps counts across that. A send's: 1 "Sent packets", 2 "Failed packets", 3 "Resyncs", 4 "Source gaps". |
| ResetEndpointCounterSet | Counts the endpoint's counters from zero again (the engine is not restarted; the reset is not saved). A send's counters start from zero at each open: a reopen after a reset drops the reset, and they read as counted. A counter falls only at a reset or a reopen. |
| GetLabel, GetOwner, GetPath | "Streams"; the root block (100); the path ["Streams"]. |

Every other method answers NotImplemented. A controller that subscribes to the object's
PropertyChanged event is told when the endpoints (property 3.10) or their statuses (3.11)
change, whoever changed them.

A refused change leaves the patch as it was:

| Answer | Why |
|---|---|
| ParameterOutOfRange | No such endpoint, port or channel; an output named twice in one map; a send's map that does not carry channels 1 to n once each, carries more than 8, or names a port that is not an input; an output endpoint with a non-zero redundant set ID (a send has no second path); text past its limit; a description of more than 64 channels; a third endpoint in a redundant set. |
| ParameterError | The adaptation data does not name a stream; the external ID is not UTF-8 text; a name, label or identity holds a control character (a newline, a tab); a second path names another stream than its set's; a send with an empty label, or a label another send has; adaptation data set on a send. |
| BufferOverflow | Already 32 subscriptions, or already 16 sends. |
| DeviceError | The patch file could not be saved (a full disk, a folder removed). Nothing changed, and the audio carries on. |
| Locked | The engine is pinned (`anyway-route run --pinned`): its patch file decides, and every change is refused. |

### A second path

Two endpoints with the same non-zero redundant set ID are the two paths of one subscription: one
stream sent twice (SMPTE ST 2022-7), each path to its own address. The second endpoint must name
the same stream as the first (else ParameterError); its description is stored, and its own
channel map, label and initial status are ignored: the subscription's stand. A third endpoint in
a set whose two paths are taken is refused (ParameterOutOfRange). Nothing is stored when it is
refused.

The engine receives both paths and plays them as one stream (Anyway Stream's
`ReceiveSession::start_redundant`, receiver class A: the paths may differ in delay by up to
10 ms): whichever copy of a packet comes first is played, so one path failing is not heard and
loses nothing. The first path is the stream the subscription finds by name, as with one path.
The second is, when the announcement the first path follows describes the stream twice (one
description with `a=group:DUP`, as ST 2110-10 and RFC 7104 have it), that description's second
section: a sender that moves its second path, or redescribes both, is followed, and the second
path's description is stored once it brings the stream. Such an announcement overrides a second
path a controller stored: its section is joined, and once it brings the stream it replaces the
controller's description of the second path in the patch file. A new version of the announcement
that changes neither path's address, format, media clock offset nor source (a new grandmaster,
say) is taken without joining again. Otherwise it is the stored second
endpoint's address (group, port, source) with the rest (format, media clock offset, clock) taken
from the first path's description as it is now, so that a sender that restarts with a new
offset or payload type is joined on both again; a renamed stream keeps its second path. A
second path whose sender moves it to another group without announcing both sections is not
followed: it reads "path 2 down" until a controller changes it. Both come in on the engine's
interface, or the second on `--second-interface` when the engine was started with it. The
player's delay on two paths is fixed at the start, to cover the slower path (20 ms on top of the
sound card's), and is not raised by late audio.

The second path is not played, and the extension's flag 32 ("second path not played") says so
with a history line giving the reason, when its stored description cannot be read, or when
Anyway Stream refuses the two as one stream (they differ in format, or share an address and
port, or an interface cannot be used: a second network whose interface has no address yet, say).
The session then runs on the first path alone, or on the second alone when the first's interface
cannot be used, and both are tried again after 5 s, then after twice the wait each time, at most
every 60 s; when both are taken the session on one is replaced by the session on both (a fade)
and the flag goes down ("second path played"). Adding, changing or removing a second path while
the subscription is joined joins it again (a fade).

While both are played, a path that has brought nothing for 1 s while the other brings the stream
is said to be down (history "path 1 down" or "path 2 down", with ": what it brings disagrees with
path N" when it brings packets the merge leaves out, another stream or copies whose bytes
differ; flag 128 or 256), and back as soon as it brings the stream again. When neither brings it
the subscription is missing, as with one path. Each path's endpoint reads as the subscription's
while that path brings the stream, and Ready while it is down and the subscription receives on
the other; the second path's endpoint reads NotReady while it is not played. The counters of
the subscription are those of the stream played: a packet one path lost and the other brought
is not lost.

### Limits

A stream name, a label and an identity hold at most 255 characters and no control characters;
a stored description holds at most 4096 bytes. Longer text is refused with ParameterOutOfRange,
text with a control character with ParameterError, and nothing is stored. With 32 subscriptions
of two paths each at these limits, GetEndpoints answers about 550 KB.

### The state

| What the engine sees | Endpoint state | Error code |
|---|---|---|
| Disabled | NotReady | 0 |
| No outputs in its map | NotReady | 0 |
| Looking for the stream (missing) | Ready | 0 |
| No sound device | Ready | 0 |
| Found, not playing yet | Connected | 0 |
| Playing | Running | 0 |
| Two sources on the network carry its name | ErrorHalt | 1 |
| A format the engine cannot play | ErrorHalt | 2 |

A stream the receive library will not take because it is over one of its limits (a sample rate
above 384 kHz, or a receive buffer that would pass 64 MiB) is not a stream found: it is not
received, a subscription waiting for it stays "missing" (Ready, error code 0), and no count changes.
It is said in the history, once for the engine (endpoint 0) and once for each subscription of
that exact name (`not received: ` and the library's own account, which names the stream, its
port and the limit). A later description of the stream within the limits is found as any other.

### Sends

A send is an output endpoint, and the engine makes the rest of it: AddEndpoint with direction
Output adds one and answers it as stored, with its new ID (IDs are shared with subscriptions, and
never reused).

- **Its name is its user label.** The label given to AddEndpoint names it (empty: ParameterError;
  one another send has: ParameterError; the limits below), and SetEndpointUserLabel renames it;
  nothing else does.
- **Its map is its pick of inputs:** stream channel k carries the input port in the map's entry
  for channel k. The map must carry channels 1 to n, each once, n from 1 to 8, each to an input
  port (else ParameterOutOfRange); the entries may come in any order, and an input may be carried
  on more than one channel. SetEndpointChannelMap changes the pick, with the same checks.
- **Its address is the engine's.** The engine picks a group from 239.69.0.1 to 239.69.255.254
  that no send has and no stream it has seen announced uses, port 5004, once; it never changes by
  itself. When another origin announces a stream at that address the send stops and reads
  conflict; a person then gives it another with the extension's RepickSendGroup (below). The
  external ID, the adaptation data and the stream mode given to AddEndpoint are not used (nor is a
  subscription's stream mode: it comes from its description), and SetEndpointAdaptationData on a
  send is ParameterError. A non-zero redundant set ID is ParameterOutOfRange: a send has no second
  path.
- An initial status of NotReady stores it disabled; any other, enabled. ApplyEndpointCommand
  enables and disables it as it does a subscription.

As read, a send's endpoint has: ID; external ID = its uid (32 hexadecimal digits) as UTF-8 text;
direction Output; user label = its name; the channel map (dynamic) of input ports; stream mode
RTP, its encoding, rate and packet time as stored (L24, 48000, 0.001 s), and its channel count;
cast mode Multicast; adaptation data (below); redundant set ID 0. Other fields are empty or zero.

The state of a send:

| What the engine sees | Endpoint state | Error code |
|---|---|---|
| Disabled | NotReady | 0 |
| Opening, no packet out yet | Connected | 0 |
| Sending | Running | 0 |
| A stored format the engine cannot send | ErrorHalt | 3 |
| Another origin announces its address | ErrorHalt | 4 |
| Another origin announces a stream of its name, on a host asked for strict names (the sound card; never Anyway Route's engine) | ErrorHalt | 5 |
| Anything else (no network, needs a wired network, no clock, no input device, an input picked beyond the device's, failed and retrying) | Ready | 0 |

The extension tells these apart (see "A send's state").

**What the engine does with a send.** An enabled send is opened at once at start (the engine does
not wait to hear the network first), with its stored session id, group and port, and announced
over SAP. Each channel carries the input its map names, in the map's order. It is timed by PTP
(domain 0, or the one the engine was started with, `--domain`) on a wired link; on Wi-Fi, or a link whose kind the system does not say, it is not sent
(needs a wired network) unless the engine was started to allow that, and then it is sent on the
engine's own clock and flagged high latency. A PTP lock lost for less than 3 s changes nothing (the
send goes on, on the last clock it had); an open asked for in that time (by a rename, a new
pick or a re-pick, say) is held back until the lock returns, since Paradiso refuses an open
without one, and is let go if the 3 s end first. Lost for longer, the send stops (no PTP clock)
and is withdrawn, and it is opened again when the lock returns. It is opened again by itself when a wired link
returns, when the input device comes back, and every 5 s while it has failed. A rename, a new
pick of inputs or a new clock opens it again on the same session and group, without withdrawing
it first; disabling it, deleting it, a new address and anything else that stops it withdraws its
announcement at once, and so does stopping the engine. After a restart it is the same session at
the same address to receivers (a new machine address makes it a new session to them, as SAP
knows a session by its origin). Another origin's announcement is a clash
when any of its streams is at a send's group and port, not only its first.

**The PTP clock the sends are timed by.** In short: when sending and alone on a wired link,
Anyway Route serves a PTP clock at the lowest priority in the chosen domain and yields to any other
clock; `--no-serve` turns that off. In full: while the engine has an enabled send timed by PTP,
its clock of the send domain (`--domain`, 0 by default) follows the best master it hears and, when it hears
none, serves the domain itself as a clock of last resort: priority1 and priority2 255, so that
any other master on the network outranks it, and only on a link the system says is wired
(never on Wi-Fi, nor on a link whose kind the system does not say; there it only follows).
While it serves, each send it times is flagged 8 ("the engine serves as the PTP master"); when
another master appears the clock follows it and the flag goes. The engine serves nothing when
it only receives (no send enabled; a stream it receives is timed by a clock that follows
only; a stream that names traceable time and no domain is timed in the engine's domain), nor when it was started with `--no-serve` (every clock follows only; sends wait for
another clock), nor with `--send-own-clock`, which times the sends by the engine's
own clock and runs no PTP clock for them. A send enabled while a stream of the same domain is
received keeps the clock the receive started, which only follows, until no join of that
domain is held (the stream is left, or the engine restarts); disabling the last send stops a
clock started to serve once nothing else uses it. Serving has been tested only against a
simulated clock (the engine's tests; what Anyway Route asks of Paradiso is its `serve_if_alone`, whose
clock of last resort has priorities 255), not on a network: opening the PTP ports (319 and 320)
needs the privilege to bind ports below 1024.

Two known limits. An input device that stops delivering audio without reporting a failure is
not seen as lost: the send goes on sending silence, shown as Sending, with its source gaps
rising (a gap is counted for each packet the capture had too little audio for). And a rename
made twice within one second can announce the second name with the same SDP version as the
first (Paradiso numbers a session's versions by the second), so a receiver may keep the first
name until the next change; that is Paradiso's to fix.

## Adaptation data

The stream an endpoint receives is named in its adaptation data, as UTF-8 text:

- line 1: `anyway-route-stream 1`
- line 2: `name: ` and the stream's session name (the SDP `s=` line), matched exactly
- optionally: `identity: ` and the sender's identity
- optionally: a blank line, then the stream's SDP description, as it is

Lines end in LF (CRLF is accepted). Line 1 `cielo-stream 1`, the name this format had before
Anyway Route, is read as well; it is never written. For example:

```
anyway-route-stream 1
name: Example Stage
identity: example-unit-1

v=0
o=- 1 1 IN IP4 192.0.2.10
s=Example Stage
c=IN IP4 239.69.10.20/32
t=0 0
m=audio 5004 RTP/AVP 97
a=rtpmap:97 L24/48000/2
```

With the description the engine can start the stream at once, before it is announced on the
network; without it, the engine waits until it sees the stream announced. The engine updates the
description it keeps as it hears the stream.

A send's adaptation data says what it sends, and is only read:

- line 1: `anyway-route-send 1`
- `name: ` and its session name
- `identity: ` and its uid
- `group: ` and its address, `a.b.c.d:port`
- while it is open: a blank line, then the description it announces

A send's line 1 `cielo-send 1` (the old name) is read too, and never written.

```
anyway-route-send 1
name: Example Send
identity: 0123456789abcdef0123456789abcdef
group: 239.69.12.34:5004
```

Anyway Route's engine does not read the adaptation data given with a new output endpoint: it picks the
address itself. A host that lets a controller name the address (the sound card's service, see
"Hosts of this face") reads it in the same format, each line after the name optional and given
once, in any order: `group: ` an IPv4 multicast address, alone or as `a.b.c.d:port`; `port: ` a
UDP port (equal to the group's, if both give one); `session: ` an SDP session id, 1 to
4294967295; `identity: ` (not used); a blank line ends it, and what follows is not used. So what
GetEndpoint answers can be given back as it is. Numbers are plain decimal digits, with no sign
and no leading zero. The `name: ` line is not used: the label names the send (a host that did
use it would check it against its own limits). Text not in this form is ParameterError.
ParameterOutOfRange: a group that is not multicast, or one Paradiso 0.1.0-beta.2 will not send
to or its card bridge keeps: the control blocks 224.0.0.0/24 and 224.0.1.0/24 (PTP's groups are
in the second), and SAP's 239.255.255.255 and 224.2.127.254; a port 0, 319 or 320 (PTP) or 9875
(SAP); session 0. Paradiso's checks are not public, so Anyway Route mirrors them. Nothing is stored
when it is refused.

### Hosts of this face

The face (the transport object, the extension and the device name) is one set of rules for
every program that serves it. Anyway Route's engine is one host; the Paradiso sound card's service is
to be another (owner ruling: the card's output-endpoint rules are Anyway Route's sending rules). In
the code a host is `anyway_route_core::control::Host`, and the rules a controller sees live in the
face, not in the host. What a host may differ in: whether it reads a send's address from the
adaptation data (above), and who may edit (`anyway_route_core::control::Access`). Every call that
changes what a controller sees asks it first, with the request's session, before its input is
checked: on the transport object AddEndpoint, DeleteEndpoint, ApplyEndpointCommand,
SetEndpointUserLabel, SetEndpointChannelMap, SetEndpointAdaptationData and
ResetEndpointCounterSet; on the extension RepickSendGroup; on the device manager every setter.
Locks are run by the AES70 library before any object is called, so an `Access` that does not
allow locks has every object of the face built not lockable, and no session can lock another
out. Anyway Route's engine lets every session edit and lock, as before. The sound card's
name rule adds flag 16 and fine state 11 (error code 5) to a send's states; Anyway Route's engine never
sets them.

## Anyway Route: the extension

What the standard class has no place for is in one extension class, **AnywayRouteSubscriptions**
(class version 4: version 1 held only GetStates, GetHistory, States and HistoryAdded, whose IDs are unchanged; the members for sends, device states and counters, marked version 2 below, came after it, and no release was tagged with a version 1 that had GetCounters; the members for what the engine sees on the network, marked version 3, came after version 2; the members for health, alerts and the event log, marked version 4, came after version 3), derived
from OcaAgent (it also answers GetLabel "Anyway Route", GetOwner and GetPath). Its class ID is
OcaAgent's, `1.2`, followed by the proprietary fields `65535`, the organisation ID in two
fields, and `1` (see "Provisional", below). Values are in OCP.1's encoding: big-endian
integers, a string as a 16-bit length and its UTF-8 bytes (the length counts characters, not
bytes), a boolean as one byte (0 or 1), a list as a 16-bit count and its items. Its SetLabel answers NotImplemented: the label is
its role, "Anyway Route".

Every number in use, with the class version and the pull request that took it, is in the
register [aes70-numbers.md](aes70-numbers.md); a new member takes its number there first.

| ID | Member | Carries |
|---|---|---|
| Method 3.1 | GetStates() | A list of states |
| Method 3.2 | GetHistory(count: u16) or GetHistory(count: u16, before: u64) | A list of up to count history lines, newest first; with before, only lines whose sequence number is below it. At most 256 KiB of lines per answer (the newest that fit): to read further back, call again with before = the oldest sequence number answered. |
| Method 3.3 | GetSendStates() | A list of send states |
| Method 3.4 | GetDeviceStates() | A list of device states; empty when all is well |
| Method 3.5 | RepickSendGroup(endpoint: u32) | Gives the send a new group, picked as at creation (no send has it, no stream seen announced uses it; the port stays), saved before it answers; answers the new address, `a.b.c.d:port`. ParameterOutOfRange if the endpoint is not a send, DeviceError if the patch file cannot be written (nothing changes). The send states are raised in the call; the endpoints just after it is answered (an object raises only its own events, so the engine's announcer raises them, woken by the call). |
| Method 3.6 | GetCounters() | A list of receive counts, one per subscription, in the order of GetStates |
| Property 3.1 | States | Raised as PropertyChanged, with the GetStates list, when a state changes |
| Property 3.2 | SendStates | Raised as PropertyChanged, with the GetSendStates list, when a send's state, flags, name or address changes |
| Property 3.3 | DeviceStates | Raised as PropertyChanged, with the GetDeviceStates list, when it changes |
| Property 3.4 | Counters | Read with GetCounters. Read-only, and never raised as PropertyChanged: it changes with every packet, so a controller reads it when it wants it |
| Method 3.7 | GetStreamsSeen() | A list of streams seen: every stream the engine sees announced on the network, its own sends' included (class version 3) |
| Method 3.8 | GetEngines() | A list of engines found: the other AES70 devices the engine finds by DNS-SD (class version 3) |
| Method 3.9 | GetWebURL() | The address of the engine's own page, `http://a.b.c.d:port/`; empty when it serves none (class version 3) |
| Property 3.5 | StreamsSeen | Raised as PropertyChanged, with the GetStreamsSeen list, when it changes (class version 3) |
| Property 3.6 | Engines | Raised as PropertyChanged, with the GetEngines list, when it changes (class version 3) |
| Property 3.7 | WebURL | Read with GetWebURL. Read-only, and never raised: it is set each time the AES70 server starts, and stays the same while the server runs (class version 3) |
| Method 3.10 | GetClock() | The engine's PTP clock in its domain (`--domain`): one clock state (class version 3) |
| Property 3.8 | Clock | Read with GetClock. Read-only; raised as PropertyChanged, with the GetClock value, when anything in it changes but the offset's and the jitter's values (they move with every measurement: a controller reads them when it wants them; a change in whether each is known is raised) (class version 3) |
| Method 3.11 | GetAlerts() | A list of alerts: those raised now, oldest first (class version 4; see "Health and alerts", below) |
| Property 3.9 | Alerts | Raised as PropertyChanged, with the GetAlerts list, when an alert is raised or cleared (class version 4) |
| Method 3.12 | GetHealth() | The health: the clock's, and one link health per subscription in the order of GetStates (class version 4) |
| Property 3.10 | Health | Read with GetHealth. Read-only, and never raised: it moves every second (class version 4) |
| Method 3.13 | GetClockHistory(count: u16) | A list of up to count clock points, newest first: one a second, the last 300 (class version 4) |
| Method 3.14 | GetEvents(count: u16) | A list of up to count events of the event log, newest first (class version 4; see "The event log", below) |
| Event 3.1 | HistoryAdded | One history line, each time one is added |
| Event 3.2 | EventAdded | One event of the event log, each time one is added (class version 4) |

A state:

| Field | Type | Meaning |
|---|---|---|
| Endpoint ID | u32 | The subscription |
| Fine state | u8 | 0 disabled, 1 missing, 2 found, 3 receiving, 4 conflict, 5 format mismatch, 6 no output device, 7 no outputs |
| Flags | u16 | 1 unit replaced, 2 renamed, 4 clock holdover, 8 clock changed, 16 on the stream's own clock, 32 second path not played, 64 another source carries its name (the engine stays with the stream it receives), 128 first path down, 256 second path down, 512 resyncing: receiving, but the playout jumped 3 times or more in the last 10 s, held until none in the last 10 s (see "Resyncing", below) |
| Stream name | string | |
| Identity | string | Empty when not known |
| Last heard | u64 | When a packet last arrived, in milliseconds since 1970; 0 = never |
| Delay | f32 | The delay it plays at, in milliseconds; 0 = not known |

A send's state:

| Field | Type | Meaning |
|---|---|---|
| Endpoint ID | u32 | The send |
| Fine state | u8 | 0 disabled, 1 sending, 2 opening, 3 needs a wired network, 4 no network, 5 no PTP clock, 6 no input device, 7 an input picked is beyond the device's, 8 failed (retried every 5 s), 9 a format the engine cannot send, 10 conflict: another origin announces its address (re-pick it), 11 halted: another origin announces a stream of its name (the sound card with strict names; never Anyway Route's engine) |
| Flags | u16 | 1 high latency (sent on a network that is not wired, which the engine was started to allow), 2 on its own clock, 4 packets are failing to leave, 8 the engine serves as the PTP master (no other is on the network), 16 another origin announces a stream of its name and the send goes on (the sound card; never Anyway Route's engine) |
| Stream name | string | |
| Uid | string | 32 hexadecimal digits |
| Destination | string | Its address, `a.b.c.d:port`; in conflict, the address another origin announces |
| Sent | u64 | Packets sent since it was last opened, as of the last report (raised with a change of state, not with each packet) |

A device state:

| Field | Type | Meaning |
|---|---|---|
| Code | u16 | 1 needs a wired network (a send is enabled, the network is not wired and the engine was not started to allow that), 2 no input device (a send is enabled and there is none); 16 to 19 are kept for the sound card, and are defined when sending from it is added |
| Text | string | "needs a wired network", "no input device" |

Receive counts (one entry of GetCounters):

| Field | Type | Meaning |
|---|---|---|
| Endpoint ID | u32 | The subscription |
| Receiving since | u64 | When it last began receiving, in milliseconds since 1970; 0 = never |
| Since receiving | counts | From when it last began receiving to now, or to when it stopped if it is not receiving now; all zero if it never has |
| Since start | counts | Since the engine started |

Counts are seven u64, in this order:

| Count | Meaning |
|---|---|
| Received | Packets taken from the stream |
| Lost | Packets that never arrived (by sequence number; one that turns up late is taken off) |
| Late | Packets that arrived too late to be kept |
| Reordered | Packets that arrived after a later one |
| Resyncs | Times the playout jumped its position to the stream's |
| Dropouts | Dropouts, as the rule below counts them |
| Dropout time | Their total length, in milliseconds |

The counts are the engine's own, kept in memory: they go on across the sessions and feeds the
engine starts for a subscription (a join again, a new map), they are not saved, and they start
from zero when the engine starts. A subscription removed is forgotten. When a subscription stops
receiving, and for each subscription when the engine stops, a history line gives its final counts
(see below). Neither ResetEndpointCounterSet nor anything else resets them.

A history line:

| Field | Type | Meaning |
|---|---|---|
| Sequence | u64 | Rises by one for each line |
| Time | u64 | Milliseconds since 1970 |
| Endpoint ID | u32 | The subscription it is about; 0 = the engine |
| Line | string | What happened, for people |

The engine keeps the newest 1000 lines. A line repeated back to back for one subscription is kept
once.

### What the engine sees on the network (class version 3)

What a controller needs to draw the network as sources and players, from any one engine: the
streams announced (the sources), the other engines (the players, and where to reach them), and
the engine's own page. All three are read-only.

A stream seen (one entry of GetStreamsSeen):

| Field | Type | Meaning |
|---|---|---|
| Name | string | Its session name (the SDP `s=` line): what a subscription's adaptation data names (`name: `) to receive it |
| Origin | string | The address in its description's origin (the SDP `o=` line), `a.b.c.d` |
| Session ID | u64 | The session id in that origin |
| Host | string | The address the announcement was heard from, `a.b.c.d`: the host that announces it, normally the one that sends it |
| Destination | string | Where its audio goes, `a.b.c.d:port` (a multicast group, or a unicast address) |
| Channels | u16 | Its channel count |
| Encoding | string | Its encoding as SDP names it: `L16`, `L24`, `L20`, `AM824` or `x.anyway-F32` |
| Sample rate | u32 | In hertz |
| Packet time | u32 | The audio in one packet, in microseconds (1000 for 1 ms) |
| Own | boolean | One of this engine's own sends: its session id is a send's, at that send's group and port (the rule by which a send tells its own announcement from another origin's, see "Sends") |

- Every stream of every announcement the engine holds is listed, over SAP or from a RAVENNA
  device (or from the DNS server it was started with), whether or not a subscription receives
  it, in the order of name, then host, then destination. One stream described twice in one
  announcement (its second path, `a=group:DUP`, SMPTE ST 2022-7) is listed once, by its first
  section. A stream over one of the receive library's limits is not listed (it is not a stream
  found, see "The state").
- A stream goes from the list when its announcement is withdrawn or times out, and a new
  version of the announcement replaces its streams.
- At most 256 are listed, the first in that order, from at most 1024 announcements held (the
  send machine's bound; a new announcement past it is not held until one held goes).
- The list is the engine's view: an engine whose network carries no announcements to it (another
  subnet, a switch that drops multicast) lists nothing of them.

An engine found (one entry of GetEngines):

| Field | Type | Meaning |
|---|---|---|
| Name | string | Its DNS-SD instance name: its device name (a name taken already on the network gets a number, `Studio (2)`) |
| WebSocket URL | string | `ws://a.b.c.d:port/path`, from its `_ocaws._tcp` service (AES70 over WebSocket, where its page is served too: `http://a.b.c.d:port/`); empty when it offers none |
| Address | string | `a.b.c.d:port`, from its `_oca._tcp` service (OCP.1 over TCP); empty when it offers none |

- Every AES70 device the engine finds by DNS-SD is listed, in the order of name,
  but the engine itself. DNS-SD does not say which device is an Anyway Route engine: a
  controller tells them by the device manager's model, "Anyway Route engine" (object 1). A
  device found on more than one address is given by its first, as anyway-control-discovery
  orders them (`DeviceRecord::candidates`: link-local last, then the lowest address).
- A limit: the engine browses on every IPv4 multicast interface of its computer, not only the
  `--interface` one, so a device's address may be on another network of that computer (a
  second interface, a VPN) that the page's browser cannot reach.
- A device goes from the list when its last service is withdrawn or its records expire. The
  engine does not list itself, and lists nothing until its own announcement's name is known.
  When the browse ends (multicast DNS stopped), the list is emptied and a history line says
  why.
- At most 256 are listed (anyway-control-discovery's `TableLimits::default`).
- The list is empty when the engine was started without DNS-SD (`--no-announce`), or could not
  start multicast DNS (a start line says why).

A clock state (GetClock, and the Clock property):

| Field | Type | Meaning |
|---|---|---|
| Domain | u8 | The PTP domain: the engine's (`--domain`, 0 by default) |
| Role | u8 | 0 no clock (no PTP clock runs in the domain: nothing the engine sends or receives is timed by PTP there), 1 leading (this engine is the grandmaster), 2 following (another clock leads), 3 alone (a clock runs but neither leads nor follows: no other clock heard yet, or held back from serving, on Wi-Fi say: free-running) |
| Locked | boolean | It has a time to give: following and locked to the leader, or leading |
| Known | u16 | Which of the fields below hold a value: 1 leader identity, 2 leader quality, 4 own identity, 8 own dataset, 16 offset, 32 jitter, 64 steadiness, 128 timestamping. A field whose bit is clear reads 0 or empty and means "unknown" |
| Leader identity | string | The leader's clock identity, eight bytes in hexadecimal joined by `-` (`00-1D-C1-FF-FE-12-34-56`): the grandmaster followed, or this engine's own while it leads |
| Leader priority1 | u8 | The leader's grandmasterPriority1, from its Announce |
| Leader class | u8 | Its clockClass |
| Leader accuracy | u8 | Its clockAccuracy |
| Leader variance | u16 | Its offsetScaledLogVariance |
| Own identity | string | This engine's clock identity, as the leader's |
| Own priority1 | u8 | This engine's announced dataset: priority1 |
| Own priority2 | u8 | priority2 |
| Own class | u8 | clockClass |
| Own accuracy | u8 | clockAccuracy |
| Own variance | u16 | offsetScaledLogVariance |
| Offset | i64 | This clock less the leader's, as measured now, in nanoseconds |
| Jitter | i64 | The scatter of the leader's Sync arrivals around the clock's fit (RMS), as measured now, in nanoseconds: timestamp noise, not the clock's error |
| Steadiness | u16 | The clock's own measured stability, as an offsetScaledLogVariance, once measured |
| Timestamping | u8 | 1 software (the operating system's or the program's time of arrival), 2 hardware (the network interface's) |

What is known today, from Anyway Stream 0.1.0-beta.3's `PtpService` (`status`, `kernel_timestamps`):
the role, locked, the leader's identity, the leader's quality while following (from its last
Announce), the own identity, the jitter while following and locked, and the timestamping
(always software: that `PtpService` stamps in software, in the kernel or after the program
wakes, and has no hardware timestamping). Unknown for now: the own dataset (it comes with
Anyway Stream's `PtpService::advertised`), the leader's quality while leading (it is the own
dataset), the offset (`PtpService` gives no offset to the leader) and the steadiness (Anyway
Stream does not measure it yet). With role 0 only the domain is known.

The WebURL is `http://` and the address and port the web listener is bound to, ending in `/`:
the `--interface` address and the `--web` port, or with `--web 0` the port the system gave.
The page's WebSocket is the same address with `ws://`. It is empty, unknown, when the engine
was started with `--no-web` or its default port 8080 was taken, and when the listener is bound to every interface (`--interface
0.0.0.0`): no one address is known to reach it. It is set each time the AES70 server starts.
A server that stopped (its listener failed) is started again by the engine, and may then be
bound to another port (with `--web 0`); every session ended with the server that stopped, so
the WebURL is never raised: a controller reads it again when it connects again.

### Health and alerts (class version 4)

The engine keeps a short history, a point a second for the last 5 minutes (300 points), of its
PTP clock (role, lock, offset, path delay, jitter, the leader followed) and of each subscription
(lost, late and resyncs in that second, whether it was missing, and its tightest headroom). The
rings are allocated once per clock and per subscription; nothing is kept per packet, the counts
are the ones its sessions keep (GetCounters). From them it raises **alerts**, each with
hysteresis: raised only once its condition has held for the time given, cleared only once the
opposite has held for the time given, so a condition that comes and goes stays raised. By this
**provisional** rule (times as sampled, so up to a second longer):

| Kind | Level | Raised when | Cleared when |
|---|---|---|---|
| 1 clock unlocked | fail | a PTP clock runs (role 1, 2 or 3) and is not locked for 10 s | locked, or no clock running, for 10 s |
| 2 leader changed | warn | the leader followed changes from one known leader to another (the text says from and to) | no further change for 60 s |
| 3 silence | fail | an enabled subscription is missing (no packet for 2 s) for 5 s | receiving for 5 s; at once when it is disabled or removed |
| 4 sync lost | warn | flag 4 (clock holdover: the PTP lock it is timed by is gone) for 2 s | the flag down for 10 s |
| 5 resyncing | warn | flag 512 is set (see "Resyncing": that rule has its own hysteresis) | the flag is cleared |
| 6 margin low | warn | receiving, and the headroom under 1 ms in every second for 3 s | 2 ms or more in every second for 10 s; at once when it stops receiving |
| 7 patch recovered | warn | at start: the patch file was damaged or missing and its previous copy was read in its place (the text says why; see [patch-file.md](patch-file.md)) | not while the engine runs |
| 8 patch unreadable | fail | at start: neither the patch file nor its previous copy could be read, so the engine runs with an empty patch and refuses changes | not while the engine runs |
| 9 changes not kept | warn | at start, with `--read-only`: changes are kept in memory only, and lost at a restart | not while the engine runs |
| 10 pinned | info | at start, with `--pinned`: the patch file decides, and changes are refused (Locked) | not while the engine runs |
| 11 patch edited | warn | at start: the patch file reads whole but does not match its checksum line (edited by hand with the line left in, or damaged and still whole), and is read as it is | not while the engine runs |

Kinds 7 to 11 are about the engine (endpoint 0) and its patch file, and stand from the start
until the engine stops; a start that reads the file whole and as written has none of them but
the mode's own. Level **info** (pinned) is a choice made when the engine was set up, not a fault:
it grades nothing and leaves the engine healthy. A page older than these kinds shows them with
their text, as about the clock (and an info one as a warning).

The **headroom** is a second's tightest margin (between the newest frame received and the
furthest frame a block needed) plus the reach of the player's resampler: how much later the
packets could have come before silence was played. A second with no block played moves the
margin alert neither way. A second between 1 and 2 ms agrees with the margin alert as it stands,
so it stops a raise or a clear on its way: each needs its whole time held without a break.
Likewise for silence, a second neither missing nor receiving (found, or a state that plays
nothing) stops a raise or a clear on its way.

**Why these numbers** (provisional, like the rest):

- Clock unlocked, 10 s: a best-master election, or the leader's restart, unlocks a follower for a
  few seconds as a matter of course; the alert means it did not settle.
- Leader changed, held 60 s: a change is worth seeing once; a further change within the minute
  holds the one alert again (its text says the newest change, and Alerts is raised) rather than
  raising another.
- Silence, 5 s on top of the 2 s that make a subscription missing: a sender that restarts, or a
  switch port that comes back, is missing for a few seconds; 7 s in all with no packet is a
  stream that went.
- Sync lost, 2 s up and 10 s down: holdover plays on, so it is a warning, quick to say and slow to
  take back, since a lock tends to come and go before it holds.
- Margin low, under 1 ms and back at 2 ms: 1 ms is one packet time at AES67's default, so under
  it one packet later is a gap; 2 ms, two packets, is a clear margin again, and the band between
  keeps a link that sits at the edge from raising and clearing by turns.

The summaries' windows ("the last minute", "the last 10 s") are measured on the engine's
monotonic clock, so a step of the wall clock does not stretch or shrink them; the times given
(Since, a clock point's Time) are wall-clock times.

**What it costs.** Each subscription keeps 300 points of 32 bytes (about 9.4 KiB); the clock keeps
300 points of 80 bytes (about 23.4 KiB) once; the event log at most 256 events of about 100 bytes
and their texts (tens of KiB at most). So the most a patch holds, 32 subscriptions, take about
0.3 MiB in all, and a device with 4 about 60 KiB. A point is taken once a second, at one step for each subscription;
the engine's other passes (20 a second) do not touch the history. These figures are worked out
from the layouts, not measured. A smaller ring for small devices is a later choice.

Each alert raised and cleared is said in the history (`alert: <text>`, `alert cleared: <text>`)
and in the event log, and raises the Alerts property. The transport's endpoint states and the
device manager's operational state do not change with them.

An alert (one entry of GetAlerts):

| Field | Type | Meaning |
|---|---|---|
| Sequence | u64 | Rises by one for each alert raised |
| Kind | u8 | As the table above |
| Level | u8 | 0 info, 1 warn, 2 fail |
| Endpoint ID | u32 | The subscription; 0 = the engine (the clock's alerts) |
| Since | u64 | When it was raised, in milliseconds since 1970 |
| Text | string | For people: `silence: no packets`, `the PTP leader changed: from ... to ...` |

The health (GetHealth):

| Field | Type | Meaning |
|---|---|---|
| Known | u16 | 1 path delay, 2 offset range, 4 jitter range; a field whose bit is clear reads 0 |
| Path delay | i64 | The mean path delay to the leader now, in nanoseconds (while following) |
| Offset min, max | i64, i64 | The offset's range over the last minute, in nanoseconds |
| Jitter min, max | i64, i64 | The jitter's range over the last minute, in nanoseconds |
| Leader changes | u64 | Since the engine started |
| Links | list | One link health per subscription, in the order of GetStates |

A link health:

| Field | Type | Meaning |
|---|---|---|
| Endpoint ID | u32 | The subscription |
| Grade | u8 | 0 off (disabled, or no point taken yet), 1 OK, 2 warn, 3 fail |
| Known | u16 | 1 headroom |
| Lost, Late, Resyncs | u64 ×3 | Over the last minute |
| Missing seconds | u64 | Seconds missing over the last minute |
| Headroom | f32 | The tightest over the last 10 s, in milliseconds |
| Missing total | u64 | Times it went missing since the engine started |

The **grade**: fail with an alert of level fail on it, or in a state that plays nothing (missing,
conflict, format mismatch, no output device, no outputs); warn with an alert of level warn, while
found but not yet receiving, or with any loss, late packet or resync in the last 10 s; OK
otherwise.

A clock point (one entry of GetClockHistory): Time (u64, milliseconds since 1970), Role (u8, as
the clock state's), Locked (boolean), Known (u16: 1 offset, 2 path delay, 4 jitter, 8 leader),
Offset, Path delay and Jitter (i64 each, nanoseconds), Leader (string, the identity as in the
clock state).

What Anyway Stream 0.1.0-beta.3 gives: the path delay and the jitter while following and
locked, the leader, the role and the lock; not the offset to the leader (see "A clock state"),
so the offset range stays unknown.

### The event log (class version 4)

Beside the history (lines for people), the engine keeps an **event log**: the newest 256 typed,
timestamped events, for a program to act on. Its kinds are numbered, and the numbering is
versioned: each event carries the version it is written in, 1 for now. A later version only adds
kinds, never renumbers or reuses one, so a controller that meets a kind it does not know shows
the text and goes on. Version 1:

| Kind | Endpoint | Source | Text (for people) |
|---|---|---|---|
| 1 engine started | 0 | `engine` | `engine started, version 0.1.0-alpha.1` |
| 2 engine stopping | 0 | `engine` | `engine stopping` |
| 3 route changed | the subscription or send | who made it | `subscription "Desk": added`; also removed, source set, channels mapped, enabled, disabled, renamed, second path added, second path removed, and `in the patch file` for each one read at start |
| 4 leader changed | 0 | `engine` | `PTP leader changed from <identity> to <identity>` (`none` when none was known) |
| 5 alert raised | the alert's | `engine` | `alert: <the alert's text>` |
| 6 alert cleared | the alert's | `engine` | `alert cleared: <the alert's text>` |

The **source** is opaque to a reader: `aes70` (a controller over AES70, the routing page
among them: the engine does not yet tell a page's session from another controller's),
`patch-file` (what the patch file held at start), `engine` (the engine's own doing). No user
identity is kept; when control is authenticated, a source may name who.

An event (one entry of GetEvents, and the EventAdded event's data):

| Field | Type | Meaning |
|---|---|---|
| Sequence | u64 | Rises by one for each event |
| Time | u64 | Milliseconds since 1970 |
| Version | u8 | The version of the kinds' numbering: 1 |
| Kind | u16 | As the table above |
| Endpoint ID | u32 | The subscription or send it is about; 0 = the engine |
| Source | string | `aes70`, `patch-file`, `engine` |
| Text | string | For people |

The log is in memory only, and starts afresh when the engine starts. At start each subscription and send the patch file holds is one event; a patch
holds at most 32 and 16, so the start stays in the log behind them. The metrics (below) do not carry it.

### Metrics

With `--metrics <port>`, the engine serves its metrics in the Prometheus text format (version
0.0.4) at `http://<--interface address>:<port>/metrics`. It is off unless asked for.

**Why its own port.** The web listener of anyway-control-net 0.1.0-alpha.9 serves only a table
of files fixed at start, so `/metrics` cannot be one of its paths; it is served beside it, under
the same rules:

- peers on loopback and on the subnet of the `--interface` address only (or link-local to
  link-local), as `PeerFilter::LocalSubnets`; another peer's connection is closed unanswered;
- every request's `Host` must be a private, link-local or loopback address, a `.local` name or
  `localhost` (the rule against DNS rebinding), else 403. This is the set the web listener lets
  in as Anyway Route runs it (it lists no other names). A scrape target must be written so: an
  address, or the engine's `.local` name, not a name from a DNS server (such as `engine.example.com`),
  which gets 403;
- a request with an `Origin` (a page's `fetch`) is 403: a scraper sends none;
- read-only: `GET` and `HEAD` of `/metrics` only (another method 405, another path 404);
- bounded: one request per connection, its head at most 4 KiB within 5 s, at most 4
  connections at once. The figures are read under the engine's lock in one go and written out
  after it is let go.

There is no login, as for control: anyone on the local network can read the metrics.

**Names** follow Prometheus's conventions: the prefix `anyway_route_`, base units (seconds),
`_total` on counters, `_info` on a series that carries only labels.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `anyway_route_info` | gauge | `version` | 1 |
| `anyway_route_clock_role` | gauge | `role` (none, leading, following, alone) | 1 for the role now, 0 for the others |
| `anyway_route_clock_locked` | gauge | | 1 when it has a time to give |
| `anyway_route_clock_domain` | gauge | | The PTP domain |
| `anyway_route_clock_offset_seconds` | gauge | | Only when known |
| `anyway_route_clock_path_delay_seconds` | gauge | | Only when known (following) |
| `anyway_route_clock_jitter_seconds` | gauge | | Only when known (following and locked) |
| `anyway_route_clock_leader_changes_total` | counter | | |
| `anyway_route_subscription_enabled` | gauge | `subscription` | |
| `anyway_route_subscription_state` | gauge | `subscription`, `state` | 1, for the fine state now (disabled, missing, found, receiving, conflict, format_mismatch, no_output_device, no_outputs) |
| `anyway_route_subscription_grade` | gauge | `subscription` | 0 off, 1 OK, 2 warn, 3 fail |
| `anyway_route_subscription_packets_received_total`, `_lost_total`, `_late_total`, `_reordered_total` | counter | `subscription` | Since the engine started |
| `anyway_route_subscription_resyncs_total`, `_dropouts_total`, `_dropout_seconds_total`, `_missing_total` | counter | `subscription` | Since the engine started |
| `anyway_route_subscription_headroom_seconds` | gauge | `subscription` | The tightest over the last 10 s, when known |
| `anyway_route_send_sending` | gauge | `send` | 1 while sending |
| `anyway_route_send_packets_sent` | gauge | `send` | Since it was last opened, as of its last report |
| `anyway_route_alerts` | gauge | `kind`, `level` | Alerts raised now |
| `anyway_route_alerts_raised_total` | counter | `kind` | Since the engine started |
| `anyway_route_healthy` | gauge | | 1 when no alert of level fail is raised |

**Labels carry no private data by default**: a subscription or send is labelled by its endpoint
number (`subscription="3"`), never by its stream name, which people often write their own names
into; the PTP leader's clock identity, often made from a network card's hardware address, is
left out. `--metrics-names` adds `anyway_route_subscription_info{subscription,name}`,
`anyway_route_send_info{send,name}` and `anyway_route_clock_leader_info{leader}`, to join on.

Suggested Prometheus alerting rules, matching the engine's own:

```yaml
groups:
  - name: anyway-route
    rules:
      - alert: AnywayRouteUnhealthy
        expr: anyway_route_healthy == 0
        for: 30s
      - alert: AnywayRouteClockUnlocked
        expr: anyway_route_clock_locked == 0 and on(instance, job) anyway_route_clock_role{role="none"} == 0
        for: 30s
      - alert: AnywayRouteLoss
        expr: increase(anyway_route_subscription_packets_lost_total[5m]) > 0
```

### Resyncing

A subscription can be receiving, every packet arriving, and still not play steadily: its playout
jumps its read position to where the stream says it should be (a **resync**, counted in
GetCounters' Resyncs) when it finds itself far from it. One resync now and then is a clock step
or a restart. Many in a row are not: the sound device and the stream disagree on time by more
than the playout can steer (measured on ALSA's `null` device, which has no clock: hundreds a
second, the audio broken up throughout), and a controller must not show such a subscription as
playing cleanly. So, by this **provisional** rule:

- While a subscription is receiving, the flag **512 (resyncing)** is set when its playout
  jumped **3 times or more within the last 10 s**, with the line `resyncing: N resyncs in the
  last 10 s`. It is cleared only once **no** jump falls within the last 10 s, with the line
  `no longer resyncing: no resyncs in the last 10 s`, and when the subscription stops receiving
  (without a line: the new state says why). So a playout that jumps every few seconds (2 or 3
  to a window) is set once and stays set, rather than set and cleared by turns, and the clear
  comes 10 to 11 s after the last jump.
- The States property is raised when the flag is set or cleared, as for every flag, so a
  controller is told without reading the counts.
- Only the extension says it. The fine state stays receiving (3), and the transport's endpoint
  state stays Running (see "The state", above), so a controller that reads only the standard
  class sees no change.
- The engine reads the session's counts on every pass (about every 100 ms), so a jump is seen
  within about that. The window is kept from samples taken once a second, so in fact it is
  10 to 11 s, and the "10 s" of both lines means that: N can be up to a tenth more than the
  jumps of exactly the last 10 s.
- A session started anew while receiving (a new player, whose count starts again from 0) has
  its jumps counted from 0, on top of the old session's jumps, which stay in the window until
  they leave it: a set flag is not cleared by the new session alone. Jumps counted before the
  subscription receives are not counted.

### Dropouts in the history

A gap too short to make a stream `missing` (about 2 s without packets) can still be heard. The
engine writes such gaps to the history by this rule, which is **provisional** (the project
manager's ruling of 2026-12-13; it may change):

- While a subscription is receiving, any gap in which audio was not played for **20 ms or more**
  is a **dropout**: frames the player needed that had not arrived, or packets that never came
  (or came too late to be kept), which the player plays as faded silence. Shorter gaps, and
  losses the playout covered (a packet that came after a later one, but in time, even across
  two samples), are counted in the loss counts above but are not dropouts and are not written.
  How "not played" is measured, and so the threshold in fact, is below.
- A dropout is written as **one line when it ends**, or when the subscription stops receiving
  first (when it goes `missing`, say), whichever comes first; it is not written again when the
  stream comes back. For example:

  ```
  dropout: 1.30 s without audio from 2026-12-13T14:47:00.000Z, 1300 packets lost
  dropout: 1.95 s without audio from 2026-12-13T14:47:00.000Z, until it stopped receiving
  dropout: 24 ms without audio from 2026-12-13T14:47:00.000Z
  dropout: 25 ms without audio from 2026-12-13T14:47:00.000Z, 25 too late to play
  dropout: 200 ms without audio from 2026-12-13T14:47:00.000Z, the sender restarted
  dropout: 100 ms without audio from 2026-12-13T14:47:00.000Z, the sender restarted (its packet numbers jumped)
  dropout: 100 ms without audio from 2026-12-13T14:47:00.000Z, 900 packets not received (the sender may have restarted)
  dropout: 1.30 s without audio from 2026-12-13T14:47:00.000Z, 1300 packets lost, and the playout resynced
  ```

  The time is when the silence began (UTC). A line with no loss count is silence with no
  packet lost or too late (packets that came after their audio was due but were kept). Packets
  lost "until it stopped receiving" are counted when the stream returns, in the counts but not
  in the line. When the packet counts cannot be trusted for a gap (below), the line says why
  instead of a loss count.
- **At most one dropout line per subscription every 10 s** (a gap ending 10 s or more after
  the last line is said). A dropout that ends sooner is counted (Dropouts, Dropout time) and
  folded into the next line said for the subscription, which then ends `; 9 more dropouts since
  the last such line, 270 ms without audio in all, the latest from <time>`; if that next line is
  the final counts, it ends `(the last 9, 270 ms, not said before, the latest from <time>)`.
- **Final counts**: when a subscription stops receiving (it goes missing, is disabled, loses
  its outputs, is removed), one line gives its counts since it began receiving, for example:

  ```
  stopped receiving after 2843 s: 2841902 packets received, 1284 lost, 0 late, 0 reordered, 0 resyncs; 1 dropout, 1.30 s without audio in all
  ```

  These too are at most one per subscription every 10 s, so a stream that comes and goes
  cannot turn the history over: the next one said ends `; 4 more times since the last such
  line`. A stop held back this way whose subscription has not received again since is said on
  its own once the 10 s are up, so its run's counts are not left to removal or the engine's
  stop. Removal is always said. A subscription removed while not receiving says its counts
  since the engine started (`removed: since the engine started, ...`), if it counted anything.
  When the engine stops, each subscription gets one line of its counts since the engine
  started: `the engine is stopping: since it started, ...` in the same form, ending `(it
  stopped receiving 4 more times, not said before)` if stops were left unsaid.

**How exactly it can tell, and the threshold in fact.** The engine samples each subscription's
session and player once a pass (about every 50 ms) on its own thread; nothing is added to the
audio thread. A gap is a run of samples that show silence; a sample in which the card played no
block says nothing and does not end one. From what Paradiso 0.1.0-beta.1 reports (its exact `ReceiveSession::counts` for packets, and the player's figures for silence), a gap's
length is the larger of two measures, and it is a dropout when that is at least 20 ms:

1. **Time played past the newest frame received**, for silence because packets had not come:
   the player's count of frames read before they arrived (`PlayerStats::underrun_frames`),
   counted only while its tightest margin (`PlayerStats::take_margin_ms`) is short by more than
   its resampler's reach (32 frames; short by less is the resampler reading ahead, not
   silence). That count runs high, by about the reach for every block (the reads overlap), so
   it is capped by the deepest the player played past the newest frame (its tightest margin
   less the reach) and by the time from the sample before the gap to the last that showed it.
   The margin is taken at the end of each block, so this measure can read **short by up to one
   device block** (at 512 frames, 10.7 ms; at 128, 2.7 ms), never long.
2. **The audio of the packets lost or too late to be kept**, for holes played as faded silence:
   their number times the audio in a packet, counted only if it fits what the gap could hold,
   the larger of two times. (a) **How long packets can have stopped**: when the count of
   packets received stopped rising for one sample or more and then rose again, the time from
   the sample before the last one by which packets had come to the one by which they came
   again. That is direct evidence of an outage, whatever the offset and whether or not the
   player has played past the newest frame yet. (b) Otherwise, for outages too short to stop a
   whole pass of packets: the time from the sample before the gap to the sample that ended it,
   plus the longest time between two of the gap's samples, plus, **if measure 1 saw at least
   20 ms of silence**, the link offset the player plays at (`PlayerStats::offset`). The offset
   is in it because the player plays the lost frames as silence an offset after they were due,
   after the packets that end the gap have come and shown no underrun, so the samples see such
   a gap close up to an offset early. It is left out when no silence was seen, so that packet
   numbers jumping forward with no gap in time are not taken for a loss. A loss that does not
   fit gives no length (below). When the stream comes back after packets stopped, the packets it lost are
   counted, so a gap that ends in lost packets that fit is measured by this exactly, at any
   block size and offset.

So the threshold is exactly 20 ms of audio for a gap that ends in lost or too-late packets. For
silence with no loss counted (a stream that stops, or packets kept after their audio had been
played), it is 20 ms measured at block ends, which reads **short by up to one device block,
never long**. Simulated (`dropouts/tests.rs`, a card model with passes of 20 and 50 ms,
jittered, never on a block):

- Lost packets, at 64-, 128- and 512-frame blocks and offsets of 2 and 10 ms: gaps of 14 and
  19 ms are never dropouts, and gaps of 20, 25 and 300 ms are each one line with the exact
  length and loss. A 1.3 s outage at 512-frame blocks, offsets of 10, 30, 70, 120 and 500 ms,
  reads `1.30 s ... 1300 packets lost` at each; with a resync as the packets come back, 1.3 s
  and 5 s outages at offsets of 10, 70 and 500 ms read in full, with the count, `..., and the
  playout resynced`.
- Outages of 30, 60, 200, 300, 450, 600 and 1300 ms at offsets of 10, 70 and 500 ms each read
  in full, length and count, and every outage from 20 to 50 ms does too (with passes of 20 and
  50 ms; those shorter than a pass are measured by (b)).
- Silence with no loss (packets kept but late by the silence plus the offset), at offsets of 2,
  10 and 70 ms (the same at each, and at either pass interval):

  | Silence played | 64 frames | 128 frames | 512 frames |
  |----------------|-----------|------------|------------|
  | 14 ms          | none      | none       | none       |
  | 19 ms          | none      | none       | none       |
  | 23 ms          | 23 ms     | 21 ms      | none       |
  | 26 ms          | 25 ms     | 24 ms      | 24 ms      |
  | 30 ms          | 29 ms     | 29 ms      | 24 ms      |
  | 300 ms         | 299 ms    | 299 ms     | 291 ms     |

  At 512 frames a silence goes unreported up to 24 ms, reads 24 ms from 25 to 34 ms and 35 ms
  from 35 ms (steps of one block, 10.7 ms). A stall of packets shorter than the link offset
  plays no silence and is not a dropout at all.

On loopback (`crates/anyway-route/tests/whole_engine.rs`, a real sender and engine, run on Linux in
CI): gaps of 10 ms, 25 ms, 1.3 s and 3 s made by losing that many 1 ms packets, and a sender
that stops for 200 ms and restarts as a new session, each leave one line and none for 10 ms
(the whole line is checked; a measured length within a stated range):
`dropout: 25 ms ..., 25 packets lost`, `dropout: 1.30 s ..., 1300 packets lost`, for 3 s a line
ending `until it stopped receiving` (it went missing after about 2 s; the 3000 lost are counted
when it returns), and for the restart a line ending `, the sender restarted` with none lost (171 ms
said of a 200 ms stop in one run: with nothing lost the silence is measured, and reads short).

What is exact and what is left. The packet counts are exact: received, lost, late and
reordered are Paradiso's `ReceiveCounts`, so a dropout's "N packets lost" and GetCounters' Lost
are the packets that never came, not an estimate (a test on loopback has a sender lose 300
known packets: the history line says `300 packets lost` and GetCounters 300). A restart of the
sender (a new SSRC, a new sequence base, a timestamp jump) is not loss in these counts: Paradiso
tells it apart, and a gap in which it counted one says `, the sender restarted`. What is left:

- **The time without audio is measured, not reported.** Paradiso reports no silence played, so
  the 20 ms rule is measured from the player's figures and the loss, as above, with the limits
  below.
- **A forward jump of the packet numbers and timestamps alike** cannot be told from loss: a
  sender that skips audio, or one that restarts with the same stream identifier and numbers
  that run on as if the time had passed. Paradiso counts it lost, and the guard written for the
  older count stays for it (the wording of its lines is unchanged). A gap whose loss does not
  fit what it could hold (measure 2) takes its length from measure 1, or from the least time
  packets were seen to have stopped (from the last sample by which they had come to the last
  that saw none), whichever is longer, so it is a dropout only if one of those is 20 ms or
  more, and its line never states that loss: up to 1 s beyond what the gap could hold, the line
  says `N packets not received (the sender may have restarted)`; beyond that, `the sender
  restarted (its packet numbers jumped)`. Such a jump with no gap in time (packets continuous)
  shows neither, so it writes no line and counts no dropout: simulated with jumps of 300,
  1,000, 1,500 and 20,000 at offsets of 10 and 500 ms and passes of 20 and 50 ms. A jump after
  packets stopped for 600 ms says that outage, as a restart, at offsets of 10, 70 and 500 ms:
  558 to 589 ms (never longer than they stopped).
- **A small such jump reads as a dropout that did not happen.** A jump small enough to fit
  what the gap could hold is written, and counted, as a dropout. As the reviewer measured it
  with a general card model at 512-frame blocks, that is about 20 to 60 packets' worth at 20 ms
  passes and 20 to 120 at 50 ms passes when no packets were held back (for example `dropout:
  60 ms without audio from ..., 60 packets lost`), and up to the time packets were held back
  plus two passes when they were.
- **A resync** (the playout jumping its position to the stream's) during a gap changes
  nothing of the above; the line adds `, and the playout resynced`.
- **A pause with nothing lost reads short at a large offset.** A sender that pauses with its
  sequence numbers continuous (nothing lost), or whose numbers jump backward, leaves only
  measure 1, the silence played past the newest frame, and at a large link offset that is
  short by about the offset: 291 ms said of 800 ms heard at a 500 ms offset, in the reviewer's
  model.
- **Partial loss reads as the audio missing, not the time it was broken.** Under random
  partial loss the length is the total audio missing, not the time during which the audio
  was broken: 50% loss for 2 s reads `dropout: 1.00 s without audio from ..., 1000 packets
  lost`.
- **Not lost.** A duplicate, and packets missed while the machine slept, while the interface
  was away, or while the stream had stopped for 5 s or more (Paradiso's `sender_away`), are not
  lost, so none of them is a dropout's "N packets lost". Reordered is Paradiso's
  `reordered` (a duplicate is not one).
- **A "late" packet** in Paradiso's counts is one too old to be kept at all. A packet that
  arrived after its audio had been played, but in time to be kept, is not counted as late: it
  shows only as silence played (measure 1).
- **When a gap began** is known to within a sample: from measure 1, the first sample showing it
  less the silence it showed; since the margin is taken at block ends, the start of a silence
  with no loss can be dated up to one device block early. A gap of loss alone is dated by the sample that first counted the
  loss; the loss was counted when the packet after it arrived, up to one sample (about 50 ms)
  before, and its silence was played about the delay the subscription plays at (34.5 ms wired,
  about 311 ms on Wi-Fi in the bench runs) after its packets were due: the time given can be off
  by about a sample plus that delay. Two gaps less than a sample apart are one.
- A gap across a restart of the session or the player (which fades) is not measured.

What Paradiso would need to report for the rule to be exact: per feed, the frames played as
silence for any reason (not arrived, lost, too late), counted once per frame played rather than
per frame read; per feed, the start and end (the play time) of each run of silence played, or a
small queue of them; per session, packets that arrived after the audio they carried had been
played; and those per-feed counts readable without taking a lock the receive thread takes for
every packet (the player's; the session's `counts` are already read without one).

## Provisional

These rules are Anyway Route's choices where neither the AES70 model nor the library it is built on
settles them. They may change:

- the extension's class ID is OcaAgent's (1.2), then 65535, then the reserved byte 0 and the three organisation ID bytes packed into two 16-bit fields, then the class index 1: the layout follows the model's OcaClassAuthorityID (sentinel, reserved, organisation ID); the sentinel value and the packing are not confirmed against the text of the standard
- ORGANISATION_ID (FF FF FF) is a placeholder, not registered with the IEEE
- the extension's member IDs and wire layouts are Anyway Route's own, one rule per member below; members added keep the IDs of those before them
- the extension's method 3.1 GetStates and property 3.1 States
- the extension's method 3.2 GetHistory and event 3.1 HistoryAdded
- the extension's method 3.3 GetSendStates and property 3.2 SendStates (class version 2)
- the extension's method 3.4 GetDeviceStates and property 3.3 DeviceStates (class version 2)
- the extension's method 3.5 RepickSendGroup (class version 2)
- the extension's method 3.6 GetCounters and property 3.4 Counters (class version 2)
- the extension's class version is 4; the members marked version 2 here are the ones added after version 1 (GetStates, GetHistory, States and HistoryAdded), whose IDs are unchanged, those marked version 3 the ones added after version 2, and those marked version 4 (GetAlerts and Alerts, GetHealth and Health, GetClockHistory, GetEvents and EventAdded) the ones added after version 3
- the extension's method 3.7 GetStreamsSeen and property 3.5 StreamsSeen (class version 3): one entry per stream announced (name, origin address, session id, the host heard from, destination, channels, encoding, sample rate, packet time in microseconds, own), in the order of name, host and destination, a stream described twice in one announcement listed once, at most 256
- the extension's method 3.8 GetEngines and property 3.6 Engines (class version 3): every AES70 device found by DNS-SD but the engine itself (name, WebSocket URL, OCP.1 TCP address), in the order of name, at most 256; DNS-SD does not tell an Anyway Route engine from another device
- the extension's method 3.9 GetWebURL and property 3.7 WebURL (class version 3): http://, the address and port the web listener is bound to, then /; empty with --no-web, when the default port 8080 was taken, and when bound to 0.0.0.0; set at each start of the AES70 server; never raised
- a stream seen is the engine's own when its session id is one of its sends' at that send's group and port
- the extension's method 3.10 GetClock and property 3.8 Clock (class version 3): the engine's PTP clock in its domain (domain, role 0 no clock 1 leading 2 following 3 alone, locked, a Known bitset 1 leader identity 2 leader quality 4 own identity 8 own dataset 16 offset 32 jitter 64 steadiness 128 timestamping, the leader's identity priority1 class accuracy variance, the own identity and dataset priority1 priority2 class accuracy variance, offset and jitter in nanoseconds, steadiness as an offsetScaledLogVariance, timestamping 1 software 2 hardware); raised when anything but the offset's and the jitter's values changes (a change in whether each is known is raised)
- the extension's method 3.11 GetAlerts and property 3.9 Alerts (class version 4): the alerts raised now, oldest first (sequence, kind 1 clock unlocked 2 leader changed 3 silence 4 sync lost 5 resyncing 6 margin low 7 patch recovered 8 patch unreadable 9 changes not kept 10 pinned 11 patch edited, level 0 info 1 warn 2 fail, endpoint 0 for the engine, raised at, text); raised when one is raised or cleared; the rules and their times (docs/aes70.md, "Health and alerts") are Anyway Route's own
- an edit refused because the engine is pinned (`anyway-route run --pinned`) answers Locked
- the extension's method 3.12 GetHealth and property 3.10 Health (class version 4): the clock's path delay now, its offset and jitter ranges and the leader's changes, and per subscription a grade (0 off 1 OK 2 warn 3 fail), its lost, late, resyncs and seconds missing over the last minute, its tightest headroom over the last 10 s and the times it went missing; never raised
- the extension's method 3.13 GetClockHistory (class version 4): the clock's points, one a second, at most 300, newest first
- the extension's method 3.14 GetEvents and event 3.2 EventAdded (class version 4): the event log, at most 256 events, newest first, each with the version of the kinds' numbering (1), its kind (1 engine started, 2 engine stopping, 3 route changed, 4 leader changed, 5 alert raised, 6 alert cleared), endpoint, source (aes70, patch-file, engine) and text; a later version only adds kinds
- the receive counts read by GetCounters, and the rule for a dropout (audio not played for 20 ms or more while receiving, at most one history line every 10 s), are Anyway Route's own
- a subscription's flag 512 (resyncing): set while receiving when the playout jumped 3 times or more in the last 10 s (a window of 10 to 11 s, as sampled), cleared when no jump is left in that window or when it stops receiving, said in the history both ways
- the adaptation data formats "anyway-route-stream 1" and "anyway-route-send 1" are Anyway Route's own, not taken from AES70's AES67 adaptation
- a send's fine state numbers (SendFine's order, 0 disabled to 10 conflict, and 11 halted because another origin announces its name) and flag bits (1 high latency, 2 own clock, 4 packets failing, 8 serving as the PTP master, 16 another origin announces its name) are Anyway Route's own; 11 and 16 are the sound card's, and Anyway Route's engine never sets them
- the device state codes (1 needs a wired network, 2 no input device; 16 to 19 kept for the card) and their texts are Anyway Route's own
- the device manager's operational state is NormalOperation with no details when there is no device state, else Fault with the codes as big-endian 16-bit numbers, in code order, as its details
- a send's re-pick is the extension's method RepickSendGroup (3.5), which gives it a group the engine picks, not one the controller names
- an output endpoint's map is read as the send's sources: stream channels 1 to n, each once, n at most 8, each port an input port; its external ID given to AddEndpoint is not used, nor its adaptation data unless the host takes a send's address from it (the sound card)
- a send's adaptation data given to AddEndpoint, for a host that reads it: "anyway-route-send 1", "name: " (not used: the label names the send), then optional "group: " (a.b.c.d or a.b.c.d:port), "port: ", "session: " (1 to 4294967295) and "identity: " (not used), each once; numbers are plain decimal digits (no sign, no leading zero); malformed text is ParameterError; a group that is not multicast or that Paradiso refuses or keeps (224.0.0.0/24 and 224.0.1.0/24, the control blocks; 239.255.255.255 and 224.2.127.254, SAP), a port 0, 319, 320 or 9875, or session 0 is ParameterOutOfRange
- every call that changes what a controller sees (the transport's endpoint edits and ResetEndpointCounterSet, RepickSendGroup, every device manager setter) asks the face's Access with the request's session before its input is checked; an Access that does not allow locks has the face's objects built not lockable; Anyway Route's engine uses Open, which refuses nothing and allows locks
- the transport object answers GetOwner and GetPath as anyway-control-device's agents do: the block holding it (the root block, 100), and a path from the root block's member down that leaves the root block out
- ErrorHalt's error codes are Anyway Route's own: 1 a name conflict, 2 a format the engine cannot play, 3 a send's format the engine cannot send, 4 a send's address another origin announces, 5 a send halted because another origin announces its name (the sound card's, with strict names)
- a send's endpoint status: disabled reads NotReady, opening Connected, sending Running, an unsendable format ErrorHalt 3, a conflict ErrorHalt 4, a name conflict with strict names ErrorHalt 5, and every other state (no network, needs a wired network, no PTP clock, no input device, an input beyond the device's, failed) Ready
- GetMaxChannelsPerEndpoint answers one number for both directions, a subscription's 64; a send takes at most 8, and a ninth channel in a send's map is ParameterOutOfRange
- AddEndpoint does not use the stream mode it is given, in either direction: a subscription's comes from its description, a send's from its stored format
- a send has no second path: AddEndpoint of an output endpoint with a non-zero redundant set ID is ParameterOutOfRange
- with two paths, each path's endpoint reads as its subscription's while that path brings the stream, and Ready while it is down and the subscription receives on the other; a second path's endpoint reads NotReady while it is not played; the flags 32 (second path not played), 128 (first path down) and 256 (second path down) are Anyway Route's own
- an endpoint's counter set ID is its endpoint ID as four big-endian bytes; its counters have IDs 1 to 4
- a reset's offset is dropped when the counters are of another open of the send (they start from zero at each), and for one counter when it reads below its offset: a counter falls only at a reset or a reopen
- ResetEndpointCounterSet resets the whole set and does not use its second input
- the controller port is 65000 by default, as Primo Mobile's virtual amp
- the web listener lets in the pages of the engines found by DNS-SD and its own (anyway-control-net's OriginPolicy::Listed, an OriginList of at most 256, set again at each change of the engines found): each engine's page by address, by its SRV host and by the computer name read from anyway-dns's <computer>-mdns.local, on the port bound, and http://anyway.local:8080 while an engine (this one, or one found that announces itself its holder) holds that name; only hosts that pass the Host rule, not loopback nor localhost, are listed; names that are not ASCII are left out; each origin given to --allow-page is listed too
