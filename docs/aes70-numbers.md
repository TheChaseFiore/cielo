# The extension's numbers

This is the one register of the member numbers in use in Anyway's own AES70 extension class,
**AnywayRouteSubscriptions** (class version 4; its class ID and members are described in
[aes70.md](aes70.md), "Anyway Route: the extension"). Every member is at level 3, the class's
own level; levels 1 and 2 are OcaRoot's and OcaAgent's.

## The rule

A new number is taken only by first adding its row here, in the same pull request that adds
the member. If two pieces of work want the same number, the row already here keeps it, and the
other takes the next free one. A number once released is never given to another member; a
member that goes keeps its row, marked withdrawn.

**Provisional.** The split of this class into AnywayDevice and AnywayEngine classes is under the
owner's review. Until 1.0 the members may be renumbered, or moved to another class, as that
review decides; this register then changes with them, and the class version rises.

## Methods

| ID | Member | Class version | Taken by |
|---|---|---|---|
| 3.1 | GetStates | 1 | #2 |
| 3.2 | GetHistory | 1 | #2 |
| 3.3 | GetSendStates | 2 | #14 |
| 3.4 | GetDeviceStates | 2 | #14 |
| 3.5 | RepickSendGroup | 2 | #14 |
| 3.6 | GetCounters | 2 | #13 |
| 3.7 | GetStreamsSeen | 3 | #32 |
| 3.8 | GetEngines | 3 | #32 |
| 3.9 | GetWebURL | 3 | #32 |
| 3.10 | GetClock | 3 | #32 |
| 3.11 | GetAlerts | 4 | #33 |
| 3.12 | GetHealth | 4 | #33 |
| 3.13 | GetClockHistory | 4 | #33 |
| 3.14 | GetEvents | 4 | #33 |

Next free: 3.15.

## Properties

| ID | Member | Class version | Taken by |
|---|---|---|---|
| 3.1 | States | 1 | #2 |
| 3.2 | SendStates | 2 | #14 |
| 3.3 | DeviceStates | 2 | #14 |
| 3.4 | Counters | 2 | #13 |
| 3.5 | StreamsSeen | 3 | #32 |
| 3.6 | Engines | 3 | #32 |
| 3.7 | WebURL | 3 | #32 |
| 3.8 | Clock | 3 | #32 |
| 3.9 | Alerts | 4 | #33 |
| 3.10 | Health | 4 | #33 |

Next free: 3.11.

## Events

| ID | Member | Class version | Taken by |
|---|---|---|---|
| 3.1 | HistoryAdded | 1 | #2 |
| 3.2 | EventAdded | 4 | #33 |

Next free: 3.3.
