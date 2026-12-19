// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The resolver: from what discovery reports (a stream appeared, changed, went), what the audio
//! side observed and the passing of time, what each subscription should do and what state it is
//! in. Pure: no I/O, no threads, no clock but the `now_ms` each call is given.
//!
//! Each numbered rule of the design is marked `Rule N` where it is applied. Rules added after
//! the design are stated here, where their tests look for them:
//!
//! - **Rule 7, moving while missing.** A missing streak runs from the moment a subscription first
//!   falls silent after audio (or after a join that brought none) until it has audio again; it
//!   also ends when the subscription is left for any other reason (disabled, no device, no
//!   outputs, a conflict, a format mismatch) or removed, or renamed. Within one streak, every
//!   change of the session's address, whatever rule asks for it, waits until
//!   [`REJOIN_MISSING_MS`] have passed since the session last left that address; the first move
//!   to an address is made at once, and so is the first return to the address the streak began
//!   at (where audio was last heard), so a sender back after a gap beside a silent rival is
//!   played again about 2 s after the rival was found silent, not 30 s. A move is remembered (the patch's description changed) only
//!   once packets arrive at the new address; until then the stored description stays what it
//!   was (a change of identity or name found with the move is stored at once, with the old
//!   description), and wherever the rules ask for the stored description (rule 6, and which
//!   source stands for a stream) the description it moved to stands in for it, so a session
//!   that has just moved stays where it is until it falls silent there. While a move waits, its
//!   own announcement (the same key) moving to a new address is followed there at once; if its
//!   description is announced nowhere any more and its key is gone, the pending move is dropped
//!   and the stored description decides, as if the move had not been made (a return to the
//!   stored address waits as any other move does; a missing session is evaluated on every
//!   tick, so it ends joined once the wait is over). "moved to" is said at most once per
//!   address per streak, and "back to" for the first return; going back to an address already
//!   moved to in the streak keeps the state Missing and says once that the addresses are tried
//!   in turn. So two silent announcers of one name are tried in turn, after the first move and
//!   the first return, at most once every 30 s, and nothing is written to the patch until one
//!   of them sends.
//! - **Rule 17, a sender restarted under a new session id.** Paradiso's SAP directory reports a
//!   session once, and again only for a new version; it does not pass on repeats. Among the SAP
//!   sources of one announcer (the key's host) and one stream name, the one whose key was first
//!   sighted last (a new version of a known key changes nothing) replaces each older one when
//!   that is safe: the older one is at the same address and port
//!   (the new description stands there, and rule 2 restarts the session for a new format), or no
//!   enabled subscription holds it: joined to it, or with it as its stored description (or the
//!   one a pending move went to), while it is Found or Receiving. So a subscription just joined,
//!   or waiting for PTP, or receiving, keeps its source; once it is Missing, or in any other
//!   state (disabled, no outputs, no device, conflict, format mismatch), it holds nothing and the
//!   older one is replaced. A session that followed a replaced source follows the newest. When
//!   a subscription is receiving from the older one and the newer is at another address, both
//!   are kept and rule 6 applies (conflict flag, audio kept); once that
//!   subscription falls silent, the older one is replaced then, and the ordinary rule 7 move
//!   follows the newer (within rule 7's 30 s limit). Sources from different announcers, and
//!   RAVENNA sources, are never replaced so. A replaced session is not forgotten: it is still
//!   announced until its own announcement goes (Paradiso does not pass on its repeats), so when
//!   the session that replaced it goes first, it is given back and weighed again; and a new
//!   version of it keeps its rank (when its key was first sighted). So one packet with a forged
//!   origin hides the real announcement only while the forged one lasts (300 s after its last
//!   packet), not until the real one changes.
//! - **Rule 18, resyncing.** While a subscription is receiving, the playout's jumps (the
//!   session's resync count, in each report) are counted over the last
//!   [`RESYNCING_WINDOW_MS`], sampled once a second: [`RESYNCING_JUMPS`] or more set the flag
//!   `resyncing`, said `resyncing: N resyncs in the last 10 s`; only a window with no jump
//!   clears it, said `no longer resyncing: no resyncs in the last 10 s`, so a playout that jumps
//!   every few seconds stays flagged. The window is 10 to 11 s, as sampled. Leaving Receiving
//!   clears it with no line of its own (the new state's line is said), and the count starts
//!   again. A new session's count, lower than the last, is counted from 0, on top of the old
//!   session's jumps, which stay in the window. Every packet may arrive while it is set: the
//!   fine state stays Receiving.
//! - **Rule 14, a second path.** A subscription with two paths is joined on both, as one stream
//!   sent twice (SMPTE ST 2022-7). The first path is the stream the rules above find. The second
//!   is the second section for the same stream in the announcement the first follows (an
//!   `a=group:DUP` description), when it has one: so a sender that moves or redescribes its
//!   second path is followed, and a new version that changes only its second section joins
//!   again. Else it is the stored second path's address (destination, port, ttl, source) with
//!   the rest of the first path's description, so the two always agree in format; its name is
//!   not looked at, so a rename keeps it. A second path with no description that can be read
//!   is not joined (the flag "second path not played" is up and the first is joined alone). An
//!   announced second path is stored (RememberSecond) once it brings the stream, as a move of
//!   the first is. A second path added, changed or removed while joined is taken by joining
//!   again. When the runner cannot take both, it says why, the flag is up, and the session runs
//!   on one path while the runner tries both again. While both are played, a path that brings
//!   nothing for [`PATH_DOWN_MS`] while the other brings the stream is said to be down (with the
//!   reason when what it brings disagrees with the other path), and back as soon as it brings
//!   it again; when neither brings it the stream is missing (rule 9), and the paths' flags are
//!   left as they were.

use std::collections::{BTreeMap, VecDeque};

use anyway_stream_proto::sdp::{RefClock, Sdp, StreamInfo};

use crate::patch::{MapEntry, Subscription, MAX_CHANNELS};

/// Rule 9: this long without a packet is "missing".
pub const MISSING_AFTER_MS: u64 = 2_000;
/// Rule 1: how long a session last timed by PTP waits for a lock at start.
pub const PTP_WAIT_MS: u64 = 5_000;
/// Rule 11: how often a failed session is joined again.
pub const RETRY_MS: u64 = 5_000;
/// Rule 8: the only sample rate the engine plays.
pub const ENGINE_RATE: u32 = 48_000;
/// Rule 12: how long a lost PTP lock is ridden out before the stream's own clock takes over.
const HOLDOVER_MS: u64 = 60_000;
/// Rule 12: how long "clock changed" stays up after a new grandmaster.
const CLOCK_CHANGED_MS: u64 = 10_000;
/// Rule 9: how long a joined session is missing before it is left and joined again (and again
/// as often while it stays missing), for an interface that went and came back.
pub const REJOIN_MISSING_MS: u64 = 30_000;

/// Rule 18: the jumps of a playout, within [`RESYNCING_WINDOW_MS`], that make a subscription
/// that receives "resyncing".
pub const RESYNCING_JUMPS: u64 = 3;
/// Rule 18: the window the jumps are counted in.
pub const RESYNCING_WINDOW_MS: u64 = 10_000;
/// Rule 16: the most sources held; a new one past this is not looked at.
pub const MAX_SOURCES: usize = 1024;
/// Rule 14: how long one path of two brings nothing while the other brings the stream before
/// it is said to be down.
pub const PATH_DOWN_MS: u64 = 1_000;

/// Rule 17: the announcer part of a SAP key ("sap <host> <session id>"), None for other keys.
fn sap_announcer(key: &str) -> Option<&str> {
    key.strip_prefix("sap ")?
        .rsplit_once(' ')
        .map(|(host, _)| host)
}

/// A stream's address: destination and port.
type Address = (std::net::Ipv4Addr, u16);

fn address(s: &StreamInfo) -> Address {
    (s.destination, s.port)
}

/// Rule 7: one missing streak, from the last audio until audio again.
struct Streak {
    /// When the subscription last had audio (or was joined), as rule 9 counts it.
    since_ms: u64,
    /// Each address left in this streak, and when.
    left: Vec<(Address, u64)>,
    /// The address joined when the streak began, where audio was last heard.
    first: Address,
    /// The session has gone back to `first` once in this streak.
    returned: bool,
    /// The addresses "moved to" has been said for.
    moved_said: Vec<Address>,
    /// That the addresses are tried in turn has been said.
    turns_said: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fine {
    Disabled,
    Missing,
    Found,
    Receiving,
    Conflict,
    FormatMismatch,
    NoOutputDevice,
    NoOutputs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub unit_replaced: bool,
    pub renamed: bool,
    pub clock_holdover: bool,
    pub clock_changed: bool,
    pub stream_clock: bool,
    /// Rule 14: a second path is stored but not played (its description cannot be read, or
    /// the session could not take it).
    pub second_path_not_played: bool,
    /// Rule 6: another source has the name, and the stream being received is kept.
    pub name_conflict: bool,
    /// Rule 14: both paths are played and the first has brought nothing for [`PATH_DOWN_MS`]
    /// while the second brings the stream.
    pub first_path_down: bool,
    /// Rule 14: the same for the second path.
    pub second_path_down: bool,
    /// Rule 18: receiving, but the playout jumped [`RESYNCING_JUMPS`] times or more within the
    /// last [`RESYNCING_WINDOW_MS`], and has jumped within it since.
    pub resyncing: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub fine: Fine,
    pub flags: Flags,
    /// Never set here (the resolver has no wall clock); Core fills it in.
    pub last_heard_unix_ms: Option<u64>,
    pub delay_ms: Option<f32>,
    pub counters: [u64; 4],
}

/// A stream as discovery reports it. One source per announcement: `key` names the announcement
/// (for SAP, the announcing host and the description's session id; for RAVENNA, the device and
/// the name it lists the session under), and a new sighting under a known key replaces that
/// announcer's earlier one, whatever its address. Rule 17: among SAP sources of one announcer and
/// one name, the session first sighted last replaces an older one when that is safe (at the same
/// address, or no subscription receiving from the older one). Sources of one name at one address
/// (SAP and RAVENNA sightings of one stream) are one stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Sighting {
    pub stream: StreamInfo,
    pub key: String,
    pub identity: Option<String>,
    /// Rule 14: the announcement's second section for the same stream (an `a=group:DUP`
    /// description, SMPTE ST 2022-7), when it has one: the stream's second path as its sender
    /// describes it now.
    pub second: Option<StreamInfo>,
}

/// Why a session is timed by the stream's own clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamClockWhy {
    /// The PTP clock it names had no lock when it started.
    NoLock,
    /// The lock was too noisy to time it by (Wi-Fi, say).
    NoisyLock,
    /// It was asked for, or the stream names no PTP clock.
    Other,
}

/// What the runner observed about a subscription's session since the last report.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// A session exists.
    pub joined: bool,
    /// Since the last packet; None = none yet.
    pub packet_age_ms: Option<u64>,
    /// Audio from this feed has reached the output.
    pub playing: bool,
    /// Some(true) timed by PTP, Some(false) by the stream's clock, None = no session.
    pub ptp: Option<bool>,
    /// The PTP service this stream names is locked.
    pub ptp_locked: bool,
    /// It is locked well enough to time a stream by (its jitter is a wire's).
    pub ptp_usable: bool,
    /// Why the session is timed by the stream's clock, when it is.
    pub stream_clock_why: Option<StreamClockWhy>,
    pub grandmaster_changed: bool,
    /// Health::Failing's error, or "stopped".
    pub failed: Option<String>,
    pub delay_ms: Option<f32>,
    /// Lost packets, late packets, gaps played, resyncs.
    pub counters: [u64; 4],
    /// Rule 14: what became of a second path the join asked for.
    pub second_path: SecondPath,
}

/// Rule 14: a session's second path, as the runner saw it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SecondPath {
    /// None was asked for, or there is no session.
    #[default]
    None,
    /// One was asked for, and the session runs on the first path only, for this reason.
    NotPlayed(String),
    /// Both paths are received (SMPTE ST 2022-7) and played as one stream; how each is doing
    /// now (first, second).
    Played { paths: [PathState; 2] },
}

/// Rule 14: how one of two paths is doing, as the runner saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathState {
    /// It brings the stream.
    Active,
    /// It brings nothing (never heard, or not lately).
    Silent,
    /// It brings packets the merge leaves out: another stream, or copies whose bytes disagree
    /// with the other path's.
    Disagrees,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Start (or restart, with a fade) a session.
    Join {
        id: u32,
        stream: StreamInfo,
        /// Rule 14: the second path's stream, to receive with the first as one (SMPTE ST
        /// 2022-7), when the subscription has a second path whose description can be read.
        second: Option<StreamInfo>,
        wait_for_ptp_ms: u64,
        stream_clock: bool,
    },
    Leave {
        id: u32,
    },
    /// The subscription's map changed while it has a session: replace its feed with one from the
    /// same running session and the current map. Changes no state and says nothing.
    Refeed {
        id: u32,
    },
    /// Store in the patch. `sdp` is always the description to keep; a None field is unchanged.
    Remember {
        id: u32,
        sdp: String,
        identity: Option<String>,
        name: Option<String>,
        last_ptp: Option<bool>,
    },
    /// Rule 14: store this as the second path's description (`paths[1]`).
    RememberSecond {
        id: u32,
        sdp: String,
    },
    /// The state shown changed.
    Changed {
        id: u32,
        state: State,
    },
    /// A history line.
    Say {
        id: u32,
        line: String,
    },
}

/// One announcement on the network, with its own description.
struct Source {
    key: String,
    stream: StreamInfo,
    identity: Option<String>,
    /// Rule 14: its description's second section for the stream (see Sighting).
    second: Option<StreamInfo>,
    /// When it was last sighted, in sightings: a higher number is newer.
    seen: u64,
    /// Rule 17: when its key was first sighted; a new version does not change it.
    first_seen: u64,
}

/// The session the runner holds for a subscription.
struct Joined {
    stream: StreamInfo,
    /// Rule 14: the second section of the announcement it follows, when it has one.
    announced_second: Option<StreamInfo>,
    /// Rule 14: the second path joined with it, if any.
    second: Option<StreamInfo>,
    /// The unit it came from, when known.
    identity: Option<String>,
    /// The announcement it follows; None when joined from the stored description alone.
    key: Option<String>,
    /// When it was (re)started.
    at_ms: u64,
    last_packet_ms: Option<u64>,
    /// Rule 9: since when it has been missing (its last packet, or its join).
    missing_since_ms: u64,
    /// Rule 11: when to join again while failing.
    retry_at_ms: Option<u64>,
    /// Rule 12: since when the PTP clock it is timed by has been unlocked.
    unlocked_since_ms: Option<u64>,
    /// Rule 9: when to leave and join again while missing.
    rejoin_at_ms: Option<u64>,
    /// Rule 7: the description to remember once packets arrive here (it moved here).
    pending: Option<(String, StreamInfo)>,
}

/// Per subscription: the stored facts, the current state and its timers.
struct Sub {
    id: u32,
    name: String,
    identity: Option<String>,
    enabled: bool,
    last_ptp: bool,
    map: Vec<MapEntry>,
    two_paths: bool,
    /// Rule 14: what `paths[1].sdp` parses to (its name is not looked at).
    second: Option<StreamInfo>,
    /// Rule 14: set by update when `second` changed, for upsert to join again.
    second_changed: bool,
    /// Rule 14: the path (0 first, 1 second) that brings nothing while the other brings the
    /// stream, and since when.
    path_down: Option<(usize, u64)>,
    /// paths[0].sdp, and what it parses to; both None if it does not parse.
    stored_sdp: Option<String>,
    stored: Option<StreamInfo>,
    joined: Option<Joined>,
    /// Rule 12: ptp_locked and ptp_usable in the last report, to see them become true.
    ptp_locked: bool,
    ptp_usable: bool,
    /// Rule 9: "joining again" has been said in this streak of missing.
    rejoin_said: bool,
    /// Rule 7: the current missing streak, if any.
    streak: Option<Streak>,
    clock_changed_until_ms: Option<u64>,
    /// Rule 8: the last sighting did not fit, so the stored description is known to be out of date.
    misfit_seen: Option<String>,
    state: State,
    /// The fine state and flags last announced with Changed; None = never announced.
    shown: Option<(Fine, Flags)>,
    /// Lines to say at the end of this call.
    lines: Vec<String>,
    /// Rule 18: the session's resync count, sampled at most once a second while receiving:
    /// (time, count), oldest first, the first at or before the window's start.
    resync_samples: VecDeque<(u64, u64)>,
    /// Rule 18: the resync count when it last began receiving, the first sample's.
    resync_base: Option<u64>,
    /// Rule 18: the last count read while receiving, and what earlier sessions counted: a
    /// new session's count starts at 0 and is counted on top, so the window keeps the old
    /// session's jumps.
    resync_last: Option<u64>,
    resync_offset: u64,
}

/// A stored description counts only if it parses and is for the subscription's name: one for
/// another name is left over from before a person renamed the subscription.
fn parse_stored(sdp: Option<&str>, name: &str) -> (Option<String>, Option<StreamInfo>) {
    let stream = sdp
        .and_then(|t| Sdp::parse(t).ok())
        .and_then(|s| s.streams().into_iter().next())
        .filter(|s| s.name == name);
    match stream {
        Some(s) => (sdp.map(str::to_string), Some(s)),
        None => (None, None),
    }
}

impl Sub {
    fn new(s: &Subscription) -> Sub {
        let mut sub = Sub {
            id: s.id,
            name: String::new(),
            identity: None,
            enabled: false,
            last_ptp: false,
            map: Vec::new(),
            two_paths: false,
            second: None,
            second_changed: false,
            path_down: None,
            stored_sdp: None,
            stored: None,
            joined: None,
            ptp_locked: false,
            ptp_usable: false,
            rejoin_said: false,
            resync_samples: VecDeque::new(),
            resync_base: None,
            resync_last: None,
            resync_offset: 0,
            streak: None,
            clock_changed_until_ms: None,
            misfit_seen: None,
            state: State {
                fine: Fine::Missing,
                flags: Flags::default(),
                last_heard_unix_ms: None,
                delay_ms: None,
                counters: [0; 4],
            },
            shown: None,
            lines: Vec::new(),
        };
        sub.update(s);
        sub
    }

    /// Takes the patch's facts. Returns true for a rename made by a person (the resolver's own
    /// renames, rule 4, already hold the new name): the old stream must be left.
    fn update(&mut self, s: &Subscription) -> bool {
        let renamed = !self.name.is_empty() && s.name != self.name;
        self.enabled = s.enabled;
        self.last_ptp = s.last_ptp;
        self.map = s.map.clone();
        self.two_paths = s.paths.len() == 2;
        let given = s.paths.first().and_then(|p| p.sdp.as_deref());
        if renamed {
            // A new source: what was known about the old one no longer applies. A description
            // given with the rename is used only if it is for the new name.
            let old = std::mem::replace(&mut self.name, s.name.clone());
            self.identity = None;
            self.misfit_seen = None;
            self.streak = None;
            (self.stored_sdp, self.stored) = parse_stored(given, &s.name);
            self.state.flags.unit_replaced = false;
            self.state.flags.renamed = false;
            self.say(format!("now subscribed to {} (was {old})", s.name));
        } else {
            self.name = s.name.clone();
            self.identity = s.identity.clone();
            let (sdp, stream) = parse_stored(given, &s.name);
            if sdp != self.stored_sdp {
                (self.stored_sdp, self.stored) = (sdp, stream);
                self.misfit_seen = None;
            }
        }
        // Rule 14: a second path is received with the first when its description can be read.
        // Its name is not looked at: only its address is used, so a rename keeps it.
        let second = if self.two_paths {
            s.paths
                .get(1)
                .and_then(|p| p.sdp.as_deref())
                .and_then(|t| Sdp::parse(t).ok())
                .and_then(|d| d.streams().into_iter().next())
        } else {
            None
        };
        self.second_changed = !same_leg_opt(second.as_ref(), self.second.as_ref());
        self.second = second;
        if !self.two_paths {
            let f = &mut self.state.flags;
            if f.second_path_not_played || f.first_path_down || f.second_path_down {
                (
                    f.second_path_not_played,
                    f.first_path_down,
                    f.second_path_down,
                ) = (false, false, false);
                self.path_down = None;
                self.say("second path removed");
            }
        } else if self.second.is_none() {
            self.set_flag(
                |f| &mut f.second_path_not_played,
                true,
                "second path not played: its description cannot be read",
            );
        } else if self.second_changed {
            // Taken at the next join; the runner says if it cannot be.
            self.set_flag(
                |f| &mut f.second_path_not_played,
                false,
                "second path stored",
            );
        }
        renamed
    }

    fn say(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    fn set_fine(&mut self, fine: Fine, line: impl Into<String>) {
        if self.state.fine != fine || self.shown.is_none() {
            if fine == Fine::Receiving && self.state.fine != Fine::Receiving {
                // Rule 18: counted from here.
                self.resync_samples.clear();
                self.resync_base = Some(self.state.counters[3]);
                self.resync_last = None;
                self.resync_offset = 0;
            }
            self.state.fine = fine;
            self.say(line);
        }
        if fine != Fine::Receiving {
            // Rule 18: the new state says why; the count starts again when it receives.
            self.state.flags.resyncing = false;
            self.resync_samples.clear();
            self.resync_last = None;
            self.resync_offset = 0;
        }
    }

    /// Rule 18: the session's resync count, read at `now`: the flag set when the playout jumped
    /// [`RESYNCING_JUMPS`] times or more within about the last [`RESYNCING_WINDOW_MS`] (at
    /// most a second more: the count is sampled once a second), cleared when it jumped not once
    /// within it.
    fn resyncs_seen(&mut self, now: u64, count: u64) {
        if self.state.fine != Fine::Receiving {
            return;
        }
        // A new session (a new player) counts from zero: its jumps are all new, and are counted
        // on top of the old session's, which stay in the window until they leave it.
        if let Some(last) = self.resync_last.filter(|&last| count < last) {
            self.resync_offset = self.resync_offset.saturating_add(last);
        }
        self.resync_last = Some(count);
        let count = self.resync_offset.saturating_add(count);
        let samples = &mut self.resync_samples;
        if samples.is_empty() {
            let base = self.resync_base.take().unwrap_or(count).min(count);
            samples.push_back((now, base));
        }
        if samples
            .back()
            .is_none_or(|&(at, _)| now >= at.saturating_add(1_000))
        {
            samples.push_back((now, count));
        }
        while samples.len() > 1 && samples[1].0.saturating_add(RESYNCING_WINDOW_MS) <= now {
            samples.pop_front();
        }
        let jumps = count - samples.front().map_or(count, |&(_, base)| base.min(count));
        // Set at RESYNCING_JUMPS, cleared only when none is left in the window: a playout that
        // jumps every few seconds stays resyncing rather than flapping.
        let on = if self.state.flags.resyncing {
            jumps > 0
        } else {
            jumps >= RESYNCING_JUMPS
        };
        if on != self.state.flags.resyncing {
            self.state.flags.resyncing = on;
            self.say(if on {
                format!("resyncing: {jumps} resyncs in the last 10 s")
            } else {
                "no longer resyncing: no resyncs in the last 10 s".to_string()
            });
        }
    }

    /// Rule 6: the name-conflict flag, said when it changes.
    fn set_conflict(&mut self, on: bool) {
        self.set_flag(
            |f| &mut f.name_conflict,
            on,
            if on {
                "conflict: another source has this name; staying with the stream received"
            } else {
                "no other source has this name"
            },
        );
    }

    fn set_flag(&mut self, pick: fn(&mut Flags) -> &mut bool, on: bool, line: &str) {
        let flag = pick(&mut self.state.flags);
        if *flag != on {
            *flag = on;
            self.say(line);
        }
    }

    fn leave(&mut self, acts: &mut Vec<Action>) {
        if self.joined.take().is_some() {
            acts.push(Action::Leave { id: self.id });
            self.end_session_clock();
        }
    }

    /// Rule 12's clock state belongs to one session: it ends with a Leave and starts afresh with a join.
    fn end_session_clock(&mut self) {
        self.ptp_locked = false;
        self.ptp_usable = false;
        self.clock_changed_until_ms = None;
        self.set_flag(|f| &mut f.clock_holdover, false, "clock holdover ended");
        self.set_flag(|f| &mut f.stream_clock, false, "off the stream's clock");
        self.set_flag(|f| &mut f.clock_changed, false, "clock settled");
        self.path_down = None;
        self.set_flag(
            |f| &mut f.first_path_down,
            false,
            "path 1 no longer watched",
        );
        self.set_flag(
            |f| &mut f.second_path_down,
            false,
            "path 2 no longer watched",
        );
    }

    /// Rule 14: what the runner saw of the second path.
    fn second_path_seen(&mut self, seen: &SecondPath, now: u64) {
        match seen {
            SecondPath::None => {}
            SecondPath::NotPlayed(why) => {
                if !self.state.flags.second_path_not_played {
                    self.state.flags.second_path_not_played = true;
                    self.say(format!("second path not played: {why}"));
                }
            }
            SecondPath::Played { paths } => {
                self.set_flag(
                    |f| &mut f.second_path_not_played,
                    false,
                    "second path played",
                );
                let active = paths.map(|p| p == PathState::Active);
                let down = match active {
                    [true, true] => None,
                    [true, false] => Some(1),
                    [false, true] => Some(0),
                    // Neither brings it: the stream is missing (rule 9), not one path.
                    [false, false] => return,
                };
                let since = match (down, self.path_down) {
                    (Some(p), Some((q, t))) if p == q => Some(t),
                    (Some(p), _) => {
                        self.path_down = Some((p, now));
                        Some(now)
                    }
                    (None, _) => {
                        self.path_down = None;
                        None
                    }
                };
                let long = since.is_some_and(|t| now.saturating_sub(t) >= PATH_DOWN_MS);
                for (path, pick) in [
                    (
                        0,
                        (|f| &mut f.first_path_down) as fn(&mut Flags) -> &mut bool,
                    ),
                    (1, |f| &mut f.second_path_down),
                ] {
                    let flag = *pick(&mut self.state.flags);
                    let is_down = down == Some(path);
                    if is_down && long && !flag {
                        let line = match paths[path] {
                            PathState::Disagrees => format!(
                                "path {} down: what it brings disagrees with path {}",
                                path + 1,
                                2 - path
                            ),
                            _ => format!("path {} down", path + 1),
                        };
                        self.set_flag(pick, true, &line);
                    } else if !is_down && flag {
                        self.set_flag(pick, false, &format!("path {} back", path + 1));
                    }
                }
            }
        }
    }

    /// Rule 14: the second path to join with `first`: the second section of the announcement
    /// followed, when it has one (its sender's description now); else the stored second path's
    /// address with the rest taken from `first`, so that the two always agree in format.
    fn leg_two(&self, first: &StreamInfo, announced: Option<&StreamInfo>) -> Option<StreamInfo> {
        if !self.two_paths {
            return None;
        }
        if let Some(a) = announced {
            return Some(a.clone());
        }
        let stored = self.second.as_ref()?;
        Some(StreamInfo {
            destination: stored.destination,
            port: stored.port,
            ttl: stored.ttl,
            source: stored.source,
            ..first.clone()
        })
    }

    fn join_action(
        &self,
        stream: StreamInfo,
        second: Option<StreamInfo>,
        force_stream_clock: bool,
    ) -> Action {
        let names_ptp = matches!(
            stream.ref_clock,
            RefClock::Ptp { .. } | RefClock::PtpTraceable
        );
        Action::Join {
            id: self.id,
            second,
            wait_for_ptp_ms: if self.last_ptp { PTP_WAIT_MS } else { 0 },
            stream_clock: force_stream_clock || !names_ptp,
            stream,
        }
    }

    /// Joins a stream it was not joined on.
    #[allow(clippy::too_many_arguments)]
    fn join(
        &mut self,
        acts: &mut Vec<Action>,
        stream: StreamInfo,
        announced_second: Option<StreamInfo>,
        identity: Option<String>,
        key: Option<String>,
        now: u64,
    ) {
        let second = self.leg_two(&stream, announced_second.as_ref());
        acts.push(self.join_action(stream.clone(), second.clone(), false));
        self.end_session_clock();
        self.joined = Some(Joined {
            stream,
            announced_second,
            second,
            identity,
            key,
            at_ms: now,
            last_packet_ms: None,
            missing_since_ms: now,
            retry_at_ms: None,
            unlocked_since_ms: None,
            rejoin_at_ms: None,
            pending: None,
        });
    }

    /// Rule 7: within a streak, notes that the joined address is being left now for `to`.
    fn note_move(&mut self, now: u64, to: &StreamInfo) {
        if let (Some(streak), Some(j)) = (self.streak.as_mut(), self.joined.as_ref()) {
            let at = address(&j.stream);
            streak.left.retain(|(a, _)| *a != at);
            streak.left.push((at, now));
            if address(to) == streak.first {
                streak.returned = true;
            }
        }
    }

    /// Rule 7: whether the session may go to this stream now: always when it stays at its address
    /// or has no session; else as [`Sub::may_try`] says.
    fn may_move_to(&self, stream: &StreamInfo, now: u64) -> bool {
        match &self.joined {
            Some(j) if !same_address(&j.stream, stream) => self.may_try(stream, now),
            _ => true,
        }
    }

    /// Rule 7: whether a move to this address may be made now: the first move to an address,
    /// and the first return to where the streak began, at once; else once 30 s have passed
    /// since the session left it.
    fn may_try(&self, stream: &StreamInfo, now: u64) -> bool {
        let to = address(stream);
        self.streak.as_ref().is_none_or(|s| {
            (to == s.first && !s.returned)
                || s.left
                    .iter()
                    .all(|(a, t)| *a != to || now.saturating_sub(*t) >= REJOIN_MISSING_MS)
        })
    }

    /// Rule 7: the description that stands for the stored one: while a move waits for its first
    /// packets, the one it moved to; else the stored one.
    fn stored_now(&self) -> Option<&StreamInfo> {
        self.joined
            .as_ref()
            .and_then(|j| j.pending.as_ref().map(|(_, s)| s))
            .or(self.stored.as_ref())
    }

    /// Leaves for a reason other than silence: the missing streak, if any, ends with it.
    fn drop_out(&mut self, acts: &mut Vec<Action>) {
        self.leave(acts);
        self.streak = None;
    }

    /// Joins the same stream again (the runner fades); the state shown carries on.
    fn restart(&mut self, acts: &mut Vec<Action>, now: u64, force_stream_clock: bool) {
        let Some(j) = self.joined.as_mut() else {
            return;
        };
        j.at_ms = now;
        j.unlocked_since_ms = None;
        let stream = j.stream.clone();
        let announced = j.announced_second.clone();
        let second = self.leg_two(&stream, announced.as_ref());
        if let Some(j) = self.joined.as_mut() {
            j.second = second.clone();
        }
        acts.push(self.join_action(stream, second, force_stream_clock));
    }

    /// Rule 12: stores which clock it was last timed by.
    fn remember_clock(&mut self, acts: &mut Vec<Action>, ptp: bool) {
        self.last_ptp = ptp;
        let sdp = match (&self.stored_sdp, &self.joined) {
            (Some(s), _) => s.clone(),
            (None, Some(j)) => j.stream.to_sdp(),
            (None, None) => return,
        };
        acts.push(Action::Remember {
            id: self.id,
            sdp,
            identity: None,
            name: None,
            last_ptp: Some(ptp),
        });
    }

    /// Rule 9: no packet for too long (or none since the join) is "missing".
    fn check_missing(&mut self, now: u64) {
        let Some(j) = self.joined.as_mut() else {
            return;
        };
        if !matches!(self.state.fine, Fine::Found | Fine::Receiving) {
            return;
        }
        let since = j.last_packet_ms.unwrap_or(0).max(j.at_ms);
        if now.saturating_sub(since) > MISSING_AFTER_MS {
            j.missing_since_ms = since;
            j.rejoin_at_ms = Some(since + REJOIN_MISSING_MS);
            // Rule 7: a streak starts with the first silence since audio.
            let first = address(&j.stream);
            self.streak.get_or_insert(Streak {
                since_ms: since,
                left: Vec::new(),
                first,
                returned: false,
                moved_said: Vec::new(),
                turns_said: false,
            });
            self.set_fine(Fine::Missing, "missing");
        }
    }

    /// Rule 11 (retry) and rule 12 (holdover running out, "clock changed" ending), from time alone.
    fn check_timers(&mut self, acts: &mut Vec<Action>, now: u64) {
        if let Some(j) = self.joined.as_ref() {
            if j.retry_at_ms.is_some_and(|t| now >= t) {
                self.restart(acts, now, false);
                if let Some(j) = self.joined.as_mut() {
                    j.retry_at_ms = Some(now + RETRY_MS);
                }
            }
        }
        let holdover_over = self
            .joined
            .as_ref()
            .and_then(|j| j.unlocked_since_ms)
            .is_some_and(|t| now.saturating_sub(t) >= HOLDOVER_MS);
        if holdover_over {
            self.remember_clock(acts, false);
            self.restart(acts, now, true);
            self.set_flag(
                |f| &mut f.clock_holdover,
                false,
                "no clock for 60 s: timed by the stream's clock",
            );
        }
        if self.clock_changed_until_ms.is_some_and(|t| now >= t) {
            self.clock_changed_until_ms = None;
            self.set_flag(|f| &mut f.clock_changed, false, "clock settled");
        }
        // Rule 9: missing that long, the session is left and joined again (the interface may
        // have gone and come back), and again as often while it stays missing.
        let rejoin = self.state.fine == Fine::Missing
            && self
                .joined
                .as_ref()
                .and_then(|j| j.rejoin_at_ms)
                .is_some_and(|t| now >= t);
        if rejoin {
            self.restart(acts, now, false);
            if let Some(j) = self.joined.as_mut() {
                j.rejoin_at_ms = Some(now + REJOIN_MISSING_MS);
            }
            if !self.rejoin_said {
                self.rejoin_said = true;
                self.say(format!(
                    "missing for {} s: joining again, and every {} s while it stays missing",
                    REJOIN_MISSING_MS / 1000,
                    REJOIN_MISSING_MS / 1000
                ));
            }
        }
    }
}

/// Rule 8: why a stream cannot be played through this subscription's map.
fn misfit(map: &[MapEntry], stream: &StreamInfo) -> Option<String> {
    if stream.channels > MAX_CHANNELS {
        return Some(format!(
            "format mismatch: {} channels, at most {MAX_CHANNELS} are received",
            stream.channels
        ));
    }
    if stream.sample_rate != ENGINE_RATE {
        return Some(format!("format mismatch: {} Hz", stream.sample_rate));
    }
    let highest = map.iter().map(|m| m.channel).max().unwrap_or(0);
    if highest > stream.channels {
        return Some(format!(
            "format mismatch: channel {highest} of {}",
            stream.channels
        ));
    }
    None
}

fn same_address(a: &StreamInfo, b: &StreamInfo) -> bool {
    a.destination == b.destination && a.port == b.port
}

/// Rule 14: whether two descriptions of a path are received alike: the same address, format,
/// media clock offset and source. A new version, origin or reference clock alone is not a
/// change of the path.
fn same_leg(a: &StreamInfo, b: &StreamInfo) -> bool {
    same_address(a, b)
        && same_format(a, b)
        && a.media_clock_offset == b.media_clock_offset
        && a.source == b.source
}

/// Rule 14: `same_leg` for paths that may be absent.
fn same_leg_opt(a: Option<&StreamInfo>, b: Option<&StreamInfo>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_leg(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// What a session must be restarted for at the same address.
fn same_format(a: &StreamInfo, b: &StreamInfo) -> bool {
    a.encoding == b.encoding
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.payload_type == b.payload_type
        && a.frames_per_packet == b.frames_per_packet
}

#[derive(Clone, Copy, PartialEq)]
enum Why {
    /// Rule 2: the unit it knows, or no identities to tell.
    Same,
    /// Rule 3: the name, from another unit.
    Replaced,
    /// Rule 4: the unit it knows, under a new name.
    RenamedStay,
    /// Rule 5: the unit it knew was renamed and another unit has the name.
    RenamedFollow,
}

enum Target<'a> {
    Follow(&'a Source, Why),
    /// Rule 6: keep the session as it is; another source has the name.
    Stay,
    /// Rule 7: the source chosen is at another address that the session left, within this missing
    /// streak, less than 30 s ago: keep the session as it is for now (a missing session is
    /// evaluated again on every tick, so the move is made once the 30 s are up).
    Wait,
    Conflict,
    Nothing,
}

/// Rule 6: which of the sources of one stream (one name at one address) stands for it: the one
/// whose description is the stored one, else the announcement the session follows, else the
/// newest. So a second announcer cannot change the format of a stream being received.
fn best<'a>(sub: &Sub, group: &[&'a Source]) -> &'a Source {
    let stored = sub.stored_now();
    let followed = sub.joined.as_ref().and_then(|j| j.key.as_deref());
    group
        .iter()
        .copied()
        .find(|s| {
            stored.is_some_and(|st| same_address(st, &s.stream) && same_format(st, &s.stream))
        })
        .or_else(|| {
            group
                .iter()
                .copied()
                .find(|s| Some(s.key.as_str()) == followed)
        })
        .or_else(|| group.iter().copied().max_by_key(|s| s.seen))
        .expect("a group is never empty")
}

/// Rules 2 to 7: which sighted source a subscription follows.
fn choose<'a>(sub: &Sub, sources: &'a [Source]) -> Target<'a> {
    let named: Vec<&Source> = sources
        .iter()
        .filter(|s| s.stream.name == sub.name)
        .collect();
    let mut renamed = false;
    if let Some(mine) = &sub.identity {
        let is_mine = |s: &Source| s.identity.as_ref() == Some(mine);
        if let Some(s) = named.iter().find(|s| is_mine(s)) {
            return Target::Follow(s, Why::Same);
        }
        if let Some(s) = sources.iter().find(|s| is_mine(s)) {
            if named.is_empty() {
                return Target::Follow(s, Why::RenamedStay); // Rule 4
            }
            renamed = true; // Rule 5: follow the name, below.
        }
    }
    let why = |s: &Source| match (&sub.identity, &s.identity) {
        _ if renamed => Why::RenamedFollow,
        (Some(a), Some(b)) if a != b => Why::Replaced,
        _ => Why::Same,
    };
    // The streams with the name, one per address.
    let mut streams: Vec<Vec<&Source>> = Vec::new();
    for s in named {
        match streams
            .iter_mut()
            .find(|g| same_address(&g[0].stream, &s.stream))
        {
            Some(g) => g.push(s),
            None => streams.push(vec![s]),
        }
    }
    let at = |stream: &StreamInfo| streams.iter().find(|g| same_address(&g[0].stream, stream));
    let follow = |g: &Vec<&'a Source>| {
        let s = best(sub, g);
        Target::Follow(s, why(s))
    };
    match streams.as_slice() {
        [] => Target::Nothing,
        [one] => follow(one), // Rules 2, 3, 5, 7
        _ => {
            if let Some(j) = &sub.joined {
                // Rule 7: a move waiting for its first packets follows its own announcement
                // (the same key) to a new address at once: the same announcer moving.
                if sub.state.fine != Fine::Receiving && j.pending.is_some() {
                    let moved = sources.iter().find(|s| {
                        Some(s.key.as_str()) == j.key.as_deref()
                            && s.stream.name == sub.name
                            && !same_address(&s.stream, &j.stream)
                    });
                    if let Some(g) = moved.and_then(|s| at(&s.stream)) {
                        return follow(g);
                    }
                }
                // Rule 6: packets still arrive: the stream received stays, whoever else
                // claims the name.
                if sub.state.fine == Fine::Receiving {
                    return at(&j.stream).map_or(Target::Stay, follow);
                }
                // Rule 7: silent where it was joined, and one other address has the name:
                // it moved (or someone else took the name while it was silent; the two
                // cannot be told apart).
                if sub.state.fine == Fine::Missing {
                    let others: Vec<&Vec<&Source>> = streams
                        .iter()
                        .filter(|g| !same_address(&g[0].stream, &j.stream))
                        .collect();
                    if let [one] = others.as_slice() {
                        return follow(one);
                    }
                }
            }
            // Rule 6: stay with the one matching the stored description (rule 7: the one it
            // moved to, while that move waits for its first packets).
            match sub.stored_now().and_then(at) {
                Some(g) => follow(g),
                None => Target::Conflict,
            }
        }
    }
}

/// How many addresses carry a stream of this name.
fn addresses_named(name: &str, sources: &[Source]) -> usize {
    let mut seen: Vec<&StreamInfo> = Vec::new();
    for s in sources.iter().filter(|s| s.stream.name == name) {
        if !seen.iter().any(|x| same_address(x, &s.stream)) {
            seen.push(&s.stream);
        }
    }
    seen.len()
}

/// Rule 6: while packets arrive on the joined session, a source from another announcement that
/// would move it or change its format is a claim on the name, not the stream: it is not
/// followed. Only the announcement the session follows, or the unit it knows by identity, moves
/// it then.
fn holds_against(sub: &Sub, source: &Source, why: Why) -> bool {
    let Some(j) = sub.joined.as_ref() else {
        return false;
    };
    // Rule 5: the unit it knows is known to carry another name now.
    if why == Why::RenamedFollow {
        return false;
    }
    if sub.state.fine != Fine::Receiving {
        return false;
    }
    // Joined from the stored description alone, the first announcement at its address is the
    // one it follows.
    let followed = match j.key.as_deref() {
        Some(k) => k == source.key,
        None => same_address(&j.stream, &source.stream),
    };
    let same_unit = sub.identity.is_some() && source.identity == sub.identity;
    let changes =
        !same_address(&j.stream, &source.stream) || !same_format(&j.stream, &source.stream);
    changes && !followed && !same_unit
}

/// Decides what one subscription should do now, from the sources sighted and the device.
fn evaluate(sub: &mut Sub, sources: &[Source], device: bool, now: u64, acts: &mut Vec<Action>) {
    // Rule 13.
    if !device {
        sub.drop_out(acts);
        sub.set_conflict(false);
        return sub.set_fine(Fine::NoOutputDevice, "no output device");
    }
    if !sub.enabled {
        sub.drop_out(acts);
        sub.set_conflict(false);
        return sub.set_fine(Fine::Disabled, "disabled");
    }
    if sub.map.is_empty() {
        sub.drop_out(acts);
        sub.set_conflict(false);
        return sub.set_fine(Fine::NoOutputs, "no outputs");
    }
    // Rule 7: a move waiting for its first packets whose description is announced nowhere
    // now (and whose announcement did not move) is dropped: the stored description decides.
    if let Some(j) = sub.joined.as_mut() {
        if let Some((_, to)) = &j.pending {
            let named = |s: &&Source| s.stream.name == sub.name;
            let announced = sources
                .iter()
                .filter(named)
                .any(|s| same_address(&s.stream, to));
            let key_held = sources
                .iter()
                .filter(named)
                .any(|s| Some(s.key.as_str()) == j.key.as_deref());
            if !announced && !key_held {
                j.pending = None;
            }
        }
    }
    let target = match choose(sub, sources) {
        Target::Follow(source, why) if holds_against(sub, source, why) => Target::Stay,
        // Rule 7: within a streak, every change of address waits its 30 s.
        Target::Follow(source, _) if !sub.may_move_to(&source.stream, now) => Target::Wait,
        other => other,
    };
    match target {
        Target::Conflict => {
            sub.drop_out(acts);
            sub.set_conflict(false);
            sub.set_fine(Fine::Conflict, "conflict: two sources have this name");
        }
        Target::Stay => sub.set_conflict(true),
        Target::Wait => {}
        Target::Follow(source, why) => {
            sub.set_conflict(addresses_named(&sub.name, sources) > 1);
            follow(sub, source, why, now, acts);
        }
        // Rules 1, 9 and 10: nothing sighted; the last description stays joined.
        Target::Nothing => {
            sub.set_conflict(false);
            match sub.stored.clone() {
                None => {
                    sub.leave(acts);
                    sub.set_fine(Fine::Missing, "missing");
                }
                Some(stored) => {
                    // Rule 8: only a sighting that fits clears a mismatch seen on the network.
                    if let Some(why) = sub
                        .misfit_seen
                        .clone()
                        .or_else(|| misfit(&sub.map, &stored))
                    {
                        sub.drop_out(acts);
                        return sub.set_fine(Fine::FormatMismatch, why);
                    }
                    if sub
                        .joined
                        .as_ref()
                        .is_some_and(|j| same_address(&j.stream, &stored))
                    {
                        return;
                    }
                    if !sub.may_move_to(&stored, now) {
                        return;
                    }
                    sub.note_move(now, &stored);
                    sub.leave(acts);
                    let identity = sub.identity.clone();
                    sub.join(acts, stored, None, identity, None, now);
                    sub.set_fine(Fine::Found, "joining the last known description");
                }
            }
        }
    }
}

/// Rules 2 to 8 for a sighted source.
fn follow(sub: &mut Sub, source: &Source, why: Why, now: u64, acts: &mut Vec<Action>) {
    let stream = source.stream.clone();
    // Rule 8: a stream that does not fit is not played, and not remembered.
    if let Some(line) = misfit(&sub.map, &stream) {
        sub.misfit_seen = Some(line.clone());
        sub.drop_out(acts);
        return sub.set_fine(Fine::FormatMismatch, line);
    }
    sub.misfit_seen = None;
    let sdp = stream.to_sdp();
    let mut remember = sub.stored_sdp.as_deref() != Some(sdp.as_str());
    let mut identity = None;
    let mut name = None;
    match why {
        Why::Same => {
            if sub.identity.is_none() && source.identity.is_some() {
                identity = source.identity.clone();
            }
        }
        // Rule 3.
        Why::Replaced => {
            identity = source.identity.clone();
            sub.state.flags.unit_replaced = true;
            sub.say("unit replaced");
        }
        // Rule 4.
        Why::RenamedStay => {
            name = Some(stream.name.clone());
            sub.state.flags.renamed = true;
            sub.say(format!("renamed to {}", stream.name));
        }
        // Rule 5.
        Why::RenamedFollow => {
            identity = source.identity.clone();
            sub.set_flag(
                |f| &mut f.renamed,
                true,
                "renamed: another unit has this name, following it",
            );
        }
    }
    if let Some(i) = &identity {
        sub.identity = Some(i.clone());
        remember = true;
    }
    if let Some(n) = &name {
        sub.name = n.clone();
        remember = true;
    }
    // Rule 7: a move (or a new sighting where it moved to, before its packets came) is
    // remembered once packets arrive there; an identity or a name found with it is stored now,
    // with the description stored before.
    let moving = sub
        .joined
        .as_ref()
        .is_some_and(|j| !same_address(&j.stream, &stream) || j.pending.is_some());
    let mut pending = None;
    let remember = match &sub.stored_sdp {
        Some(old) if moving => {
            if old != &sdp {
                pending = Some((sdp.clone(), stream.clone()));
            }
            (identity.is_some() || name.is_some()).then(|| Action::Remember {
                id: sub.id,
                sdp: old.clone(),
                identity,
                name,
                last_ptp: None,
            })
        }
        _ => {
            let remember = remember.then(|| Action::Remember {
                id: sub.id,
                sdp: sdp.clone(),
                identity,
                name,
                last_ptp: None,
            });
            if remember.is_some() {
                sub.stored_sdp = Some(sdp);
                sub.stored = Some(stream.clone());
            }
            remember
        }
    };

    let other_unit = matches!(why, Why::Replaced | Why::RenamedFollow);
    let key = Some(source.key.clone());
    match sub.joined.as_mut() {
        None => {
            sub.join(
                acts,
                stream,
                source.second.clone(),
                source.identity.clone(),
                key,
                now,
            );
            sub.set_fine(Fine::Found, "found");
        }
        // Rule 7: it moved.
        Some(j) if !same_address(&j.stream, &stream) => {
            let to = address(&stream);
            // Rule 7: back where the streak began (the first return is made at once).
            let back = sub.streak.as_ref().is_some_and(|s| s.first == to);
            let line = format!(
                "{} {}:{}",
                if back { "back to" } else { "moved to" },
                stream.destination,
                stream.port
            );
            sub.note_move(now, &stream);
            sub.leave(acts);
            sub.join(
                acts,
                stream,
                source.second.clone(),
                source.identity.clone(),
                key,
                now,
            );
            match sub.streak.as_mut() {
                // Back to an address already moved to in this streak: still missing.
                Some(streak) if streak.moved_said.contains(&to) => {
                    if let Some(j) = sub.joined.as_mut() {
                        j.missing_since_ms = streak.since_ms;
                        j.rejoin_at_ms = Some(now + REJOIN_MISSING_MS);
                    }
                    if !streak.turns_said {
                        streak.turns_said = true;
                        sub.lines.push(format!(
                            "silent at every address with this name: trying each in turn, at most every {} s",
                            REJOIN_MISSING_MS / 1000
                        ));
                    }
                }
                streak => {
                    if let Some(streak) = streak {
                        streak.moved_said.push(to);
                    }
                    if sub.state.fine == Fine::Found {
                        sub.say(line);
                    } else {
                        sub.set_fine(Fine::Found, line);
                    }
                }
            }
        }
        // Rule 3 and 5: another unit at the same address; or a new format there.
        Some(j)
            if (other_unit && j.identity != source.identity)
                || !same_format(&j.stream, &stream) =>
        {
            j.stream = stream;
            j.announced_second = source.second.clone();
            j.identity = source.identity.clone();
            j.key = key;
            sub.restart(acts, now, false);
        }
        // Rule 2: the same stream; a new version restarts nothing, unless (rule 14) the second
        // path it announces changed for a subscription with two paths.
        Some(j) => {
            j.stream = stream;
            j.key = key;
            // Only what changes how the second path is received joins again; a new version, origin
            // or reference clock alone is kept without a restart.
            let leg_changed = !same_leg_opt(j.announced_second.as_ref(), source.second.as_ref());
            j.announced_second = source.second.clone();
            if leg_changed && sub.two_paths {
                sub.restart(acts, now, false);
            }
        }
    }
    if moving {
        if let Some(j) = sub.joined.as_mut() {
            j.pending = pending;
        }
    }
    acts.extend(remember);
}

pub struct Resolver {
    subs: BTreeMap<u32, Sub>,
    /// Every source sighted, one per announcement (key).
    sources: Vec<Source>,
    /// Rule 17: each source replaced by a newer session, with the key of the one that replaced
    /// it: given back if that one goes while it is still announced.
    retired: Vec<(Source, String)>,
    device_present: bool,
    /// Sightings so far, to tell which source is newest.
    sightings: u64,
    /// Rule 16: that sources were turned away has been said.
    full_said: bool,
}

impl Resolver {
    /// At start: every enabled subscription with a stored description is joined at once (wait_for_ptp_ms = PTP_WAIT_MS if last_ptp, else 0).
    pub fn new(
        subs: &[Subscription],
        device_present: bool,
        now_ms: u64,
    ) -> (Resolver, Vec<Action>) {
        let mut r = Resolver {
            subs: subs.iter().map(|s| (s.id, Sub::new(s))).collect(),
            sources: Vec::new(),
            retired: Vec::new(),
            device_present,
            sightings: 0,
            full_said: false,
        };
        let acts = r.evaluate_all(now_ms, Vec::new());
        (r, acts)
    }

    /// A sighting replaces the earlier one under its key, wherever that was sent; each
    /// announcement keeps its own description. Rule 16: past MAX_SOURCES a new key is turned
    /// away (said once, at the first), and nothing is evaluated for it.
    pub fn found(&mut self, now_ms: u64, sighting: Sighting) -> Vec<Action> {
        let Sighting {
            stream,
            key,
            identity,
            second,
        } = sighting;
        self.sightings += 1;
        let seen = self.sightings;
        let name = stream.name.clone();
        // Rule 17: a replaced session sighted again (a new version) keeps its rank, and is
        // weighed again below.
        if let Some(i) = self.retired.iter().position(|(s, _)| s.key == key) {
            let (source, _) = self.retired.remove(i);
            self.sources.push(source);
        }
        let full = self.sources.len() + self.retired.len() >= MAX_SOURCES;
        match self.sources.iter_mut().find(|s| s.key == key) {
            Some(s) => {
                s.stream = stream;
                s.identity = identity;
                s.second = second;
                s.seen = seen;
            }
            None if full => {
                if self.full_said {
                    return Vec::new();
                }
                self.full_said = true;
                return vec![Action::Say {
                    id: 0,
                    line: format!(
                        "{MAX_SOURCES} announcements are held: new ones are not looked at until some go"
                    ),
                }];
            }
            None => self.sources.push(Source {
                key,
                stream,
                identity,
                second,
                seen,
                first_seen: seen,
            }),
        }
        self.retire(&name);
        self.evaluate_all(now_ms, Vec::new())
    }

    /// Rule 17: among the SAP sources of one announcer and this name, ranked by when each key was
    /// first sighted (a new version changes nothing), the one first sighted last replaces each
    /// older one that is at its address, or that no enabled subscription holds: joined to it, or
    /// with it as its stored description (or the one a pending move went to), while it is Found
    /// or Receiving.
    /// A session that followed a replaced source follows the newest. Returns whether any was
    /// replaced.
    fn retire(&mut self, name: &str) -> bool {
        let holds = |sub: &Sub, s: &Source| {
            let joined = sub.joined.as_ref().is_some_and(|j| match &j.key {
                Some(k) => *k == s.key,
                None => same_address(&j.stream, &s.stream),
            });
            let stored = sub
                .stored_now()
                .is_some_and(|st| st.name == s.stream.name && same_address(st, &s.stream));
            sub.enabled
                && matches!(sub.state.fine, Fine::Found | Fine::Receiving)
                && (joined || stored)
        };
        let mut gone: Vec<(String, String)> = Vec::new();
        for s in self.sources.iter().filter(|s| s.stream.name == name) {
            let Some(announcer) = sap_announcer(&s.key) else {
                continue;
            };
            let newest = self
                .sources
                .iter()
                .filter(|t| t.stream.name == name && sap_announcer(&t.key) == Some(announcer))
                .max_by_key(|t| t.first_seen)
                .expect("s is among them");
            if newest.key == s.key {
                continue;
            }
            let safe = same_address(&s.stream, &newest.stream)
                || !self.subs.values().any(|sub| holds(sub, s));
            if safe {
                gone.push((s.key.clone(), newest.key.clone()));
            }
        }
        if gone.is_empty() {
            return false;
        }
        let (old, kept): (Vec<Source>, Vec<Source>) = std::mem::take(&mut self.sources)
            .into_iter()
            .partition(|s| gone.iter().any(|(old, _)| *old == s.key));
        self.sources = kept;
        for s in old {
            let by = gone
                .iter()
                .find(|(old, _)| *old == s.key)
                .map(|(_, new)| new.clone())
                .expect("partitioned on it");
            self.retired.push((s, by));
        }
        for sub in self.subs.values_mut() {
            if let Some(j) = sub.joined.as_mut() {
                if let Some((_, new)) = gone.iter().find(|(old, _)| j.key.as_ref() == Some(old)) {
                    j.key = Some(new.clone());
                }
            }
        }
        true
    }

    /// The announcement with this key went. Rule 17: the sessions it replaced that are still
    /// announced are given back, and weighed again against the others of their announcer.
    pub fn lost(&mut self, now_ms: u64, key: &str) -> Vec<Action> {
        let before = self.sources.len() + self.retired.len();
        self.sources.retain(|s| s.key != key);
        self.retired.retain(|(s, _)| s.key != key);
        if self.sources.len() + self.retired.len() == before {
            return Vec::new();
        }
        let (back, still): (Vec<_>, Vec<_>) = std::mem::take(&mut self.retired)
            .into_iter()
            .partition(|(_, by)| by == key);
        self.retired = still;
        let mut names: Vec<String> = Vec::new();
        for (source, _) in back {
            if !names.contains(&source.stream.name) {
                names.push(source.stream.name.clone());
            }
            self.sources.push(source);
        }
        for name in &names {
            self.retire(name);
        }
        self.evaluate_all(now_ms, Vec::new())
    }

    pub fn report(&mut self, now_ms: u64, id: u32, report: Report) -> Vec<Action> {
        let mut acts = Vec::new();
        let Some(sub) = self.subs.get_mut(&id) else {
            return acts;
        };
        sub.state.delay_ms = report.delay_ms;
        sub.state.counters = report.counters;
        sub.resyncs_seen(now_ms, report.counters[3]);
        if sub.joined.is_none() {
            return self.finish(acts);
        }
        if report.joined {
            sub.second_path_seen(&report.second_path, now_ms);
            // Rule 14: a second path joined from the announcement is stored once it brings the
            // stream, as a move of the first is (rule 7).
            let joined_second = sub.joined.as_ref().and_then(|j| j.second.clone());
            let brings = matches!(
                report.second_path,
                SecondPath::Played {
                    paths: [_, PathState::Active]
                }
            );
            if let (true, Some(second)) = (brings, joined_second) {
                if !same_leg_opt(sub.second.as_ref(), Some(&second)) {
                    let sdp = second.to_sdp();
                    // Kept as the next parse of the stored text gives it, as `update` reads it.
                    sub.second = Sdp::parse(&sdp)
                        .ok()
                        .and_then(|d| d.streams().into_iter().next())
                        .or(Some(second));
                    acts.push(Action::RememberSecond { id: sub.id, sdp });
                }
            }
        }
        let j = sub.joined.as_mut().expect("joined above");
        let names_ptp = matches!(
            j.stream.ref_clock,
            RefClock::Ptp { .. } | RefClock::PtpTraceable
        );

        // Rule 11: say the error once; tick joins again every RETRY_MS until healthy.
        match &report.failed {
            Some(e) if j.retry_at_ms.is_none() => {
                j.retry_at_ms = Some(now_ms + RETRY_MS);
                sub.say(format!("failed: {e}"));
            }
            Some(_) => {}
            None => j.retry_at_ms = None,
        }

        // Rule 9.
        let j = sub.joined.as_mut().expect("joined above");
        // No session and no failure: the runner holds the join for a PTP lock (at most the
        // join's wait). Nothing is expected until it starts, so the missing clock waits too.
        if !report.joined && report.failed.is_none() {
            j.at_ms = now_ms;
        }
        if let Some(age) = report.packet_age_ms {
            j.last_packet_ms = Some(now_ms.saturating_sub(age));
        }
        let missing_since = j.missing_since_ms;
        let fresh = report.packet_age_ms.is_some_and(|a| a <= MISSING_AFTER_MS);
        let was_missing = sub.state.fine == Fine::Missing;
        // Rule 7: packets at the address it moved to: now it is remembered.
        if fresh {
            if let Some((sdp, stream)) = j.pending.take() {
                if sub.stored_sdp.as_deref() != Some(sdp.as_str()) {
                    acts.push(Action::Remember {
                        id: sub.id,
                        sdp: sdp.clone(),
                        identity: None,
                        name: None,
                        last_ptp: None,
                    });
                }
                sub.stored_sdp = Some(sdp);
                sub.stored = Some(stream);
            }
        }
        if report.playing && fresh {
            if let Some(j) = sub.joined.as_mut() {
                j.rejoin_at_ms = None;
            }
            sub.rejoin_said = false;
            sub.streak = None;
            match sub.state.fine {
                Fine::Found => sub.set_fine(Fine::Receiving, "receiving"),
                Fine::Missing => {
                    let secs = (now_ms.saturating_sub(missing_since) + 500) / 1000;
                    sub.set_fine(Fine::Receiving, format!("receiving again after {secs} s"));
                }
                _ => {}
            }
        }
        sub.check_missing(now_ms);
        // Rule 7: fallen silent, it may follow a stream that moved while it played.
        let went_missing = !was_missing && sub.state.fine == Fine::Missing;
        if went_missing {
            evaluate(sub, &self.sources, self.device_present, now_ms, &mut acts);
        }
        let name = sub.name.clone();

        // Rule 12.
        if let Some(by_ptp) = report.ptp {
            sub.set_flag(
                |f| &mut f.stream_clock,
                !by_ptp,
                if by_ptp {
                    "timed by ptp"
                } else {
                    "timed by the stream's clock"
                },
            );
            // Rejoined for PTP only when it started without a lock and a usable one has come
            // since; a lock too noisy to use would start it on the stream's clock again. That
            // it was timed by PTP is stored once a session is (below), not on hope.
            let usable_arrived = report.ptp_usable && !sub.ptp_usable;
            let without_lock = report.stream_clock_why == Some(StreamClockWhy::NoLock);
            if !by_ptp && usable_arrived && without_lock && names_ptp {
                sub.restart(&mut acts, now_ms, false);
            }
            if by_ptp {
                if report.ptp_locked {
                    if let Some(j) = sub.joined.as_mut() {
                        j.unlocked_since_ms = None;
                    }
                    sub.set_flag(|f| &mut f.clock_holdover, false, "clock locked again");
                    if !sub.last_ptp {
                        sub.remember_clock(&mut acts, true);
                    }
                } else {
                    if let Some(j) = sub.joined.as_mut() {
                        j.unlocked_since_ms.get_or_insert(now_ms);
                    }
                    sub.set_flag(|f| &mut f.clock_holdover, true, "clock holdover");
                }
            }
            sub.ptp_locked = report.ptp_locked;
            sub.ptp_usable = report.ptp_usable;
        }
        if report.grandmaster_changed {
            sub.clock_changed_until_ms = Some(now_ms + CLOCK_CHANGED_MS);
            sub.set_flag(|f| &mut f.clock_changed, true, "clock changed");
        }
        sub.check_timers(&mut acts, now_ms);
        if went_missing {
            self.retire_and_evaluate(&name, now_ms, &mut acts);
        }
        self.finish(acts)
    }

    /// Rule 17, once a subscription has fallen silent: an older session it held on to may now be
    /// retired, and what follows from that is evaluated.
    fn retire_and_evaluate(&mut self, name: &str, now_ms: u64, acts: &mut Vec<Action>) {
        if self.retire(name) {
            for sub in self.subs.values_mut() {
                evaluate(sub, &self.sources, self.device_present, now_ms, acts);
            }
        }
    }

    pub fn tick(&mut self, now_ms: u64) -> Vec<Action> {
        let mut acts = Vec::new();
        let mut went_missing = Vec::new();
        for sub in self.subs.values_mut() {
            let was_missing = sub.state.fine == Fine::Missing;
            sub.check_missing(now_ms);
            if !was_missing && sub.state.fine == Fine::Missing {
                went_missing.push(sub.name.clone());
            }
            // Rule 7: while missing, a move held back for 30 s may be due.
            let moves_due = was_missing && sub.joined.is_some() && sub.streak.is_some();
            if sub.state.fine == Fine::Missing && (!was_missing || moves_due) {
                evaluate(sub, &self.sources, self.device_present, now_ms, &mut acts);
            }
            sub.check_timers(&mut acts, now_ms);
        }
        for name in went_missing {
            self.retire_and_evaluate(&name, now_ms, &mut acts);
        }
        self.finish(acts)
    }

    /// Added, re-enabled, disabled, remapped, lost some or every output. A map that changed while
    /// the subscription stays joined is a Refeed: the patch says who owns an output at once.
    pub fn upsert(&mut self, now_ms: u64, sub: &Subscription) -> Vec<Action> {
        let mut acts = Vec::new();
        let before = self.subs.get(&sub.id).map(|s| s.map.clone());
        match self.subs.get_mut(&sub.id) {
            Some(s) => {
                if s.update(sub) {
                    s.leave(&mut acts);
                } else if s.second_changed && s.joined.is_some() {
                    // Rule 14: a second path added, changed or removed is taken by joining again.
                    s.restart(&mut acts, now_ms, false);
                }
            }
            None => {
                self.subs.insert(sub.id, Sub::new(sub));
            }
        }
        if let Some(s) = self.subs.get_mut(&sub.id) {
            evaluate(s, &self.sources, self.device_present, now_ms, &mut acts);
            let joined_or_left = acts.iter().any(
                |a| matches!(a, Action::Join { id, .. } | Action::Leave { id } if *id == sub.id),
            );
            if before.is_some_and(|m| m != s.map) && !joined_or_left && s.joined.is_some() {
                acts.push(Action::Refeed { id: sub.id });
            }
        }
        self.finish(acts)
    }

    pub fn remove(&mut self, _now_ms: u64, id: u32) -> Vec<Action> {
        let mut acts = Vec::new();
        if let Some(mut sub) = self.subs.remove(&id) {
            sub.leave(&mut acts);
        }
        acts
    }

    pub fn device(&mut self, now_ms: u64, present: bool) -> Vec<Action> {
        self.device_present = present;
        self.evaluate_all(now_ms, Vec::new())
    }

    pub fn state(&self, id: u32) -> Option<&State> {
        self.subs.get(&id).map(|s| &s.state)
    }

    fn evaluate_all(&mut self, now_ms: u64, mut acts: Vec<Action>) -> Vec<Action> {
        for sub in self.subs.values_mut() {
            evaluate(sub, &self.sources, self.device_present, now_ms, &mut acts);
        }
        self.finish(acts)
    }

    /// Rule 15: one Changed and one Say for each subscription whose state shown changed; a Say
    /// alone for one that has something to say without a change (an error, a move).
    fn finish(&mut self, mut acts: Vec<Action>) -> Vec<Action> {
        for sub in self.subs.values_mut() {
            let now = (sub.state.fine, sub.state.flags);
            let changed = sub.shown != Some(now);
            if changed {
                sub.shown = Some(now);
                acts.push(Action::Changed {
                    id: sub.id,
                    state: sub.state.clone(),
                });
            }
            if !sub.lines.is_empty() {
                acts.push(Action::Say {
                    id: sub.id,
                    line: std::mem::take(&mut sub.lines).join("; "),
                });
            }
        }
        acts
    }
}

#[cfg(test)]
mod tests;
