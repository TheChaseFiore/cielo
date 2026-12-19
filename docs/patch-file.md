# The patch file

Anyway Route remembers what it receives and what it sends in one TOML file, `patch.toml`.
The engine reads the file once, when it starts. Changes made to the file while Anyway Route is
running are not noticed, and the next save from Anyway Route replaces them. Edit it only with
Anyway Route stopped. Each save writes a temporary file and syncs it to the disk; gives the
current file a second name, `patch.toml.previous.tmp` (a hard link, so no bytes are written for
it; on a filesystem without hard links, a synced copy); renames the temporary over
`patch.toml`; then renames `patch.toml.previous.tmp` over `patch.toml.previous`; and syncs the
folder. A power cut leaves either the old file or the new one, whole, and a previous copy, whole
(between the two renames, one save older). `patch.toml` and `.previous` are never two names for
one file: a save that fails before its first rename leaves both as they were. That is two syncs a
save. A temporary left by a save that failed is removed.

**The checksum line.** A save ends the file with one comment line:

```text
# crc32 0be1d82b: written by Anyway Route over the lines above; remove this line if you edit the file by hand
```

the CRC-32 (the zlib one) of every byte above it. Being a TOML comment, it is read past by every
Anyway Route, older ones too. When the file is read, a last line that starts with `# crc32 ` is
checked. A file that does not match it, but still reads as a patch and passes every check below,
is read as it is: almost always it was edited by hand with the line left in. Anyway Route says so
on stderr, in its history and with an alert of level warn ("the patch file was edited by hand
(or damaged and still whole): read as it is"), and the next save writes a fresh line. A file
without the line (written by hand, or by an Anyway Route before it) is read as it is, and says
nothing. Damage that a power cut or a worn card really leaves (a file cut short, a block of
zeros or of garbage) does not read as a patch, and is treated as damaged (below). It is not a
signature.

**One engine to a store.** The engine locks the store when it starts (an advisory lock on
`patch.toml.lock`, beside the file) and keeps the lock until it stops; the system lets it go if
the engine crashes. A second engine on the same patch file refuses to start and says which file.
The lock file is left behind and may be deleted when no engine runs. On Windows the lock is the
file held open with no sharing. With `--read-only` or `--pinned` no lock file is made: one
already there is used, and without one the engine says it is not locked.

**Where it is.** `anyway-route run --state-dir DIR` keeps the patch file, its previous copy and
its lock in `DIR` (`DIR/patch.toml`), in place of `--patch`; `--log-dir DIR` puts the history
log there. See [service.md](service.md).

Default places: macOS `~/Library/Application Support/Anyway Route/patch.toml`; Linux
`$XDG_CONFIG_HOME/anyway-route/patch.toml` (or `~/.config/anyway-route/patch.toml`); Windows
`%APPDATA%\Anyway Route\patch.toml`; elsewhere `patch.toml` in the current folder, unless the
app gives its own path.

**Saved under the old name.** Before it was Anyway Route this program was called Cielo and kept
the file in `Cielo/patch.toml` (macOS, in Application Support), `cielo/patch.toml` (Linux, same
folder as above) or `Cielo\patch.toml` (Windows, in `%APPDATA%`). When `anyway-route run` is given
no `--patch`, finds nothing at the new place and a file at the old one, it copies that one file
to the new place (the old file is left where it is, and its `.previous`, `.v1` and history log are
not copied) and says so in its start lines. The file's contents did not change with the name, so
it loads as it did. Once there is a file at the new place the old one is never looked at again.

**The history log.** `anyway-route run` also writes its history, one line per event, to the patch's
path with the extension `log` (`patch.log` beside `patch.toml`), or to `patch.log` in
`--log-dir`; with `--read-only` or `--pinned`, only to `--log-dir`. Past 1 MiB the file is renamed
with `.1` added (`patch.log.1`, replacing an older one) and a new one is started. A log that
cannot be written is said once in the history; the engine carries on without it.

**Versions.** This is version 2. A version 1 file (receiving only) is read as it is, with every
field it had unchanged and no inputs and no sends, and the next save writes it as version 2;
that save keeps the version 1 file as `patch.toml.previous` (a later save replaces it) and,
once, writes its exact bytes to `patch.toml.v1` beside it (through a temporary file, so the copy
is whole or absent). Anything already at that path is never touched, and the history says the
bytes were not copied; if the copy cannot be written the save fails and `patch.toml` is left as
it was. A migrated file is not given a send: only a patch file made
for the first time gets the default send. A file with a version above 2 is refused.

**Going back to an older Anyway Route.** An Anyway Route that only knows version 1 cannot read a version 2
file: it starts with an empty patch, says so, and does not overwrite the file. To return to it,
stop Anyway Route and copy `patch.toml.v1` (the exact version 1 bytes, kept at the first save) over
`patch.toml`; whatever was added since (every send, and any change to subscriptions) is lost.

A field this Anyway Route does not know, in a version 2 file, is read past and dropped at the next
save. That is why a field that may not be dropped raises `version` (see Frozen).

**A damaged file.** If the file cannot be read for damage (it cannot be read from the disk, is
not UTF-8, is not TOML, or contradicts itself: for example two
subscriptions on one output, a repeated id, a channel of 0, two sends with one group, or a send
that takes an input the device does not have), Anyway Route reads `patch.toml.previous` in its
place, which holds the patch as it was before the last save: at most the last change is lost.
It then moves the damaged file aside to `patch.toml.damaged` (or `.damaged.1` up to
`.damaged.8`, never over an earlier one), saves the patch as `patch.toml` again, and says all of
it loudly: on stderr at start, in its history, and as an alert ("the patch file was damaged: the
engine runs on its previous copy") that stands on the routing page until the engine is started
again. With `--read-only` or `--pinned` the previous copy is read the same way but nothing is
moved or written. If the damaged file cannot be moved aside, the engine runs on the previous
copy's patch and refuses every change, so the damaged file is left alone; the alert says so.

If the previous copy cannot be read either, or there is none, Anyway Route starts empty, says
why in its history and with an alert of level fail ("the patch file cannot be read"), refuses
every change, and never saves over the file.

**A missing file.** If `patch.toml` is not there but `patch.toml.previous` is and can be read,
Anyway Route runs on the previous copy and saves it as `patch.toml` again, saying so as for a
damaged file. That is how a recovery cut short (the damaged file moved aside, then the power lost
or the disk full before the patch was written again) still finds the patch, and how a pinned
engine whose image holds only the previous copy runs on it. To start afresh, remove
`patch.toml.previous` too. If the previous copy is there but cannot be read, Anyway Route starts
with a new patch, and leaves that copy as it is (no save replaces it) until the first change a
person makes, so that an empty start never takes the place of a copy someone may still mend.
Each step of a save and of a recovery has been checked to leave one of these states.

**A file from a newer Anyway Route** is not damage: Anyway Route does not read the previous copy
in its place. It starts empty, says why, and never saves over it, so the newer Anyway Route
finds it as it left it. A file that says a newer version but does not match its own checksum
line is taken for damage: its version number is more likely the damage than a newer program's.

**Channel, output and input numbers start at 1.**

**Limits:** a subscription's `name`, `label` and `identity`, and each name in `outputs`, hold
at most 255 characters; `name`, `label` and `identity` hold no control characters (no newlines
or tabs); a send's `name` and `format.encoding` hold at most 255 characters and no control
characters, and the `name` is not empty; each name in `inputs` holds at most 255 characters; a
path's `sdp` holds at most 4096 bytes. A file past these limits cannot be read (see
above). Output names longer than 255 characters, as a sound device reports them, are cut when a
patch is first made.

## Frozen

**Version 2 is frozen from the first beta.** Anyway Route's own tests hold it to that from now on
(see Tests below). Frozen means this.

*What never changes in version 2:*

- The name, type, meaning and unit of every field in the tables below, and which of them may
  be left out and what a missing one means (its default).
- The table layout: top-level fields, `[[subscription]]` with its `[[subscription.map]]` and
  `[[subscription.path]]`, `[[send]]` with `[send.format]`. The file is TOML, read as UTF-8.
- Every rule that refuses a file: the limits (255 characters, 4096 bytes of `sdp`, 32
  subscriptions, 16 sends, 8 sources, channel counts), the control-character rule, the
  uniqueness rules (ids, outputs, groups, session ids, uids, names) and the rule that a
  version above 2 is refused. They are not tightened, because a file that loads today must
  keep loading. They are not loosened either, because a file a later Anyway Route wrote under looser
  rules could not be read by an earlier one.
- Any file that this or an earlier Anyway Route can read or write as version 1 or 2 is read by every
  later Anyway Route with the same patch as a result. The fixtures under `crates/anyway-route-core/tests/fixtures/`
  are such files; none is ever edited or removed, and a test pins each one's length and SHA-256.
- The way back: the exact version 1 bytes kept as `patch.toml.v1`, and `patch.toml.previous`.

*What may be added in a compatible way, still as version 2:* a new optional field (a key with
a default, or a new optional table) whose absence means what every Anyway Route before it did, and
which an earlier Anyway Route can drop at its next save without harm: a hint or a cache, not
something the user chose and would lose. The addition must be written in this document, in
the CHANGELOG, in a new golden file (a new file beside the existing ones; an existing golden
is not edited except to add the new field where the new Anyway Route writes it) and in a fixture that
uses it. Anything else is not compatible and is a new version: a field that must not be
dropped, a changed meaning or range, a new required field, a new refusal rule, or a changed
default.

*How a version 3 would be introduced.* Only when something cannot be added compatibly. A
Anyway Route that writes version 3 must: read versions 1, 2 and 3 (`Patch::migrate` brings each up to
date, and its fixtures stay); keep the exact version 2 bytes as `patch.toml.v2` at the first
save after migrating, once, never touching an existing copy, as it does for `.v1` now; add a
`tests/fixtures/v3/` folder and a migration test from version 2 as thorough as the one from
version 1 (`store.rs`, tests on version 1 files); document the way back to an Anyway Route that knows
only version 2, which cannot read a version 3 file and starts empty without overwriting it; and
move the golden "what a save writes" tests to version 3, leaving every version 2 fixture a
load-and-migrate fixture. An Anyway Route that knows only 2 refuses a 3 as it refuses any newer
version, and says so in its history.

*What frozen does not cover:* the exact spacing, quoting and key order the TOML writer
produces (they come from the pinned `toml` crate: a change in them that still reads as the same
patch is fine, but it fails the golden test on purpose, so it is looked at and the golden
files are made again by a person); the checksum line at the end (a comment, added after the
first beta: the goldens were made again for it, and the frozen fixtures, which have none, still
load); the files `patch.log`, `patch.toml.lock` and `patch.toml.damaged`; and the
AES70 face, which has its own rules in [aes70.md](aes70.md).

*Tests.* `crates/anyway-route-core/tests/patch_file_golden.rs` pins, byte for byte (the goldens, in
`tests/golden/v2/`, the only files a person regenerates), what a save
writes for a new patch, a patch using every field and a migrated version 1 file; loads every
fixture of every version; and checks each version 2 fixture round-trips byte for byte. The
migration from version 1, the `.v1` copy and the way back are tested in `store.rs`. The parser
`Patch::parse_file` is fed hostile input (oversize, deep, duplicate keys, huge arrays,
non-UTF-8 bytes, control characters) in `patch.rs`, and is fuzzed: `fuzz/` (see its README),
which CI runs for 60 s on a seed corpus made from the fixtures.

## Top level

| Field | Meaning |
|---|---|
| `version` | File format version. This is 2. A larger number is refused; 1 is migrated (see Versions). |
| `name` | The engine's name, shown by the AES70 device manager. |
| `device` | Part of the sound device's name. Left out means the default output. `anyway-route run` without `--device` opens this one; with a `--device` that differs, it opens that one and saves it here, with a history line. |
| `outputs` | One name per output of the device, fixed when the device was first chosen. |
| `input_device` | Part of the sound input device's name. Left out means the default input. |
| `inputs` | One name per input of the input device, fixed when the device was first chosen. A send's `sources` count these from 1. Empty when the file came from version 1 and no input device has been chosen since. |
| `default_send_decided` | Whether the default send has been settled (see The default send). A file without it reads as `true`. |
| `last_id` | The highest ID ever used, by a subscription's endpoint or by a send. New IDs start above it, so an ID is never reused, and a send's `id` is never a subscription's. If it is missing or too low, Anyway Route raises it to the highest ID in the file. |

## `[[subscription]]` (at most 32)

| Field | Meaning |
|---|---|
| `id` | 1 and up. The AES70 endpoint ID of path 1. |
| `label` | A name for people. |
| `name` | The stream's session name (the SDP `s=` line), matched exactly. |
| `identity` | Optional. Extra identity of the stream's sender. |
| `enabled` | Whether the engine should receive it. |
| `last_ptp` | Whether it was last timed by PTP. |
| `redundant_set` | 0 = none; subscriptions sharing a number are one redundant stream. |
| `[[subscription.map]]` | One `output` and `channel` per entry: stream channel `channel` is played on output `output`. An output appears in only one subscription, and once per map. |
| `[[subscription.path]]` | One or two paths; the engine runs the first. `endpoint` is its AES70 endpoint ID (path 1's equals `id`); `sdp` is the last known description of the stream. |

## `[[send]]` (at most 16)

One stream the engine sends from the input device.

| Field | Meaning |
|---|---|
| `id` | 1 and up, from the same counter as the subscriptions' IDs (see `last_id`). |
| `uid` | 32 hexadecimal digits, made once when the send is made and never changed. Two sends never have one. |
| `session_id` | The SDP session id (the number in the `o=` line), 1 to 4294967295, made once and never changed. Two sends never have one. |
| `name` | The stream's session name (the SDP `s=` line). Only a rename changes it; renaming the engine does not. Two sends never have one name. |
| `enabled` | Whether the engine should send it. |
| `group` | The IPv4 multicast group (a file with any other address cannot be read), picked from 239.69.0.1 to 239.69.255.254 so that no other send has it and no stream the engine has seen announced uses it. It never changes by itself: only a person re-picking it (over AES70, see [aes70.md](aes70.md)) gives it a new one, picked the same way. Two sends never have one. |
| `port` | The UDP port, 1 to 65535. Anyway Route makes it 5004. |
| `sources` | The inputs the stream carries, 1-based, in the order of its channels: 1 to 8 of them, each an input in `inputs`. An input may be picked by more than one send, and the same input may appear more than once in one send. |
| `[send.format]` | `encoding` (`"L24"`), `sample_rate` (48000) and `frames_per_packet` (48, which is 1 ms at 48 kHz). Any field left out takes that value. A format this Anyway Route cannot send is kept as it is, not refused. |

**The default send's address** is picked when the store is made (or when its inputs are
first known), before discovery has run, so the rule that a group be one no announced stream uses
cannot apply to it: only the groups of the store's own sends are avoided. If another stream is
announced at its address, it reads `conflict` (see [aes70.md](aes70.md)) and is given another
with the re-pick, as any send is.

**The default send.** One send is made for a store that has never had one, at the first moment
both are known: the sound input device's inputs and the computer's name (the send's `name`).
That is when the store is made, if the program gives both then; otherwise when a later start
gives them, or when the inputs are set later by the program. It takes `sources = [1, 2]`
(`[1]` if the device has one input) and `enabled = true`. If the store already holds a send
when that moment comes (one a person added first), none is made and nothing is said: the
endpoint is on air already. If the inputs are known and there are none, no send is made and
that is said once in the history. A start that cannot save the change makes none and says so;
the next start that can save makes it, so the send that is used is always the one in the file. A store made while the inputs
are not known (for example by a program that does not know them) has none, and
`default_send_decided = false`, until then. `default_send_decided` is the top-level field that
records this: false only in such a store, and once true it never becomes false, so a default
send that was deleted is not made again. A file without the field (from version 1, or version 2
without it) reads as true: a migrated file is never given a send.

## Example

```toml
version = 2
name = "Example Engine"
device = "Example Interface"
outputs = ["Out 1", "Out 2", "Out 3", "Out 4"]
input_device = "Example Interface"
inputs = ["In 1", "In 2"]
default_send_decided = true
last_id = 3

[[subscription]]
id = 1
label = "Stage left"
name = "Example Stage"
enabled = true
last_ptp = true
redundant_set = 0

[[subscription.map]]
output = 1
channel = 1

[[subscription.map]]
output = 2
channel = 2

[[subscription.path]]
endpoint = 1
sdp = "v=0\r\ns=Example Stage\r\n"

[[subscription]]
id = 2
label = "Talkback"
name = "Example Talkback"
enabled = true
last_ptp = false
redundant_set = 0

[[subscription.map]]
output = 4
channel = 1

[[subscription.path]]
endpoint = 2

[[send]]
id = 3
uid = "00112233445566778899aabbccddeeff"
session_id = 1234567890
name = "example-host"
enabled = true
group = "239.69.12.34"
port = 5004
sources = [1, 2]

[send.format]
encoding = "L24"
sample_rate = 48000
frames_per_packet = 48
```
