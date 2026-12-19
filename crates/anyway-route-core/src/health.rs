// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Network health: a short history of the engine's PTP clock and of each subscription, and the
//! alerts read from it. Pure: no I/O, no threads, no clock but the times each call is given.
//!
//! **The history.** Once a second ([`SAMPLE_MS`]) the engine's clock (offset, path delay,
//! jitter, leader, lock) and each subscription's counts (lost, late and resyncs in that second,
//! whether it was missing, its tightest margin) are kept as one point, in rings of
//! [`HISTORY_POINTS`] points (5 minutes). Each ring is allocated once, when the clock or the
//! subscription is first seen; a point is a few plain numbers, so taking one allocates
//! nothing, and no packet ever passes through here (the engine's passes give the counts its
//! sessions keep).
//!
//! **The alerts**, each with hysteresis: raised only once its condition has held for the time
//! given, and cleared only once the opposite has held for the time given, so a condition that
//! comes and goes stays raised rather than raised and cleared by turns. Times are measured on
//! the points, so in fact they are up to a second longer.
//!
//! | Alert | Level | Raised when | Cleared when |
//! |---|---|---|---|
//! | clock unlocked | fail | a PTP clock runs and is not locked for 10 s | locked for 10 s, or no clock runs for 10 s |
//! | leader changed | warn | the leader followed changes from one known leader to another | no change for 60 s |
//! | silence | fail | an enabled subscription is missing (no packet for 2 s, rule 9) for 5 s | receiving for 5 s; at once when disabled |
//! | sync lost | warn | the clock a subscription is timed by lost its lock (flag 4, clock holdover) for 2 s | the flag down for 10 s |
//! | resyncing | warn | flag 512 (rule 18, its own hysteresis) is set | it is cleared |
//! | margin low | warn | receiving, with a headroom under 1 ms in every second for 3 s | 2 ms or more in every second for 10 s |
//!
//! Four more are about the patch file and stand for the engine's life, from its start
//! ([`Health::stand`]); a restart that reads the file whole clears them:
//!
//! | Alert | Level | Raised when |
//! |---|---|---|
//! | patch recovered | warn | the patch file was damaged and its previous copy was read in its place |
//! | patch unreadable | fail | neither the patch file nor its previous copy could be read: an empty patch |
//! | changes not kept | warn | read-only (`--read-only`): changes are kept in memory only |
//! | pinned | warn | pinned (`--pinned`): the file decides, and changes are refused |
//!
//! The headroom is the tightest margin of a second (between the newest frame received and the
//! furthest one a block needed) plus the reach of the player's resampler: how much later the
//! packets could have come before silence was played. A second with no block played moves
//! neither way; a second between 1 and 2 ms agrees with the alert as it stands, so it stops a
//! raise or a clear on its way (each needs its whole time held without a break). For silence,
//! likewise, a second neither missing nor receiving (found, say) agrees with it as it stands.
//!
//! **Why these numbers** (all provisional):
//! - Clock unlocked, 10 s: a best-master election, or a leader's restart, unlocks a follower for
//!   a few seconds as a matter of course; an alert should mean it did not settle.
//! - Leader changed, held 60 s: a change is worth seeing, but once is enough; a further change
//!   within the minute holds it again rather than raising another.
//! - Silence, 5 s on top of rule 9's 2 s: a sender that restarts, or a switch port that comes
//!   back, is missing for a few seconds; 7 s in all with no packet is a stream that went.
//! - Sync lost, 2 s up, 10 s down: holdover plays on, so it is a warning; quick to say, slow to
//!   take back, as the lock tends to come and go before it holds.
//! - Margin low, under 1 ms, back at 2 ms: 1 ms is one AES67 packet time (the default), so under
//!   it one late packet more is a gap; 2 ms, two packets, is a clear margin again, and the gap
//!   between them keeps a link that sits at the edge from raising and clearing by turns.
//!
//! **Cost.** Each subscription keeps HISTORY_POINTS points of 32 bytes (about 9.4 KiB); the
//! clock keeps HISTORY_POINTS of 80 bytes (about 23.4 KiB) once. A point is taken once a second,
//! and costs one step for each subscription.

use std::collections::{BTreeMap, BTreeSet};

use crate::dropouts::Counts;
use crate::network::{ClockRole, ClockState};
use crate::resolve::{Fine, Flags};

/// How often a point is taken.
pub const SAMPLE_MS: u64 = 1_000;
/// Points kept in each ring: 5 minutes at one a second.
pub const HISTORY_POINTS: usize = 300;
/// The span the summaries are read over (GetHealth, /metrics).
pub const SUMMARY_MS: u64 = 60_000;
/// The span the tightest headroom and the counts that grade a link are read over.
pub const RECENT_MS: u64 = 10_000;

pub const CLOCK_UNLOCKED_RAISE_MS: u64 = 10_000;
pub const CLOCK_UNLOCKED_CLEAR_MS: u64 = 10_000;
pub const LEADER_CHANGED_HOLD_MS: u64 = 60_000;
pub const SILENCE_RAISE_MS: u64 = 5_000;
pub const SILENCE_CLEAR_MS: u64 = 5_000;
pub const SYNC_LOST_RAISE_MS: u64 = 2_000;
pub const SYNC_LOST_CLEAR_MS: u64 = 10_000;
pub const MARGIN_LOW_RAISE_MS: u64 = 3_000;
pub const MARGIN_LOW_CLEAR_MS: u64 = 10_000;
/// Headroom under this is low.
pub const MARGIN_LOW_MS: f64 = 1.0;
/// Headroom at or over this is enough again.
pub const MARGIN_OK_MS: f64 = 2.0;

/// A ring of at most its capacity of points, oldest dropped first. Allocated once.
#[derive(Clone, Debug)]
pub struct Ring<T: Copy + Default> {
    buf: Box<[T]>,
    /// The index of the oldest point.
    start: usize,
    len: usize,
}

impl<T: Copy + Default> Ring<T> {
    pub fn new(capacity: usize) -> Ring<T> {
        Ring {
            buf: vec![T::default(); capacity.max(1)].into_boxed_slice(),
            start: 0,
            len: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Adds a point, dropping the oldest when full. Never allocates.
    pub fn push(&mut self, value: T) {
        let cap = self.buf.len();
        if self.len < cap {
            self.buf[(self.start + self.len) % cap] = value;
            self.len += 1;
        } else {
            self.buf[self.start] = value;
            self.start = (self.start + 1) % cap;
        }
    }

    /// The points, newest first.
    pub fn newest_first(&self) -> impl Iterator<Item = &T> + '_ {
        let cap = self.buf.len();
        (0..self.len)
            .rev()
            .map(move |i| &self.buf[(self.start + i) % cap])
    }

    pub fn newest(&self) -> Option<&T> {
        self.newest_first().next()
    }
}

/// One point of the clock's history.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClockPoint {
    /// When it was taken on the engine's monotonic clock, which the summaries' windows are
    /// measured on (a step of the wall clock does not stretch or shrink them).
    pub at_ms: u64,
    /// When it was taken, in milliseconds since 1970 (for people, and GetClockHistory).
    pub unix_ms: u64,
    pub role: ClockRole,
    pub locked: bool,
    pub offset_ns: Option<i64>,
    pub path_delay_ns: Option<i64>,
    pub jitter_ns: Option<i64>,
    /// The leader's clock identity.
    pub leader: Option<[u8; 8]>,
}

/// One point of a subscription's history: what happened in the second before it. Kept small
/// (32 bytes), since each subscription keeps HISTORY_POINTS of them: a second's counts fit a
/// u32 (they saturate there), and a headroom an f32.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkPoint {
    /// When it was taken on the engine's monotonic clock (see [`ClockPoint::at_ms`]).
    pub at_ms: u64,
    pub lost: u32,
    pub late: u32,
    pub resyncs: u32,
    /// Its tightest headroom in the second, in ms; NaN when no block was played (see
    /// [`LinkPoint::headroom`]).
    pub headroom_ms: f32,
    /// It was missing (fine state Missing) at the point.
    pub missing: bool,
}

impl LinkPoint {
    /// Its tightest headroom in the second, in ms; None when no block was played.
    pub fn headroom(&self) -> Option<f64> {
        (!self.headroom_ms.is_nan()).then_some(f64::from(self.headroom_ms))
    }
}

/// What an alert is about. Numbered for the wire (the extension's Alerts); new kinds take new
/// numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertKind {
    ClockUnlocked,
    LeaderChanged,
    Silence,
    SyncLost,
    Resyncing,
    MarginLow,
    PatchRecovered,
    PatchUnreadable,
    ChangesNotKept,
    Pinned,
    PatchEdited,
}

impl AlertKind {
    pub const ALL: [AlertKind; 11] = [
        AlertKind::ClockUnlocked,
        AlertKind::LeaderChanged,
        AlertKind::Silence,
        AlertKind::SyncLost,
        AlertKind::Resyncing,
        AlertKind::MarginLow,
        AlertKind::PatchRecovered,
        AlertKind::PatchUnreadable,
        AlertKind::ChangesNotKept,
        AlertKind::Pinned,
        AlertKind::PatchEdited,
    ];

    pub fn number(self) -> u8 {
        match self {
            AlertKind::ClockUnlocked => 1,
            AlertKind::LeaderChanged => 2,
            AlertKind::Silence => 3,
            AlertKind::SyncLost => 4,
            AlertKind::Resyncing => 5,
            AlertKind::MarginLow => 6,
            AlertKind::PatchRecovered => 7,
            AlertKind::PatchUnreadable => 8,
            AlertKind::ChangesNotKept => 9,
            AlertKind::Pinned => 10,
            AlertKind::PatchEdited => 11,
        }
    }

    /// Its name, as /metrics labels it.
    pub fn name(self) -> &'static str {
        match self {
            AlertKind::ClockUnlocked => "clock_unlocked",
            AlertKind::LeaderChanged => "leader_changed",
            AlertKind::Silence => "silence",
            AlertKind::SyncLost => "sync_lost",
            AlertKind::Resyncing => "resyncing",
            AlertKind::MarginLow => "margin_low",
            AlertKind::PatchRecovered => "patch_recovered",
            AlertKind::PatchUnreadable => "patch_unreadable",
            AlertKind::ChangesNotKept => "changes_not_kept",
            AlertKind::Pinned => "pinned",
            AlertKind::PatchEdited => "patch_edited",
        }
    }

    pub fn level(self) -> Level {
        match self {
            AlertKind::ClockUnlocked | AlertKind::Silence | AlertKind::PatchUnreadable => {
                Level::Fail
            }
            // A choice made when the engine was set up, not a fault: said, not warned of.
            AlertKind::Pinned => Level::Info,
            _ => Level::Warn,
        }
    }

    /// Words for people.
    fn words(self) -> &'static str {
        match self {
            AlertKind::ClockUnlocked => "the PTP clock is not locked",
            AlertKind::LeaderChanged => "the PTP leader changed",
            AlertKind::Silence => "silence: no packets",
            AlertKind::SyncLost => "sync lost: the PTP lock it is timed by is gone",
            AlertKind::Resyncing => "resyncing: the playout keeps jumping",
            AlertKind::MarginLow => "margin low: packets arrive close to when they are played",
            AlertKind::PatchRecovered => {
                "the patch file was damaged: the engine runs on its previous copy"
            }
            AlertKind::PatchUnreadable => {
                "the patch file cannot be read: the engine runs with an empty patch"
            }
            AlertKind::ChangesNotKept => {
                "read-only: changes are kept in memory only, and lost at a restart"
            }
            AlertKind::Pinned => "pinned: the patch file decides, and changes are refused",
            AlertKind::PatchEdited => {
                "the patch file was edited by hand (or damaged and still whole): read as it is"
            }
        }
    }
}

/// How bad an alert, or a link, is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Said, not a fault: the engine runs as it was set up to (pinned). Grades nothing.
    Info,
    Warn,
    Fail,
}

impl Level {
    pub fn number(self) -> u8 {
        match self {
            Level::Info => 0,
            Level::Warn => 1,
            Level::Fail => 2,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Fail => "fail",
        }
    }
}

/// One alert raised.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    /// Rises by one for each alert raised.
    pub seq: u64,
    pub kind: AlertKind,
    /// The subscription it is about; 0 = the engine (the clock).
    pub endpoint: u32,
    /// When it was raised, in unix milliseconds.
    pub since_unix_ms: u64,
    /// For people.
    pub text: String,
}

impl Alert {
    pub fn level(&self) -> Level {
        self.kind.level()
    }
}

/// A link's grade, as the page shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grade {
    /// Disabled: nothing to grade.
    Off,
    Ok,
    Warn,
    Fail,
}

impl Grade {
    pub fn number(self) -> u8 {
        match self {
            Grade::Off => 0,
            Grade::Ok => 1,
            Grade::Warn => 2,
            Grade::Fail => 3,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Grade::Off => "off",
            Grade::Ok => "ok",
            Grade::Warn => "warn",
            Grade::Fail => "fail",
        }
    }
}

/// What the alerts said at a point.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Raised(Alert),
    Cleared(Alert),
    /// The leader followed changed (from a known leader, or from none).
    LeaderChanged {
        from: Option<[u8; 8]>,
        to: Option<[u8; 8]>,
    },
}

/// A condition with hysteresis.
#[derive(Clone, Copy, Debug, Default)]
struct Hyst {
    raised: bool,
    /// Since when the opposite of `raised` has held.
    since_ms: Option<u64>,
}

impl Hyst {
    /// `bad`: Some(true) the condition holds, Some(false) it does not, None neither (no
    /// reading). Returns Some(raised) when it changes.
    fn step(
        &mut self,
        now_ms: u64,
        bad: Option<bool>,
        raise_ms: u64,
        clear_ms: u64,
    ) -> Option<bool> {
        let bad = bad?;
        if bad == self.raised {
            self.since_ms = None;
            return None;
        }
        let since = *self.since_ms.get_or_insert(now_ms);
        let wait = if self.raised { clear_ms } else { raise_ms };
        if now_ms.saturating_sub(since) >= wait {
            self.raised = bad;
            self.since_ms = None;
            Some(bad)
        } else {
            None
        }
    }

    fn reset(&mut self) -> bool {
        let was = self.raised;
        *self = Hyst::default();
        was
    }
}

/// What the core gives for one subscription at a point.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkInput {
    pub id: u32,
    pub enabled: bool,
    pub fine: Fine,
    pub flags: Flags,
    /// Its counts since the engine started.
    pub since_start: Counts,
}

/// One subscription's health, as GetHealth and /metrics read it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkSummary {
    pub id: u32,
    pub grade: Option<Grade>,
    /// Over the last SUMMARY_MS.
    pub lost: u64,
    pub late: u64,
    pub resyncs: u64,
    /// Seconds missing.
    pub missing_s: u64,
    /// The tightest headroom over the last RECENT_MS, in ms.
    pub headroom_ms: Option<f64>,
    /// Times it went missing since the engine started.
    pub missing_total: u64,
}

/// The clock's health over the last SUMMARY_MS.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClockSummary {
    pub path_delay_ns: Option<i64>,
    pub offset_range_ns: Option<(i64, i64)>,
    pub jitter_range_ns: Option<(i64, i64)>,
    /// Since the engine started.
    pub leader_changes: u64,
}

struct Link {
    history: Ring<LinkPoint>,
    /// The counts at the last point.
    last: Option<Counts>,
    /// The tightest headroom since the last point.
    headroom_ms: Option<f64>,
    fine: Fine,
    enabled: bool,
    was_missing: bool,
    missing_total: u64,
    silence: Hyst,
    sync_lost: Hyst,
    resyncing: Hyst,
    margin_low: Hyst,
}

impl Link {
    fn new() -> Link {
        Link {
            history: Ring::new(HISTORY_POINTS),
            last: None,
            headroom_ms: None,
            fine: Fine::Missing,
            enabled: false,
            was_missing: false,
            missing_total: 0,
            silence: Hyst::default(),
            sync_lost: Hyst::default(),
            resyncing: Hyst::default(),
            margin_low: Hyst::default(),
        }
    }
}

/// The history and the alerts.
pub struct Health {
    clock: Ring<ClockPoint>,
    clock_unlocked: Hyst,
    /// The last known leader, and when it last changed.
    leader: Option<[u8; 8]>,
    leader_changed_ms: Option<u64>,
    leader_changes: u64,
    links: BTreeMap<u32, Link>,
    alerts: Vec<Alert>,
    next_seq: u64,
    next_point_ms: Option<u64>,
    /// Alerts raised since the engine started, by kind.
    raised: BTreeMap<AlertKind, u64>,
}

impl Default for Health {
    fn default() -> Health {
        Health::new()
    }
}

/// A clock identity as `00-1D-C1-FF-FE-12-34-56` read back to its bytes.
pub fn identity_bytes(text: &str) -> Option<[u8; 8]> {
    let mut out = [0u8; 8];
    let mut parts = text.split('-');
    for byte in &mut out {
        let p = parts.next()?;
        if p.len() != 2 {
            return None;
        }
        *byte = u8::from_str_radix(p, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// The bytes of a clock identity as the extension writes it.
pub fn identity_text(id: &[u8; 8]) -> String {
    id.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

impl Health {
    pub fn new() -> Health {
        Health {
            clock: Ring::new(HISTORY_POINTS),
            clock_unlocked: Hyst::default(),
            leader: None,
            leader_changed_ms: None,
            leader_changes: 0,
            links: BTreeMap::new(),
            alerts: Vec::new(),
            next_seq: 1,
            next_point_ms: None,
            raised: BTreeMap::new(),
        }
    }

    /// Whether [`Health::tick`] takes a point at `now_ms`: the caller can leave building its
    /// inputs until it does.
    pub fn due(&self, now_ms: u64) -> bool {
        self.next_point_ms.is_none_or(|at| now_ms >= at)
    }

    /// A subscription's tightest headroom in a pass: its margin, in ms, and its player's reach.
    /// A subscription not seen yet gets its ring here (the next point forgets it if it went).
    pub fn margin(&mut self, id: u32, margin_ms: Option<f64>, reach_frames: u32, rate: u32) {
        let (Some(margin), true) = (margin_ms, rate > 0) else {
            return;
        };
        let headroom = margin + f64::from(reach_frames) * 1000.0 / f64::from(rate);
        if !headroom.is_finite() {
            return;
        }
        let link = self.links.entry(id).or_insert_with(Link::new);
        link.headroom_ms = Some(link.headroom_ms.map_or(headroom, |h| h.min(headroom)));
    }

    /// Takes a point if one is due ([`Health::due`]: SAMPLE_MS since the last), and says what
    /// the alerts did. Subscriptions not in `links` are forgotten, their alerts cleared.
    pub fn tick(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        clock: &ClockState,
        links: &[LinkInput],
    ) -> Vec<Change> {
        if !self.due(now_ms) {
            return Vec::new();
        }
        self.next_point_ms = Some(now_ms + SAMPLE_MS);
        let mut changes = Vec::new();
        self.clock_point(now_ms, unix_ms, clock, &mut changes);
        let present: BTreeSet<u32> = links.iter().map(|l| l.id).collect();
        let gone: Vec<u32> = self
            .links
            .keys()
            .filter(|id| !present.contains(id))
            .copied()
            .collect();
        for id in gone {
            self.links.remove(&id);
            for a in self.take_alerts(|a| a.endpoint == id) {
                changes.push(Change::Cleared(a));
            }
        }
        for input in links {
            self.link_point(now_ms, unix_ms, input, &mut changes);
        }
        changes
    }

    fn clock_point(&mut self, now_ms: u64, unix_ms: u64, c: &ClockState, out: &mut Vec<Change>) {
        let leader = c.leader.as_deref().and_then(identity_bytes);
        self.clock.push(ClockPoint {
            at_ms: now_ms,
            unix_ms,
            role: c.role,
            locked: c.locked,
            offset_ns: c.offset_ns,
            path_delay_ns: c.path_delay_ns,
            jitter_ns: c.jitter_ns,
            leader,
        });
        let bad = c.role != ClockRole::None && !c.locked;
        match self.clock_unlocked.step(
            now_ms,
            Some(bad),
            CLOCK_UNLOCKED_RAISE_MS,
            CLOCK_UNLOCKED_CLEAR_MS,
        ) {
            Some(true) => self.raise(AlertKind::ClockUnlocked, 0, unix_ms, String::new(), out),
            Some(false) => self.clear(AlertKind::ClockUnlocked, 0, out),
            None => {}
        }
        // A change of leader is from one known leader to another: losing the leader is the
        // unlocked alert's, and the first one found is no change.
        if let Some(to) = leader {
            if self.leader.is_some_and(|from| from != to) {
                let from = self.leader;
                self.leader_changes += 1;
                self.leader_changed_ms = Some(now_ms);
                out.push(Change::LeaderChanged { from, to: Some(to) });
                let text = format!(
                    "from {} to {}",
                    from.map(|f| identity_text(&f)).unwrap_or_default(),
                    identity_text(&to)
                );
                if let Some(a) = self
                    .alerts
                    .iter_mut()
                    .find(|a| a.kind == AlertKind::LeaderChanged)
                {
                    // Still raised: it says the newest change and holds again.
                    a.text = format!("{}: {text}", AlertKind::LeaderChanged.words());
                } else {
                    self.raise(AlertKind::LeaderChanged, 0, unix_ms, text, out);
                }
            }
            self.leader = Some(to);
        }
        if self
            .leader_changed_ms
            .is_some_and(|at| now_ms.saturating_sub(at) >= LEADER_CHANGED_HOLD_MS)
        {
            self.leader_changed_ms = None;
            self.clear(AlertKind::LeaderChanged, 0, out);
        }
    }

    fn link_point(&mut self, now_ms: u64, unix_ms: u64, l: &LinkInput, out: &mut Vec<Change>) {
        let second =
            |now: u64, then: u64| u32::try_from(now.saturating_sub(then)).unwrap_or(u32::MAX);
        let link = self.links.entry(l.id).or_insert_with(Link::new);
        let c = l.since_start;
        let last = link.last.unwrap_or(c);
        let missing = l.enabled && l.fine == Fine::Missing;
        let headroom = link.headroom_ms.take();
        link.history.push(LinkPoint {
            at_ms: now_ms,
            lost: second(c.lost, last.lost),
            late: second(c.late, last.late),
            resyncs: second(c.resyncs, last.resyncs),
            headroom_ms: headroom.map_or(f32::NAN, |h| h as f32),
            missing,
        });
        link.last = Some(c);
        if missing && !link.was_missing {
            link.missing_total += 1;
        }
        link.was_missing = missing;
        link.fine = l.fine;
        link.enabled = l.enabled;
        let receiving = l.fine == Fine::Receiving;
        let mut steps = Vec::new();
        if !l.enabled {
            for (kind, h) in [
                (AlertKind::Silence, &mut link.silence),
                (AlertKind::SyncLost, &mut link.sync_lost),
                (AlertKind::Resyncing, &mut link.resyncing),
                (AlertKind::MarginLow, &mut link.margin_low),
            ] {
                if h.reset() {
                    steps.push((kind, false));
                }
            }
        } else {
            // A second neither missing nor receiving (found, or a state that plays nothing)
            // agrees with the alert as it stands: it stops a change on its way, so a raise
            // or a clear needs its whole time held without a break.
            let silence = match l.fine {
                Fine::Missing => Some(true),
                Fine::Receiving => Some(false),
                _ => Some(link.silence.raised),
            };
            // Likewise a headroom between the two thresholds; only a second with no block
            // played moves it neither way (it gives no reading).
            let margin = headroom.filter(|_| receiving).map(|h| {
                if h < MARGIN_LOW_MS {
                    true
                } else if h >= MARGIN_OK_MS {
                    false
                } else {
                    link.margin_low.raised
                }
            });
            let margin = if receiving { margin } else { Some(false) };
            let rules = [
                (
                    AlertKind::Silence,
                    &mut link.silence,
                    silence,
                    SILENCE_RAISE_MS,
                    SILENCE_CLEAR_MS,
                ),
                (
                    AlertKind::SyncLost,
                    &mut link.sync_lost,
                    Some(l.flags.clock_holdover),
                    SYNC_LOST_RAISE_MS,
                    SYNC_LOST_CLEAR_MS,
                ),
                (
                    AlertKind::Resyncing,
                    &mut link.resyncing,
                    Some(l.flags.resyncing),
                    0,
                    0,
                ),
                (
                    AlertKind::MarginLow,
                    &mut link.margin_low,
                    margin,
                    MARGIN_LOW_RAISE_MS,
                    // Leaving Receiving clears it at once: the state says why.
                    if receiving { MARGIN_LOW_CLEAR_MS } else { 0 },
                ),
            ];
            for (kind, h, bad, raise, clear) in rules {
                if let Some(up) = h.step(now_ms, bad, raise, clear) {
                    steps.push((kind, up));
                }
            }
        }
        for (kind, up) in steps {
            if up {
                self.raise(kind, l.id, unix_ms, String::new(), out);
            } else {
                self.clear(kind, l.id, out);
            }
        }
    }

    /// Raises an alert about the engine (endpoint 0) that stands until the engine stops: the
    /// patch file's alerts, which no point clears.
    pub fn stand(&mut self, kind: AlertKind, unix_ms: u64, detail: String) -> Change {
        let mut out = Vec::with_capacity(1);
        self.raise(kind, 0, unix_ms, detail, &mut out);
        out.remove(0)
    }

    fn raise(
        &mut self,
        kind: AlertKind,
        endpoint: u32,
        unix_ms: u64,
        detail: String,
        out: &mut Vec<Change>,
    ) {
        let text = if detail.is_empty() {
            kind.words().to_string()
        } else {
            format!("{}: {detail}", kind.words())
        };
        let alert = Alert {
            seq: self.next_seq,
            kind,
            endpoint,
            since_unix_ms: unix_ms,
            text,
        };
        self.next_seq += 1;
        *self.raised.entry(kind).or_default() += 1;
        self.alerts.push(alert.clone());
        out.push(Change::Raised(alert));
    }

    fn clear(&mut self, kind: AlertKind, endpoint: u32, out: &mut Vec<Change>) {
        for a in self.take_alerts(|a| a.kind == kind && a.endpoint == endpoint) {
            out.push(Change::Cleared(a));
        }
    }

    fn take_alerts(&mut self, which: impl Fn(&Alert) -> bool) -> Vec<Alert> {
        let (taken, kept) = std::mem::take(&mut self.alerts)
            .into_iter()
            .partition(which);
        self.alerts = kept;
        taken
    }

    /// The alerts raised now, oldest first.
    pub fn alerts(&self) -> &[Alert] {
        &self.alerts
    }

    /// Alerts raised since the engine started, by kind.
    pub fn raised_total(&self, kind: AlertKind) -> u64 {
        self.raised.get(&kind).copied().unwrap_or(0)
    }

    /// The clock's points, newest first.
    pub fn clock_history(&self) -> impl Iterator<Item = &ClockPoint> + '_ {
        self.clock.newest_first()
    }

    /// A subscription's points, newest first; none for one not seen.
    pub fn link_history(&self, id: u32) -> Vec<LinkPoint> {
        self.links
            .get(&id)
            .map(|l| l.history.newest_first().copied().collect())
            .unwrap_or_default()
    }

    pub fn clock_summary(&self) -> ClockSummary {
        let newest = self.clock.newest().map_or(0, |p| p.at_ms);
        let widen = |r: Option<(i64, i64)>, v: Option<i64>| match (r, v) {
            (r, None) => r,
            (None, Some(v)) => Some((v, v)),
            (Some((lo, hi)), Some(v)) => Some((v.min(lo), v.max(hi))),
        };
        let (mut offset, mut jitter) = (None, None);
        for p in self
            .clock
            .newest_first()
            .take_while(|p| newest.saturating_sub(p.at_ms) < SUMMARY_MS)
        {
            offset = widen(offset, p.offset_ns);
            jitter = widen(jitter, p.jitter_ns);
        }
        ClockSummary {
            path_delay_ns: self.clock.newest().and_then(|p| p.path_delay_ns),
            offset_range_ns: offset,
            jitter_range_ns: jitter,
            leader_changes: self.leader_changes,
        }
    }

    /// A subscription's summary and grade; None for one not seen yet.
    pub fn link_summary(&self, id: u32) -> Option<LinkSummary> {
        let link = self.links.get(&id)?;
        let newest = link.history.newest().map_or(0, |p| p.at_ms);
        let mut s = LinkSummary {
            id,
            missing_total: link.missing_total,
            ..LinkSummary::default()
        };
        let (mut recent_counts, mut any) = (0, false);
        for p in link.history.newest_first() {
            let age = newest.saturating_sub(p.at_ms);
            if age >= SUMMARY_MS {
                break;
            }
            any = true;
            let (lost, late, resyncs) =
                (u64::from(p.lost), u64::from(p.late), u64::from(p.resyncs));
            s.lost += lost;
            s.late += late;
            s.resyncs += resyncs;
            s.missing_s += u64::from(p.missing);
            if age < RECENT_MS {
                recent_counts += lost + late + resyncs;
                if let Some(h) = p.headroom() {
                    s.headroom_ms = Some(s.headroom_ms.map_or(h, |m: f64| m.min(h)));
                }
            }
        }
        if any {
            s.grade = Some(self.grade(id, link, recent_counts));
        }
        Some(s)
    }

    fn grade(&self, id: u32, link: &Link, recent_counts: u64) -> Grade {
        if !link.enabled {
            return Grade::Off;
        }
        let worst = self
            .alerts
            .iter()
            .filter(|a| a.endpoint == id)
            .map(Alert::level)
            .max();
        match (worst, link.fine) {
            (Some(Level::Fail), _)
            | (
                _,
                Fine::Missing
                | Fine::Conflict
                | Fine::FormatMismatch
                | Fine::NoOutputDevice
                | Fine::NoOutputs,
            ) => Grade::Fail,
            (Some(Level::Warn), _) | (_, Fine::Found) => Grade::Warn,
            _ if recent_counts > 0 => Grade::Warn,
            _ => Grade::Ok,
        }
    }
}

#[cfg(test)]
mod tests;
