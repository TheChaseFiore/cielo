// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The core: one patch, its resolver, its history and its file, held together. Every change to
//! the patch passes through here, so a change is saved before it takes effect and every
//! consequence (a state shown, a line of history, a session to start or stop) is recorded.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::dropouts::{Counters, Dropouts, Sample};
use crate::event_log::{EventLog, Kind, RouteChange, Source};
use crate::health::{identity_text, AlertKind, Change, Health, LinkInput};
use crate::history::History;
use crate::ident::{new_session_id, new_uid, random_u64};
use crate::network::{ClockState, FoundEngine, SeenStream, StreamsSeen, MAX_ENGINES};
use crate::patch::{
    check_sdp, check_text, Format, MapEntry, Patch, PatchError, SendStream, Subscription, MAX_TEXT,
    SEND_PORT,
};
use crate::resolve::{Action, Fine, Report, Resolver, Sighting, State};
use crate::send_state::{
    Announced, ClockChange, DeviceState, LinkKind, PtpState, SendAction, SendMachine, SendReport,
    SendRules, SendState,
};
use crate::store::{Loaded, Mode, Store};

/// Why an edit was not made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    Patch(PatchError),
    /// The patch could not be saved (the reason); nothing was changed.
    NotSaved(String),
    /// The engine is pinned (`--pinned`): the patch file decides, and nothing was changed.
    Pinned,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Patch(e) => e.fmt(f),
            Refused::NotSaved(why) => write!(f, "the patch could not be saved: {why}"),
            Refused::Pinned => write!(
                f,
                "the patch is pinned (--pinned): the patch file decides, and changes are refused"
            ),
        }
    }
}

impl std::error::Error for Refused {}

impl From<PatchError> for Refused {
    fn from(e: PatchError) -> Refused {
        Refused::Patch(e)
    }
}

/// What changed, for whoever tells controllers. Drained by the control side.
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    /// The set of subscriptions, or something a controller shows about one, was edited.
    Endpoints,
    /// The set of sends, or something a controller shows about one, was edited.
    Sends,
    /// The state of this subscription changed.
    Status(u32),
    /// The state of this send changed.
    SendStatus(u32),
    /// The device states (see `Core::device_states`) changed.
    Device,
    /// A history line with this sequence number was added.
    History(u64),
    /// The streams seen announced (see `Core::streams_seen`) changed.
    StreamsSeen,
    /// The devices found by DNS-SD (see `Core::engines`) changed.
    Engines,
    /// The PTP clock (see `Core::clock`) changed in more than its measured values.
    Clock,
    /// The alerts raised (see `Core::health`) changed.
    Alerts,
    /// An event with this sequence number was added to the event log (see `Core::events`).
    Event(u64),
}

/// What a new patch is made of when there is no patch file yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPatch {
    /// The engine's name.
    pub name: String,
    /// Part of the sound output device's name; None = the default output.
    pub device: Option<String>,
    /// One name per output of the device.
    pub outputs: Vec<String>,
    /// Part of the sound input device's name; None = the default input.
    pub input_device: Option<String>,
    /// One name per input of the input device.
    pub inputs: Vec<String>,
    /// The name of the default send: the computer's name. Empty = not known, so no default
    /// send is made (the core keeps it, for a default send made when inputs arrive later).
    pub send_name: String,
}

/// What a controller gives to make a send; the core makes the rest (id, uid, session id, group).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSend {
    pub name: String,
    /// Inputs, 1-based, in channel order.
    pub sources: Vec<u16>,
    pub enabled: bool,
}

pub struct Core {
    patch: Patch,
    /// The name the default send will take (see NewPatch::send_name); empty = not known.
    send_name: String,
    resolver: Resolver,
    /// What each send should do and what state it is in.
    sends: SendMachine,
    history: History,
    store: Store,
    /// The resolver's state for each subscription, with last heard filled in.
    states: BTreeMap<u32, State>,
    /// When each subscription last had a packet, in unix milliseconds.
    heard: BTreeMap<u32, u64>,
    notices: Vec<Notice>,
    actions: Vec<Action>,
    /// The send machine's Open, Close and Resync, for the runner.
    send_actions: Vec<SendAction>,
    /// A save of remembered values failed and none has worked since; said once per streak.
    save_failing: bool,
    /// When each subscription's remembered values were last saved (now_ms).
    remember_saved: BTreeMap<u32, u64>,
    /// Subscriptions whose remembered values wait for a save, and when it is due.
    remember_waiting: BTreeSet<u32>,
    remember_due_ms: Option<u64>,
    /// Where a group pick starts (see `Patch::pick_group`); random but for tests.
    random: fn() -> u32,
    /// Dropouts and receive counts.
    dropouts: Dropouts,
    /// Every stream seen announced, by announcement, for a controller to draw (not the
    /// resolver's: it is never acted on).
    seen: StreamsSeen,
    /// The other AES70 devices found by DNS-SD, as the browser last said.
    engines: Vec<FoundEngine>,
    /// The engine's own page, `http://a.b.c.d:port/`; empty when it serves none.
    web_url: String,
    /// The engine's PTP clock, as the engine last read it.
    clock: ClockState,
    /// The clock's and the subscriptions' recent history, and the alerts.
    health: Health,
    /// Typed events: route changes, leader changes, alerts, start and stop.
    events: EventLog,
}

// Each subscription and send read from the patch file at start is one event: a patch holds so
// few that the start stays in the log behind them.
const _: () = assert!(
    crate::patch::MAX_SUBSCRIPTIONS + crate::patch::MAX_SENDS < crate::event_log::EVENT_LOG_LEN / 4
);

/// Remembered values (descriptions, identities, the clock) of one subscription are saved at most
/// this often; the newest wait in memory, and are saved when it is up.
pub const REMEMBER_SAVE_MS: u64 = 1_000;

pub type Shared = Arc<Mutex<Core>>;

/// Locks the core; a thread that panicked while holding it does not stop the others.
pub fn lock(shared: &Shared) -> MutexGuard<'_, Core> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Core {
    /// Loads the patch. Absent: a new patch from the arguments, saved. Unreadable: an empty
    /// patch in memory, a loud history line, and no saving. A patch with no inputs.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        store: Store,
        log: Option<&Path>,
        name: &str,
        device: Option<&str>,
        outputs: Vec<String>,
        device_present: bool,
        now_ms: u64,
        unix_ms: u64,
    ) -> Core {
        let new = NewPatch {
            name: name.to_string(),
            device: device.map(str::to_string),
            outputs,
            input_device: None,
            inputs: Vec::new(),
            send_name: String::new(),
        };
        Core::open_with(
            store,
            log,
            new,
            SendRules::default(),
            device_present,
            now_ms,
            unix_ms,
        )
    }

    /// Loads the patch. Absent: a new patch from `new`, saved; it gets the default send (see
    /// `Patch::default_send_decided` for exactly when) if the inputs and the name are given
    /// now. A patch file that exists and has not decided it gets it the first time a start
    /// gives the inputs and the name, unless it already holds a send; one that has decided
    /// never does, so a send deleted stays deleted and a file from version 1 is not given
    /// one. What is changed here is kept in memory only once it is saved. Unreadable: an empty patch in memory, a loud history
    /// line, and no saving. `rules` are the send machine's start options: never stored.
    pub fn open_with(
        mut store: Store,
        log: Option<&Path>,
        new: NewPatch,
        rules: SendRules,
        device_present: bool,
        now_ms: u64,
        unix_ms: u64,
    ) -> Core {
        let mut history = History::new(log);
        let mut notices = Vec::new();
        let mut say = |history: &mut History, line: String| {
            if let Some(e) = history.add(unix_ms, 0, line) {
                notices.push(Notice::History(e.seq));
            }
        };
        let fresh = |new: &NewPatch| {
            let mut p = Patch::new(&new.name, new.device.as_deref(), new.outputs.clone());
            p.input_device = new.input_device.clone();
            p.inputs = new
                .inputs
                .iter()
                .map(|i| i.chars().take(MAX_TEXT).collect())
                .collect();
            p
        };
        // Inputs are known when the caller named an input device or listed inputs; an empty
        // list with the default device is "not asked for", and says nothing.
        let inputs_known = new.input_device.is_some() || !new.inputs.is_empty();
        let send_name = clean_send_name(&new.send_name);
        let mode = store.store_mode();
        // The patch file's alerts, raised once the core is made.
        let mut standing: Vec<(AlertKind, String)> = Vec::new();
        let loaded = match store.load() {
            // A damaged file read from its previous copy: in Normal mode the damaged file is
            // set aside and the copy's patch saved as the file, so that the next start reads it
            // whole. Said first, on the line the program prints to stderr.
            Loaded::Recovered(p, mut why) => {
                let previous = "patch.toml.previous";
                let head = format!(
                    "the patch file could not be read ({why}); running on {previous} in its place, so the last change may be lost"
                );
                let line = if mode != Mode::Normal {
                    format!(
                        "{head}; nothing is written in this mode, so the damaged file is left where it is"
                    )
                } else {
                    match store.set_aside_damaged() {
                        Ok(aside) => {
                            let kept = match aside {
                                Some(a) => format!("the damaged file is kept as {}", a.display()),
                                None => "there was no file to set aside".to_string(),
                            };
                            match store.save(&p) {
                                Ok(()) => format!("{head}; {kept}, and the patch is saved again"),
                                Err(e) => format!(
                                    "{head}; {kept}, but the patch could not be saved again ({e}), so the next start reads {previous} again"
                                ),
                            }
                        }
                        Err(e) => {
                            store.mark_unreadable();
                            why.push_str("; it could not be set aside, so changes are refused");
                            format!(
                                "{head}; the damaged file could not be set aside ({e}), so it is left alone and changes are refused"
                            )
                        }
                    }
                };
                say(&mut history, line);
                standing.push((AlertKind::PatchRecovered, why));
                Loaded::Patch(p)
            }
            other => other,
        };
        let patch = match loaded {
            Loaded::Recovered(p, _) => p,
            Loaded::Patch(mut p) => {
                if let Some(why) = store.edited() {
                    say(
                        &mut history,
                        format!(
                            "the patch file was changed since Anyway Route wrote it ({why}); it is read as it is, and the next save writes a fresh checksum line"
                        ),
                    );
                    standing.push((AlertKind::PatchEdited, why.to_string()));
                }
                if let Some(v) = store.migrated_from() {
                    let v1 = if store.v1_copy_taken() {
                        "something already exists at patch.toml.v1, so the version 1 bytes are not copied there"
                    } else {
                        "and with the first save the version 1 bytes are copied, once, to patch.toml.v1"
                    };
                    say(
                        &mut history,
                        format!(
                            "the patch file is version {v}; read as version {}, with no sends, and written so with the next save (the old file is kept as patch.toml.previous; {v1})",
                            p.version
                        ),
                    );
                }
                // A store made without inputs known takes them when a later start knows them.
                // Memory follows the disk: the settled patch replaces the loaded one only
                // once it is saved, so a send that was not saved is never in use.
                // A pinned patch is the file's: nothing is added to it.
                if !p.default_send_decided && inputs_known && mode != Mode::Pinned {
                    let mut settled = p.clone();
                    if settled.inputs.is_empty() {
                        // The device and its inputs go together.
                        settled.inputs = fresh(&new).inputs;
                        settled.input_device = new.input_device.clone();
                    }
                    let lines = settle_default_send(
                        &mut settled,
                        &send_name,
                        true,
                        &BTreeSet::new(),
                        pick_start,
                    );
                    if settled != p {
                        match store.save(&settled) {
                            Ok(()) => {
                                p = settled;
                                for line in lines {
                                    say(&mut history, line);
                                }
                            }
                            Err(e) => say(
                                &mut history,
                                format!("the default send could not be saved ({e}); it is made at the next start that can save"),
                            ),
                        }
                    }
                }
                p
            }
            Loaded::Absent => {
                let mut p = fresh(&new);
                let mut settled = p.clone();
                let lines = settle_default_send(
                    &mut settled,
                    &send_name,
                    inputs_known,
                    &BTreeSet::new(),
                    pick_start,
                );
                match store.save(&settled) {
                    Ok(()) => {
                        p = settled;
                        for line in lines {
                            say(&mut history, line);
                        }
                    }
                    // The new patch stays as it was made, without the send: it is made at
                    // the next start that can save, never two different ones.
                    Err(e) => say(
                        &mut history,
                        format!("the new patch could not be saved: {e}"),
                    ),
                }
                p
            }
            Loaded::Unreadable(why) => {
                say(
                    &mut history,
                    format!(
                        "the patch file could not be read ({why}); starting with an empty patch and leaving the file alone"
                    ),
                );
                standing.push((AlertKind::PatchUnreadable, why));
                let mut p = fresh(&new);
                // Nothing is saved, so nothing is decided.
                p.default_send_decided = true;
                p
            }
        };
        let (resolver, acts) = Resolver::new(&patch.subscriptions, device_present, now_ms);
        let (sends, send_acts) = SendMachine::new(&patch.sends, rules, now_ms);
        let mut core = Core {
            patch,
            send_name,
            resolver,
            sends,
            history,
            store,
            states: BTreeMap::new(),
            heard: BTreeMap::new(),
            notices,
            actions: Vec::new(),
            send_actions: Vec::new(),
            save_failing: false,
            remember_saved: BTreeMap::new(),
            remember_waiting: BTreeSet::new(),
            remember_due_ms: None,
            random: pick_start,
            dropouts: Dropouts::new(),
            seen: StreamsSeen::default(),
            engines: Vec::new(),
            web_url: String::new(),
            clock: ClockState::default(),
            health: Health::new(),
            events: EventLog::new(),
        };
        core.log(unix_ms, 0, Source::Engine, Kind::EngineStarted);
        match mode {
            Mode::Normal => {}
            Mode::ReadOnly => standing.push((AlertKind::ChangesNotKept, String::new())),
            Mode::Pinned => standing.push((AlertKind::Pinned, String::new())),
        }
        for (kind, detail) in standing {
            let change = core.health.stand(kind, unix_ms, detail);
            core.take_change(unix_ms, change);
        }
        let loaded: Vec<(u32, String)> = core
            .patch
            .subscriptions
            .iter()
            .map(|s| (s.id, subscription_words(&s.name)))
            .chain(core.patch.sends.iter().map(|s| (s.id, send_words(&s.name))))
            .collect();
        for (id, what) in loaded {
            core.route(unix_ms, id, Source::PatchFile, RouteChange::Loaded, what);
        }
        core.apply(now_ms, unix_ms, acts);
        core.apply_sends(unix_ms, send_acts);
        core
    }

    /// Fixes where group picks start, so that a test can tell what is picked.
    #[cfg(test)]
    pub(crate) fn set_random(&mut self, random: fn() -> u32) {
        self.random = random;
    }

    /// Where the patch file is.
    pub fn store_path(&self) -> &Path {
        self.store.path()
    }

    /// What the store may write.
    pub fn store_mode(&self) -> Mode {
        self.store.store_mode()
    }

    pub fn patch(&self) -> &Patch {
        &self.patch
    }

    /// The state, with `last_heard_unix_ms` filled in (the resolver has no wall clock).
    pub fn state(&self, id: u32) -> Option<&State> {
        self.states.get(&id)
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    /// The send machine's state for a send.
    pub fn send_state(&self, id: u32) -> Option<&SendState> {
        self.sends.state(id)
    }

    /// The device states the send machine holds (extension codes, `DeviceState::code`).
    pub fn device_states(&self) -> &[DeviceState] {
        self.sends.device_states()
    }

    /// Takes what the send machine said: notes the changes, keeps Open, Close and Resync.
    fn apply_sends(&mut self, unix_ms: u64, acts: Vec<SendAction>) {
        for act in acts {
            match act {
                SendAction::Changed { id, .. } => self.notices.push(Notice::SendStatus(id)),
                SendAction::Say { id, line } => self.say(unix_ms, id, line),
                SendAction::Device { .. } => self.notices.push(Notice::Device),
                for_runner => self.send_actions.push(for_runner),
            }
        }
    }

    /// Tells the send machine of a send as the patch now holds it.
    fn upsert_send(&mut self, now_ms: u64, unix_ms: u64, id: u32) {
        let Some(s) = self.patch.send(id).cloned() else {
            return;
        };
        let acts = self.sends.upsert(now_ms, &s);
        self.apply_sends(unix_ms, acts);
    }

    /// Saves a changed copy of the patch; only if that works does it replace the patch.
    fn commit(&mut self, unix_ms: u64, copy: Patch) -> Result<(), Refused> {
        if self.store.store_mode() == Mode::Pinned {
            return Err(Refused::Pinned);
        }
        // A person's change: once saved, the previous copy an empty start left alone is replaced.
        self.store
            .save_change(&copy)
            .map_err(|e| Refused::NotSaved(e.to_string()))?;
        self.patch = copy;
        // The file now holds whatever was waiting too.
        self.remember_waiting.clear();
        self.remember_due_ms = None;
        self.note_saved(unix_ms);
        Ok(())
    }

    /// A save worked: if the last ones had failed, say the file is being written again.
    fn note_saved(&mut self, unix_ms: u64) {
        if self.save_failing {
            self.save_failing = false;
            self.say(unix_ms, 0, "the patch file is being saved again");
        }
    }

    /// Tells the resolver of a changed subscription, applying what it answers.
    fn upsert(&mut self, now_ms: u64, unix_ms: u64, id: u32) {
        let Some(sub) = self.patch.get(id).cloned() else {
            return;
        };
        let acts = self.resolver.upsert(now_ms, &sub);
        self.apply(now_ms, unix_ms, acts);
    }

    /// Takes what the resolver said: remembers, notes the changes, keeps Join, Leave and Refeed.
    fn apply(&mut self, now_ms: u64, unix_ms: u64, acts: Vec<Action>) {
        let mut remembered = Vec::new();
        let mut shown = Vec::new();
        for act in acts {
            match act {
                Action::Remember {
                    id,
                    sdp,
                    identity,
                    name,
                    last_ptp,
                } => {
                    if let Some(s) = self.patch.get_mut(id) {
                        // What the file could not hold is not kept: the file must stay readable.
                        if let Some(p) = s
                            .paths
                            .first_mut()
                            .filter(|_| check_sdp(Some(&sdp)).is_ok())
                        {
                            p.sdp = Some(sdp);
                        }
                        if let Some(i) = identity.filter(|i| check_text("identity", i).is_ok()) {
                            s.identity = Some(i);
                        }
                        if let Some(n) =
                            name.filter(|n| !n.is_empty() && check_text("name", n).is_ok())
                        {
                            s.name = n;
                        }
                        if let Some(p) = last_ptp {
                            s.last_ptp = p;
                        }
                        remembered.push(id);
                    }
                }
                Action::RememberSecond { id, sdp } => {
                    if let Some(p) = self
                        .patch
                        .get_mut(id)
                        .and_then(|s| s.paths.get_mut(1))
                        .filter(|_| check_sdp(Some(&sdp)).is_ok())
                    {
                        p.sdp = Some(sdp);
                        remembered.push(id);
                    }
                }
                Action::Changed { id, state } => {
                    shown.push((id, state.fine));
                    self.notices.push(Notice::Status(id));
                }
                Action::Say { id, line } => self.say(unix_ms, id, line),
                for_runner => self.actions.push(for_runner),
            }
        }
        // The in-memory patch has the values whether or not the file does: audio does not wait
        // for it. Each subscription's are saved at most once every REMEMBER_SAVE_MS.
        for id in remembered {
            let due = self
                .remember_saved
                .get(&id)
                .map_or(0, |t| t + REMEMBER_SAVE_MS);
            self.remember_waiting.insert(id);
            self.remember_due_ms = Some(self.remember_due_ms.map_or(due, |d| d.min(due)));
        }
        if self.remember_due_ms.is_some_and(|due| now_ms >= due) {
            self.save_remembered(now_ms, unix_ms);
        }
        for (id, fine) in shown {
            for line in self.dropouts.state(now_ms, unix_ms, id, fine) {
                self.say(unix_ms, id, line);
            }
        }
        self.refresh();
    }

    /// Saves the patch for the remembered values waiting.
    fn save_remembered(&mut self, now_ms: u64, unix_ms: u64) {
        for id in std::mem::take(&mut self.remember_waiting) {
            self.remember_saved.insert(id, now_ms);
        }
        self.remember_due_ms = None;
        match self.store.save(&self.patch) {
            Ok(()) => self.note_saved(unix_ms),
            // Said once per streak of failures, not on every remembered value.
            Err(e) if !self.save_failing => {
                self.save_failing = true;
                self.say(unix_ms, 0, format!("the patch could not be saved: {e}"));
            }
            Err(_) => {}
        }
    }

    /// Copies the resolver's states, adding when each was last heard.
    fn refresh(&mut self) {
        self.states = self
            .patch
            .subscriptions
            .iter()
            .filter_map(|s| {
                let mut st = self.resolver.state(s.id)?.clone();
                st.last_heard_unix_ms = self.heard.get(&s.id).copied();
                Some((s.id, st))
            })
            .collect();
    }

    /// Adds a subscription (its id must be `patch().next_id()`). Each subscription that lost an
    /// output to it is told.
    pub fn add(&mut self, now_ms: u64, unix_ms: u64, sub: Subscription) -> Result<u32, Refused> {
        let id = sub.id;
        let mut copy = self.patch.clone();
        let lost = copy.add(sub)?;
        self.commit(unix_ms, copy)?;
        self.route_sub(unix_ms, id, RouteChange::Added);
        self.upsert(now_ms, unix_ms, id);
        for l in lost {
            self.upsert(now_ms, unix_ms, l);
        }
        self.notices.push(Notice::Endpoints);
        Ok(id)
    }

    pub fn remove(&mut self, now_ms: u64, unix_ms: u64, id: u32) -> Result<(), Refused> {
        let mut copy = self.patch.clone();
        copy.remove(id)?;
        let what = subscription_words(self.patch.get(id).map_or("", |s| s.name.as_str()));
        self.commit(unix_ms, copy)?;
        self.route(unix_ms, id, Source::Aes70, RouteChange::Removed, what);
        let acts = self.resolver.remove(now_ms, id);
        for line in self.dropouts.remove(now_ms, unix_ms, id) {
            self.say(unix_ms, id, line);
        }
        self.heard.remove(&id);
        self.remember_saved.remove(&id);
        self.apply(now_ms, unix_ms, acts);
        self.notices.push(Notice::Endpoints);
        Ok(())
    }

    pub fn set_map(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        map: Vec<MapEntry>,
    ) -> Result<(), Refused> {
        let mut copy = self.patch.clone();
        let lost = copy.set_map(id, map)?;
        self.commit(unix_ms, copy)?;
        self.route_sub(unix_ms, id, RouteChange::MapSet);
        self.upsert(now_ms, unix_ms, id);
        for l in lost {
            self.upsert(now_ms, unix_ms, l);
        }
        self.notices.push(Notice::Endpoints);
        Ok(())
    }

    /// Gives subscription `id` a second path (its endpoint is `patch().next_id()`), with the
    /// path's description if one is known. Returns the new endpoint.
    pub fn add_path(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        sdp: Option<String>,
    ) -> Result<u32, Refused> {
        let mut copy = self.patch.clone();
        let endpoint = copy.add_path(id, sdp)?;
        self.commit(unix_ms, copy)?;
        self.route_sub(unix_ms, id, RouteChange::SecondPathAdded);
        self.upsert(now_ms, unix_ms, id);
        self.notices.push(Notice::Endpoints);
        Ok(endpoint)
    }

    /// Removes the second path whose endpoint this is; the subscription stays.
    pub fn remove_path(&mut self, now_ms: u64, unix_ms: u64, endpoint: u32) -> Result<(), Refused> {
        let mut copy = self.patch.clone();
        let id = copy.remove_path(endpoint)?;
        self.commit(unix_ms, copy)?;
        self.route_sub(unix_ms, id, RouteChange::SecondPathRemoved);
        self.upsert(now_ms, unix_ms, id);
        self.notices.push(Notice::Endpoints);
        Ok(())
    }

    /// Adds a send: its id comes from `patch().next_id()`, and its uid, session id and group
    /// are made here, once, and never change. Returns the id.
    /// The group is one no send uses and no stream announced on the network uses.
    pub fn add_send(&mut self, now_ms: u64, unix_ms: u64, s: NewSend) -> Result<u32, Refused> {
        let mut copy = self.patch.clone();
        let announced = self.sends.announced_groups();
        let send = make_send(&copy, s, &announced, &mut || (self.random)());
        let id = send.id;
        copy.add_send(send)?;
        self.commit(unix_ms, copy)?;
        self.route_send(unix_ms, id, RouteChange::Added);
        self.upsert_send(now_ms, unix_ms, id);
        self.notices.push(Notice::Sends);
        Ok(id)
    }

    pub fn remove_send(&mut self, now_ms: u64, unix_ms: u64, id: u32) -> Result<(), Refused> {
        let mut copy = self.patch.clone();
        copy.remove_send(id)?;
        let what = send_words(self.patch.send(id).map_or("", |s| s.name.as_str()));
        self.commit(unix_ms, copy)?;
        self.route(unix_ms, id, Source::Aes70, RouteChange::Removed, what);
        let acts = self.sends.remove(now_ms, id);
        self.apply_sends(unix_ms, acts);
        self.notices.push(Notice::Sends);
        Ok(())
    }

    /// Edits one send in a copy of the patch and saves. The name it checks is the send's own;
    /// the sources are checked against the inputs.
    fn edit_send(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        (id, what): (u32, RouteChange),
        change: impl FnOnce(&mut SendStream),
    ) -> Result<(), Refused> {
        let mut copy = self.patch.clone();
        let send = copy.send_mut(id).ok_or(PatchError::UnknownId(id))?;
        change(send);
        let send = send.clone();
        send.check()?;
        copy.check_sources(&send.sources)?;
        if copy.sends.iter().any(|o| o.id != id && o.name == send.name) {
            return Err(PatchError::DuplicateSendName.into());
        }
        self.commit(unix_ms, copy)?;
        self.route_send(unix_ms, id, what);
        self.upsert_send(now_ms, unix_ms, id);
        self.notices.push(Notice::Sends);
        Ok(())
    }

    pub fn set_send_enabled(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        on: bool,
    ) -> Result<(), Refused> {
        let what = if on {
            RouteChange::Enabled
        } else {
            RouteChange::Disabled
        };
        self.edit_send(now_ms, unix_ms, (id, what), |s| s.enabled = on)
    }

    /// The only edit that changes a send's name.
    pub fn rename_send(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        name: String,
    ) -> Result<(), Refused> {
        self.edit_send(now_ms, unix_ms, (id, RouteChange::Renamed), |s| {
            s.name = name
        })
    }

    /// A person re-picks a send's group: a new one, picked as at creation (no send uses it, no
    /// stream announced on the network uses it), saved; the only edit besides creation that
    /// sets a group. The port, uid, session id and name stay. Returns the new group.
    pub fn repick_send_group(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
    ) -> Result<Ipv4Addr, Refused> {
        if self.patch.send(id).is_none() {
            return Err(PatchError::UnknownId(id).into());
        }
        let announced = self.sends.announced_groups();
        let group = self.patch.pick_group(&announced, &mut || (self.random)());
        self.edit_send(now_ms, unix_ms, (id, RouteChange::SourceSet), |s| {
            s.group = group
        })?;
        Ok(group)
    }

    pub fn set_send_sources(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        sources: Vec<u16>,
    ) -> Result<(), Refused> {
        self.edit_send(now_ms, unix_ms, (id, RouteChange::MapSet), |s| {
            s.sources = sources
        })
    }

    /// Edits one subscription in a copy of the patch, saves, and tells the resolver if asked.
    fn edit(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        (id, what): (u32, RouteChange),
        resolve: bool,
        change: impl FnOnce(&mut Subscription),
    ) -> Result<(), Refused> {
        let mut copy = self.patch.clone();
        let sub = copy.get_mut(id).ok_or(PatchError::UnknownId(id))?;
        change(sub);
        sub.check()?;
        self.commit(unix_ms, copy)?;
        self.route_sub(unix_ms, id, what);
        if resolve {
            self.upsert(now_ms, unix_ms, id);
        }
        self.notices.push(Notice::Endpoints);
        Ok(())
    }

    pub fn set_enabled(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        enabled: bool,
    ) -> Result<(), Refused> {
        let what = if enabled {
            RouteChange::Enabled
        } else {
            RouteChange::Disabled
        };
        self.edit(now_ms, unix_ms, (id, what), true, |s| s.enabled = enabled)
    }

    pub fn set_label(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        label: String,
    ) -> Result<(), Refused> {
        self.edit(now_ms, unix_ms, (id, RouteChange::Renamed), false, |s| {
            s.label = label
        })
    }

    /// Re-points a subscription at a stream name, with a description of it if one is known. A
    /// new name forgets the unit the old one was on.
    pub fn set_source(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        name: String,
        sdp: Option<String>,
    ) -> Result<(), Refused> {
        if name.is_empty() {
            return Err(PatchError::EmptyName.into());
        }
        self.edit(now_ms, unix_ms, (id, RouteChange::SourceSet), true, |s| {
            let same = s.name == name;
            if !same {
                s.identity = None;
            }
            s.name = name;
            // The same name with no description keeps the one stored.
            if let Some(p) = s.paths.first_mut().filter(|_| sdp.is_some() || !same) {
                p.sdp = sdp;
            }
        })
    }

    /// Renames the engine (the patch's name, which is the AES70 device name): saved, with a
    /// history line. Refused, changing nothing, when the patch cannot hold the name or the save
    /// fails. The name it already has changes nothing and says nothing.
    pub fn set_name(&mut self, unix_ms: u64, name: String) -> Result<(), Refused> {
        if name == self.patch.name {
            return Ok(());
        }
        check_text("name", &name)?;
        let mut copy = self.patch.clone();
        let old = std::mem::replace(&mut copy.name, name.clone());
        self.commit(unix_ms, copy)?;
        self.say(
            unix_ms,
            0,
            format!("the engine is now named \"{name}\" (was \"{old}\"); saved"),
        );
        Ok(())
    }

    /// The sound device the program was told to use, when it is not the one the patch names: it
    /// is saved, with a history line. Refused, changing nothing, when the patch cannot hold it
    /// or the save fails.
    pub fn set_device(&mut self, unix_ms: u64, device: Option<String>) -> Result<(), Refused> {
        if device == self.patch.device {
            return Ok(());
        }
        if let Some(d) = &device {
            check_text("device", d)?;
        }
        let mut copy = self.patch.clone();
        copy.device = device.clone();
        self.commit(unix_ms, copy)?;
        let line = match device {
            Some(d) => format!("the sound device is now \"{d}\", as the program was told; saved"),
            None => "the sound device is now the default output; saved".to_string(),
        };
        self.say(unix_ms, 0, line);
        Ok(())
    }

    /// The names of the sound input device's inputs, set once: only while the patch has none (a
    /// send's sources count them, so they are not changed under it). The same names again
    /// change nothing. Saved, with a history line. In a store whose default send is not yet
    /// decided, this is the moment it is: made (from the name given at open) or, with no input
    /// at all, decided against, said once.
    pub fn set_inputs(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        names: Vec<String>,
    ) -> Result<(), Refused> {
        if names != self.patch.inputs && !self.patch.inputs.is_empty() {
            return Err(PatchError::InputsFixed.into());
        }
        for n in &names {
            check_text("input", n)?;
        }
        let mut copy = self.patch.clone();
        let count = names.len();
        copy.inputs = names;
        let announced = self.sends.announced_groups();
        let lines = settle_default_send(&mut copy, &self.send_name, true, &announced, self.random);
        if copy == self.patch {
            return Ok(());
        }
        let made = copy.sends.len() != self.patch.sends.len();
        let set = copy.inputs != self.patch.inputs;
        self.commit(unix_ms, copy)?;
        if set && count > 0 {
            self.say(
                unix_ms,
                0,
                format!("the sound input device has {count} inputs; saved"),
            );
        }
        for line in lines {
            self.say(unix_ms, 0, line);
        }
        if made {
            let ids: Vec<u32> = self.patch.sends.iter().map(|s| s.id).collect();
            for id in ids {
                self.upsert_send(now_ms, unix_ms, id);
            }
            self.notices.push(Notice::Sends);
        }
        Ok(())
    }

    /// The sound input device the program was told to use, when it is not the one the patch
    /// names: saved, with a history line.
    pub fn set_input_device(&mut self, unix_ms: u64, d: Option<String>) -> Result<(), Refused> {
        if d == self.patch.input_device {
            return Ok(());
        }
        if let Some(d) = &d {
            check_text("input device", d)?;
        }
        let mut copy = self.patch.clone();
        copy.input_device = d.clone();
        self.commit(unix_ms, copy)?;
        let line = match d {
            Some(d) => {
                format!("the sound input device is now \"{d}\", as the program was told; saved")
            }
            None => "the sound input device is now the default input; saved".to_string(),
        };
        self.say(unix_ms, 0, line);
        Ok(())
    }

    pub fn found(&mut self, now_ms: u64, unix_ms: u64, sighting: Sighting) {
        let acts = self.resolver.found(now_ms, sighting);
        self.apply(now_ms, unix_ms, acts);
    }

    /// The announcement with this key (see Sighting) went.
    pub fn lost(&mut self, now_ms: u64, unix_ms: u64, key: &str) {
        let acts = self.resolver.lost(now_ms, key);
        self.apply(now_ms, unix_ms, acts);
    }

    pub fn report(&mut self, now_ms: u64, unix_ms: u64, id: u32, report: Report) {
        if let Some(age) = report.packet_age_ms {
            if self.patch.get(id).is_some() {
                self.heard.insert(id, unix_ms.saturating_sub(age));
            }
        }
        let acts = self.resolver.report(now_ms, id, report);
        self.apply(now_ms, unix_ms, acts);
    }

    /// What a subscription's session and player count now (give it before the pass's report):
    /// a dropout that ended is said.
    pub fn sample(&mut self, now_ms: u64, unix_ms: u64, id: u32, sample: &Sample) {
        if self.patch.get(id).is_none() {
            return;
        }
        for line in self.dropouts.sample(now_ms, unix_ms, id, sample) {
            self.say(unix_ms, id, line);
        }
        self.health
            .margin(id, sample.margin_ms, sample.reach_frames, sample.rate);
    }

    /// A subscription's receive counts, since it last began receiving and since the start.
    pub fn counters(&self, id: u32) -> Option<Counters> {
        self.dropouts.counters(id)
    }

    /// The engine is stopping: each subscription's final counts are said.
    pub fn stopping(&mut self, now_ms: u64, unix_ms: u64) {
        for (id, line) in self.dropouts.stop(now_ms, unix_ms) {
            self.say(unix_ms, id, line);
        }
        self.log(unix_ms, 0, Source::Engine, Kind::EngineStopping);
    }

    pub fn tick(&mut self, now_ms: u64, unix_ms: u64) {
        let acts = self.resolver.tick(now_ms);
        self.apply(now_ms, unix_ms, acts);
        // A stop the rate limit held back is said once its time is up.
        for (id, line) in self.dropouts.tick(now_ms, unix_ms) {
            self.say(unix_ms, id, line);
        }
        let acts = self.sends.tick(now_ms);
        self.apply_sends(unix_ms, acts);
        self.health_tick(now_ms, unix_ms);
    }

    /// Takes a point of the health history when one is due, and says what the alerts did: a
    /// history line and an event each, and the Alerts notice.
    fn health_tick(&mut self, now_ms: u64, unix_ms: u64) {
        // The inputs are built only for a pass that takes a point (one a second).
        if !self.health.due(now_ms) {
            return;
        }
        let links: Vec<LinkInput> = self
            .patch
            .subscriptions
            .iter()
            .map(|s| {
                let state = self.states.get(&s.id);
                LinkInput {
                    id: s.id,
                    enabled: s.enabled,
                    fine: state.map_or(Fine::Missing, |st| st.fine),
                    flags: state.map(|st| st.flags).unwrap_or_default(),
                    since_start: self
                        .dropouts
                        .counters(s.id)
                        .map(|c| c.since_start)
                        .unwrap_or_default(),
                }
            })
            .collect();
        let changes = self.health.tick(now_ms, unix_ms, &self.clock, &links);
        for change in changes {
            self.take_change(unix_ms, change);
        }
    }

    /// Says what an alert did: a history line and an event, and the Alerts notice.
    fn take_change(&mut self, unix_ms: u64, change: Change) {
        match change {
            Change::Raised(a) => {
                self.say(unix_ms, a.endpoint, format!("alert: {}", a.text));
                let kind = Kind::AlertRaised { text: a.text };
                self.log(unix_ms, a.endpoint, Source::Engine, kind);
                self.notices.push(Notice::Alerts);
            }
            Change::Cleared(a) => {
                self.say(unix_ms, a.endpoint, format!("alert cleared: {}", a.text));
                let kind = Kind::AlertCleared { text: a.text };
                self.log(unix_ms, a.endpoint, Source::Engine, kind);
                self.notices.push(Notice::Alerts);
            }
            Change::LeaderChanged { from, to } => {
                let kind = Kind::LeaderChanged {
                    from: from.map(|f| identity_text(&f)),
                    to: to.map(|t| identity_text(&t)).unwrap_or_default(),
                };
                self.say(unix_ms, 0, kind.text());
                self.log(unix_ms, 0, Source::Engine, kind);
                // A change while the alert is still raised changes its text.
                self.notices.push(Notice::Alerts);
            }
        }
    }

    /// Adds an event to the event log, with its notice.
    pub fn log(&mut self, unix_ms: u64, endpoint: u32, source: Source, kind: Kind) {
        let seq = self.events.add(unix_ms, endpoint, source, kind);
        self.notices.push(Notice::Event(seq));
    }

    fn route(&mut self, unix_ms: u64, id: u32, source: Source, change: RouteChange, what: String) {
        self.log(unix_ms, id, source, Kind::RouteChanged { change, what });
    }

    /// A subscription changed over AES70 (the only way the core is edited).
    fn route_sub(&mut self, unix_ms: u64, id: u32, change: RouteChange) {
        let what = subscription_words(self.patch.get(id).map_or("", |s| s.name.as_str()));
        self.route(unix_ms, id, Source::Aes70, change, what);
    }

    fn route_send(&mut self, unix_ms: u64, id: u32, change: RouteChange) {
        let what = send_words(self.patch.send(id).map_or("", |s| s.name.as_str()));
        self.route(unix_ms, id, Source::Aes70, change, what);
    }

    /// The clock's and the subscriptions' recent history, and the alerts raised.
    pub fn health(&self) -> &Health {
        &self.health
    }

    /// The event log.
    pub fn events(&self) -> &EventLog {
        &self.events
    }

    /// The send interface's link (see `LinkKind`).
    pub fn send_link(&mut self, now_ms: u64, unix_ms: u64, kind: LinkKind) {
        let acts = self.sends.link(now_ms, kind);
        self.apply_sends(unix_ms, acts);
    }

    /// What the clock service says of PTP.
    pub fn send_clock(&mut self, now_ms: u64, unix_ms: u64, ptp: PtpState) {
        let acts = self.sends.clock(now_ms, ptp);
        self.apply_sends(unix_ms, acts);
    }

    /// The time sends are timed by slewed or stepped.
    pub fn send_clock_changed(&mut self, now_ms: u64, unix_ms: u64, how: ClockChange) {
        let acts = self.sends.clock_changed(now_ms, how);
        self.apply_sends(unix_ms, acts);
    }

    /// The input device's inputs; None = no input device.
    pub fn send_source(&mut self, now_ms: u64, unix_ms: u64, channels: Option<usize>) {
        let acts = self.sends.source(now_ms, channels);
        self.apply_sends(unix_ms, acts);
    }

    /// The engine holds a send's open back for a moment (the clock's lock is lost and being
    /// waited for): the send waits Opening and does not fail as a stall.
    pub fn send_open_waits(&mut self, now_ms: u64, id: u32) {
        self.sends.open_waits(now_ms, id);
    }

    /// What the runner observed of an open send.
    pub fn send_report(&mut self, now_ms: u64, unix_ms: u64, id: u32, report: SendReport) {
        let acts = self.sends.report(now_ms, id, report);
        self.apply_sends(unix_ms, acts);
    }

    /// A stream announced on the network, as the browser sees it (a send's clash is found so).
    pub fn send_announced(&mut self, now_ms: u64, unix_ms: u64, a: Announced) {
        let acts = self.sends.announced(now_ms, a);
        self.apply_sends(unix_ms, acts);
    }

    /// Every stream of one announcement, under `key`: they replace what was held under it.
    pub fn send_announced_streams(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        key: &str,
        streams: Vec<Announced>,
    ) {
        let acts = self.sends.announced_streams(now_ms, key, streams);
        self.apply_sends(unix_ms, acts);
    }

    /// The groups of every stream announced on the network that the send machine holds.
    pub fn send_announced_groups(&self) -> std::collections::BTreeSet<std::net::Ipv4Addr> {
        self.sends.announced_groups()
    }

    /// The announcement under this key was withdrawn or timed out.
    pub fn send_withdrawn(&mut self, now_ms: u64, unix_ms: u64, key: &str) {
        let acts = self.sends.withdrawn(now_ms, key);
        self.apply_sends(unix_ms, acts);
    }

    pub fn device(&mut self, now_ms: u64, unix_ms: u64, present: bool) {
        let acts = self.resolver.device(now_ms, present);
        self.apply(now_ms, unix_ms, acts);
    }

    /// Discovery said a stream named `name` is not offered because it is over one of the receive
    /// library's limits; `why` is its own account of which. Said for the engine, and for each
    /// subscription of that name (names match exactly), so that a subscription that stays
    /// missing says why. It is not a sighting: nothing is joined, no state or count changes, and
    /// a later description of the stream within the limits is found as any other.
    pub fn left_out(&mut self, unix_ms: u64, name: &str, why: &str) {
        self.say(unix_ms, 0, why);
        let ids: Vec<u32> = self
            .patch
            .subscriptions
            .iter()
            .filter(|s| s.name == name)
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.say(unix_ms, id, format!("not received: {why}"));
        }
    }

    /// A history line; 0 is the engine.
    pub fn say(&mut self, unix_ms: u64, id: u32, line: impl Into<String>) {
        if let Some(e) = self.history.add(unix_ms, id, line) {
            self.notices.push(Notice::History(e.seq));
        }
    }

    /// The Join, Leave and Refeed actions for the runner, oldest first.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// The send machine's Open, Close and Resync actions for the runner, oldest first.
    pub fn take_send_actions(&mut self) -> Vec<SendAction> {
        std::mem::take(&mut self.send_actions)
    }

    /// The streams of the announcement under `key` (all of them, as discovery found them):
    /// they replace what was held under it, for `streams_seen`.
    pub fn seen_announced(&mut self, key: &str, streams: Vec<SeenStream>) {
        if self.seen.announced(key, streams) {
            self.notices.push(Notice::StreamsSeen);
        }
    }

    /// The announcement under `key` was withdrawn or timed out.
    pub fn seen_withdrawn(&mut self, key: &str) {
        if self.seen.withdrawn(key) {
            self.notices.push(Notice::StreamsSeen);
        }
    }

    /// Every stream seen announced, in the order of name, host and destination, at most
    /// `network::MAX_STREAMS_SEEN`, each with whether it is one of this engine's sends.
    pub fn streams_seen(&self) -> Vec<(SeenStream, bool)> {
        self.seen
            .list()
            .into_iter()
            .map(|s| (s.clone(), s.is_one_of(&self.patch.sends)))
            .collect()
    }

    /// The other AES70 devices found by DNS-SD, as the browser says them now (in name order),
    /// at most `network::MAX_ENGINES`.
    pub fn set_engines(&mut self, mut engines: Vec<FoundEngine>) {
        engines.truncate(MAX_ENGINES);
        if engines != self.engines {
            self.engines = engines;
            self.notices.push(Notice::Engines);
        }
    }

    pub fn engines(&self) -> &[FoundEngine] {
        &self.engines
    }

    /// The engine's own page, said once its web listener is bound; empty for none.
    pub fn set_web_url(&mut self, url: String) {
        self.web_url = url;
    }

    pub fn web_url(&self) -> &str {
        &self.web_url
    }

    /// The engine's PTP clock as read now; controllers are told when it changes in more than
    /// the offset's and the jitter's values.
    pub fn set_clock(&mut self, clock: ClockState) {
        if clock.changed_from(&self.clock) {
            self.notices.push(Notice::Clock);
        }
        self.clock = clock;
    }

    pub fn clock(&self) -> &ClockState {
        &self.clock
    }

    /// Whether notices are waiting, without taking them.
    pub fn has_notices(&self) -> bool {
        !self.notices.is_empty()
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }
}

/// A subscription as an event names it.
fn subscription_words(name: &str) -> String {
    format!("subscription {name:?}")
}

/// A send as an event names it.
fn send_words(name: &str) -> String {
    format!("send {name:?}")
}

/// The computer's name as a send's name: no control characters, at most MAX_TEXT characters.
fn clean_send_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT)
        .collect()
}

/// Settles the default send of a patch that has not decided it (its group not one in `announced`,
/// which is empty at open: nothing has been heard yet) (see
/// `Patch::default_send_decided`): with inputs known and none, decides against it (said); with
/// inputs and a name, makes it (inputs 1 and 2, or 1 alone) unless the patch already holds a
/// send, in which case it only decides, saying nothing; otherwise waits. Returns the history
/// lines. A patch that is decided is left as it is, for good.
fn settle_default_send(
    p: &mut Patch,
    name: &str,
    inputs_known: bool,
    announced: &BTreeSet<Ipv4Addr>,
    random: fn() -> u32,
) -> Vec<String> {
    if p.default_send_decided || !inputs_known {
        return Vec::new();
    }
    if p.inputs.is_empty() {
        p.default_send_decided = true;
        return vec!["the sound input device has no input, so there is no send".to_string()];
    }
    if name.is_empty() {
        return Vec::new();
    }
    if !p.sends.is_empty() {
        // A person made a send first: the endpoint is on air already.
        p.default_send_decided = true;
        return Vec::new();
    }
    let sources: Vec<u16> = (1..=p.inputs.len().min(2) as u16).collect();
    let send = make_send(
        p,
        NewSend {
            name: name.to_string(),
            sources,
            enabled: true,
        },
        announced,
        &mut || random(),
    );
    let line = format!(
        "made the default send \"{}\" of inputs {:?} to {}:{}",
        send.name, send.sources, send.group, send.port
    );
    // With no send, the send limit and a name clash cannot arise, and the name is clean and
    // not empty; only an id counter at its top could refuse, which no file or edit reaches in
    // practice. If it happens the store stays undecided, so a later start can try again.
    match p.add_send(send) {
        Ok(()) => {
            p.default_send_decided = true;
            vec![line]
        }
        Err(e) => vec![format!("the default send could not be made: {e}")],
    }
}

/// Where a group pick starts: random.
fn pick_start() -> u32 {
    random_u64() as u32
}

/// A send made from what a controller gave: the next id, and a uid, session id and group no
/// other send has; the group is not one in `announced` either (see `Patch::pick_group`).
fn make_send(
    patch: &Patch,
    s: NewSend,
    announced: &BTreeSet<Ipv4Addr>,
    random: &mut dyn FnMut() -> u32,
) -> SendStream {
    let taken: Vec<u64> = patch.sends.iter().map(|o| o.session_id).collect();
    SendStream {
        id: patch.next_id(),
        uid: new_uid(),
        session_id: new_session_id(&taken),
        name: s.name,
        enabled: s.enabled,
        group: patch.pick_group(announced, random),
        port: SEND_PORT,
        sources: s.sources,
        format: Format::default(),
    }
}

#[cfg(test)]
mod tests;
