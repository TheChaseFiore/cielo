# Running Anyway Route as a service

An engine on a box nobody logs in to has to come back by itself: after a crash, after a hang,
after a power cut, and when the network gives it another address. This document says what the
program does for that, and how to put it under each system's supervisor. The unit files are in
[`dist/`](../dist).

## What the program does

- **Waits for its network.** `--interface` takes an IPv4 address or an interface's name
  (`eth0`, `en0`, `Ethernet`, as the system lists it). At start the engine waits up to
  `--wait-interface` seconds (60 by default) for the address to be there, says once that it is
  waiting, and then starts; if it never comes, the program ends with an error, for the
  supervisor to start it again. `--wait-interface 0` does not wait. Loopback is not taken by
  name: give `127.0.0.1`.
- **Follows its address.** Given a name, the engine takes the interface's address and looks at
  it every 2 s. When the interface holds another address (a DHCP renewal to a new one, a
  link-local 169.254.0.0/16 fallback when no DHCP server answered, or a DHCP address after that
  fallback), and two looks running agree, the engine stops (its sends are withdrawn, as at
  Ctrl-C) and starts again on the new address, with the patch restored, in the same process. A
  routable address is preferred to a link-local one; the address in use is kept while it is
  held. An interface with no address (a cable pulled) is not a change: the engine waits for the
  address to come back, as it always has. Given an address, the engine never changes it.
- **Watches itself.** A watchdog thread looks once a second at the engine thread's heartbeat
  (one number the engine pass writes each round, about 20 a second; nothing is allocated and no
  lock is taken for it) and at the main loop's (the loop that also serves AES70 and the page).
  When either has not gone round for `--watchdog` seconds (30 by default; 0 for none), or the
  engine thread has ended, the program says why, on stderr and in the history when it can, and
  ends with **status 70**, so that the supervisor starts it again. The heartbeat is written when
  a pass is done, not when it begins: a pass that faults every time (and recovers) does not beat,
  and is ended too. Between two engines (an address changed) the time with none counts against
  the same limit, so a stop or a start that hangs is caught as well. Before the first engine (the
  program starting, or waiting for its address) nothing is judged: that wait has its own bound.
  With no supervisor (a program started by hand) a watchdog that trips just ends the program;
  give `--watchdog 0` there if that is not wanted.
  *Not verified:* on Windows, whether the clock the watchdog reads (`Instant`) goes on counting
  while the machine sleeps. If it does, the first look after waking finds the heartbeats old and
  ends the program; on Linux and macOS it does not count sleep.
- **Speaks systemd's notify protocol.** Under a unit of `Type=notify` the program sends
  `READY=1` once the engine runs, `STATUS=` lines (waiting for an address, running on an
  address, starting again), `STOPPING=1`, and, with `WatchdogSec=`, `WATCHDOG=1` at half that
  period, only while the program is healthy by that same half period: an engine running with
  both heartbeats younger than it, or a gap between engines shorter than it. None is sent before
  the first engine, none while it is hung, and none once the watchdog thread itself has stopped,
  so systemd ends the program in each case: within one `WatchdogSec` of its being hung by half
  of it (with the unit's 60 s, hung at 30 s and ended by 90 s after its last heartbeat at the
  latest). `--watchdog 0` keeps the program from ending itself, not systemd's watchdog: the
  keep-alives follow the same rule. The protocol is one datagram to the Unix socket `$NOTIFY_SOCKET`
  names; the program writes it itself, with no library. Off systemd nothing is sent.
- **Recovers its patch file.** A damaged or missing `patch.toml` is read from
  `patch.toml.previous` (see [patch-file.md](patch-file.md)), said on stderr, in the history and
  as an alert on the page. One edited by hand with its checksum line left in is read as it is,
  with a warning.
- **Keeps its state where it is told.** `--state-dir DIR` holds the patch file, its previous
  copy and its lock; `--log-dir DIR` the history log.
  `--read-only` and `--pinned` write nothing beside the patch file (see below).

## systemd, as a system service (Linux)

[`dist/systemd/anyway-route.service`](../dist/systemd/anyway-route.service):

```sh
sudo install -m 0755 anyway-route /usr/local/bin/anyway-route
sudo install -m 0644 dist/systemd/anyway-route.service /etc/systemd/system/
echo 'ANYWAY_ROUTE_ARGS=--interface eth0' | sudo tee /etc/default/anyway-route
sudo systemctl daemon-reload
sudo systemctl enable --now anyway-route
journalctl -u anyway-route -f
```

Put every other option for this machine in `ANYWAY_ROUTE_ARGS` (`--device`, `--name`,
`--metrics 9100`, ...). What the unit does, and why:

| Setting | Why |
|---|---|
| `Restart=always`, `RestartSec=1`, `StartLimitIntervalSec=0` | Started again a second after any end (a crash, status 70, no address), and never given up on; each start says why in the journal. |
| `Type=notify`, `WatchdogSec=60` | systemd knows when the engine runs, and ends it if its keep-alives stop. |
| `TimeoutStartSec=180` | Room for `--wait-interface` and the start. |
| `Wants=`/`After=network-online.target` | Starts after the network is configured, where the system says so; the engine waits for its address anyway. |
| `DynamicUser=yes`, `SupplementaryGroups=audio` | Its own user, which can open the sound devices (ALSA) and nothing of anyone else's. |
| `StateDirectory=anyway-route` | `/var/lib/anyway-route`, the `--state-dir`: the patch file and its copies. |
| `RuntimeDirectory=anyway-route`, `RuntimeDirectoryPreserve=restart`, `--log-dir /run/anyway-route` | The history log in RAM, so the flash is not written for it (the journal keeps the same lines); kept across restarts (the watchdog's among them), cleared at a reboot; at most 2 MiB, as it is rotated at 1 MiB. To keep it on disk, a drop-in can set `ExecStart=` again with `--log-dir /var/log/anyway-route`, and `LogsDirectory=anyway-route`. |
| `Environment="ANYWAY_ROUTE_ARGS=--interface eth0"` | A default for a machine with no `/etc/default/anyway-route`. Quoted whole: unquoted, systemd would end the value at the space and the program would be started with no interface. |
| `AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_SYS_NICE`, `LimitRTPRIO=95` | PTP's ports 319 and 320, and real-time priority for the send and receive threads. This replaces `setcap` on the binary, which had to be done again after every build; a sender without real-time priority under load runs late. |
| `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`, `NoNewPrivileges=yes`, `ProtectKernelTunables=`, `ProtectKernelModules=`, `ProtectKernelLogs=`, `ProtectControlGroups=`, `RestrictNamespaces=`, `LockPersonality=`, `SystemCallArchitectures=native`, `RestrictAddressFamilies=...` | Nothing else on the machine is written or reachable. Not `RestrictRealtime=` (the engine uses real-time priority), and not `ProtectClock=` (it blocks `ntp_adjtime`, which the engine reads the clock's state with, and implies a `DeviceAllow=` that shuts out the sound devices). |
| `MemoryMax=256M` | A backstop well above the engine's bounded worst case. On a board with 256 MB or less, lower it, with a `MemoryHigh=` under it, in a drop-in. |

Hardware timestamping, when the engine comes to use it, will need `CAP_NET_ADMIN` as well. With
systemd 254 or later, `RestartSteps=` and `RestartMaxDelaySec=` (in the unit, commented) start a
fault that keeps coming back more slowly; older releases do not know them.

A system service plays through ALSA directly. On a desktop whose sound goes through PipeWire or
PulseAudio, use the user service below.

## systemd, as a user service (Linux desktop)

[`dist/systemd/user/anyway-route.service`](../dist/systemd/user/anyway-route.service): the
same restart, notify and watchdog settings, running as the logged-in user with that user's
sound devices and the patch at the default place.

```sh
install -m 0755 anyway-route ~/.local/bin/anyway-route
install -D -m 0644 dist/systemd/user/anyway-route.service ~/.config/systemd/user/anyway-route.service
mkdir -p ~/.config/anyway-route
echo 'ANYWAY_ROUTE_ARGS=--interface eth0' > ~/.config/anyway-route/service.env
systemctl --user daemon-reload
systemctl --user enable --now anyway-route
loginctl enable-linger "$USER"     # to start at boot, before anyone logs in
```

A user service cannot be given capabilities. Two things then need the system's help, once:

- **PTP's ports 319 and 320.** Either `sudo setcap cap_net_bind_service,cap_sys_nice+ep
  ~/.local/bin/anyway-route` after each install (the old way), or let every user bind ports from
  319 up: `echo 'net.ipv4.ip_unprivileged_port_start=319' | sudo tee
  /etc/sysctl.d/50-anyway-route.conf && sudo sysctl --system`.
- **Real-time priority.** The unit's `LimitRTPRIO=95` is held to the hard limit the system
  gives the user: for example `@audio - rtprio 95` in `/etc/security/limits.d/audio.conf`, with
  the user in the `audio` group.

## launchd (macOS)

[`dist/launchd/audio.anyway.route.plist`](../dist/launchd/audio.anyway.route.plist), as a
LaunchAgent: it runs as the logged-in user, with that user's sound devices, from login.

```sh
mkdir -p ~/Library/Logs/anyway-route
# Edit the interface (en0) and the path to the binary in the file first.
sed "s|HOME_FOLDER|$HOME|g" dist/launchd/audio.anyway.route.plist > ~/Library/LaunchAgents/audio.anyway.route.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/audio.anyway.route.plist
launchctl print gui/$(id -u)/audio.anyway.route
```

`KeepAlive` starts it again whenever it ends; `ThrottleInterval` 2 s between starts (launchd's
own default is 10 s). Its output goes to `~/Library/Logs/anyway-route/output.log` (launchd
needs the whole path, so the install writes the home folder in; a file in a folder of the
user's own, not in the shared `/tmp`). launchd does not rotate it; the history log is beside the
patch file, as without launchd, and is rotated at 1 MiB. macOS lets any user bind ports under 1024, so PTP needs no
capability here.

**To start at boot, before a login** (a headless Mac), make it a LaunchDaemon: copy it to
`/Library/LaunchDaemons/` (owned by root, mode 0644), add a `UserName` key naming the user to
run as, add `--state-dir` and the folder to its `ProgramArguments` (a daemon has no home's
Application Support), and load it with `sudo launchctl bootstrap system
/Library/LaunchDaemons/audio.anyway.route.plist`. Whether every sound device is usable from a
daemon before a login depends on the device's driver (not verified).

launchd has no notify protocol: the program's own watchdog (status 70) and `KeepAlive` do the
work.

## Windows (a later step)

The program cannot run as a Windows service yet: that needs a service entry point (the service
control manager's start, stop and status calls) in the binary, which is a later step. Until
then, a scheduled task started at boot and started again when it ends is the nearest thing
(not tested):

```powershell
$a = New-ScheduledTaskAction -Execute 'C:\Program Files\Anyway Route\anyway-route.exe' -Argument 'run --interface Ethernet'
$t = New-ScheduledTaskTrigger -AtStartup
$s = New-ScheduledTaskSettingsSet -RestartCount 9999 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit 0
Register-ScheduledTask -TaskName 'Anyway Route' -Action $a -Trigger $t -Settings $s -User 'NT AUTHORITY\LOCAL SERVICE'
```

Task Scheduler waits at least a minute between restarts.

## Read-only and pinned

For a device whose storage should not, or cannot, be written:

- **`--read-only`**: nothing is written beside the patch file. Changes from controllers are
  made and used, but kept in memory only, and lost at a restart; the page shows an alert that
  says so ("changes are kept in memory only"). An engine started again on a new address keeps
  them, in the same process. No history log is written unless `--log-dir` names a folder, and no
  lock file is made (one already there is used). For a rental or demo box, or a read-only root
  whose patch is set up for the day.
  *Why in memory, and not refused:* refusing every change is what `--pinned` is for; the useful
  thing a device that cannot write can still do is take the day's patch from a controller, as
  long as everyone is told it will not survive a restart. A read-only root used to give the
  worst of both: every change refused with "the patch could not be saved", and nothing said
  before a change was tried.
- **`--pinned`**: the patch file decides. Changes from controllers are refused (they answer
  Locked, and the page says "the engine's patch is pinned"), nothing is written beside the file,
  and what the engine learns as it runs (a stream's moved address, its identity) is kept in
  memory only. The page lists it among the alerts at level **info** ("pinned"), a choice made
  when the box was set up, not a fault: it does not make the engine unhealthy, and is not a
  warning. The file must be there (or its previous copy, which is then read): the program ends
  with an error otherwise. For an installer's box whose patch is part of
  its image.

Both are for this run only and never saved. Without either, a read-only filesystem still
refuses each change with the reason, as before.

## Small devices

What these features cost: the watchdog is one thread that wakes once a second and reads three
numbers; the engine pass writes one number a round; following an address lists the interfaces
once every 2 s (one `getifaddrs`) on the main loop; the notify protocol is one datagram per
state and one every half `WatchdogSec`. A save writes the patch file (a few KB) once and syncs
it, gives the old file its second name (no bytes written), and syncs the folder: two syncs per
save, at a person's pace, and for values the engine learns, at most once a second per
subscription and only when they change. The saves are made under the core's lock (which the
engine pass and AES70 take too, not the audio threads); how long a sync takes on a given card is
not measured here, and is one reason the watchdog's limit is generous. No dependency was added
for any of it.
