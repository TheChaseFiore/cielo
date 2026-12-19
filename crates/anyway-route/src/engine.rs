// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The engine thread: discovery, the core, the runner and the sends, in step. Each pass polls
//! discovery, tells the core what it found and the time, carries out the core's Join and Leave
//! on the runner and its Open and Close on the send path, and tells the core what the runner and
//! the sends see. On the send side it also tells the core the network link, the PTP clock of the
//! send domain and the input device. The core's lock is never held across a Paradiso call, a
//! sink call, a send path call or a sleep.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_route_core::core::{lock, Core, Shared};
use anyway_route_core::network::{ClockQuality, ClockRole, ClockState, SeenStream, Timestamping};
use anyway_route_core::resolve::{Action, Sighting, RETRY_MS};
use anyway_route_core::send_state::{
    Announced, ClockChange, Close, LinkKind, PtpState, SendAction, SendClock, SendReport,
    SendRules, SendSpec,
};
use anyway_route_core::store::{LockError, StoreLock};
use anyway_stream::browse::{Browser, Lookup, StreamEvent};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::ordinary_clock::Role;
use anyway_stream::proto::ptp::{Announce, ClockIdentity};
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::ptp_service::PtpService;

use crate::discover::{Discover, DiscoveryStart};
use crate::runner::Runner;
use crate::send_runner::{panic_text, SendPath};

pub struct EngineOptions {
    pub interface: Ipv4Addr,
    pub lookup: Lookup,
    /// Starts discovery in place of Paradiso's `Browser` made from `lookup` (None, as the
    /// program has it): a test gives one that listens on loopback for SAP alone, so that it
    /// opens neither a real interface nor port 5353.
    pub discovery: Option<DiscoveryStart>,
    /// How long a pass waits when discovery is not running to wait for it (50).
    pub tick_ms: u64,
    /// The time base the engine gives its core; share it with whatever else edits that core.
    pub clock: Clock,
    /// The send machine's start options: the same as the core was opened with
    /// (`Core::open_with`). The engine times the sends by the PTP domain of `clock`, and while
    /// a send is enabled its clock serves that domain when no other master is heard.
    pub sends: SendRules,
}

/// The link a send is on, as the send machine takes it: loopback is wired (Paradiso reads it as
/// Unknown on macOS and Wired on Linux), and a kind Paradiso adds later is Unknown, which the
/// machine treats as not wired.
pub fn send_link(interface: Ipv4Addr, kind: net::LinkKind) -> LinkKind {
    if interface.is_loopback() {
        return LinkKind::Wired;
    }
    match kind {
        net::LinkKind::Wired => LinkKind::Wired,
        net::LinkKind::Wireless => LinkKind::Wireless,
        net::LinkKind::Absent => LinkKind::Absent,
        _ => LinkKind::Unknown,
    }
}

/// What the clock service says of PTP, as the send machine takes it. While the engine has an
/// enabled send timed by PTP, the send domain's service may serve as a clock of last resort
/// (`PtpConfig::serve_if_alone`: priority 255, on a wired link only) when it hears no other
/// master: it is then Master, which is Serving here. Otherwise it follows a locked master, or
/// has no lock (listening, or following without a lock yet).
pub fn send_ptp_state(role: Role, locked: bool) -> PtpState {
    match role {
        Role::Master => PtpState::Serving,
        Role::Follower if locked => PtpState::Following,
        // `Role` is `#[non_exhaustive]`: a role this program does not know is not a lock.
        Role::Follower | Role::Listening => PtpState::Unlocked,
        _ => PtpState::Unlocked,
    }
}

/// The engine's time base: `now_ms` counts milliseconds from when the clock was made, `unix_ms`
/// is the wall clock. Copies share the base.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    began: Instant,
}

impl Clock {
    pub fn new() -> Clock {
        Clock {
            began: Instant::now(),
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.began.elapsed().as_millis() as u64
    }

    pub fn unix_ms(&self) -> u64 {
        unix_ms()
    }

    /// (now_ms, unix_ms), as Core's calls take them.
    pub fn now(&self) -> (u64, u64) {
        (self.now_ms(), unix_ms())
    }
}

impl Default for Clock {
    fn default() -> Clock {
        Clock::new()
    }
}

/// What a watchdog reads of the engine thread: when its pass last went round, and whether the
/// thread is still there. The pass writes one atomic number a round, no more: nothing is
/// allocated and no lock is taken for it.
#[derive(Clone)]
pub struct Heartbeat {
    /// The engine clock's `now_ms` at the start of the last round.
    beat: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    clock: Clock,
}

impl Heartbeat {
    /// Milliseconds since the pass last went round.
    pub fn age_ms(&self) -> u64 {
        self.clock
            .now_ms()
            .saturating_sub(self.beat.load(Ordering::Relaxed))
    }

    /// The engine thread has not ended (it ends only when the engine is stopped, or by a fault
    /// no pass caught).
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

/// Marks the thread ended when it is dropped, however the thread ends.
struct Alive(Arc<AtomicBool>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

pub struct Engine {
    thread: Option<JoinHandle<()>>,
    heartbeat: Heartbeat,
    /// The claim on the store, released (after the thread is joined) when the engine is dropped.
    _store: Option<StoreLock>,
    stop: Arc<AtomicBool>,
    clock: Clock,
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// The id an action is for.
fn action_id(action: &Action) -> u32 {
    match action {
        Action::Join { id, .. }
        | Action::Leave { id }
        | Action::Refeed { id }
        | Action::Remember { id, .. }
        | Action::RememberSecond { id, .. }
        | Action::Changed { id, .. }
        | Action::Say { id, .. } => *id,
    }
}

/// Gives the core what discovery found, keyed by announcement (see Sighting), for the resolver
/// and for the send machine (whose sends' addresses another origin may announce). The streams
/// of one announcement come one after another, all under its key. The resolver is given the
/// first, with (rule 14) the next one of the same name at another address as its second path
/// (an `a=group:DUP` description), since the others are not rivals for its name; the send
/// machine is given all of them at once, since another origin's stream at a send's address is a
/// clash whichever stream of its announcement it is. Every Lost, a time-out included, is a
/// withdrawal to the send machine.
pub fn take_events(core: &mut Core, now_ms: u64, unix_ms: u64, events: &mut Vec<StreamEvent>) {
    let mut streams: Vec<Announced> = Vec::new();
    let mut seen: Vec<SeenStream> = Vec::new();
    let mut sighting: Option<Sighting> = None;
    let flush = |core: &mut Core,
                 streams: &mut Vec<Announced>,
                 seen: &mut Vec<SeenStream>,
                 sighting: &mut Option<Sighting>| {
        if let Some(sighting) = sighting.take() {
            core.found(now_ms, unix_ms, sighting);
        }
        if let Some(key) = streams.first().map(|a| a.key.clone()) {
            core.send_announced_streams(now_ms, unix_ms, &key, std::mem::take(streams));
            // Every stream of the announcement, for a controller to draw.
            core.seen_announced(&key, std::mem::take(seen));
        }
    };
    for event in events.drain(..) {
        let key = event.key().to_string();
        if streams.first().is_some_and(|a| a.key != key)
            || matches!(event, StreamEvent::Lost { .. })
        {
            flush(core, &mut streams, &mut seen, &mut sighting);
        }
        match event {
            StreamEvent::Found { stream, from, .. } => {
                seen.push(seen_stream(&stream, from));
                streams.push(Announced {
                    key: key.clone(),
                    session_id: stream.session_id,
                    group: stream.destination,
                    port: stream.port,
                });
                match sighting.as_mut() {
                    None => {
                        sighting = Some(Sighting {
                            stream,
                            key,
                            identity: None,
                            second: None,
                        })
                    }
                    Some(first)
                        if first.second.is_none()
                            && stream.name == first.stream.name
                            && (stream.destination, stream.port)
                                != (first.stream.destination, first.stream.port) =>
                    {
                        first.second = Some(stream);
                    }
                    Some(_) => {}
                }
            }
            StreamEvent::Lost { .. } => {
                core.send_withdrawn(now_ms, unix_ms, &key);
                core.lost(now_ms, unix_ms, &key);
                core.seen_withdrawn(&key);
            }
            // A stream over one of the receive library's limits (a sample rate above 384 kHz, a
            // receive buffer past 64 MiB): not a sighting, since it cannot be received, but said,
            // for the engine and for any subscription of its name, so that the subscription
            // that stays missing says why. Paradiso says it once per session version.
            StreamEvent::LeftOut { left_out, .. } => {
                core.left_out(unix_ms, &left_out.name, &left_out.to_string());
            }
            // An event this program does not know (the enum is `#[non_exhaustive]`): not acted on.
            _ => {}
        }
    }
    flush(core, &mut streams, &mut seen, &mut sighting);
}

/// The engine's clock in `domain`, from its running PTP service (Anyway Stream's `status`).
/// What that does not give stays unknown: the own dataset (`PtpService::advertised`, in a later
/// Anyway Stream), the offset to the leader and the measured steadiness.
pub fn clock_state(domain: u8, service: Option<&PtpService>) -> ClockState {
    let Some(service) = service else {
        return ClockState::none(domain);
    };
    let status = service.status();
    clock_from(
        domain,
        (status.role, status.locked(), status.identity),
        status.follower.announce.as_ref(),
        (status.follower.jitter_ns, status.follower.path_delay_ns),
    )
}

/// `clock_state`'s reading of a status: the role, whether it is locked and this clock's
/// identity; the followed master's last Announce; the lock's jitter and the path delay.
fn clock_from(
    domain: u8,
    (role, locked, identity): (Role, bool, ClockIdentity),
    announce: Option<&Announce>,
    (jitter_ns, path_delay_ns): (f64, Option<i64>),
) -> ClockState {
    let own = identity.to_string();
    let role = match role {
        Role::Master => ClockRole::Leading,
        Role::Follower => ClockRole::Following,
        // Listening, or a role a later Anyway Stream adds: neither leading nor following.
        _ => ClockRole::Alone,
    };
    let following = role == ClockRole::Following;
    let announce = announce.filter(|_| following);
    ClockState {
        domain,
        role,
        locked,
        leader: match role {
            ClockRole::Leading => Some(own.clone()),
            ClockRole::Following => announce.map(|a| a.grandmaster.to_string()),
            _ => None,
        },
        leader_quality: announce.map(|a| ClockQuality {
            priority1: a.priority1,
            class: a.clock_class,
            accuracy: a.clock_accuracy,
            variance: a.variance,
        }),
        own_identity: Some(own),
        own_dataset: None,
        offset_ns: None,
        jitter_ns: (following && locked && jitter_ns.is_finite()).then(|| jitter_ns.round() as i64),
        path_delay_ns: path_delay_ns.filter(|_| following),
        steadiness: None,
        // Anyway Stream 0.1.0-beta.3 stamps arrivals in software only (in the kernel or after
        // the program wakes).
        timestamping: Some(Timestamping::Software),
    }
}

/// A stream found, as the extension lists it: `from` is the address its announcement was
/// heard from.
fn seen_stream(stream: &StreamInfo, from: IpAddr) -> SeenStream {
    SeenStream {
        name: stream.name.clone(),
        origin: stream.origin,
        session_id: stream.session_id,
        host: from,
        destination: stream.destination,
        port: stream.port,
        channels: stream.channels,
        encoding: stream.encoding.name(),
        sample_rate: stream.sample_rate,
        packet_time_us: u32::try_from(stream.packet_time_us()).unwrap_or(u32::MAX),
    }
}

/// A resolver action, with the feed map of the subscription it is for.
type MappedAction = (Action, Option<Vec<Option<u16>>>);

/// How long the PTP lock of the send domain may be gone before the sends are told there is no
/// lock. A lock lost for a moment (a missed Sync, a grandmaster handing over) would otherwise
/// withdraw every send timed by PTP and announce it again a moment later, and receivers would
/// drop and rejoin it; meanwhile Paradiso's session holds the last clock model it had, and sends
/// on it. A lock never had at start is no lock at once.
pub const PTP_LOSS_HOLD_MS: u64 = 3_000;

/// What the send machine was last told of the clock, with a loss of lock held for
/// PTP_LOSS_HOLD_MS before it is told.
#[derive(Debug, Default)]
struct LockHold {
    told: Option<PtpState>,
    /// Since when the lock has been gone, while that is not yet told.
    lost_since: Option<u64>,
}

impl LockHold {
    /// What to tell the machine now that the clock service says `seen`, if anything.
    fn next(&mut self, now_ms: u64, seen: PtpState) -> Option<PtpState> {
        let had_lock = matches!(self.told, Some(PtpState::Following | PtpState::Serving));
        let tell = if seen == PtpState::Unlocked && had_lock {
            let since = *self.lost_since.get_or_insert(now_ms);
            (now_ms.saturating_sub(since) >= PTP_LOSS_HOLD_MS).then_some(seen)
        } else {
            self.lost_since = None;
            (self.told != Some(seen)).then_some(seen)
        };
        if let Some(told) = tell {
            self.told = Some(told);
            self.lost_since = None;
        }
        tell
    }

    /// The lock of a send domain that was told held is gone, and the machine not yet told so:
    /// the hold is running.
    fn holding(&self) -> bool {
        self.lost_since.is_some()
    }

    /// The machine was last told it has a clock to send by.
    fn clock_told(&self) -> bool {
        matches!(self.told, Some(PtpState::Following | PtpState::Serving))
    }
}

/// How the engine reads the send interface's link; Paradiso's `net::link_kind`, but for tests.
type LinkOf = Box<dyn Fn(Ipv4Addr) -> net::LinkKind + Send>;

/// The engine thread's own state.
struct Pass {
    core: Shared,
    runner: Runner,
    sends: Box<dyn SendPath>,
    options: EngineOptions,
    notify: Box<dyn Fn() + Send>,
    link_of: LinkOf,
    /// When to look at the link and open a missing input device next.
    send_at_ms: u64,
    /// What the core was last told of the link, the clock and the input device.
    link_told: Option<LinkKind>,
    /// What the core was last told of the send domain's clock, holding a short loss.
    ptp_hold: LockHold,
    /// Opens of PTP-timed sends kept back while the lock-loss hold runs, by send id (the newest
    /// of each): issued when the lock is back, dropped when the machine is told there is no lock.
    held_opens: BTreeMap<u32, SendSpec>,
    /// The send domain's clock as a test sets it, in place of a PTP service.
    #[cfg(test)]
    fake_ptp: Option<Arc<std::sync::Mutex<PtpState>>>,
    source_told: Option<Option<usize>>,
    /// The send domain's clock service, once started.
    send_ptp: Option<Arc<PtpService>>,
    /// The last grandmaster the sends followed, to tell a change.
    grandmaster: Option<ClockIdentity>,
    /// The last line said about the input device, and about the send domain's clock service.
    source_said: Option<String>,
    send_ptp_said: Option<String>,
    /// The input device was lost and has not been opened since.
    source_lost: bool,
    browser: Option<Box<dyn Discover>>,
    /// When to try starting discovery again.
    browse_at_ms: u64,
    /// A test's pass that faults every time.
    #[cfg(test)]
    fault_each_pass: bool,
    /// The last discovery error said, so that each is said once.
    browse_said: Option<String>,
    /// When to look at the sound device next.
    device_at_ms: u64,
    /// The last device error said.
    device_said: Option<String>,
    /// The device was lost and has not been opened since: its opening is said as "again".
    device_lost: bool,
    /// The SAP directory's cap was said.
    sap_full_said: bool,
    /// The last error said for each subscription's join.
    join_said: BTreeMap<u32, String>,
    events: Vec<StreamEvent>,
}

impl Pass {
    fn now_ms(&self) -> u64 {
        self.options.clock.now_ms()
    }

    /// An engine history line (subscription 0).
    fn say(&self, line: String) {
        lock(&self.core).say(unix_ms(), 0, line);
    }

    /// Says a line from the runner about a subscription, unless it is the last one said for it
    /// since an action for it last went through cleanly.
    fn say_for(&mut self, id: u32, line: String) {
        if self.join_said.get(&id) != Some(&line) {
            lock(&self.core).say(unix_ms(), id, line.clone());
            self.join_said.insert(id, line);
        }
    }

    /// Says a discovery error unless it was the last one said.
    fn say_browse(&mut self, line: String) {
        if self.browse_said.as_deref() != Some(line.as_str()) {
            self.say(line.clone());
            self.browse_said = Some(line);
        }
    }

    /// Discovery: started (or started again every RETRY_MS) and polled. The poll is the wait of a
    /// pass; without discovery a pass waits tick_ms.
    fn discover(&mut self) {
        if self.browser.is_none() && self.now_ms() >= self.browse_at_ms {
            let started = match &self.options.discovery {
                Some(start) => start(self.options.interface),
                None => Browser::start(self.options.interface, &self.options.lookup)
                    .map(|b| Box::new(b) as Box<dyn Discover>),
            };
            match started {
                Ok(browser) => {
                    if let Some(why) = browser.ravenna_unavailable() {
                        let line = format!("RAVENNA sessions are not looked for: {why}");
                        self.say_browse(line);
                    }
                    self.browser = Some(browser);
                }
                Err(e) => {
                    self.say_browse(format!("discovery could not start: {e}"));
                    self.browse_at_ms = self.now_ms() + RETRY_MS;
                }
            }
        }
        self.events.clear();
        let polled = match self.browser.as_mut() {
            Some(browser) => browser.poll(&mut self.events),
            None => {
                std::thread::sleep(Duration::from_millis(self.options.tick_ms));
                Ok(())
            }
        };
        if let Err(e) = polled {
            self.say_browse(format!("discovery: {e}"));
        }
        let dropped = self.browser.as_ref().map_or(0, |b| b.sap_dropped());
        if dropped > 0 && !self.sap_full_said {
            self.sap_full_said = true;
            self.say(format!(
                "{} SAP sessions are held: new ones are not looked at until some go",
                anyway_stream::discovery::MAX_SESSIONS
            ));
        }
    }

    /// A failed sound device is dropped on the pass that sees it, and said; a missing one is
    /// opened every RETRY_MS.
    fn check_device(&mut self) {
        let now = self.now_ms();
        if let Some(why) = self.runner.drop_failed() {
            self.device_lost = true;
            let line = format!("output device lost: {why}");
            self.device_said = Some(line.clone());
            let mut core = lock(&self.core);
            core.say(unix_ms(), 0, line);
            core.device(now, unix_ms(), false);
        }
        if now < self.device_at_ms {
            return;
        }
        self.device_at_ms = now + RETRY_MS;
        let mut changed = false;
        let mut line = None;
        if self.runner.open_if_missing() {
            changed = true;
            let again = if self.device_lost { " again" } else { "" };
            self.device_lost = false;
            line = Some(match self.runner.outputs() {
                Some(n) => format!("output device opened{again}: {n} outputs"),
                None => format!("output device opened{again}"),
            });
        } else if let Some(why) = self
            .runner
            .device_error()
            .filter(|_| !self.runner.device_present())
        {
            line = Some(format!("no output device: {why}"));
        }
        if let Some(line) = line.filter(|l| self.device_said.as_ref() != Some(l)) {
            self.device_said = Some(line.clone());
            let mut core = lock(&self.core);
            core.say(unix_ms(), 0, line);
        }
        if changed {
            let now = self.now_ms();
            lock(&self.core).device(now, unix_ms(), true);
        }
    }

    /// A send whose open did not go ahead: reported as a path that died, so the send machine
    /// says why, keeps it Failed and opens it again.
    fn send_died(&self, spec: &SendSpec, why: String) {
        let report = SendReport {
            open: false,
            sent: 0,
            failed: 0,
            resyncs: 0,
            source_gaps: 0,
            sdp: None,
            died: Some(why),
            generation: spec.generation,
        };
        let (now, unix) = (self.now_ms(), unix_ms());
        lock(&self.core).send_report(now, unix, spec.id, report);
    }

    /// The send machine's Open and Close, each handled whole under its own guard, so that no
    /// action is dropped: a fault in one is mended (below) and the next is carried out. Resync
    /// is nothing to do: a Paradiso session rejoins the present by itself when its clock steps,
    /// and counts it.
    fn apply_sends(&mut self, actions: Vec<SendAction>) {
        // An open held for a send that is closed in this very pass is no longer wanted: it would
        // go out ahead of the close.
        for action in &actions {
            if let SendAction::Close { id, .. } = action {
                self.held_opens.remove(id);
            }
        }
        self.release_held_opens();
        for action in actions {
            let fault = match catch_unwind(AssertUnwindSafe(|| self.apply_send(&action))) {
                Ok(()) => continue,
                Err(panic) => panic_text(panic.as_ref()),
            };
            self.mend(&action, fault);
        }
    }

    /// Opens kept back in the lock-loss hold: gone once the machine is told there is no lock
    /// (it closes those sends, and opens them when a lock returns); issued once the lock is back.
    fn release_held_opens(&mut self) {
        if self.held_opens.is_empty() {
            return;
        }
        if self.ptp_hold.holding() {
            // Waiting is not a stall: the machine is told at each pass.
            let now = self.now_ms();
            let mut core = lock(&self.core);
            for id in self.held_opens.keys() {
                core.send_open_waits(now, *id);
            }
            return;
        }
        let held = std::mem::take(&mut self.held_opens);
        if !self.ptp_hold.clock_told() {
            return;
        }
        for spec in held.into_values() {
            let action = SendAction::Open { spec };
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.apply_send(&action))) {
                self.mend(&action, panic_text(panic.as_ref()));
            }
        }
    }

    fn apply_send(&mut self, action: &SendAction) {
        match action {
            SendAction::Open { spec } => {
                // The clock service has no lock while the hold runs, and Paradiso refuses an open
                // without one (the send would read Failed until the hold ended): wait.
                if matches!(spec.clock, SendClock::Ptp { .. }) && self.ptp_hold.holding() {
                    self.held_opens.insert(spec.id, spec.clone());
                    return;
                }
                #[cfg(test)]
                if self.fake_ptp.is_some() {
                    if let Err(why) = self.sends.open(spec, None) {
                        self.send_died(spec, why);
                    }
                    return;
                }
                let ptp = match spec.clock {
                    SendClock::Ptp { domain } => match self.runner.ptp_service(domain) {
                        Ok(service) => Some(service),
                        Err(why) => return self.send_died(spec, why),
                    },
                    SendClock::Own => None,
                };
                if let Err(why) = self.sends.open(spec, ptp) {
                    self.send_died(spec, why);
                }
            }
            SendAction::Close { id, how } => {
                self.held_opens.remove(id);
                self.sends.close(*id, *how)
            }
            _ => {}
        }
    }

    /// After handling an action faulted: an Open is a path that died (the machine retries it);
    /// a Close is tried again as a withdrawal, the safe way down whatever the path holds now,
    /// and said. The machine already holds it closed, so nothing of it is left running unsaid.
    fn mend(&mut self, action: &SendAction, fault: String) {
        let why = format!("the engine recovered from a fault: {fault}");
        match action {
            SendAction::Open { spec } => {
                let _ = catch_unwind(AssertUnwindSafe(|| self.send_died(spec, why)));
            }
            SendAction::Close { id, .. } => {
                let sends = &mut self.sends;
                let again = catch_unwind(AssertUnwindSafe(|| sends.close(*id, Close::Withdraw)));
                let line = match again {
                    Ok(()) => format!("{why}, while closing the send; it was withdrawn"),
                    Err(panic) => format!(
                        "{why}, while closing the send, and again withdrawing it: {}",
                        panic_text(panic.as_ref())
                    ),
                };
                lock(&self.core).say(unix_ms(), *id, line);
            }
            _ => {}
        }
    }

    /// Says a line about the input device unless it was the last one said.
    fn say_source(&mut self, line: String) {
        if self.source_said.as_deref() != Some(line.as_str()) {
            self.say(line.clone());
            self.source_said = Some(line);
        }
    }

    /// The send side's world, for the send machine: the input device (a failed one is dropped
    /// on the pass that sees it; a missing one is opened every RETRY_MS), the link (every
    /// RETRY_MS) and the send domain's clock (every pass). The core is told each only when it
    /// changes. The engine does not wait for discovery: the first look is at the first pass.
    fn check_sends(&mut self) {
        let now = self.now_ms();
        let due = now >= self.send_at_ms;
        if due {
            self.send_at_ms = now + RETRY_MS;
        }
        let check = self.sends.check_source(due);
        if let Some(why) = &check.lost {
            self.source_lost = true;
            self.say_source(format!("input device lost: {why}"));
            lock(&self.core).send_source(now, unix_ms(), None);
            self.source_told = Some(None);
        }
        if check.opened {
            let again = if self.source_lost { " again" } else { "" };
            self.source_lost = false;
            let n = check.channels.unwrap_or(0);
            self.say_source(format!("input device opened{again}: {n} inputs"));
            let mut core = lock(&self.core);
            // A patch made with no input device takes the inputs of the first one opened.
            if core.patch().inputs.is_empty() && n > 0 {
                let names = (1..=n).map(|k| format!("In {k}")).collect();
                if let Err(e) = core.set_inputs(now, unix_ms(), names) {
                    core.say(unix_ms(), 0, format!("the inputs could not be saved: {e}"));
                }
            }
        } else if let Some(why) = &check.error {
            self.say_source(format!("no input device: {why}"));
        }
        if self.source_told != Some(check.channels) {
            lock(&self.core).send_source(now, unix_ms(), check.channels);
            self.source_told = Some(check.channels);
        }
        if due {
            let interface = self.options.interface;
            let kind = send_link(interface, (self.link_of)(interface));
            if self.link_told != Some(kind) {
                lock(&self.core).send_link(now, unix_ms(), kind);
                self.link_told = Some(kind);
            }
        }
        self.check_send_clock(due);
    }

    /// The clock of the send domain: its service is started, to serve when alone, once the patch
    /// holds an enabled send (tried again every RETRY_MS), and what it says goes to the core when
    /// it changes. A new grandmaster followed is a slew to the sends.
    fn check_send_clock(&mut self, due: bool) {
        // The send domain's clock may serve when alone only while a send is enabled; with the
        // sends on the engine's own clock (`--send-own-clock`), or none enabled, every clock
        // the engine runs follows only.
        let SendClock::Ptp { domain } = self.options.sends.clock else {
            self.runner.keep_serving(None);
            return;
        };
        let enabled = lock(&self.core).patch().sends.iter().any(|s| s.enabled);
        if !enabled {
            // Let go, so that the runner can stop a clock started to serve.
            self.send_ptp = None;
        }
        self.runner.keep_serving(enabled.then_some(domain));
        if self.send_ptp.is_none() && due && enabled {
            match self.runner.ptp_service(domain) {
                Ok(service) => self.send_ptp = Some(service),
                Err(why) => {
                    if self.send_ptp_said.as_deref() != Some(why.as_str()) {
                        self.say(format!("{why}; sends timed by PTP wait for it"));
                        self.send_ptp_said = Some(why);
                    }
                }
            }
        }
        let (state, grandmaster) = match &self.send_ptp {
            Some(service) => {
                let status = service.status();
                let state = send_ptp_state(status.role, service.clock().is_some());
                (state, status.grandmaster())
            }
            None => (PtpState::Unlocked, None),
        };
        #[cfg(test)]
        let (state, grandmaster) = match &self.fake_ptp {
            Some(fake) => (*fake.lock().unwrap(), None),
            None => (state, grandmaster),
        };
        let now = self.now_ms();
        if let Some(told) = self.ptp_hold.next(now, state) {
            lock(&self.core).send_clock(now, unix_ms(), told);
        }
        if state == PtpState::Following {
            if let (Some(was), Some(is)) = (self.grandmaster, grandmaster) {
                if was != is {
                    lock(&self.core).send_clock_changed(now, unix_ms(), ClockChange::Slewed);
                }
            }
            if grandmaster.is_some() {
                self.grandmaster = grandmaster;
            }
        }
    }

    /// What the sends' threads report, to the core, taken now.
    fn read_send_reports(&mut self) {
        let reports = self.sends.reports();
        if reports.is_empty() {
            return;
        }
        let (now, unix) = (self.now_ms(), unix_ms());
        let mut core = lock(&self.core);
        for (id, report) in reports {
            core.send_report(now, unix, id, report);
        }
    }

    fn once(&mut self) {
        #[cfg(test)]
        if self.fault_each_pass {
            panic!("a fault in every pass");
        }
        self.discover();
        // What the sends' world is now, before the core is asked what to do. Their reports come
        // first, once to the pass: a stall is judged from them, so that a pass held for a second
        // while the send threads went on finds the count risen, and not a send with nothing to
        // show for it (a send opened in this pass reports at the next).
        self.check_sends();
        self.read_send_reports();

        let (now, unix) = (self.now_ms(), unix_ms());
        let (actions, send_actions): (Vec<MappedAction>, _) = {
            let mut core = lock(&self.core);
            take_events(&mut core, now, unix, &mut self.events);
            core.tick(now, unix);
            let actions = core
                .take_actions()
                .into_iter()
                .map(|action| {
                    let map = match &action {
                        Action::Join { id, .. } | Action::Refeed { id } => {
                            core.patch().feed_map(*id)
                        }
                        _ => None,
                    };
                    (action, map)
                })
                .collect();
            (actions, core.take_send_actions())
        };

        for (action, map) in actions {
            let id = action_id(&action);
            let runner = &mut self.runner;
            let applied = match catch_unwind(AssertUnwindSafe(|| runner.apply(&action, map))) {
                Ok(applied) => applied,
                Err(panic) => {
                    let why = format!(
                        "the engine recovered from a fault: {}",
                        panic_text(panic.as_ref())
                    );
                    // Leaves nothing the resolver cannot mend: a failed join is joined again.
                    runner.abandon(&action, why.clone());
                    Err(why)
                }
            };
            match applied {
                Ok(()) => {
                    self.join_said.remove(&id);
                }
                Err(e) => self.say_for(id, e),
            }
        }

        self.apply_sends(send_actions);

        self.report();
        // Lines from sessions started or feeds added in reports, said by the same rule.
        for (id, line) in self.runner.take_notes() {
            self.say_for(id, line);
        }
        self.runner.collect();
        self.check_device();
        let domain = self.runner.domain();
        let clock = clock_state(domain, self.runner.running_ptp(domain).as_deref());
        lock(&self.core).set_clock(clock);

        let waiting = lock(&self.core).has_notices();
        if waiting {
            (self.notify)();
        }
    }

    /// Tells the core what the runner sees: each subscription's counts first, so that a gap
    /// still open when its report makes it missing ends with this pass's silence in it.
    fn report(&mut self) {
        let reports = self.runner.reports(local_now_ns());
        let samples = self.runner.take_samples();
        if !reports.is_empty() {
            let (now, unix) = (self.now_ms(), unix_ms());
            let mut core = lock(&self.core);
            for (id, sample) in &samples {
                core.sample(now, unix, *id, sample);
            }
            for (id, report) in reports {
                core.report(now, unix, id, report);
            }
        }
    }

    fn run(mut self, stop: &AtomicBool, beat: &AtomicU64) {
        beat.store(self.now_ms(), Ordering::Relaxed);
        let (now, present) = (self.now_ms(), self.runner.device_present());
        lock(&self.core).device(now, unix_ms(), present);
        if let Some(why) = self.runner.device_error().filter(|_| !present) {
            let line = format!("no output device: {why}");
            self.say(line.clone());
            self.device_said = Some(line);
        }
        while !stop.load(Ordering::Relaxed) {
            // The beat says a pass was done, not only begun: a pass that faults every time
            // goes round, but does not beat, and the watchdog ends it.
            match catch_unwind(AssertUnwindSafe(|| self.once())) {
                Ok(()) => beat.store(self.now_ms(), Ordering::Relaxed),
                Err(panic) => {
                    self.say(format!(
                        "the engine recovered from a fault: {}",
                        panic_text(panic.as_ref())
                    ));
                    std::thread::sleep(Duration::from_millis(self.options.tick_ms));
                }
            }
        }
        // Every send is withdrawn, then the sound fades out.
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.sends.stop_all())) {
            self.say(format!(
                "the engine recovered from a fault while withdrawing the sends: {}",
                panic_text(panic.as_ref())
            ));
        }
        // The last counts, read without starting anything, then the final ones said, before
        // the sessions stop. This last read feeds no core.report(): a change of the resolver's
        // state that only it would have shown (receiving to missing, say) goes unseen, and
        // the subscription's final counts are said as of the state seen last.
        let last = catch_unwind(AssertUnwindSafe(|| {
            let samples = self.runner.samples();
            let (now, unix) = (self.now_ms(), unix_ms());
            let mut core = lock(&self.core);
            for (id, sample) in &samples {
                core.sample(now, unix, *id, sample);
            }
            core.stopping(now, unix);
        }));
        if let Err(panic) = last {
            self.say(format!(
                "the engine recovered from a fault: {}",
                panic_text(panic.as_ref())
            ));
        }
        self.runner.stop_all();
    }

    fn new(
        core: Shared,
        runner: Runner,
        sends: Box<dyn SendPath>,
        options: EngineOptions,
        notify: Box<dyn Fn() + Send>,
    ) -> Pass {
        Pass {
            core,
            runner,
            sends,
            options,
            notify,
            link_of: Box::new(net::link_kind),
            send_at_ms: 0,
            link_told: None,
            ptp_hold: LockHold::default(),
            held_opens: BTreeMap::new(),
            #[cfg(test)]
            fake_ptp: None,
            source_told: None,
            send_ptp: None,
            grandmaster: None,
            source_said: None,
            send_ptp_said: None,
            source_lost: false,
            browser: None,
            browse_at_ms: 0,
            #[cfg(test)]
            fault_each_pass: false,
            browse_said: None,
            device_at_ms: RETRY_MS,
            device_said: None,
            device_lost: false,
            sap_full_said: false,
            join_said: BTreeMap::new(),
            events: Vec::new(),
        }
    }
}

impl Engine {
    /// Starts the engine thread (named route-engine: a Linux thread name holds 15 characters). `notify` is called, outside the core's
    /// lock, after each pass that leaves notices waiting in the core. `sends` carries out the
    /// send machine's actions; it is told to withdraw every send when the engine stops.
    pub fn start(
        core: Shared,
        runner: Runner,
        sends: Box<dyn SendPath>,
        options: EngineOptions,
        notify: Box<dyn Fn() + Send>,
    ) -> io::Result<Engine> {
        let clock = options.clock;
        // One engine to a store: a second would send the same sessions to the same addresses,
        // and a send's own session id is never a clash.
        let (store, mode) = {
            let c = lock(&core);
            (c.store_path().to_path_buf(), c.store_mode())
        };
        // A store that writes nothing makes no lock file (it takes one that is there).
        let create = mode == anyway_route_core::store::Mode::Normal;
        let (claim, claim_said) = match StoreLock::take_with(&store, create) {
            Ok(claim) => (Some(claim), None),
            Err(e @ LockError::Held(_)) => {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, e.to_string()))
            }
            Err(e) => (None, Some(e.to_string())),
        };
        if let Some(said) = claim_said {
            lock(&core).say(unix_ms(), 0, said);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let pass = Pass::new(core, runner, sends, options, notify);
        let stopping = stop.clone();
        let heartbeat = Heartbeat {
            beat: Arc::new(AtomicU64::new(clock.now_ms())),
            alive: Arc::new(AtomicBool::new(true)),
            clock,
        };
        let (beat, alive) = (heartbeat.beat.clone(), Alive(heartbeat.alive.clone()));
        let thread = std::thread::Builder::new()
            .name("route-engine".into())
            .spawn(move || {
                let _alive = alive;
                pass.run(&stopping, &beat)
            })?;
        Ok(Engine {
            _store: claim,
            heartbeat,
            thread: Some(thread),
            stop,
            clock,
        })
    }

    /// The engine's clock (`EngineOptions::clock`): the `now_ms` its core is given.
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// What a watchdog reads: the pass's last round, and whether the thread is there.
    pub fn heartbeat(&self) -> Heartbeat {
        self.heartbeat.clone()
    }

    /// Withdraws the sends, fades out, joins the thread.
    pub fn stop(self) {}
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    use anyway_route_core::core::Core;
    use anyway_route_core::patch::{MapEntry, PathEntry, Subscription};
    use anyway_route_core::resolve::{Fine, Report};
    use anyway_route_core::store::Store;
    use anyway_stream::browse::StreamEvent;
    use anyway_stream::browse::{SessionKey, Via};
    use anyway_stream::discovery::Directory;
    use anyway_stream::proto::sap;
    use anyway_stream::proto::sdp::LeftOut;
    use anyway_stream::proto::sdp::StreamInfo;
    use std::net::IpAddr;

    use super::*;

    /// What `StreamEvent::from_ravenna` makes of a listed RAVENNA session (`RavennaSession` is
    /// `#[non_exhaustive]`, so a test cannot build one): one Found per stream, then one LeftOut
    /// for each over a limit.
    fn ravenna_events(
        name: &str,
        address: Ipv4Addr,
        streams: Vec<StreamInfo>,
        left_out: Vec<LeftOut>,
    ) -> Vec<StreamEvent> {
        let key = SessionKey::Ravenna {
            session: name.to_string(),
            address,
        };
        let via = Via::Ravenna {
            session: name.to_string(),
        };
        let from = IpAddr::V4(address);
        let found = streams.into_iter().map(|stream| StreamEvent::Found {
            stream,
            from,
            via: via.clone(),
            key: key.clone(),
        });
        let left_out = left_out.into_iter().map(|left_out| StreamEvent::LeftOut {
            left_out,
            from,
            via: via.clone(),
            key: key.clone(),
        });
        found.chain(left_out).collect()
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Dir {
            let d = std::env::temp_dir()
                .join(format!("anyway-route-pass-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn core(&self, subs: &[Subscription]) -> Core {
            let mut core = Core::open(
                Store::at(self.0.join("patch.toml")),
                None,
                "Anyway Route test",
                None,
                (1..=2).map(|n| format!("Out {n}")).collect(),
                true,
                0,
                1_000,
            );
            for s in subs {
                core.add(0, 1_000, s.clone()).unwrap();
            }
            core.take_actions();
            core
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sub(name: &str) -> Subscription {
        Subscription {
            id: 1,
            label: "Desk".into(),
            name: name.into(),
            identity: None,
            enabled: true,
            last_ptp: false,
            redundant_set: 0,
            map: vec![MapEntry {
                output: 1,
                channel: 1,
            }],
            paths: vec![PathEntry {
                endpoint: 1,
                sdp: None,
            }],
        }
    }

    const ORIGIN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 5);

    /// A SAP announcement of session 77, version `version`, its streams sent to `groups`.
    fn announce(name: &str, version: u32, groups: &[&str]) -> Vec<u8> {
        let mut text = format!("v=0\r\no=- 77 {version} IN IP4 {ORIGIN}\r\ns={name}\r\nt=0 0\r\n");
        for g in groups {
            text.push_str(&format!(
                "m=audio 5004 RTP/AVP 97\r\nc=IN IP4 {g}/32\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
            ));
        }
        sap::write(false, sap::id_hash(&text), ORIGIN, &text)
    }

    fn joined(core: &mut Core) -> Vec<Ipv4Addr> {
        core.take_actions()
            .into_iter()
            .filter_map(|a| match a {
                Action::Join { stream, .. } => Some(stream.destination),
                _ => None,
            })
            .collect()
    }

    fn playing() -> Report {
        Report {
            joined: true,
            packet_age_ms: Some(1),
            playing: true,
            ptp: Some(false),
            ptp_locked: false,
            ptp_usable: false,
            stream_clock_why: Some(anyway_route_core::resolve::StreamClockWhy::Other),
            grandmaster_changed: false,
            failed: None,
            delay_ms: Some(2.0),
            counters: [0; 4],
            second_path: anyway_route_core::resolve::SecondPath::None,
        }
    }

    #[test]
    fn a_session_announced_again_at_a_new_group_is_followed_with_no_lost_event() {
        let d = Dir::new("moved");
        let mut core = d.core(&[sub("Stage")]);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce("Stage", 1, &["239.69.7.1"]), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut core, 100, 1_100, &mut events);
        assert_eq!(joined(&mut core), [Ipv4Addr::new(239, 69, 7, 1)]);
        core.report(200, 1_200, 1, playing());
        assert_eq!(core.state(1).unwrap().fine, Fine::Receiving);

        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce("Stage", 2, &["239.69.7.2"]), 300)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        assert!(
            events
                .iter()
                .all(|e| matches!(e, StreamEvent::Found { .. })),
            "{events:?}"
        );
        take_events(&mut core, 300, 1_300, &mut events);
        assert_eq!(joined(&mut core), [Ipv4Addr::new(239, 69, 7, 2)]);
        assert!(!core.state(1).unwrap().flags.name_conflict);
    }

    #[test]
    fn a_ravenna_session_listed_under_another_name_is_lost_by_its_key() {
        let d = Dir::new("ravenna");
        let mut core = d.core(&[]);
        let device = Ipv4Addr::new(192, 0, 2, 9);
        let mut directory = Directory::new();
        let sap_stream = directory
            .handle_packet(&announce("Channel One", 1, &["239.69.7.3"]), 0)
            .expect("added");
        let mut events = ravenna_events(
            "Studio Mix",
            device,
            vec![StreamInfo {
                destination: Ipv4Addr::new(239, 69, 7, 4),
                ..sap_stream_info(&sap_stream)
            }],
            Vec::new(),
        );
        events.extend(StreamEvent::from_sap(sap_stream));
        take_events(&mut core, 0, 1_000, &mut events);
        core.add(10, 1_010, sub("Channel One")).unwrap();
        assert!(joined(&mut core).is_empty());
        assert_eq!(core.state(1).unwrap().fine, Fine::Conflict);

        let mut events = vec![StreamEvent::ravenna_lost("Studio Mix", device)];
        take_events(&mut core, 20, 1_020, &mut events);
        assert_eq!(joined(&mut core), [Ipv4Addr::new(239, 69, 7, 3)]);
    }

    /// A SAP announcement of session 77 with one stream at `rate` Hz and `channels` channels.
    fn announce_sized(name: &str, version: u32, group: &str, rate: u32, channels: u16) -> Vec<u8> {
        let text = format!(
            "v=0\r\no=- 77 {version} IN IP4 {ORIGIN}\r\ns={name}\r\nt=0 0\r\n\
             m=audio 5004 RTP/AVP 97\r\nc=IN IP4 {group}/32\r\n\
             a=rtpmap:97 L24/{rate}/{channels}\r\na=ptime:1\r\n"
        );
        sap::write(false, sap::id_hash(&text), ORIGIN, &text)
    }

    fn said(core: &Core, id: u32) -> Vec<String> {
        core.history()
            .since(0)
            .into_iter()
            .filter(|e| e.subscription == id)
            .map(|e| e.line)
            .collect()
    }

    #[test]
    fn a_stream_over_a_limit_is_said_and_the_subscription_for_it_stays_missing() {
        let d = Dir::new("left-out");
        let mut core = d.core(&[sub("Dxd")]);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce_sized("Dxd", 1, "239.69.7.6", 768_000, 2), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        assert!(
            matches!(events.as_slice(), [StreamEvent::LeftOut { .. }]),
            "{events:?}"
        );
        take_events(&mut core, 100, 1_100, &mut events);
        assert!(joined(&mut core).is_empty());
        assert_eq!(core.state(1).unwrap().fine, Fine::Missing);
        let engine = said(&core, 0);
        assert_eq!(engine.len(), 1, "{engine:?}");
        assert!(engine[0].contains("\"Dxd\"") && engine[0].contains("left out"));
        let sub_lines = said(&core, 1);
        assert_eq!(
            sub_lines.last().unwrap(),
            &format!("not received: {}", engine[0])
        );
    }

    #[test]
    fn a_stream_over_a_limit_is_said_for_no_other_subscription() {
        let d = Dir::new("left-out-other");
        let mut core = d.core(&[sub("Stage")]);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce_sized("Dxd", 1, "239.69.7.6", 768_000, 2), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut core, 100, 1_100, &mut events);
        assert_eq!(said(&core, 0).len(), 1);
        assert_eq!(said(&core, 1), ["missing"]);
    }

    #[test]
    fn a_stream_left_out_is_found_when_a_later_description_is_within_the_limits() {
        let d = Dir::new("left-out-then-found");
        let mut core = d.core(&[sub("Dxd")]);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce_sized("Dxd", 1, "239.69.7.6", 768_000, 2), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut core, 100, 1_100, &mut events);
        assert!(joined(&mut core).is_empty());
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce_sized("Dxd", 2, "239.69.7.6", 48_000, 2), 200)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut core, 200, 1_200, &mut events);
        assert_eq!(joined(&mut core), [Ipv4Addr::new(239, 69, 7, 6)]);
    }

    #[test]
    fn a_ravenna_stream_over_a_limit_is_said_like_a_sap_one() {
        let d = Dir::new("left-out-ravenna");
        let mut core = d.core(&[sub("Studio Mix")]);
        let mut directory = Directory::new();
        let big = directory
            .handle_packet(
                &announce_sized("Studio Mix", 1, "239.69.7.7", 768_000, 2),
                0,
            )
            .map(|e| match e {
                anyway_stream::discovery::Event::Added(s)
                | anyway_stream::discovery::Event::Removed(s) => s,
                _ => unreachable!("an event this test does not make"),
            })
            .expect("added");
        let mut events = ravenna_events(
            "Studio Mix",
            Ipv4Addr::new(192, 0, 2, 9),
            Vec::new(),
            big.left_out,
        );
        assert!(
            matches!(events.as_slice(), [StreamEvent::LeftOut { .. }]),
            "{events:?}"
        );
        take_events(&mut core, 0, 1_000, &mut events);
        assert_eq!(said(&core, 0).len(), 1);
        assert!(said(&core, 1).last().unwrap().starts_with("not received: "));
    }

    #[test]
    fn a_session_with_one_stream_in_and_one_over_the_limits_joins_the_first_and_says_the_other() {
        let d = Dir::new("left-out-mixed");
        let mut core = d.core(&[sub("Stage")]);
        let text = format!(
            "v=0\r\no=- 77 1 IN IP4 {ORIGIN}\r\ns=Stage\r\nt=0 0\r\n\
             m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.7.8/32\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.69.8.8/32\r\n\
             a=rtpmap:97 L24/768000/2\r\na=ptime:1\r\n"
        );
        let packet = sap::write(false, sap::id_hash(&text), ORIGIN, &text);
        let mut events: Vec<StreamEvent> = Directory::new()
            .handle_packet(&packet, 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        assert_eq!(events.len(), 2, "{events:?}");
        take_events(&mut core, 0, 1_000, &mut events);
        assert_eq!(joined(&mut core), [Ipv4Addr::new(239, 69, 7, 8)]);
        assert_eq!(said(&core, 0).len(), 1);
    }

    fn sap_stream_info(event: &anyway_stream::discovery::Event) -> StreamInfo {
        match event {
            anyway_stream::discovery::Event::Added(s)
            | anyway_stream::discovery::Event::Removed(s) => s.streams[0].clone(),
            _ => unreachable!("an event this test does not make"),
        }
    }

    #[test]
    fn the_clock_is_read_from_the_ptp_status_and_the_rest_is_unknown() {
        use anyway_stream::ordinary_clock::Role;
        use anyway_stream::proto::ptp::{Announce, ClockIdentity};
        let own = ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]);
        let gm = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]);
        let announce = Announce {
            origin_ns: 0,
            utc_offset: 37,
            priority1: 128,
            clock_class: 6,
            clock_accuracy: 0x21,
            variance: 0x4e5d,
            priority2: 128,
            grandmaster: gm,
            steps_removed: 0,
            time_source: 0x20,
        };
        let following = clock_from(
            0,
            (Role::Follower, true, own),
            Some(&announce),
            (812.4, Some(31_000)),
        );
        assert_eq!(following.role, ClockRole::Following);
        assert!(following.locked);
        assert_eq!(following.leader.as_deref(), Some("00-1D-C1-FF-FE-12-34-56"));
        assert_eq!(
            following.leader_quality,
            Some(ClockQuality {
                priority1: 128,
                class: 6,
                accuracy: 0x21,
                variance: 0x4e5d
            })
        );
        assert_eq!(
            following.own_identity.as_deref(),
            Some("02-00-00-FF-FE-00-00-01")
        );
        assert_eq!(following.jitter_ns, Some(812));
        assert_eq!(following.path_delay_ns, Some(31_000));
        assert_eq!(following.timestamping, Some(Timestamping::Software));
        assert_eq!(
            (
                following.own_dataset,
                following.offset_ns,
                following.steadiness
            ),
            (None, None, None),
            "not given by Anyway Stream yet"
        );

        let locking = clock_from(
            0,
            (Role::Follower, false, own),
            Some(&announce),
            (812.4, None),
        );
        assert_eq!(locking.jitter_ns, None, "no jitter before the lock");

        let leading = clock_from(3, (Role::Master, true, own), None, (0.0, Some(9)));
        assert_eq!((leading.domain, leading.role), (3, ClockRole::Leading));
        assert_eq!(leading.leader, leading.own_identity, "it leads itself");
        assert_eq!(leading.path_delay_ns, None, "no path delay while leading");
        assert_eq!(
            leading.leader_quality, None,
            "its own dataset, not known yet"
        );
        assert_eq!(leading.jitter_ns, None);

        let alone = clock_from(
            0,
            (Role::Listening, false, own),
            Some(&announce),
            (5.0, None),
        );
        assert_eq!(alone.role, ClockRole::Alone);
        assert_eq!((alone.leader, alone.leader_quality), (None, None));

        assert_eq!(clock_state(7, None), ClockState::none(7));
    }

    #[test]
    fn every_stream_announced_is_seen_until_it_is_withdrawn() {
        use anyway_route_core::core::Notice;
        let d = Dir::new("seen");
        let mut core = d.core(&[]);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce("Stage", 1, &["239.69.7.5", "239.69.8.5"]), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        events.extend(ravenna_events(
            "Studio Mix",
            Ipv4Addr::new(192, 0, 2, 9),
            vec![StreamInfo {
                name: "Desk".into(),
                destination: Ipv4Addr::new(239, 69, 7, 6),
                channels: 8,
                ..sap_stream_info(
                    &directory
                        .handle_packet(&announce("x", 9, &["239.69.9.9"]), 0)
                        .unwrap(),
                )
            }],
            Vec::new(),
        ));
        core.take_notices();
        take_events(&mut core, 0, 1_000, &mut events);
        assert!(core.take_notices().contains(&Notice::StreamsSeen));
        let seen = core.streams_seen();
        let names: Vec<&str> = seen.iter().map(|(s, _)| s.name.as_str()).collect();
        assert_eq!(names, ["Desk", "Stage"], "the second path of Stage once");
        let (stage, own) = &seen[1];
        assert!(!own);
        assert_eq!(stage.host, IpAddr::V4(ORIGIN));
        assert_eq!(stage.origin, ORIGIN);
        assert_eq!(stage.session_id, 77);
        assert_eq!(stage.destination, Ipv4Addr::new(239, 69, 7, 5));
        assert_eq!((stage.port, stage.channels), (5004, 2));
        assert_eq!((stage.encoding, stage.sample_rate), ("L24", 48_000));
        assert_eq!(stage.packet_time_us, 1_000);
        assert_eq!(seen[0].0.host, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)));
        assert_eq!(seen[0].0.channels, 8);

        // The same announcement again changes nothing; its withdrawal takes it away.
        let mut again: Vec<StreamEvent> = directory
            .handle_packet(&announce("Stage", 1, &["239.69.7.5", "239.69.8.5"]), 10)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut core, 10, 1_010, &mut again);
        assert!(!core.take_notices().contains(&Notice::StreamsSeen));
        let mut gone = vec![StreamEvent::ravenna_lost(
            "Studio Mix",
            Ipv4Addr::new(192, 0, 2, 9),
        )];
        take_events(&mut core, 20, 1_020, &mut gone);
        assert!(core.take_notices().contains(&Notice::StreamsSeen));
        let names: Vec<String> = core
            .streams_seen()
            .into_iter()
            .map(|(s, _)| s.name)
            .collect();
        assert_eq!(names, ["Stage"]);
    }

    #[test]
    fn the_second_stream_of_one_announcement_is_not_a_rival() {
        let d = Dir::new("two-paths");
        let mut core = d.core(&[sub("Stage")]);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&announce("Stage", 1, &["239.69.7.5", "239.69.8.5"]), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        assert_eq!(events.len(), 2);
        take_events(&mut core, 0, 1_000, &mut events);
        assert_eq!(joined(&mut core), [Ipv4Addr::new(239, 69, 7, 5)]);
        assert!(events.is_empty(), "taken");
    }

    // The send side of a pass, in a fake world: a send path that records what it is told, a
    // link the test sets, and the engine's own clock for sends (no PTP service is needed).

    use std::sync::atomic::AtomicU8;
    use std::sync::Mutex;
    use std::time::Instant;

    use anyway_route_core::core::NewPatch;
    use anyway_route_core::send_state::{Close, SendFine};

    use crate::runner::tests::Asked;
    use crate::runner::SinkOpener;
    use crate::send_runner::SourceCheck;
    use crate::sink::{Sink, TestSink};
    use anyway_stream::ptp_service::Serve;

    #[derive(Default)]
    struct World {
        /// What the path was told: "open 1 g1", "close 1 Withdraw".
        calls: Vec<String>,
        /// The specs it opened.
        opened: Vec<SendSpec>,
        /// What the next opens answer, first first; then Ok.
        open_results: Vec<Result<(), String>>,
        /// The next open panics.
        open_panics: bool,
        /// Calls that panic, once each, after they are recorded.
        panic_once: Vec<String>,
        /// Packets each open send has sent.
        sent: u64,
        channels: Option<usize>,
        lost: Option<String>,
    }

    /// The send path's side of the fake world.
    #[derive(Clone, Default)]
    struct FakePath(Arc<Mutex<World>>);

    impl FakePath {
        fn world(&self) -> std::sync::MutexGuard<'_, World> {
            self.0.lock().unwrap()
        }
    }

    impl SendPath for FakePath {
        fn open(&mut self, spec: &SendSpec, _: Option<Arc<PtpService>>) -> Result<(), String> {
            let mut w = self.world();
            let call = format!("open {} g{}", spec.id, spec.generation);
            w.calls.push(call.clone());
            if let Some(i) = w.panic_once.iter().position(|c| *c == call) {
                w.panic_once.remove(i);
                drop(w);
                panic!("a test fault at {call}");
            }
            if std::mem::take(&mut w.open_panics) {
                drop(w);
                panic!("a test fault in an open");
            }
            let result = if w.open_results.is_empty() {
                Ok(())
            } else {
                w.open_results.remove(0)
            };
            if result.is_ok() {
                w.opened.push(spec.clone());
            }
            result
        }
        fn close(&mut self, id: u32, how: Close) {
            let mut w = self.world();
            let call = format!("close {id} {how:?}");
            w.calls.push(call.clone());
            if let Some(i) = w.panic_once.iter().position(|c| *c == call) {
                w.panic_once.remove(i);
                drop(w);
                panic!("a test fault at {call}");
            }
            w.opened.retain(|s| s.id != id);
        }
        fn reports(&mut self) -> Vec<(u32, SendReport)> {
            let w = self.world();
            w.opened
                .iter()
                .map(|s| {
                    let report = SendReport {
                        open: true,
                        sent: w.sent,
                        failed: 0,
                        resyncs: 0,
                        source_gaps: 0,
                        sdp: Some("v=0".to_string()),
                        died: None,
                        generation: s.generation,
                    };
                    (s.id, report)
                })
                .collect()
        }
        fn check_source(&mut self, _open: bool) -> SourceCheck {
            let mut w = self.world();
            let lost = w.lost.take();
            SourceCheck {
                channels: if lost.is_some() { None } else { w.channels },
                lost,
                ..SourceCheck::default()
            }
        }
        fn stop_all(&mut self) {
            let mut w = self.world();
            let ids: Vec<u32> = w.opened.iter().map(|s| s.id).collect();
            for id in ids {
                w.calls.push(format!("close {id} Withdraw"));
            }
            w.opened.clear();
        }
    }

    const EXAMPLE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);

    /// The link the fake world shows, as Paradiso's LinkKind: 0 wired, 1 wireless, 2 unknown.
    fn link_reader(link: Arc<AtomicU8>) -> LinkOf {
        Box::new(move |_| match link.load(Ordering::Relaxed) {
            0 => net::LinkKind::Wired,
            1 => net::LinkKind::Wireless,
            _ => net::LinkKind::Unknown,
        })
    }

    struct Fake {
        pass: Pass,
        path: FakePath,
        link: Arc<AtomicU8>,
        _dir: Dir,
    }

    impl Fake {
        /// A pass on a patch whose default send is "Example Send" of inputs 1 and 2, with an
        /// input device of `channels`, on a wired link.
        fn new(tag: &str, rules: SendRules, channels: Option<usize>) -> Fake {
            let dir = Dir::new(tag);
            let core = Core::open_with(
                Store::at(dir.0.join("patch.toml")),
                None,
                NewPatch {
                    name: "Anyway Route test".into(),
                    device: None,
                    outputs: vec!["Out 1".into(), "Out 2".into()],
                    input_device: None,
                    inputs: vec!["In 1".into(), "In 2".into()],
                    send_name: "Example Send".into(),
                },
                rules,
                true,
                0,
                1_000,
            );
            assert_eq!(core.patch().sends.len(), 1, "no default send");
            let path = FakePath::default();
            path.world().channels = channels;
            let sink = TestSink::new(2, 48_000);
            let opener: SinkOpener = Box::new(move || Ok(Box::new(sink.clone()) as Box<dyn Sink>));
            let options = EngineOptions {
                interface: EXAMPLE,
                lookup: Lookup::Multicast,
                discovery: None,
                tick_ms: 1,
                clock: Clock::new(),
                sends: rules,
            };
            let mut pass = Pass::new(
                Arc::new(std::sync::Mutex::new(core)),
                Runner::new(EXAMPLE, opener),
                Box::new(path.clone()),
                options,
                Box::new(|| {}),
            );
            // No discovery in the fake world.
            pass.browse_at_ms = u64::MAX;
            let link = Arc::new(AtomicU8::new(0));
            pass.link_of = link_reader(link.clone());
            Fake {
                pass,
                path,
                link,
                _dir: dir,
            }
        }

        /// One pass, with the link and the input device looked at now.
        fn pass(&mut self) {
            self.pass.send_at_ms = 0;
            self.pass.once();
        }

        fn fine(&self) -> SendFine {
            lock(&self.pass.core).send_state(1).expect("a send").fine
        }

        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut self.path.world().calls)
        }

        fn lines(&self) -> Vec<String> {
            lock(&self.pass.core)
                .history()
                .since(0)
                .into_iter()
                .filter(|e| e.subscription == 1)
                .map(|e| e.line)
                .collect()
        }
    }

    fn own_clock() -> SendRules {
        SendRules {
            allow_wifi: false,
            clock: SendClock::Own,
        }
    }

    #[test]
    fn loopback_is_wired_and_a_link_of_no_known_kind_is_unknown() {
        let lo = Ipv4Addr::LOCALHOST;
        // macOS reads loopback as Unknown, Linux as Wired: both are wired here.
        assert_eq!(send_link(lo, net::LinkKind::Unknown), LinkKind::Wired);
        assert_eq!(send_link(lo, net::LinkKind::Wired), LinkKind::Wired);
        assert_eq!(send_link(EXAMPLE, net::LinkKind::Wired), LinkKind::Wired);
        assert_eq!(
            send_link(EXAMPLE, net::LinkKind::Wireless),
            LinkKind::Wireless
        );
        assert_eq!(send_link(EXAMPLE, net::LinkKind::Absent), LinkKind::Absent);
        assert_eq!(
            send_link(EXAMPLE, net::LinkKind::Unknown),
            LinkKind::Unknown
        );
    }

    #[test]
    fn the_send_clock_is_a_locked_follower_or_the_master_served() {
        assert_eq!(send_ptp_state(Role::Follower, true), PtpState::Following);
        assert_eq!(send_ptp_state(Role::Follower, false), PtpState::Unlocked);
        assert_eq!(send_ptp_state(Role::Listening, false), PtpState::Unlocked);
        // Serving when no other master is heard (the service's role is Master).
        assert_eq!(send_ptp_state(Role::Master, true), PtpState::Serving);
        assert_eq!(send_ptp_state(Role::Master, false), PtpState::Serving);
    }

    /// The send flags of send 1, as the extension's SendStates carry them.
    fn send_flags(fake: &Fake) -> u16 {
        let core = lock(&fake.pass.core);
        let stream = core.patch().sends[0].clone();
        anyway_route_core::control::extension::send_state_entry(&stream, core.send_state(1)).flags
    }

    #[test]
    fn a_send_timed_by_the_clock_the_engine_serves_is_flagged_serving() {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 0 },
        };
        let mut fake = Fake::new("serving-flag", rules, Some(2));
        let ptp = Arc::new(Mutex::new(PtpState::Serving));
        fake.pass.fake_ptp = Some(ptp.clone());
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        fake.path.world().sent = 5;
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Sending);
        assert_eq!(send_flags(&fake) & 8, 8, "serving, flag 8");
        assert_eq!(send_flags(&fake) & 2, 0, "not on its own clock");
        // Another master heard: following it, no longer serving, and the send goes on.
        *ptp.lock().unwrap() = PtpState::Following;
        fake.pass();
        assert_eq!(send_flags(&fake) & 8, 0);
        assert_eq!(fake.fine(), SendFine::Sending);
        // Alone again: serving again.
        *ptp.lock().unwrap() = PtpState::Serving;
        fake.pass();
        assert_eq!(send_flags(&fake) & 8, 8);
    }

    /// A Fake whose runner records the PTP clocks it is asked to start, and starts none.
    fn recording(tag: &str, rules: SendRules) -> (Fake, Asked) {
        let mut fake = Fake::new(tag, rules, Some(2));
        let asked = Arc::new(Mutex::new(Vec::new()));
        fake.pass
            .runner
            .set_ptp_start(crate::runner::tests::recording_ptp(asked.clone()));
        (fake, asked)
    }

    #[test]
    fn an_enabled_send_timed_by_ptp_serves_its_domain_when_alone() {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 0 },
        };
        let (mut fake, asked) = recording("serve-if-alone", rules);
        fake.pass();
        assert_eq!(asked.lock().unwrap().first(), Some(&(0, Serve::IfAlone)));
        // A receive in that domain shares the clock the sends asked for.
        assert!(fake.pass.runner.ptp_service(0).is_err());
        assert!(asked
            .lock()
            .unwrap()
            .iter()
            .all(|a| *a == (0, Serve::IfAlone)));
        // With no enabled send the engine only receives, and follows.
        let now = fake.pass.now_ms();
        lock(&fake.pass.core)
            .set_send_enabled(now, 1_000, 1, false)
            .unwrap();
        fake.pass();
        asked.lock().unwrap().clear();
        fake.pass.send_at_ms = 0;
        fake.pass();
        assert!(
            asked.lock().unwrap().is_empty(),
            "the send side asked again"
        );
        assert!(fake.pass.runner.ptp_service(0).is_err());
        assert_eq!(*asked.lock().unwrap(), [(0, Serve::Never)]);
    }

    #[test]
    fn with_no_serve_a_send_timed_by_ptp_serves_nothing() {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 3 },
        };
        let (mut fake, asked) = recording("no-serve", rules);
        // What --no-serve asks for.
        fake.pass.runner.set_may_serve(false);
        fake.pass();
        fake.pass.send_at_ms = 0;
        fake.pass();
        let asked = asked.lock().unwrap();
        assert!(!asked.is_empty(), "no clock asked for");
        assert!(asked.iter().all(|a| *a == (3, Serve::Never)), "{asked:?}");
    }

    #[test]
    fn with_the_sends_on_the_engines_own_clock_nothing_is_served() {
        // What --send-own-clock asks for.
        let (mut fake, asked) = recording("own-clock-serves-nothing", own_clock());
        fake.pass();
        fake.path.world().sent = 5;
        for _ in 0..3 {
            fake.pass();
        }
        assert_eq!(fake.fine(), SendFine::Sending);
        assert_eq!(send_flags(&fake) & 8, 0);
        assert!(
            asked.lock().unwrap().is_empty(),
            "{:?}",
            asked.lock().unwrap()
        );
        // A receive timed by PTP in the send domain follows only.
        assert!(fake.pass.runner.ptp_service(0).is_err());
        assert_eq!(*asked.lock().unwrap(), [(0, Serve::Never)]);
    }

    #[test]
    fn a_send_opens_at_the_first_pass_with_its_stored_session_and_address() {
        let mut fake = Fake::new("first-pass", own_clock(), Some(2));
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"], "not opened at the first pass");
        let spec = fake.path.world().opened[0].clone();
        let stored = lock(&fake.pass.core).patch().sends[0].clone();
        assert_eq!(
            (spec.session_id, spec.group, spec.port),
            (stored.session_id, stored.group, stored.port)
        );
        assert_eq!(spec.sources, [1, 2]);
        assert_eq!(spec.clock, SendClock::Own);
        assert_eq!(fake.fine(), SendFine::Opening);
        fake.path.world().sent = 5;
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Sending);
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_send_on_wifi_waits_for_a_wired_link_and_opens_by_itself_when_one_returns() {
        let mut fake = Fake::new("wifi", own_clock(), Some(2));
        fake.link.store(1, Ordering::Relaxed);
        fake.pass();
        fake.pass();
        assert_eq!(fake.fine(), SendFine::NeedsWired);
        assert!(fake.calls().is_empty(), "sent on Wi-Fi");
        let states = lock(&fake.pass.core).device_states().to_vec();
        assert_eq!(
            states,
            [anyway_route_core::send_state::DeviceState::NeedsWiredNetwork]
        );
        // A link whose kind is not known is not wired either.
        fake.link.store(2, Ordering::Relaxed);
        fake.pass();
        assert_eq!(fake.fine(), SendFine::NeedsWired);
        assert!(fake.calls().is_empty());
        fake.link.store(0, Ordering::Relaxed);
        fake.pass();
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        assert!(lock(&fake.pass.core).device_states().is_empty());
        // And off a wired link again, it is withdrawn.
        fake.link.store(1, Ordering::Relaxed);
        fake.pass();
        fake.pass();
        assert_eq!(fake.calls(), ["close 1 Withdraw"]);
    }

    #[test]
    fn a_send_allowed_on_wifi_is_sent_on_its_own_clock_marked_high_latency() {
        let rules = SendRules {
            allow_wifi: true,
            clock: SendClock::Ptp { domain: 0 },
        };
        let mut fake = Fake::new("wifi-allowed", rules, Some(2));
        fake.link.store(1, Ordering::Relaxed);
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        assert_eq!(fake.path.world().opened[0].clock, SendClock::Own);
        let state = lock(&fake.pass.core).send_state(1).unwrap().clone();
        assert!(
            state.flags.high_latency && state.flags.own_clock,
            "{state:?}"
        );
    }

    #[test]
    fn an_open_that_fails_or_faults_is_a_failed_send_and_the_engine_carries_on() {
        let mut fake = Fake::new("open-fails", own_clock(), Some(2));
        fake.path.world().open_results = vec![Err("the network refused it".to_string())];
        fake.pass();
        // The failure comes back as a path that died: Failed, said, opened again later.
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Failed);
        let said = fake.lines();
        assert!(
            said.iter().any(|l| l.contains("the network refused it")),
            "{said:?}"
        );
        let mut fake = Fake::new("open-faults", own_clock(), Some(2));
        fake.path.world().open_panics = true;
        fake.pass();
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Failed);
        let said = fake.lines();
        assert!(
            said.iter().any(|l| l.contains("a test fault in an open")),
            "{said:?}"
        );
    }

    #[test]
    fn a_lost_input_device_withdraws_the_send_and_one_opened_again_reopens_it() {
        let mut fake = Fake::new("source-lost", own_clock(), Some(2));
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        fake.path.world().lost = Some("unplugged".to_string());
        fake.pass();
        fake.pass();
        let calls = fake.calls();
        assert_eq!(calls[0], "close 1 Withdraw", "{calls:?}");
        // The same pass that saw it lost saw the device back: a new open, on the new device.
        assert_eq!(calls[1..], ["open 1 g2"]);
        let engine: Vec<String> = lock(&fake.pass.core)
            .history()
            .since(0)
            .into_iter()
            .filter(|e| e.subscription == 0)
            .map(|e| e.line)
            .collect();
        assert!(
            engine.iter().any(|l| l == "input device lost: unplugged"),
            "{engine:?}"
        );
        // Too few inputs: the send waits, and says so.
        fake.path.world().channels = Some(1);
        fake.path.world().lost = Some("unplugged".to_string());
        fake.pass();
        fake.pass();
        assert_eq!(fake.fine(), SendFine::SourceMissing);
    }

    #[test]
    fn stopping_the_engine_withdraws_every_send() {
        let mut fake = Fake::new("stop", own_clock(), Some(2));
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        let stop = AtomicBool::new(true);
        let path = fake.path.clone();
        fake.pass.run(&stop, &AtomicU64::new(0));
        assert_eq!(path.world().calls, ["close 1 Withdraw"]);
    }

    #[test]
    fn a_pass_that_faults_every_time_does_not_beat() {
        let run = |fault: bool| {
            let Fake { mut pass, _dir, .. } = Fake::new("faulting", own_clock(), Some(2));
            pass.fault_each_pass = fault;
            let stop = Arc::new(AtomicBool::new(false));
            let beat = Arc::new(AtomicU64::new(u64::MAX));
            let (s, b) = (stop.clone(), beat.clone());
            let thread = std::thread::spawn(move || pass.run(&s, &b));
            std::thread::sleep(Duration::from_millis(100));
            let first = beat.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(200));
            let last = beat.load(Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
            thread.join().unwrap();
            drop(_dir);
            (first, last)
        };
        let (first, last) = run(true);
        assert_eq!(first, last, "no pass was done, so no beat after the start");
        let (first, last) = run(false);
        assert!(last > first, "a pass done beats: {first} then {last}");
    }

    /// A SAP announcement from another origin at `group`, session `id`.
    fn other(group: Ipv4Addr, id: u64, deleted: bool) -> Vec<u8> {
        let text = format!(
            "v=0\r\no=- {id} 1 IN IP4 {ORIGIN}\r\ns=Other\r\nt=0 0\r\nm=audio 5004 RTP/AVP 97\r\nc=IN IP4 {group}/32\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
        );
        sap::write(deleted, sap::id_hash(&text), ORIGIN, &text)
    }

    #[test]
    fn another_origin_announcing_a_sends_address_stops_it_until_that_announcement_goes() {
        let mut fake = Fake::new("conflict", own_clock(), Some(2));
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        let group = lock(&fake.pass.core).patch().sends[0].group;
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&other(group, 991, false), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut lock(&fake.pass.core), 10, 1_010, &mut events);
        assert_eq!(fake.fine(), SendFine::Conflict);
        fake.pass();
        assert_eq!(fake.calls(), ["close 1 Withdraw"]);
        // The other origin withdraws (a time-out would be a Lost too): the send opens again.
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&other(group, 991, true), 20)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        assert!(
            matches!(events[..], [StreamEvent::Lost { .. }]),
            "{events:?}"
        );
        take_events(&mut lock(&fake.pass.core), 30, 1_030, &mut events);
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g2"]);
    }

    #[test]
    fn a_sends_address_on_the_second_stream_of_an_announcement_is_a_conflict() {
        let mut fake = Fake::new("second-stream", own_clock(), Some(2));
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        let group = lock(&fake.pass.core).patch().sends[0].group;
        let elsewhere = Ipv4Addr::new(239, 69, 77, 1);
        let text = format!(
            "v=0\r\no=- 992 1 IN IP4 {ORIGIN}\r\ns=Other Two\r\nt=0 0\r\n\
             m=audio 5004 RTP/AVP 97\r\nc=IN IP4 {elsewhere}/32\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
             m=audio 5004 RTP/AVP 97\r\nc=IN IP4 {group}/32\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
        );
        let packet = sap::write(false, sap::id_hash(&text), ORIGIN, &text);
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&packet, 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        assert_eq!(events.len(), 2, "{events:?}");
        take_events(&mut lock(&fake.pass.core), 10, 1_010, &mut events);
        assert_eq!(fake.fine(), SendFine::Conflict);
        let groups = lock(&fake.pass.core).send_announced_groups();
        assert_eq!(groups, [group, elsewhere].into_iter().collect());
    }

    #[test]
    fn the_sends_own_announcement_is_not_a_conflict() {
        let mut fake = Fake::new("own", own_clock(), Some(2));
        fake.pass();
        let (group, id) = {
            let core = lock(&fake.pass.core);
            (
                core.patch().sends[0].group,
                core.patch().sends[0].session_id,
            )
        };
        let mut directory = Directory::new();
        let mut events: Vec<StreamEvent> = directory
            .handle_packet(&other(group, id, false), 0)
            .map(StreamEvent::from_sap)
            .unwrap_or_default();
        take_events(&mut lock(&fake.pass.core), 10, 1_010, &mut events);
        assert_eq!(fake.fine(), SendFine::Opening);
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
    }

    #[test]
    fn a_fault_in_one_send_action_of_three_is_mended_and_the_others_are_carried_out() {
        let mut fake = Fake::new("three", own_clock(), Some(2));
        for name in ["Example Two", "Example Three"] {
            let now = fake.pass.now_ms();
            lock(&fake.pass.core)
                .add_send(
                    now,
                    1_000,
                    anyway_route_core::core::NewSend {
                        name: name.into(),
                        sources: vec![1],
                        enabled: true,
                    },
                )
                .unwrap();
        }
        let ids: Vec<u32> = lock(&fake.pass.core)
            .patch()
            .sends
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids.len(), 3);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        fake.path.world().panic_once = vec![format!("open {b} g1")];
        fake.pass();
        fake.pass();
        let calls = fake.calls();
        for id in [a, b, c] {
            assert!(calls.contains(&format!("open {id} g1")), "{calls:?}");
        }
        let fine = |id| lock(&fake.pass.core).send_state(id).unwrap().fine;
        // The open that faulted is a path that died: Failed, opened again later.
        assert_eq!(fine(b), SendFine::Failed);
        assert_eq!(fine(a), SendFine::Opening);
        assert_eq!(fine(c), SendFine::Opening);

        // A close that faults is tried again as a withdrawal; the next close still happens.
        fake.path.world().panic_once = vec![format!("close {a} Withdraw")];
        for id in [a, c] {
            let now = fake.pass.now_ms();
            lock(&fake.pass.core)
                .set_send_enabled(now, 1_000, id, false)
                .unwrap();
        }
        fake.pass();
        let calls = fake.calls();
        let closes_of_a = calls
            .iter()
            .filter(|c| **c == format!("close {a} Withdraw"))
            .count();
        assert_eq!(closes_of_a, 2, "not tried again: {calls:?}");
        assert!(calls.contains(&format!("close {c} Withdraw")), "{calls:?}");
        assert!(fake.path.world().opened.iter().all(|s| s.id != a));
    }

    #[test]
    fn a_loss_of_lock_is_held_three_seconds_before_the_sends_are_told() {
        let mut hold = LockHold::default();
        // Never locked: no lock at once.
        assert_eq!(hold.next(0, PtpState::Unlocked), Some(PtpState::Unlocked));
        assert_eq!(hold.next(10, PtpState::Unlocked), None);
        assert_eq!(
            hold.next(20, PtpState::Following),
            Some(PtpState::Following)
        );
        // A flicker of one pass: nothing.
        assert_eq!(hold.next(70, PtpState::Unlocked), None);
        assert_eq!(hold.next(120, PtpState::Following), None);
        // 2.9 s without, then back: nothing.
        assert_eq!(hold.next(1_000, PtpState::Unlocked), None);
        assert_eq!(hold.next(3_899, PtpState::Unlocked), None);
        assert_eq!(hold.next(3_900, PtpState::Following), None);
        // 3.1 s without: no lock; then back: following.
        assert_eq!(hold.next(5_000, PtpState::Unlocked), None);
        assert_eq!(hold.next(7_999, PtpState::Unlocked), None);
        assert_eq!(
            hold.next(8_100, PtpState::Unlocked),
            Some(PtpState::Unlocked)
        );
        assert_eq!(hold.next(8_200, PtpState::Unlocked), None);
        assert_eq!(
            hold.next(8_300, PtpState::Following),
            Some(PtpState::Following)
        );
        assert_eq!(PTP_LOSS_HOLD_MS, 3_000);
    }

    #[test]
    fn a_send_rides_out_a_short_loss_of_lock_and_stops_after_a_long_one() {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 0 },
        };
        let mut fake = Fake::new("lock-hold", rules, Some(2));
        let ptp = Arc::new(Mutex::new(PtpState::Following));
        fake.pass.fake_ptp = Some(ptp.clone());
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        fake.path.world().sent = 5;
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Sending);
        // One pass without a lock: nothing closes, nothing is announced anew.
        *ptp.lock().unwrap() = PtpState::Unlocked;
        fake.pass();
        *ptp.lock().unwrap() = PtpState::Following;
        fake.pass();
        assert!(fake.calls().is_empty());
        assert_eq!(fake.fine(), SendFine::Sending);
        // A long loss: closed after the hold, with the reason as before.
        *ptp.lock().unwrap() = PtpState::Unlocked;
        let lost = Instant::now();
        let closed = loop {
            // Packets keep leaving, on the last clock model.
            fake.path.world().sent += 1;
            fake.pass();
            let calls = fake.calls();
            if !calls.is_empty() {
                break (calls, lost.elapsed());
            }
            assert!(lost.elapsed() < Duration::from_secs(5), "never closed");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(closed.0, ["close 1 Withdraw"]);
        assert!(closed.1 >= Duration::from_millis(2_900), "{:?}", closed.1);
        assert_eq!(fake.fine(), SendFine::NoClock);
        assert!(fake.lines().iter().any(|l| l == "waiting for a PTP clock"));
        // The lock back: opened again.
        *ptp.lock().unwrap() = PtpState::Following;
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g2"]);
    }

    /// A Fake on a PTP-timed send that is sending on a lock the test controls.
    fn locked_sending(tag: &str) -> (Fake, Arc<Mutex<PtpState>>) {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 0 },
        };
        let mut fake = Fake::new(tag, rules, Some(2));
        let ptp = Arc::new(Mutex::new(PtpState::Following));
        fake.pass.fake_ptp = Some(ptp.clone());
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        fake.path.world().sent = 5;
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Sending);
        (fake, ptp)
    }

    fn rename(fake: &Fake, name: &str) {
        let now = fake.pass.now_ms();
        lock(&fake.pass.core)
            .rename_send(now, 1_000, 1, name.to_string())
            .unwrap();
    }

    #[test]
    fn an_open_during_the_lock_hold_waits_for_the_lock_to_return() {
        let (mut fake, ptp) = locked_sending("hold-open-back");
        *ptp.lock().unwrap() = PtpState::Unlocked;
        fake.pass();
        // A rename in the hold: Paradiso would refuse an open without a lock, so none is issued.
        rename(&fake, "Example Renamed");
        fake.pass();
        fake.pass();
        // The old session is parked (its announcement stays up); no open goes out.
        assert_eq!(
            fake.calls(),
            ["close 1 LeaveAnnounced"],
            "opened with no lock"
        );
        assert!(
            fake.lines().iter().all(|l| !l.contains("fail")),
            "{:?}",
            fake.lines()
        );
        // The lock back inside the hold: the open goes out then, once.
        *ptp.lock().unwrap() = PtpState::Following;
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g2"]);
        fake.pass();
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn an_open_held_when_the_hold_ends_is_dropped_and_the_send_waits_for_a_clock() {
        let (mut fake, ptp) = locked_sending("hold-open-ends");
        *ptp.lock().unwrap() = PtpState::Unlocked;
        fake.pass();
        rename(&fake, "Example Renamed");
        fake.pass();
        assert_eq!(
            fake.calls(),
            ["close 1 LeaveAnnounced"],
            "opened with no lock"
        );
        let began = Instant::now();
        let mut calls = Vec::new();
        while calls.is_empty() {
            fake.pass();
            calls = fake.calls();
            assert!(began.elapsed() < Duration::from_secs(5), "never closed");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Only the close: never an open that the clock service would refuse.
        assert_eq!(calls, ["close 1 Withdraw"]);
        assert_eq!(fake.fine(), SendFine::NoClock);
        assert!(
            fake.lines().iter().all(|l| !l.contains("fail")),
            "{:?}",
            fake.lines()
        );
        fake.pass();
        assert!(fake.calls().is_empty());
        *ptp.lock().unwrap() = PtpState::Following;
        fake.pass();
        assert_eq!(fake.calls().len(), 1);
        assert!(fake.calls().is_empty());
    }

    fn engine_lines(fake: &Fake) -> Vec<String> {
        lock(&fake.pass.core)
            .history()
            .since(0)
            .into_iter()
            .filter(|e| e.subscription == 0)
            .map(|e| e.line)
            .collect()
    }

    // What the fake clock above leaves out is Runner::ptp_service and the service it starts. Its
    // port 319 needs a capability not every machine (or CI runner) has, but a service that
    // cannot start is the same path on any of them: the interface here is an address of this
    // machine's documentation range, which no local interface holds.

    #[test]
    fn a_ptp_service_that_cannot_start_is_said_and_the_send_waits_for_a_clock() {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 0 },
        };
        let mut fake = Fake::new("ptp-cannot-start", rules, Some(2));
        for _ in 0..3 {
            fake.pass();
        }
        // The real Runner::ptp_service ran (no fake clock is set) and failed, each pass.
        assert!(fake.pass.send_ptp.is_none());
        assert_eq!(fake.fine(), SendFine::NoClock);
        assert!(fake.calls().is_empty(), "opened with no clock");
        let said: Vec<String> = engine_lines(&fake)
            .into_iter()
            .filter(|l| l.contains("could not start"))
            .collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("PTP in domain 0 could not start: ")
                && said[0].ends_with("; sends timed by PTP wait for it"),
            "{said:?}"
        );
    }

    #[test]
    fn an_open_timed_by_ptp_whose_service_cannot_start_is_a_send_that_died() {
        let rules = SendRules {
            allow_wifi: false,
            clock: SendClock::Ptp { domain: 0 },
        };
        let mut fake = Fake::new("ptp-open-died", rules, Some(2));
        // The machine is told there is a lock without the pass, so that its open goes to the
        // engine's real path (a fake clock would put it to the fake one).
        let now = fake.pass.now_ms();
        let actions = {
            let mut core = lock(&fake.pass.core);
            core.send_link(now, 1_000, LinkKind::Wired);
            core.send_source(now, 1_000, Some(2));
            core.send_clock(now, 1_000, PtpState::Following);
            core.take_send_actions()
        };
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, SendAction::Open { spec } if matches!(spec.clock, SendClock::Ptp { .. }))),
            "{actions:?}"
        );
        fake.pass.apply_sends(actions);
        assert!(
            fake.calls().is_empty(),
            "the path was opened with no service"
        );
        // The open that could not go ahead is a send that died, said with the service's error.
        assert_eq!(fake.fine(), SendFine::Failed);
        assert!(
            fake.lines()
                .iter()
                .any(|l| l.contains("PTP in domain 0 could not start")),
            "{:?}",
            fake.lines()
        );
    }

    /// A send of the own clock, sending (its count at 5).
    fn own_sending(tag: &str) -> Fake {
        let mut fake = Fake::new(tag, own_clock(), Some(2));
        fake.pass();
        assert_eq!(fake.calls(), ["open 1 g1"]);
        fake.path.world().sent = 5;
        fake.pass();
        assert_eq!(fake.fine(), SendFine::Sending);
        fake
    }

    #[test]
    fn a_slow_pass_is_not_a_stall_when_the_packets_kept_leaving() {
        let mut fake = own_sending("slow-pass");
        // The engine thread is held for 1.2 s (a device opened, a save, a withdrawal) while the
        // send thread goes on: the count rose over the pass, so nothing is stalled.
        std::thread::sleep(Duration::from_millis(1_200));
        fake.path.world().sent = 1_205;
        fake.pass();
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        assert_eq!(fake.fine(), SendFine::Sending);
    }

    #[test]
    fn a_count_flat_across_a_second_of_reports_is_a_stall() {
        let mut fake = own_sending("real-stall");
        let began = Instant::now();
        let calls = loop {
            fake.pass();
            let calls = fake.calls();
            if !calls.is_empty() {
                break calls;
            }
            assert!(began.elapsed() < Duration::from_secs(4), "never stalled");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(calls, ["close 1 LeaveAnnounced"]);
        assert!(
            began.elapsed() >= Duration::from_millis(980),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(fake.fine(), SendFine::Failed);
    }

    #[test]
    fn a_slow_pass_then_a_flat_report_needs_a_full_second_of_flat_reports() {
        let mut fake = own_sending("slow-then-flat");
        std::thread::sleep(Duration::from_millis(1_200));
        // The count did not move, but nothing says it was flat before this report.
        fake.pass();
        assert!(
            fake.calls().is_empty(),
            "failed at once: {:?}",
            fake.calls()
        );
        assert_eq!(fake.fine(), SendFine::Sending);
        let flat_from = Instant::now();
        let calls = loop {
            fake.pass();
            let calls = fake.calls();
            if !calls.is_empty() {
                break calls;
            }
            assert!(
                flat_from.elapsed() < Duration::from_secs(4),
                "never stalled"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(calls, ["close 1 LeaveAnnounced"]);
        assert!(
            flat_from.elapsed() >= Duration::from_millis(980),
            "{:?}",
            flat_from.elapsed()
        );
    }

    #[test]
    fn an_open_held_for_a_send_closed_in_the_same_pass_is_not_issued() {
        let (mut fake, ptp) = locked_sending("hold-open-closed");
        *ptp.lock().unwrap() = PtpState::Unlocked;
        fake.pass();
        rename(&fake, "Example Renamed");
        fake.pass();
        assert_eq!(fake.calls(), ["close 1 LeaveAnnounced"]);
        // In one pass the lock is back and the send is deleted: its held open must not go out
        // before (or after) the close.
        *ptp.lock().unwrap() = PtpState::Following;
        let now = fake.pass.now_ms();
        lock(&fake.pass.core).remove_send(now, 1_000, 1).unwrap();
        fake.pass();
        assert_eq!(fake.calls(), ["close 1 Withdraw"]);
        fake.pass();
        assert!(fake.calls().is_empty());
    }
}
