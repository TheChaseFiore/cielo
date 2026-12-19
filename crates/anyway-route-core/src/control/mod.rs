// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The AES70 face of Anyway Route: the objects a controller talks to. The transport object holds the
//! subscriptions and the sends as endpoints of the standard class OcaMediaTransportApplication;
//! the extension object holds what the standard has no place for (fine states, device states,
//! the re-pick of a send's address, the event history); the device manager's operational state
//! follows the device states. Every edit goes through the core, which saves it before it is
//! answered. See docs/aes70.md.

pub mod access;
pub mod adaptation;
pub mod extension;
pub mod host;
pub mod sending;
pub mod transport;

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyway_control_device::model::object_numbers::SUBSCRIPTION_MANAGER;
use anyway_control_device::model::{
    OcaDeviceGenericState, OcaDeviceOperationalState, OcaStatus, OcaString,
};
use anyway_control_device::{Device, DeviceInfo, DeviceManagerHook, Handle, Limits, SessionId};
use anyway_control_net::device::{DeviceHandle, Server};
use anyway_control_net::web::WebOptions;

use crate::core::Notice;
use crate::send_state::DeviceState;
pub use access::{Access, Open};
pub use extension::{Extension, ORGANISATION_ID};
pub use host::{lock, Host, SharedHost};
pub use transport::Transport;

/// The port controllers connect to when none is given.
pub const DEFAULT_PORT: u16 = 65000;

/// Rules this face follows that neither the AES70 model nor anyway-control-device settles, one entry
/// per rule; do not present them as settled.
pub const PROVISIONAL: &[&str] = &[
    "the extension's class ID is OcaAgent's (1.2), then 65535, then the reserved byte 0 and the three organisation ID bytes packed into two 16-bit fields, then the class index 1: the layout follows the model's OcaClassAuthorityID (sentinel, reserved, organisation ID); the sentinel value and the packing are not confirmed against the text of the standard",
    "ORGANISATION_ID (FF FF FF) is a placeholder, not registered with the IEEE",
    "the extension's member IDs and wire layouts are Anyway Route's own, one rule per member below; members added keep the IDs of those before them",
    "the extension's method 3.1 GetStates and property 3.1 States",
    "the extension's method 3.2 GetHistory and event 3.1 HistoryAdded",
    "the extension's method 3.3 GetSendStates and property 3.2 SendStates (class version 2)",
    "the extension's method 3.4 GetDeviceStates and property 3.3 DeviceStates (class version 2)",
    "the extension's method 3.5 RepickSendGroup (class version 2)",
    "the extension's method 3.6 GetCounters and property 3.4 Counters (class version 2)",
    "the extension's class version is 4; the members marked version 2 here are the ones added after version 1 (GetStates, GetHistory, States and HistoryAdded), whose IDs are unchanged, those marked version 3 the ones added after version 2, and those marked version 4 (GetAlerts and Alerts, GetHealth and Health, GetClockHistory, GetEvents and EventAdded) the ones added after version 3",
    "the extension's method 3.7 GetStreamsSeen and property 3.5 StreamsSeen (class version 3): one entry per stream announced (name, origin address, session id, the host heard from, destination, channels, encoding, sample rate, packet time in microseconds, own), in the order of name, host and destination, a stream described twice in one announcement listed once, at most 256",
    "the extension's method 3.8 GetEngines and property 3.6 Engines (class version 3): every AES70 device found by DNS-SD but the engine itself (name, WebSocket URL, OCP.1 TCP address), in the order of name, at most 256; DNS-SD does not tell an Anyway Route engine from another device",
    "the extension's method 3.9 GetWebURL and property 3.7 WebURL (class version 3): http://, the address and port the web listener is bound to, then /; empty with --no-web, when the default port 8080 was taken, and when bound to 0.0.0.0; set at each start of the AES70 server; never raised",
    "a stream seen is the engine's own when its session id is one of its sends' at that send's group and port",
    "the extension's method 3.10 GetClock and property 3.8 Clock (class version 3): the engine's PTP clock in its domain (domain, role 0 no clock 1 leading 2 following 3 alone, locked, a Known bitset 1 leader identity 2 leader quality 4 own identity 8 own dataset 16 offset 32 jitter 64 steadiness 128 timestamping, the leader's identity priority1 class accuracy variance, the own identity and dataset priority1 priority2 class accuracy variance, offset and jitter in nanoseconds, steadiness as an offsetScaledLogVariance, timestamping 1 software 2 hardware); raised when anything but the offset's and the jitter's values changes (a change in whether each is known is raised)",
    "the extension's method 3.11 GetAlerts and property 3.9 Alerts (class version 4): the alerts raised now, oldest first (sequence, kind 1 clock unlocked 2 leader changed 3 silence 4 sync lost 5 resyncing 6 margin low 7 patch recovered 8 patch unreadable 9 changes not kept 10 pinned 11 patch edited, level 0 info 1 warn 2 fail, endpoint 0 for the engine, raised at, text); raised when one is raised or cleared; the rules and their times (docs/aes70.md, \"Health and alerts\") are Anyway Route's own",
    "an edit refused because the engine is pinned (`anyway-route run --pinned`) answers Locked",
    "the extension's method 3.12 GetHealth and property 3.10 Health (class version 4): the clock's path delay now, its offset and jitter ranges and the leader's changes, and per subscription a grade (0 off 1 OK 2 warn 3 fail), its lost, late, resyncs and seconds missing over the last minute, its tightest headroom over the last 10 s and the times it went missing; never raised",
    "the extension's method 3.13 GetClockHistory (class version 4): the clock's points, one a second, at most 300, newest first",
    "the extension's method 3.14 GetEvents and event 3.2 EventAdded (class version 4): the event log, at most 256 events, newest first, each with the version of the kinds' numbering (1), its kind (1 engine started, 2 engine stopping, 3 route changed, 4 leader changed, 5 alert raised, 6 alert cleared), endpoint, source (aes70, patch-file, engine) and text; a later version only adds kinds",
    "the receive counts read by GetCounters, and the rule for a dropout (audio not played for 20 ms or more while receiving, at most one history line every 10 s), are Anyway Route's own",
    "a subscription's flag 512 (resyncing): set while receiving when the playout jumped 3 times or more in the last 10 s (a window of 10 to 11 s, as sampled), cleared when no jump is left in that window or when it stops receiving, said in the history both ways",
    "the adaptation data formats \"anyway-route-stream 1\" and \"anyway-route-send 1\" are Anyway Route's own, not taken from AES70's AES67 adaptation",
    "a send's fine state numbers (SendFine's order, 0 disabled to 10 conflict, and 11 halted because another origin announces its name) and flag bits (1 high latency, 2 own clock, 4 packets failing, 8 serving as the PTP master, 16 another origin announces its name) are Anyway Route's own; 11 and 16 are the sound card's, and Anyway Route's engine never sets them",
    "the device state codes (1 needs a wired network, 2 no input device; 16 to 19 kept for the card) and their texts are Anyway Route's own",
    "the device manager's operational state is NormalOperation with no details when there is no device state, else Fault with the codes as big-endian 16-bit numbers, in code order, as its details",
    "a send's re-pick is the extension's method RepickSendGroup (3.5), which gives it a group the engine picks, not one the controller names",
    "an output endpoint's map is read as the send's sources: stream channels 1 to n, each once, n at most 8, each port an input port; its external ID given to AddEndpoint is not used, nor its adaptation data unless the host takes a send's address from it (the sound card)",
    "a send's adaptation data given to AddEndpoint, for a host that reads it: \"anyway-route-send 1\", \"name: \" (not used: the label names the send), then optional \"group: \" (a.b.c.d or a.b.c.d:port), \"port: \", \"session: \" (1 to 4294967295) and \"identity: \" (not used), each once; numbers are plain decimal digits (no sign, no leading zero); malformed text is ParameterError; a group that is not multicast or that Paradiso refuses or keeps (224.0.0.0/24 and 224.0.1.0/24, the control blocks; 239.255.255.255 and 224.2.127.254, SAP), a port 0, 319, 320 or 9875, or session 0 is ParameterOutOfRange",
    "every call that changes what a controller sees (the transport's endpoint edits and ResetEndpointCounterSet, RepickSendGroup, every device manager setter) asks the face's Access with the request's session before its input is checked; an Access that does not allow locks has the face's objects built not lockable; Anyway Route's engine uses Open, which refuses nothing and allows locks",
    "the transport object answers GetOwner and GetPath as anyway-control-device's agents do: the block holding it (the root block, 100), and a path from the root block's member down that leaves the root block out",
    "ErrorHalt's error codes are Anyway Route's own: 1 a name conflict, 2 a format the engine cannot play, 3 a send's format the engine cannot send, 4 a send's address another origin announces, 5 a send halted because another origin announces its name (the sound card's, with strict names)",
    "a send's endpoint status: disabled reads NotReady, opening Connected, sending Running, an unsendable format ErrorHalt 3, a conflict ErrorHalt 4, a name conflict with strict names ErrorHalt 5, and every other state (no network, needs a wired network, no PTP clock, no input device, an input beyond the device's, failed) Ready",
    "GetMaxChannelsPerEndpoint answers one number for both directions, a subscription's 64; a send takes at most 8, and a ninth channel in a send's map is ParameterOutOfRange",
    "AddEndpoint does not use the stream mode it is given, in either direction: a subscription's comes from its description, a send's from its stored format",
    "a send has no second path: AddEndpoint of an output endpoint with a non-zero redundant set ID is ParameterOutOfRange",
    "with two paths, each path's endpoint reads as its subscription's while that path brings the stream, and Ready while it is down and the subscription receives on the other; a second path's endpoint reads NotReady while it is not played; the flags 32 (second path not played), 128 (first path down) and 256 (second path down) are Anyway Route's own",
    "an endpoint's counter set ID is its endpoint ID as four big-endian bytes; its counters have IDs 1 to 4",
    "a reset's offset is dropped when the counters are of another open of the send (they start from zero at each), and for one counter when it reads below its offset: a counter falls only at a reset or a reopen",
    "ResetEndpointCounterSet resets the whole set and does not use its second input",
    "the controller port is 65000 by default, as Primo Mobile's virtual amp",
    "the web listener lets in the pages of the engines found by DNS-SD and its own (anyway-control-net's OriginPolicy::Listed, an OriginList of at most 256, set again at each change of the engines found): each engine's page by address, by its SRV host and by the computer name read from anyway-dns's <computer>-mdns.local, on the port bound, and http://anyway.local:8080 while an engine (this one, or one found that announces itself its holder) holds that name; only hosts that pass the Host rule, not loopback nor localhost, are listed; names that are not ASCII are left out; each origin given to --allow-page is listed too",
];

/// A clock giving (now_ms, unix_ms): the engine's monotonic milliseconds and the wall clock.
pub type Clock = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;

/// The device and its two objects.
pub struct Face {
    pub device: Device,
    pub transport: Handle<Transport>,
    pub extension: Handle<Extension>,
}

/// The device manager's model name; DNS-SD names the engine by it when its name is empty.
pub const MODEL: &str = "Anyway Route engine";

/// Builds the device: device manager named from the patch (a controller may rename it), model "Anyway Route engine", manufacturer
/// "Anyway Audio", version = the crate's. Every session may edit (`Open`).
pub fn build(core: SharedHost, clock: Clock) -> Face {
    build_with(core, clock, Arc::new(Open))
}

/// As `build`, every edit asking `access` first.
pub fn build_with(core: SharedHost, clock: Clock, access: Arc<dyn Access>) -> Face {
    let name = lock(&core).patch().name.clone();
    let mut info = DeviceInfo::default();
    info.model = MODEL.into();
    info.manufacturer = "Anyway Audio".into();
    info.name = name;
    info.version = env!("CARGO_PKG_VERSION").into();
    let mut device = Device::new(info, Limits::default());
    let manager = device.device_manager();
    let hook = NameHook {
        core: core.clone(),
        clock: clock.clone(),
        access: access.clone(),
    };
    device.with(manager, |m, _| m.set_hook(hook));
    let root = device.root();
    let clock_for_extension = clock.clone();
    let transport = device
        .add(
            root,
            transport::ROLE,
            Transport::new(core.clone(), clock, access.clone()),
        )
        .expect("a new device's root block takes members");
    let initial = operational_state(lock(&core).device_states());
    device.with(manager, |m, cx| m.set_operational_state(cx, initial));
    let locks = access.allows_locks();
    let extension = device
        .add(
            root,
            extension::ROLE,
            Extension::new(core, clock_for_extension, access),
        )
        .expect("a new device's root block takes members");
    // The device manager, the subscription manager and the root block are never lockable, as
    // in anyway-control-device 0.1.0-alpha.5 (alpha.6 made them lockable): a controller must not be able
    // to lock the whole device. The engine's own objects lock as before under `Open`.
    for ono in [manager.ono(), SUBSCRIPTION_MANAGER, root.ono()] {
        device.set_lockable(ono, false);
    }
    if !locks {
        // anyway-control-device runs the lock methods with no hook to ask: no object is lockable, so
        // no session can lock another out.
        let all: Vec<u32> = device.tree().objects().collect();
        for ono in all {
            device.set_lockable(ono, false);
        }
    }
    Face {
        device,
        transport,
        extension,
    }
}

/// Sends a set device name through the core: the name is the patch's, so it is kept only once
/// the patch file holds it. The save is one small file written in the server's task, as every
/// other edit over AES70 is.
struct NameHook {
    core: SharedHost,
    clock: Clock,
    access: Arc<dyn Access>,
}

impl DeviceManagerHook for NameHook {
    fn set_device_name(
        &mut self,
        from: Option<SessionId>,
        name: OcaString,
    ) -> Result<OcaString, OcaStatus> {
        self.access.edit(from)?;
        if name.trim().is_empty() {
            return Err(OcaStatus::ParameterError);
        }
        let (_, unix_ms) = (self.clock)();
        lock(&self.core)
            .set_name(unix_ms, name.clone())
            .map_err(transport::refused)?;
        Ok(name)
    }

    // The other setters keep anyway-control-device's answer (NotImplemented) for a session that may
    // edit; one that may not is told so first.
    fn set_device_role(
        &mut self,
        from: Option<SessionId>,
        _role: OcaString,
    ) -> Result<OcaString, OcaStatus> {
        self.access.edit(from)?;
        Err(OcaStatus::NotImplemented)
    }

    fn set_user_inventory_code(
        &mut self,
        from: Option<SessionId>,
        _code: OcaString,
    ) -> Result<OcaString, OcaStatus> {
        self.access.edit(from)?;
        Err(OcaStatus::NotImplemented)
    }

    #[allow(deprecated)]
    fn set_enabled(&mut self, from: Option<SessionId>, _enabled: bool) -> Result<bool, OcaStatus> {
        self.access.edit(from)?;
        Err(OcaStatus::NotImplemented)
    }

    fn set_message(
        &mut self,
        from: Option<SessionId>,
        _text: OcaString,
    ) -> Result<OcaString, OcaStatus> {
        self.access.edit(from)?;
        Err(OcaStatus::NotImplemented)
    }

    fn set_logging_enabled(
        &mut self,
        from: Option<SessionId>,
        _enabled: bool,
    ) -> Result<bool, OcaStatus> {
        self.access.edit(from)?;
        Err(OcaStatus::NotImplemented)
    }
}

/// The device manager's operational state for the device states: NormalOperation with no
/// details when there are none, else Fault with their codes as big-endian u16s. Provisional.
pub fn operational_state(states: &[DeviceState]) -> OcaDeviceOperationalState {
    if states.is_empty() {
        return OcaDeviceOperationalState {
            generic: OcaDeviceGenericState::NormalOperation,
            details: Vec::new(),
        };
    }
    OcaDeviceOperationalState {
        generic: OcaDeviceGenericState::Fault,
        details: states.iter().flat_map(|d| d.code().to_be_bytes()).collect(),
    }
}

/// Tells subscribed controllers what the notices say (property changes on the transport object,
/// the extension and the device manager's operational state, the history event). The core is locked only to take the notices and read
/// what they point at, never while the device is called. A value already raised, by a
/// controller's own edit or an earlier announce, is not raised again.
pub fn announce<H: Host>(
    dev: &mut Device,
    face: (Handle<Transport>, Handle<Extension>),
    core: &Mutex<H>,
) {
    let (transport, extension) = face;
    let (since, since_event) = dev.with(extension, |x, _| (x.told_seq(), x.told_event()));
    let (shown, device, lines, (seen, engines, clock), (alerts, events)) = {
        let mut guard = lock(core);
        let core: &mut H = &mut guard;
        let notices = core.take_notices();
        let changed = notices.iter().any(|n| {
            matches!(
                n,
                Notice::Endpoints | Notice::Status(_) | Notice::Sends | Notice::SendStatus(_)
            )
        });
        let shown = changed.then(|| {
            (
                transport::endpoints(core),
                transport::statuses(core),
                extension::states(core),
                extension::send_states(core),
            )
        });
        let device = notices
            .iter()
            .any(|n| matches!(n, Notice::Device))
            .then(|| {
                (
                    extension::device_states(core),
                    operational_state(core.device_states()),
                )
            });
        // A stream's own flag follows the sends, so the list is read again when they change.
        let seen = notices
            .iter()
            .any(|n| matches!(n, Notice::StreamsSeen | Notice::Sends))
            .then(|| extension::streams_seen(core));
        let engines = notices
            .iter()
            .any(|n| matches!(n, Notice::Engines))
            .then(|| extension::engines(core));
        let clock = notices
            .iter()
            .any(|n| matches!(n, Notice::Clock))
            .then(|| extension::clock(core));
        let alerts = notices
            .iter()
            .any(|n| matches!(n, Notice::Alerts))
            .then(|| extension::alerts(core));
        let events: Vec<_> = if notices.iter().any(|n| matches!(n, Notice::Event(_))) {
            core.events()
                .map(|l| l.since(since_event).map(extension::event_entry).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let lines: Vec<_> = if notices.iter().any(|n| matches!(n, Notice::History(_))) {
            core.history()
                .since(since)
                .iter()
                .map(extension::history_entry)
                .collect()
        } else {
            Vec::new()
        };
        (
            shown,
            device,
            lines,
            (seen, engines, clock),
            (alerts, events),
        )
    };
    let mut told = extension::Shown::default();
    if let Some((endpoints, statuses, states, sends)) = shown {
        dev.with(transport, |t, cx| t.tell(cx, endpoints, statuses));
        told.states = Some(states);
        told.sends = Some(sends);
    }
    if let Some((states, operational)) = device {
        let manager = dev.device_manager();
        dev.with(manager, |m, cx| m.set_operational_state(cx, operational));
        told.device = Some(states);
    }
    told.seen = seen;
    told.engines = engines;
    told.clock = clock;
    told.alerts = alerts;
    let any = told.states.is_some()
        || told.device.is_some()
        || told.seen.is_some()
        || told.engines.is_some()
        || told.clock.is_some()
        || told.alerts.is_some();
    if any || !lines.is_empty() || !events.is_empty() {
        dev.with(extension, |x, cx| x.tell(cx, told, (lines, events)));
    }
}

/// Where the face is served: OCP.1 over TCP, and, when given, a web listener (anyway-control-net's,
/// feature `web`) serving a page's files and AES70 over WebSocket on one HTTP port. Both admit
/// peers on loopback and the local subnet only (anyway-control-net's default peer filter).
pub struct Listen {
    pub tcp: SocketAddr,
    pub web: Option<(SocketAddr, WebOptions)>,
}

/// A face being served: the server to run, a handle to its device (for an announcement, say),
/// and the function the engine calls when notices wait.
pub struct Served {
    pub server: Server,
    pub handle: DeviceHandle,
    pub notify: Box<dyn Fn() + Send>,
}

/// Serves it over TCP on `addr`; returns the server to run and a function the engine calls when
/// notices wait (it wakes a task that calls announce through DeviceHandle::with). Must be called
/// inside a tokio runtime, which runs that task.
pub async fn serve<H: Host + 'static>(
    face: Face,
    core: Arc<Mutex<H>>,
    addr: SocketAddr,
) -> io::Result<(Server, Box<dyn Fn() + Send>)> {
    let listen = Listen {
        tcp: addr,
        web: None,
    };
    let served = serve_on(face, core, listen).await?;
    Ok((served.server, served.notify))
}

/// As `serve`, on the listeners of `listen`: every listener feeds the one device, so a session
/// over WebSocket is one more session of the same face. Nothing stays bound when one cannot be.
pub async fn serve_on<H: Host + 'static>(
    face: Face,
    core: Arc<Mutex<H>>,
    listen: Listen,
) -> io::Result<Served> {
    let Face {
        mut device,
        transport,
        extension,
    } = face;
    let wake = Arc::new(tokio::sync::Notify::new());
    let for_extension = wake.clone();
    device.with(extension, |x, _| {
        x.set_wake(Arc::new(move || for_extension.notify_one()))
    });
    let mut builder = Server::builder(device).tcp(listen.tcp);
    if let Some((addr, options)) = listen.web {
        builder = builder.web(addr, options);
    }
    let (server, handle) = builder.start().await?;
    let woken = wake.clone();
    let announcer = handle.clone();
    tokio::spawn(async move {
        loop {
            woken.notified().await;
            let core = core.clone();
            let told = announcer
                .with(move |d| announce(d, (transport, extension), &core))
                .await;
            // The server has stopped.
            if told.is_none() {
                break;
            }
        }
    });
    // What waited before the server started is told once it runs.
    wake.notify_one();
    Ok(Served {
        server,
        handle,
        notify: Box::new(move || wake.notify_one()),
    })
}

#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod tests;
