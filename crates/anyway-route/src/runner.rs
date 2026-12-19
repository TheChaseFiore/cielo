// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The audio side of the engine: one receiving session per subscription, the PTP services they
//! are timed by, and their feeds on the one sound device. It does what it is told (Join, Leave)
//! and says what it sees (reports); it never decides to join again by itself.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyway_route_core::dropouts::Sample;
use anyway_route_core::resolve::{Action, PathState, Report, SecondPath, StreamClockWhy};
use anyway_stream::net::local_now_ns;
use anyway_stream::playout::Playout;
use anyway_stream::playout::{LinkOffset, MAX_OFFSET_MS};
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::ptp_service::{PtpConfig, PtpService};
use anyway_stream::receive_session::{
    choose_timing, Health, Leg, LegState, ReceiveClock, ReceiveOptions, ReceiveSession,
    RedundancyOptions, StreamDescription, Timing, Why, NETWORK_ALLOWANCE_MS, STREAM_ALLOWANCE_MS,
};
use anyway_stream::receiver::ReceiveCounts;
use anyway_stream::resample::TAPS;
use anyway_stream_audio::{AddError, FeedConfig, FeedId, PlayerStats};

use crate::sink::Sink;

/// Starts a PTP clock on an interface: `PtpService::start_with`, except in tests.
pub type PtpStart = Box<dyn Fn(Ipv4Addr, PtpConfig) -> std::io::Result<PtpService> + Send>;

/// Opens the sound device; called at start and again while it is missing.
pub type SinkOpener = Box<dyn FnMut() -> Result<Box<dyn Sink>, String> + Send>;

/// The longest stop_all waits for the feeds to fade out and be retired before their sessions stop.
const FADE_WAIT: Duration = Duration::from_millis(250);

/// Numbers each session and feed started, so that a sample says whose counts it carries.
static STARTED: AtomicU64 = AtomicU64::new(1);

fn next_number() -> u64 {
    STARTED.fetch_add(1, Ordering::Relaxed)
}

/// One subscription's join.
struct Held {
    stream: StreamInfo,
    /// The second path's stream, received with the first as one (SMPTE ST 2022-7).
    second: Option<StreamInfo>,
    /// Why the session runs on one path, when a second was asked for and both could not be
    /// taken; it is tried again on both at `retry_at_ns`.
    second_refused: Option<String>,
    /// The session runs on the second path alone (the first's could not be joined).
    only_second: bool,
    /// When to try both paths again (Paradiso's local clock), and how long the wait was.
    retry_at_ns: Option<i64>,
    retry_wait_ns: i64,
    /// By the patch's outputs; fitted to the device's channels when the feed is added.
    map: Vec<Option<u16>>,
    /// The PTP domain the stream names.
    domain: Option<u8>,
    stream_clock: bool,
    /// Held for a PTP lock until this local time; no session yet.
    wait_until_ns: Option<i64>,
    session: Option<ReceiveSession>,
    /// The session's number (see STARTED); 0 before the first.
    session_number: u64,
    feed: Option<(FeedId, Arc<PlayerStats>)>,
    /// The feed's number; 0 before the first.
    feed_number: u64,
    /// The sink was busy, or was replaced: the feed is added on the next report.
    add_pending: bool,
    /// Why the session could not be started or played.
    failed: Option<String>,
    /// The grandmaster last seen, to see it change.
    grandmaster: Option<ClockIdentity>,
    /// The resampler's reach for this stream at a device rate, `(device rate, frames)`: made
    /// once (a `Playout` holds a kernel table and buffers) and made again only when the device
    /// rate changes.
    reach: Option<(u32, u32)>,
}

pub struct Runner {
    interface: Ipv4Addr,
    /// The interface a second path is received on (None: `interface`).
    second_interface: Option<Ipv4Addr>,
    /// How long a session on one path of two waits before both are tried again, at first and
    /// at most (doubling between): SECOND_RETRY_MS.
    second_retry_ns: (i64, i64),
    sink: Option<Box<dyn Sink>>,
    open_sink: SinkOpener,
    /// Why there is no sink.
    device_error: Option<String>,
    held: BTreeMap<u32, Held>,
    /// One per domain, started by the first join or send that names it, with whether it may
    /// serve. Kept while the runner lives, except one whose serving no longer matches
    /// `serve` and that nothing else holds (see keep_serving).
    ptp: BTreeMap<u8, (Arc<PtpService>, bool)>,
    /// The domain whose clock may serve when no other master is heard: the sends', while
    /// the engine has an enabled send timed by PTP. Every other domain follows only.
    serve: Option<u8>,
    /// False: no clock serves, whatever keep_serving says (`--no-serve`).
    may_serve: bool,
    /// The engine's PTP domain, for streams that name traceable time and no domain.
    domain: u8,
    ptp_start: PtpStart,
    /// Lines from `reports` for the engine to say; see take_notes.
    notes: Vec<(u32, String)>,
    /// What the last `reports` counted; see take_samples.
    samples: Vec<(u32, Sample)>,
}

/// The PTP domain a stream is timed in, if it names PTP; a stream that names traceable time
/// and no domain is timed in the engine's.
fn ptp_domain(stream: &StreamInfo, engines: u8) -> Option<u8> {
    match stream.ref_clock {
        RefClock::Ptp { domain, .. } => Some(domain),
        RefClock::PtpTraceable => Some(engines),
        _ => None,
    }
}

/// The interfaces a held join's paths come in on: the first path's, and the second's.
#[derive(Clone, Copy)]
struct Interfaces {
    first: Ipv4Addr,
    second: Ipv4Addr,
}

/// How long a session on one path of two waits before both are tried again: 5 s at first,
/// doubling to at most 60 s.
pub const SECOND_RETRY_MS: (u64, u64) = (5_000, 60_000);

/// Opens a session on both paths of a join that has two (SMPTE ST 2022-7, receiver class A).
fn open_both(
    interfaces: Interfaces,
    held: &Held,
    second: &StreamInfo,
    ptp: Option<Arc<PtpService>>,
    options: ReceiveOptions,
) -> std::io::Result<ReceiveSession> {
    let legs = [
        Leg::new(interfaces.first, &held.stream),
        Leg::new(interfaces.second, second),
    ];
    ReceiveSession::start_redundant(
        &legs,
        ReceiveClock::Ptp(ptp),
        options,
        RedundancyOptions::default(),
        StreamDescription::of(&held.stream),
    )
}

/// Whether a second path can be played in place of the first by the first's player.
fn plays_as(second: &StreamInfo, first: &StreamInfo) -> bool {
    (second.encoding, second.sample_rate, second.channels)
        == (first.encoding, first.sample_rate, first.channels)
}

/// Starts a held join's session and adds its feed. Errors are kept in `held.failed` as well. A
/// join with a second path is received on both paths as one stream; when Paradiso refuses the
/// two (they differ in format, or share an address, or an interface cannot be used), it is
/// received on the first alone, or, when the first cannot be joined, on the second alone; why
/// is kept, and both are tried again after a wait (see `retry_both`).
fn start(
    interfaces: Interfaces,
    sink: &mut dyn Sink,
    ptp: Option<Arc<PtpService>>,
    held: &mut Held,
    now_ns: i64,
    retry_ns: (i64, i64),
) -> Result<(), String> {
    held.wait_until_ns = None;
    held.second_refused = None;
    held.only_second = false;
    held.retry_at_ns = None;
    // `ReceiveOptions` is `#[non_exhaustive]`: start from its default and set what is asked.
    let mut options = ReceiveOptions::default();
    options.stream_clock = held.stream_clock;
    let started = match held.second.clone() {
        None => ReceiveSession::start(interfaces.first, &held.stream, ptp, options),
        Some(second) => match open_both(interfaces, held, &second, ptp.clone(), options) {
            Ok(session) => Ok(session),
            Err(both) => {
                held.second_refused = Some(both.to_string());
                held.retry_wait_ns = retry_ns.0;
                held.retry_at_ns = Some(now_ns.saturating_add(retry_ns.0));
                match ReceiveSession::start(interfaces.first, &held.stream, ptp.clone(), options) {
                    Ok(session) => Ok(session),
                    Err(first) if plays_as(&second, &held.stream) => {
                        let alone = ReceiveSession::start(interfaces.second, &second, ptp, options);
                        held.only_second = alone.is_ok();
                        alone.map_err(|_| first)
                    }
                    Err(first) => Err(first),
                }
            }
        },
    };
    match started {
        Ok(session) => {
            held.session = Some(session);
            held.session_number = next_number();
        }
        Err(e) => {
            held.retry_at_ns = None;
            let why = format!("the stream could not be joined: {e}");
            held.failed = Some(why.clone());
            return Err(why);
        }
    }
    add_feed(sink, held)
}

/// A session on one path of two: once its wait is over, both are tried again, and on success
/// the session on both replaces it (the feed is replaced, with a fade); else the wait doubles,
/// up to its longest.
fn retry_both(
    interfaces: Interfaces,
    sink: &mut dyn Sink,
    ptp: Option<Arc<PtpService>>,
    held: &mut Held,
    now_ns: i64,
    retry_ns: (i64, i64),
) -> Result<(), String> {
    let (Some(at), Some(second), true) = (
        held.retry_at_ns,
        held.second.clone(),
        held.session.is_some(),
    ) else {
        return Ok(());
    };
    if now_ns < at {
        return Ok(());
    }
    let mut options = ReceiveOptions::default();
    options.stream_clock = held.stream_clock;
    match open_both(interfaces, held, &second, ptp, options) {
        Ok(session) => {
            if let Some((feed, _)) = held.feed.take() {
                sink.remove(feed);
            }
            held.session = Some(session);
            held.session_number = next_number();
            held.second_refused = None;
            held.only_second = false;
            held.retry_at_ns = None;
            add_feed(sink, held)
        }
        Err(e) => {
            held.second_refused = Some(e.to_string());
            held.retry_wait_ns = held.retry_wait_ns.saturating_mul(2).min(retry_ns.1);
            held.retry_at_ns = Some(now_ns.saturating_add(held.retry_wait_ns));
            Ok(())
        }
    }
}

/// "output 5 is not on this device, which has 2", for the 1-based outputs given.
fn not_on_device(outputs: &[usize], channels: usize) -> String {
    let names: Vec<String> = outputs.iter().map(usize::to_string).collect();
    match names.as_slice() {
        [one] => format!("output {one} is not on this device, which has {channels}"),
        [rest @ .., last] => format!(
            "outputs {} and {last} are not on this device, which has {channels}",
            rest.join(", ")
        ),
        [] => format!("no outputs are mapped on this device, which has {channels}"),
    }
}

/// Fits a map made for the patch's outputs to a device of `channels`: the outputs it has, and
/// what to say about those it lacks. None of them on the device is an error.
fn fit_map(
    map: &[Option<u16>],
    channels: usize,
) -> Result<(Vec<Option<u16>>, Option<String>), String> {
    let beyond: Vec<usize> = map
        .iter()
        .enumerate()
        .skip(channels)
        .filter(|(_, entry)| entry.is_some())
        .map(|(index, _)| index + 1)
        .collect();
    let mut fitted: Vec<Option<u16>> = map.iter().take(channels).copied().collect();
    fitted.resize(channels, None);
    let note = (!beyond.is_empty()).then(|| not_on_device(&beyond, channels));
    if fitted.iter().all(Option::is_none) {
        return Err(note.unwrap_or_else(|| not_on_device(&[], channels)));
    }
    Ok((fitted, note))
}

/// Puts what was said together: the first error, then the notes.
fn combine(results: impl IntoIterator<Item = Result<(), String>>) -> Result<(), String> {
    let lines: Vec<String> = results.into_iter().filter_map(Result::err).collect();
    if lines.is_empty() {
        Ok(())
    } else {
        Err(lines.join("; "))
    }
}

/// Adds the feed of a held session, as `paradiso receive --play` builds it, on the outputs the
/// device has (an Err with nothing failed says which it lacks). A busy sink is tried again on
/// the next report; a refusal, or a map with no output on the device, stops the session.
fn add_feed(sink: &mut dyn Sink, held: &mut Held) -> Result<(), String> {
    let Some(session) = held.session.as_ref() else {
        return Ok(());
    };
    let (map, note) = match fit_map(&held.map, sink.channels()) {
        Ok(fitted) => fitted,
        Err(why) => {
            held.add_pending = false;
            held.session = None;
            held.failed = Some(why.clone());
            return Err(why);
        }
    };
    let rate = held.stream.sample_rate;
    let ms_to_frames = |ms: f64| (ms * rate as f64 / 1000.0).round() as u32;
    let link_offset = if session.stream_timed() {
        LinkOffset::told(rate, ms_to_frames(STREAM_ALLOWANCE_MS))
    } else if session.leg_count() > 1 {
        // On two paths the network's part is fixed at the start, covering the slower path
        // (ST 2022-7: the delay is set at the start); late audio raising it would be the gap
        // the second path is there to prevent.
        LinkOffset::redundant(
            rate,
            ms_to_frames(RedundancyOptions::default().network_allowance_ms()),
            ms_to_frames(f64::from(MAX_OFFSET_MS)),
        )
    } else {
        LinkOffset::automatic(rate, ms_to_frames(NETWORK_ALLOWANCE_MS))
    };
    // `FeedConfig` is `#[non_exhaustive]`: `new` makes it, and the receive's own lateness counter
    // replaces the fresh one.
    let mut config = FeedConfig::new(
        session.reader(),
        session.clock(),
        session.media(),
        link_offset,
        usize::from(held.stream.channels),
        map,
    );
    config.running_late = session.running_late();
    match sink.add(config) {
        Ok(feed) => {
            held.feed = Some(feed);
            held.feed_number = next_number();
            held.add_pending = false;
            note.map_or(Ok(()), Err)
        }
        Err(AddError::Busy) => {
            held.add_pending = true;
            note.map_or(Ok(()), Err)
        }
        Err(e) => {
            held.add_pending = false;
            held.session = None;
            let why = format!("the stream could not be played: {e}");
            held.failed = Some(why.clone());
            Err(why)
        }
    }
}

/// What a held join shows, at `now_ns` on Paradiso's local clock, and what its session and
/// player have counted. Read here, on the engine's thread: nothing on the audio thread waits
/// for it.
/// How far past the frame it plays the player reads, in stream frames: the resampler's reach
/// (`Playout::reach_ahead`: its taps, times the halvings of a stream much faster than the
/// device, plus the halfbands' delay). Without a device rate (no sink) the kernel's own half.
fn reach_frames(stream_rate: u32, device_rate: Option<u32>) -> u32 {
    device_rate.map_or((TAPS / 2) as u32, |device| {
        Playout::with_max_block(1, stream_rate, device, 1).reach_ahead()
    })
}

fn report(
    held: &mut Held,
    ptp: Option<&PtpService>,
    now_ns: i64,
    device_rate: Option<u32>,
) -> (Report, Sample) {
    let reach_frames = held.reach_frames(device_rate);
    let session = held.session.as_ref();
    let player = held.feed.as_ref().map(|(_, stats)| stats);
    let last_packet = session.and_then(ReceiveSession::last_packet_ns);
    let packet_age_ms = last_packet.map(|t| (now_ns.saturating_sub(t).max(0) / 1_000_000) as u64);
    // The link offset is set once the feed's first blocks have played from a clock; with packets
    // taken, its audio is at the output.
    let playing = last_packet.is_some() && player.is_some_and(|p| p.offset().is_some());
    let grandmaster = ptp.and_then(|p| p.status().grandmaster());
    let grandmaster_changed =
        matches!((held.grandmaster, grandmaster), (Some(a), Some(b)) if a != b);
    if grandmaster.is_some() {
        held.grandmaster = grandmaster;
    }
    let failed = held.failed.clone().or_else(|| match session?.health() {
        Health::Running => None,
        Health::Failing { error } => Some(error),
        Health::Stopped => Some("stopped".to_string()),
        // `Health` is `#[non_exhaustive]`: a state this program does not know is not a failure.
        _ => None,
    });
    let tally = session.map(|s| Tally::of(&s.counts()));
    let second_path = match (session, &held.second) {
        (Some(_), Some(_)) if held.only_second => {
            // The second path alone: it brings the stream while packets come.
            let fresh = packet_age_ms.is_some_and(|a| a <= 100);
            SecondPath::Played {
                paths: [
                    PathState::Silent,
                    if fresh {
                        PathState::Active
                    } else {
                        PathState::Silent
                    },
                ],
            }
        }
        (Some(s), Some(_)) if s.leg_count() > 1 => {
            let state = |leg| match s.leg_state(leg) {
                Some(LegState::Active) => PathState::Active,
                Some(LegState::Disagrees) => PathState::Disagrees,
                // Absent, Silent, and a state this program does not know (`#[non_exhaustive]`).
                _ => PathState::Silent,
            };
            SecondPath::Played {
                paths: [state(0), state(1)],
            }
        }
        (Some(_), Some(_)) => SecondPath::NotPlayed(
            held.second_refused
                .clone()
                .unwrap_or_else(|| "the session took the first path alone".to_string()),
        ),
        _ => SecondPath::None,
    };
    let ptp_locked = ptp.is_some_and(|p| p.clock().is_some());
    // Locked well enough that a session started now would be timed by it.
    let ptp_usable = ptp_locked
        && ptp.is_some_and(|p| {
            let jitter_ns = p.status().follower.jitter_ns;
            choose_timing(false, true, true, jitter_ns) == Timing::Ptp
        });
    let stream_clock_why = session.and_then(|s| match s.timing() {
        Timing::Ptp => None,
        Timing::Stream { why: Why::NoLock } => Some(StreamClockWhy::NoLock),
        Timing::Stream {
            why: Why::NoisyLock { .. },
        } => Some(StreamClockWhy::NoisyLock),
        Timing::Stream { .. } => Some(StreamClockWhy::Other),
        // `Timing` is `#[non_exhaustive]`: a timing this program does not know is said as other.
        _ => Some(StreamClockWhy::Other),
    });
    let sample = Sample {
        session: if session.is_some() {
            held.session_number
        } else {
            0
        },
        packets: tally.map_or(0, |t| t.packets),
        lost: tally.map_or(0, |t| t.lost),
        late: tally.map_or(0, |t| t.late),
        reordered: tally.map_or(0, |t| t.reordered),
        restarts: tally.map_or(0, |t| t.restarts),
        feed: if player.is_some() {
            held.feed_number
        } else {
            0
        },
        resyncs: player.map_or(0, |p| p.read().2),
        underrun_frames: player.map_or(0, |p| p.underrun_frames()),
        margin_ms: player.and_then(|p| p.take_margin_ms()),
        reach_frames,
        rate: held.stream.sample_rate,
        packet_frames: held.stream.frames_per_packet,
        offset_ms: player.and_then(|p| p.offset()).map(|(ms, _)| ms),
    };
    let report = Report {
        joined: session.is_some(),
        packet_age_ms,
        playing,
        ptp: session.map(|s| !s.stream_timed()),
        ptp_locked,
        ptp_usable,
        stream_clock_why,
        grandmaster_changed,
        failed,
        delay_ms: player.and_then(|p| p.offset()).map(|(ms, _)| ms as f32),
        counters: [
            tally.map_or(0, |t| t.lost),
            tally.map_or(0, |t| t.late),
            player.map_or(0, |p| p.gaps()),
            player.map_or(0, |p| p.read().2),
        ],
        second_path,
    };
    (report, sample)
}

/// What a report says a session has received, from Paradiso's exact counts (`ReceiveCounts`), not
/// the older `stats`, whose `lost` takes a sender's restart (a new sequence base) as up to 32,767
/// packets lost and a duplicate as one fewer lost. Here a restart, a duplicate, and packets missed
/// while the machine slept, its interface was away or the stream stopped are none of them lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tally {
    packets: u64,
    lost: u64,
    /// Packets too old to store at all.
    late: u64,
    reordered: u64,
    /// The sender's restarts Paradiso told apart from loss.
    restarts: u64,
}

impl Tally {
    fn of(c: &ReceiveCounts) -> Tally {
        Tally {
            packets: c.packets,
            lost: c.lost,
            late: c.too_late,
            reordered: c.reordered,
            restarts: c.restarts(),
        }
    }
}

/// Keeps a line a start or a feed returned to be said later, unless it was a failure, which the
/// report carries.
fn note(notes: &mut Vec<(u32, String)>, id: u32, held: &Held, said: Result<(), String>) {
    if let (Err(line), None) = (said, &held.failed) {
        notes.push((id, line));
    }
}

impl Held {
    fn new(
        stream: &StreamInfo,
        map: Vec<Option<u16>>,
        domain: Option<u8>,
        stream_clock: bool,
    ) -> Held {
        Held {
            stream: stream.clone(),
            second: None,
            second_refused: None,
            only_second: false,
            retry_at_ns: None,
            retry_wait_ns: 0,
            map,
            domain,
            stream_clock,
            wait_until_ns: None,
            session: None,
            feed: None,
            add_pending: false,
            failed: None,
            grandmaster: None,
            session_number: 0,
            feed_number: 0,
            reach: None,
        }
    }

    /// `reach_frames` for the stream at `device_rate`, kept from the last time it was asked.
    fn reach_frames(&mut self, device_rate: Option<u32>) -> u32 {
        let Some(device) = device_rate else {
            return reach_frames(self.stream.sample_rate, None);
        };
        match self.reach {
            Some((rate, frames)) if rate == device => frames,
            _ => {
                let frames = reach_frames(self.stream.sample_rate, Some(device));
                self.reach = Some((device, frames));
                frames
            }
        }
    }

    /// A join that cannot go ahead: reported as failed, so the resolver joins it again.
    fn failed(stream: &StreamInfo, why: &str) -> Held {
        Held {
            failed: Some(why.to_string()),
            ..Held::new(stream, Vec::new(), None, false)
        }
    }
}

impl Runner {
    /// Opens the sink at once; a sink that cannot be opened is tried again by check_device.
    pub fn new(interface: Ipv4Addr, open_sink: SinkOpener) -> Runner {
        let mut runner = Runner {
            interface,
            second_interface: None,
            second_retry_ns: (
                SECOND_RETRY_MS.0 as i64 * 1_000_000,
                SECOND_RETRY_MS.1 as i64 * 1_000_000,
            ),
            sink: None,
            open_sink,
            device_error: None,
            held: BTreeMap::new(),
            ptp: BTreeMap::new(),
            serve: None,
            may_serve: true,
            domain: 0,
            ptp_start: Box::new(PtpService::start_with),
            notes: Vec::new(),
            samples: Vec::new(),
        };
        runner.open();
        runner
    }

    fn open(&mut self) {
        match (self.open_sink)() {
            Ok(sink) => {
                self.sink = Some(sink);
                self.device_error = None;
            }
            Err(e) => self.device_error = Some(e),
        }
    }

    pub fn device_present(&self) -> bool {
        self.sink.is_some()
    }

    /// Receives every second path on `interface` (None: on the engine's interface), from the
    /// next join on.
    pub fn set_second_interface(&mut self, interface: Option<Ipv4Addr>) {
        self.second_interface = interface;
    }

    /// How long a session on one path of two waits before both are tried again, at first and
    /// at most (SECOND_RETRY_MS unless changed).
    pub fn set_second_retry_ms(&mut self, first: u64, most: u64) {
        let ns = |ms: u64| i64::try_from(ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        self.second_retry_ns = (ns(first), ns(most));
    }

    fn interfaces(&self) -> Interfaces {
        Interfaces {
            first: self.interface,
            second: self.second_interface.unwrap_or(self.interface),
        }
    }

    /// The sound device's output channels.
    pub fn outputs(&self) -> Option<usize> {
        self.sink.as_ref().map(|s| s.channels())
    }

    /// Why there is no sound device: its failure, or why it could not be opened.
    pub fn device_error(&self) -> Option<&str> {
        self.device_error.as_deref()
    }

    /// The PTP clock running in `domain`, if one is (none is started for asking).
    pub fn running_ptp(&self, domain: u8) -> Option<Arc<PtpService>> {
        self.ptp.get(&domain).map(|(service, _)| service.clone())
    }

    /// The engine's PTP domain (see `set_domain`).
    pub fn domain(&self) -> u8 {
        self.domain
    }

    /// The PTP service of a domain, started if this is the first join or send to name it. The
    /// receive side and the send side share it. The domain `keep_serving` names is started to
    /// serve as a clock of last resort when no other master is heard, on a wired link only
    /// (`PtpConfig::serve_if_alone`: priority 255, so any other master outranks it); every
    /// other domain is started to follow only.
    pub fn ptp_service(&mut self, domain: u8) -> Result<Arc<PtpService>, String> {
        if let Some((service, _)) = self.ptp.get(&domain) {
            return Ok(service.clone());
        }
        let serves = self.serve == Some(domain);
        let config = if serves {
            PtpConfig::serve_if_alone(domain)
        } else {
            PtpConfig::follow(domain)
        };
        let service = (self.ptp_start)(self.interface, config)
            .map_err(|e| format!("PTP in domain {domain} could not start: {e}"))?;
        let service = Arc::new(service);
        self.ptp.insert(domain, (service.clone(), serves));
        Ok(service)
    }

    /// Which domain's clock may serve when alone (None: none may), told at every pass. A
    /// service started the other way is stopped once nothing uses it (no join of its domain is
    /// held and no send is timed by it), and is started again as asked by the next join or send
    /// that needs it. While something uses it, it runs on as it was started: a send enabled
    /// while a stream of its domain is received serves only once no join of that domain is
    /// held at a pass (or the engine restarts).
    pub fn keep_serving(&mut self, domain: Option<u8>) {
        let domain = domain.filter(|_| self.may_serve);
        self.serve = domain;
        let joined: Vec<u8> = self.held.values().filter_map(|h| h.domain).collect();
        self.ptp.retain(|d, (service, serves)| {
            *serves == (domain == Some(*d)) || Arc::strong_count(service) > 1 || joined.contains(d)
        });
    }

    /// Whether any clock may serve (false: `--no-serve`, every clock follows only). Set before
    /// the engine starts.
    pub fn set_may_serve(&mut self, may: bool) {
        self.may_serve = may;
    }

    /// The engine's PTP domain (0 unless `--domain` says otherwise), in which a stream that
    /// names traceable time and no domain is timed. Set before the engine starts.
    pub fn set_domain(&mut self, domain: u8) {
        self.domain = domain;
    }

    /// Starts PTP clocks with `start` from now on, in place of `PtpService::start_with`.
    #[cfg(test)]
    pub(crate) fn set_ptp_start(&mut self, start: PtpStart) {
        self.ptp_start = start;
    }

    /// Stops a subscription's session, removing its feed, which fades.
    fn leave(&mut self, id: u32) {
        if let Some(mut held) = self.held.remove(&id) {
            if let (Some(sink), Some((feed, _))) = (self.sink.as_mut(), held.feed.take()) {
                sink.remove(feed);
            }
        }
    }

    /// Join: stop any session this id has (removing its feed, which fades), start a new one, add
    /// its feed with feed_map. Refeed: replace a running session's feed with one on the current
    /// map; nothing for a join still held for PTP or without a session. An error is something to
    /// say; whether the join went ahead (on the stream's clock, say) shows in the reports. A Join
    /// that cannot go ahead is kept as failed, so the resolver joins it again; an action for a
    /// subscription gone from the patch (no feed_map) leaves nothing of it.
    pub fn apply(
        &mut self,
        action: &Action,
        feed_map: Option<Vec<Option<u16>>>,
    ) -> Result<(), String> {
        let (id, stream, second, wait_for_ptp_ms, stream_clock) = match action {
            Action::Join {
                id,
                stream,
                second,
                wait_for_ptp_ms,
                stream_clock,
            } => (*id, stream, second, *wait_for_ptp_ms, *stream_clock),
            Action::Leave { id } => {
                self.leave(*id);
                return Ok(());
            }
            Action::Refeed { id } => return self.refeed(*id, feed_map),
            _ => return Ok(()),
        };
        self.leave(id);
        let Some(map) = feed_map else {
            return Ok(());
        };
        let Some(channels) = self.outputs() else {
            let why = "no output device";
            self.held.insert(id, Held::failed(stream, why));
            return Err(why.to_string());
        };
        if let Err(why) = fit_map(&map, channels) {
            self.held.insert(id, Held::failed(stream, &why));
            return Err(why);
        }
        let domain = ptp_domain(stream, self.domain);
        let mut held = Held::new(stream, map, domain, stream_clock);
        held.second = second.clone();
        let (ptp, ptp_error) = match held.domain.map(|d| self.ptp_service(d)) {
            Some(Ok(service)) => (Some(service), None),
            Some(Err(e)) => (None, Some(format!("{e}; timed by the stream's clock"))),
            None => (None, None),
        };
        let locked = ptp.as_ref().is_some_and(|p| p.clock().is_some());
        let hold = !stream_clock && ptp.is_some() && !locked && wait_for_ptp_ms > 0;
        let started = if hold {
            let wait_ns =
                i64::try_from(wait_for_ptp_ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
            held.wait_until_ns = Some(local_now_ns().saturating_add(wait_ns));
            Ok(())
        } else {
            let interfaces = self.interfaces();
            let retry = self.second_retry_ns;
            let sink = self.sink.as_deref_mut().expect("checked above");
            start(interfaces, sink, ptp, &mut held, local_now_ns(), retry)
        };
        self.held.insert(id, held);
        combine([started, ptp_error.map_or(Ok(()), Err)])
    }

    /// A new feed from the same running session on the current map.
    fn refeed(&mut self, id: u32, feed_map: Option<Vec<Option<u16>>>) -> Result<(), String> {
        let Some(map) = feed_map else {
            self.leave(id);
            return Ok(());
        };
        let Some(held) = self.held.get_mut(&id) else {
            return Ok(());
        };
        // A join held for PTP, or failed, reads the map when its session starts.
        held.map = map;
        let (Some(sink), true) = (self.sink.as_deref_mut(), held.session.is_some()) else {
            return Ok(());
        };
        if let Some((feed, _)) = held.feed.take() {
            sink.remove(feed);
        }
        add_feed(sink, held)
    }

    /// After `apply` panicked on this action: leaves nothing the resolver cannot mend. A Join or
    /// Refeed becomes a failed join (reported, so the resolver joins it again); a Leave leaves.
    pub fn abandon(&mut self, action: &Action, why: String) {
        match action {
            Action::Join { id, stream, .. } => {
                self.leave(*id);
                self.held.insert(*id, Held::failed(stream, &why));
            }
            Action::Leave { id } => self.leave(*id),
            Action::Refeed { id } => {
                if let Some(held) = self.held.get_mut(id) {
                    if let (Some(sink), Some((feed, _))) = (self.sink.as_mut(), held.feed.take()) {
                        sink.remove(feed);
                    }
                    held.session = None;
                    held.wait_until_ns = None;
                    held.add_pending = false;
                    held.failed = Some(why);
                }
            }
            _ => {}
        }
    }

    /// One Report per subscription the runner holds a join for: with a session, held for a PTP
    /// lock, or failed. A held join starts here once its clock locks or its wait is over, and a
    /// feed the sink was too busy for is added again. `now_ns` is Paradiso's local clock
    /// (`net::local_now_ns`), the one the sessions stamp packets with.
    pub fn reports(&mut self, now_ns: i64) -> Vec<(u32, Report)> {
        let mut reports = Vec::with_capacity(self.held.len());
        self.samples.clear();
        let device_rate = self.sink.as_deref().map(|s| s.rate());
        let interfaces = self.interfaces();
        let retry = self.second_retry_ns;
        for (id, held) in self.held.iter_mut() {
            let ptp = held
                .domain
                .and_then(|d| self.ptp.get(&d))
                .map(|p| p.0.clone());
            if let (Some(until), Some(sink)) = (held.wait_until_ns, self.sink.as_deref_mut()) {
                let locked = ptp.as_ref().is_some_and(|p| p.clock().is_some());
                if locked || now_ns >= until {
                    let started = start(interfaces, sink, ptp.clone(), held, now_ns, retry);
                    note(&mut self.notes, *id, held, started);
                }
            }
            if let Some(sink) = self.sink.as_deref_mut() {
                let retried = retry_both(interfaces, sink, ptp.clone(), held, now_ns, retry);
                note(&mut self.notes, *id, held, retried);
            }
            if let (true, Some(sink)) = (held.add_pending, self.sink.as_deref_mut()) {
                let added = add_feed(sink, held);
                note(&mut self.notes, *id, held, added);
            }
            let (report, sample) = report(held, ptp.as_deref(), now_ns, device_rate);
            reports.push((*id, report));
            self.samples.push((*id, sample));
        }
        reports
    }

    /// What each session and its player have counted now, starting nothing (a join held for a
    /// PTP lock stays held, a feed the sink was busy for is not added): for the last counts on
    /// the way down.
    pub fn samples(&mut self) -> Vec<(u32, Sample)> {
        let now_ns = local_now_ns();
        let ptp = &self.ptp;
        let device_rate = self.sink.as_deref().map(|s| s.rate());
        self.held
            .iter_mut()
            .map(|(id, held)| {
                let service = held.domain.and_then(|d| ptp.get(&d)).map(|p| p.0.clone());
                (*id, report(held, service.as_deref(), now_ns, device_rate).1)
            })
            .collect()
    }

    /// What each session and its player had counted at the last `reports`, one per report:
    /// for the core, before it is given the reports.
    pub fn take_samples(&mut self) -> Vec<(u32, Sample)> {
        std::mem::take(&mut self.samples)
    }

    /// Drops the sink if it has failed (it was unplugged, its stream must be rebuilt): the
    /// failure, once. Cheap enough for every pass. Sessions outlive a sink: their feeds go onto
    /// the next.
    pub fn drop_failed(&mut self) -> Option<String> {
        let failure = self.sink.as_ref().and_then(|s| s.failed())?;
        self.sink = None;
        for held in self.held.values_mut() {
            held.feed = None;
            held.add_pending = held.session.is_some();
        }
        self.device_error = Some(failure.clone());
        Some(failure)
    }

    /// Opens the sound device if there is none (the engine asks every RETRY_MS): true when it
    /// was opened now.
    pub fn open_if_missing(&mut self) -> bool {
        if self.sink.is_some() {
            return false;
        }
        self.open();
        self.sink.is_some()
    }

    /// drop_failed then open_if_missing: true when the presence changed.
    pub fn check_device(&mut self) -> bool {
        let before = self.sink.is_some();
        let failure = self.drop_failed();
        if self.sink.is_none() {
            self.open();
            if let (Some(failure), Some(open)) = (&failure, &self.device_error) {
                if failure != open {
                    self.device_error = Some(format!("{failure} (opening again: {open})"));
                }
            }
        }
        before != self.sink.is_some()
    }

    /// Lines a start or a feed made in `reports` had to say (such as outputs the device lacks),
    /// which nothing could return then: (subscription, line), oldest first. Failures are not
    /// here; they are in the reports.
    pub fn take_notes(&mut self) -> Vec<(u32, String)> {
        std::mem::take(&mut self.notes)
    }

    /// Lets go of the feeds the sink is done with.
    pub fn collect(&mut self) {
        if let Some(sink) = self.sink.as_mut() {
            sink.collect();
        }
    }

    /// Removes every feed, waits for their fades until the sink has retired them (at most
    /// FADE_WAIT), stops the sessions.
    pub fn stop_all(&mut self) {
        for held in self.held.values_mut() {
            if let (Some(sink), Some((feed, _))) = (self.sink.as_mut(), held.feed.take()) {
                sink.remove(feed);
            }
        }
        if let Some(sink) = self.sink.as_mut() {
            let began = std::time::Instant::now();
            loop {
                sink.collect();
                if sink.feeds() == 0 || began.elapsed() >= FADE_WAIT {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        self.held.clear();
        self.collect();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use anyway_stream::clock::ClockModel;
    use anyway_stream::net;
    use anyway_stream::proto::ptp::ClockIdentity;
    use anyway_stream::ptp_service::Serve;
    use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};
    use std::sync::atomic::AtomicU32;

    use super::*;
    use crate::sink::TestSink;

    const RATE: u32 = 48_000;
    /// 10 ms.
    const BLOCK: usize = 480;
    const LEVEL_DB: f64 = -20.0;
    const DEADLINE: Duration = Duration::from_secs(10);

    /// The interface every test here opens sockets on: loopback (127.0.0.1), never a real
    /// interface; None, with a message on stderr, where multicast out of loopback is not heard.
    fn interface() -> Option<Ipv4Addr> {
        crate::discover::loopback()
    }

    /// A tone on both channels of a stream, sent from its own thread until stopped.
    struct Sender {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        stream: StreamInfo,
    }

    impl Sender {
        fn start(interface: Ipv4Addr, name: &str, group: Ipv4Addr, port: u16) -> Sender {
            let (tx, rx) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let stopping = stop.clone();
            let mut config = SendConfig::new(name, 2);
            config.destination = Some(group);
            config.port = port;
            let thread = std::thread::spawn(move || {
                let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
                let mut session =
                    SendSession::open(interface, config, None, model).expect("the sender opens");
                tx.send(session.stream().clone()).unwrap();
                let mut tone = Tone::new(1000.0, LEVEL_DB, RATE, 2);
                while !stopping.load(Ordering::Relaxed) {
                    session.send_next(&mut tone);
                }
            });
            let stream = rx.recv().expect("the sender started");
            Sender {
                stop,
                thread: Some(thread),
                stream,
            }
        }

        fn stop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for Sender {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Renders a sink as a card would: a block for each 10 ms of real time.
    struct Card {
        sink: TestSink,
        began: Instant,
        blocks: u64,
        channels: usize,
        /// Everything rendered, interleaved.
        out: Vec<f32>,
    }

    impl Card {
        fn new(sink: &TestSink, channels: usize) -> Card {
            Card {
                sink: sink.clone(),
                began: Instant::now(),
                blocks: 0,
                channels,
                out: Vec::new(),
            }
        }

        /// Renders the blocks now due (waiting a moment if none is); returns how many samples came.
        fn run(&mut self) -> usize {
            let due = self.began.elapsed().as_millis() as u64 / 10;
            if due <= self.blocks {
                std::thread::sleep(Duration::from_millis(2));
                return 0;
            }
            let before = self.out.len();
            while self.blocks < due {
                let block = self.sink.render(BLOCK);
                self.out.extend(block);
                self.blocks += 1;
            }
            self.out.len() - before
        }

        /// Renders until `blocks` more blocks have come.
        fn run_blocks(&mut self, blocks: usize) -> &[f32] {
            let start = self.out.len();
            while self.out.len() < start + blocks * BLOCK * self.channels {
                self.run();
            }
            &self.out[start..]
        }

        fn channel(samples: &[f32], channel: usize, channels: usize) -> Vec<f32> {
            samples
                .iter()
                .skip(channel)
                .step_by(channels)
                .copied()
                .collect()
        }
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |p, s| p.max(s.abs()))
    }

    fn opener(sink: &TestSink) -> SinkOpener {
        let sink = sink.clone();
        Box::new(move || Ok(Box::new(sink.clone()) as Box<dyn Sink>))
    }

    fn join(stream: &StreamInfo) -> Action {
        Action::Join {
            id: 1,
            stream: stream.clone(),
            second: None,
            wait_for_ptp_ms: 0,
            stream_clock: true,
        }
    }

    fn report(runner: &mut Runner) -> Report {
        let reports = runner.reports(net::local_now_ns());
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert_eq!(reports[0].0, 1);
        reports[0].1.clone()
    }

    /// Renders until the runner says subscription 1 plays.
    fn until_playing(runner: &mut Runner, card: &mut Card) {
        let began = Instant::now();
        while !report(runner).playing {
            assert!(began.elapsed() < DEADLINE, "never played");
            card.run();
        }
    }

    #[test]
    fn a_join_plays_the_tone_on_the_mapped_output_only() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner tone",
            Ipv4Addr::new(239, 69, 251, 1),
            5111,
        );
        let sink = TestSink::new(4, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        assert!(runner.device_present());
        assert_eq!(runner.outputs(), Some(4));
        runner
            .apply(&join(&sender.stream), Some(vec![None, None, Some(0), None]))
            .unwrap();
        let first = report(&mut runner);
        assert!(first.joined);
        assert!(!first.playing, "playing before any render");
        assert_eq!(first.ptp, Some(false));
        assert_eq!(first.failed, None);

        let mut card = Card::new(&sink, 4);
        until_playing(&mut runner, &mut card);
        // Playing means its audio is at the output: within a block or two, past the fade in.
        let next = Card::channel(card.run_blocks(2), 2, 4);
        assert!(peak(&next) > 0.05, "playing but silent: {}", peak(&next));
        let heard = report(&mut runner);
        assert!(heard.packet_age_ms.is_some_and(|a| a < 1_000), "{heard:?}");
        assert!(heard.delay_ms.is_some_and(|d| d > 0.0), "{heard:?}");
        let last = card.run_blocks(20)[10 * BLOCK * 4..].to_vec();
        let level = 20.0 * f64::from(peak(&Card::channel(&last, 2, 4))).log10();
        assert!(
            (level - LEVEL_DB).abs() < 1.0,
            "output 3 at {level:.2} dBFS"
        );
        for silent in [0, 1, 3] {
            assert!(
                Card::channel(&card.out, silent, 4)
                    .iter()
                    .all(|s| *s == 0.0),
                "output {} is not silent",
                silent + 1
            );
        }
        runner.stop_all();
        assert!(runner.reports(net::local_now_ns()).is_empty());
        sender.stop();
    }

    #[test]
    fn a_leave_fades_to_silence() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner leave",
            Ipv4Addr::new(239, 69, 251, 2),
            5112,
        );
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        runner
            .apply(&join(&sender.stream), Some(vec![Some(0), None]))
            .unwrap();
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        let playing = Card::channel(card.run_blocks(20), 0, 2);
        assert!(peak(&playing[playing.len() - BLOCK..]) > 0.05, "not heard");

        runner.apply(&Action::Leave { id: 1 }, None).unwrap();
        assert!(runner.reports(net::local_now_ns()).is_empty());
        let after = Card::channel(card.run_blocks(3), 0, 2);
        // The first block fades (10 ms) rather than stopping dead; then nothing.
        assert!(peak(&after[..48]) > 0.05, "cut rather than faded");
        assert!(peak(&after[BLOCK - 48..BLOCK]) < 0.02, "not fading");
        assert!(
            after[BLOCK..].iter().all(|s| *s == 0.0),
            "sound after the fade"
        );
        runner.stop_all();
        sender.stop();
    }

    #[test]
    fn a_dead_sink_is_reported_and_reopened() {
        let Some(interface) = interface() else { return };
        let first = TestSink::new(2, RATE);
        let second = TestSink::new(8, RATE);
        let calls = Arc::new(AtomicUsize::new(0));
        let opener: SinkOpener = {
            let (first, second, calls) = (first.clone(), second.clone(), calls.clone());
            Box::new(move || match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Ok(Box::new(first.clone()) as Box<dyn Sink>),
                1 => Err("no device yet".to_string()),
                _ => Ok(Box::new(second.clone()) as Box<dyn Sink>),
            })
        };
        let mut runner = Runner::new(interface, opener);
        assert!(runner.device_present());
        assert!(!runner.check_device(), "a healthy sink is kept");
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        first.fail("unplugged");
        assert!(runner.check_device(), "the dead sink was kept");
        assert!(!runner.device_present());
        assert_eq!(runner.outputs(), None);
        let why = runner.device_error().unwrap_or_default().to_string();
        assert!(why.contains("unplugged"), "{why}");
        let stream = StreamInfo {
            name: "anyway-route runner dead".to_string(),
            origin: interface,
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 251, 3),
            port: 5113,
            ttl: 32,
            payload_type: 97,
            encoding: anyway_stream::proto::pcm::Encoding::L24,
            sample_rate: RATE,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        };
        let refused = runner.apply(&join(&stream), Some(vec![Some(0)]));
        assert_eq!(refused, Err("no output device".to_string()));
        // Kept as failed, so the resolver joins it again until it hears the device is gone.
        let failed = report(&mut runner);
        assert_eq!(failed.failed.as_deref(), Some("no output device"));
        assert!(!failed.joined && !failed.playing);

        assert!(runner.check_device(), "not reopened");
        assert!(runner.device_present());
        assert_eq!(runner.outputs(), Some(8));
        assert_eq!(runner.device_error(), None);
        assert!(!runner.check_device());
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        runner.stop_all();
    }

    /// A sink that is busy for its first `busy` adds.
    struct BusySink {
        sink: TestSink,
        busy: Arc<AtomicUsize>,
    }

    impl Sink for BusySink {
        fn channels(&self) -> usize {
            self.sink.channels()
        }
        fn rate(&self) -> u32 {
            self.sink.rate()
        }
        fn add(&mut self, config: FeedConfig) -> Result<(FeedId, Arc<PlayerStats>), AddError> {
            if self.busy.load(Ordering::Relaxed) > 0 {
                self.busy.fetch_sub(1, Ordering::Relaxed);
                return Err(AddError::Busy);
            }
            self.sink.add(config)
        }
        fn remove(&mut self, id: FeedId) {
            self.sink.remove(id)
        }
        fn collect(&mut self) {
            self.sink.collect()
        }
        fn failed(&self) -> Option<String> {
            self.sink.failed()
        }
        fn feeds(&self) -> usize {
            self.sink.feeds()
        }
    }

    #[test]
    fn a_busy_sink_takes_the_feed_on_a_later_report() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner busy",
            Ipv4Addr::new(239, 69, 251, 4),
            5114,
        );
        let sink = TestSink::new(2, RATE);
        let busy = Arc::new(AtomicUsize::new(2));
        let opener: SinkOpener = {
            let (sink, busy) = (sink.clone(), busy.clone());
            Box::new(move || {
                Ok(Box::new(BusySink {
                    sink: sink.clone(),
                    busy: busy.clone(),
                }) as Box<dyn Sink>)
            })
        };
        let mut runner = Runner::new(interface, opener);
        runner
            .apply(&join(&sender.stream), Some(vec![Some(0), None]))
            .unwrap();
        assert_eq!(
            busy.load(Ordering::Relaxed),
            1,
            "the first add was not tried"
        );
        assert_eq!(report(&mut runner).failed, None, "busy is not a failure");
        assert_eq!(busy.load(Ordering::Relaxed), 0, "not tried again");
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        runner.stop_all();
        sender.stop();
    }

    #[test]
    fn a_join_waits_for_a_ptp_lock_then_takes_the_streams_clock() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let stream = StreamInfo {
            name: "anyway-route runner ptp".to_string(),
            origin: interface,
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 251, 5),
            port: 5115,
            ttl: 32,
            payload_type: 97,
            encoding: anyway_stream::proto::pcm::Encoding::L24,
            sample_rate: RATE,
            channels: 2,
            frames_per_packet: 48,
            // A domain no clock on a test network serves.
            ref_clock: RefClock::Ptp {
                grandmaster: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]),
                domain: 123,
            },
            media_clock_offset: Some(0),
            source: None,
        };
        let wait = Action::Join {
            id: 1,
            stream,
            second: None,
            wait_for_ptp_ms: 300,
            stream_clock: false,
        };
        if let Err(e) = runner.apply(&wait, Some(vec![Some(0), None])) {
            eprintln!("{e}: skipped");
            runner.stop_all();
            return;
        }
        let began = Instant::now();
        let held = report(&mut runner);
        assert!(!held.joined && held.failed.is_none(), "{held:?}");
        assert!(!held.ptp_locked);
        assert_eq!(held.ptp, None);
        let mut started = held;
        while !started.joined {
            assert!(began.elapsed() < DEADLINE, "never started");
            std::thread::sleep(Duration::from_millis(10));
            started = report(&mut runner);
        }
        assert!(
            began.elapsed() >= Duration::from_millis(250),
            "did not wait"
        );
        assert_eq!(started.ptp, Some(false), "not on the stream's clock");
        assert_eq!(started.failed, None);
        runner.stop_all();
    }

    /// A stream nobody sends.
    fn unsent(interface: Ipv4Addr, name: &str, last: u8, port: u16) -> StreamInfo {
        StreamInfo {
            name: name.to_string(),
            origin: interface,
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, 251, last),
            port,
            ttl: 32,
            payload_type: 97,
            encoding: anyway_stream::proto::pcm::Encoding::L24,
            sample_rate: RATE,
            channels: 2,
            frames_per_packet: 48,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        }
    }

    /// `count` stereo L24 packets of 48 frames, from sequence `seq` and timestamp `ts`.
    fn rtp(ssrc: u32, seq: u16, ts: u32, count: u16) -> Vec<Vec<u8>> {
        use anyway_stream::proto::rtp::RtpHeader;
        (0..count)
            .map(|n| {
                let mut out = vec![0u8; 12 + 48 * 2 * 3];
                RtpHeader {
                    marker: false,
                    payload_type: 97,
                    sequence: seq.wrapping_add(n),
                    timestamp: ts.wrapping_add(u32::from(n) * 48),
                    ssrc,
                }
                .write(&mut out);
                out
            })
            .collect()
    }

    fn tally_after(packets: &[Vec<u8>]) -> (Tally, u64) {
        use anyway_stream::proto::pcm::Encoding;
        use anyway_stream::receiver::{Receiver, ReceiverConfig};
        let mut r = Receiver::new(ReceiverConfig::new(97, Encoding::L24, 2, 48_000, 1 << 15));
        for p in packets {
            r.push(p, 0, None).unwrap();
        }
        (Tally::of(&r.counts()), r.stats().lost)
    }

    #[test]
    fn a_sender_restart_does_not_raise_the_lost_count_and_a_real_gap_does() {
        // A sender that restarts with a new sequence base and timestamps: Paradiso's older
        // figure reads 20,000 lost, the exact counts none.
        let mut restart = rtp(7, 100, 1_000, 10);
        restart.extend(rtp(7, 20_110, 1_000 + 20 * 48, 10));
        let (tally, old) = tally_after(&restart);
        assert_eq!(old, 20_000, "the figure no longer shown");
        assert_eq!((tally.packets, tally.lost), (20, 0));
        // Told as a restart, exactly.
        assert_eq!(tally.restarts, 1);

        // The same with a new SSRC.
        let mut restart = rtp(7, 100, 1_000, 10);
        restart.extend(rtp(8, 30_000, 900_000, 60));
        let (tally, _) = tally_after(&restart);
        assert_eq!((tally.lost, tally.restarts), (0, 1));

        // Three packets that never came are lost, and no restart.
        let mut gap = rtp(7, 100, 1_000, 10);
        gap.extend(rtp(7, 113, 1_000 + 13 * 48, 10));
        let (tally, _) = tally_after(&gap);
        assert_eq!((tally.lost, tally.restarts), (3, 0));
    }

    fn packets(runner: &Runner, id: u32) -> u64 {
        runner.held[&id]
            .session
            .as_ref()
            .expect("a session")
            .stats()
            .packets
    }

    #[test]
    fn a_refeed_moves_an_output_away_without_restarting_the_session() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner refeed",
            Ipv4Addr::new(239, 69, 251, 6),
            5116,
        );
        let sink = TestSink::new(4, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        runner
            .apply(
                &join(&sender.stream),
                Some(vec![None, Some(0), Some(0), None]),
            )
            .unwrap();
        let mut card = Card::new(&sink, 4);
        until_playing(&mut runner, &mut card);
        let both = card.run_blocks(20).to_vec();
        assert!(peak(&Card::channel(&both, 1, 4)) > 0.05);
        assert!(peak(&Card::channel(&both, 2, 4)) > 0.05);
        let before = packets(&runner, 1);

        // Output 3 goes to another subscription, whose stream never comes.
        let other = Action::Join {
            id: 2,
            stream: unsent(interface, "anyway-route runner nobody", 7, 5117),
            second: None,
            wait_for_ptp_ms: 0,
            stream_clock: true,
        };
        runner
            .apply(&other, Some(vec![None, None, Some(0), None]))
            .unwrap();
        runner
            .apply(
                &Action::Refeed { id: 1 },
                Some(vec![None, Some(0), None, None]),
            )
            .unwrap();
        let began = Instant::now();
        loop {
            assert!(began.elapsed() < DEADLINE, "output 3 never went silent");
            let block = Card::channel(card.run_blocks(1), 2, 4);
            if block.iter().all(|s| *s == 0.0) {
                break;
            }
        }
        let began = Instant::now();
        let playing = |runner: &mut Runner| {
            runner
                .reports(net::local_now_ns())
                .iter()
                .any(|(id, r)| *id == 1 && r.playing)
        };
        while !playing(&mut runner) {
            assert!(began.elapsed() < DEADLINE, "the new feed never played");
            card.run();
        }
        let after = card.run_blocks(30).to_vec();
        assert!(
            Card::channel(&after, 2, 4).iter().all(|s| *s == 0.0),
            "output 3 still sounds"
        );
        let last = Card::channel(&after[20 * BLOCK * 4..], 1, 4);
        let level = 20.0 * f64::from(peak(&last)).log10();
        assert!(
            (level - LEVEL_DB).abs() < 1.0,
            "output 2 at {level:.2} dBFS"
        );
        // The same session: its count went on from where it was.
        assert!(packets(&runner, 1) > before, "the session was restarted");
        runner.stop_all();
        sender.stop();
    }

    #[test]
    fn a_refeed_without_a_session_does_nothing() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let refeed = Action::Refeed { id: 1 };
        assert_eq!(runner.apply(&refeed, Some(vec![Some(0), None])), Ok(()));
        assert!(runner.reports(net::local_now_ns()).is_empty());
    }

    #[test]
    fn a_map_partly_beyond_the_device_plays_what_it_has_and_says_so() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner partly",
            Ipv4Addr::new(239, 69, 251, 8),
            5118,
        );
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let said = runner.apply(
            &join(&sender.stream),
            Some(vec![Some(0), None, None, Some(0), Some(0)]),
        );
        assert_eq!(
            said,
            Err("outputs 4 and 5 are not on this device, which has 2".to_string())
        );
        assert_eq!(report(&mut runner).failed, None);
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        let out = card.run_blocks(20).to_vec();
        assert!(peak(&Card::channel(&out[10 * BLOCK * 2..], 0, 2)) > 0.05);
        runner.stop_all();
        sender.stop();
    }

    #[test]
    fn a_map_wholly_beyond_the_device_fails_and_never_plays() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner beyond",
            Ipv4Addr::new(239, 69, 251, 9),
            5119,
        );
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let why = "output 3 is not on this device, which has 2".to_string();
        let said = runner.apply(&join(&sender.stream), Some(vec![None, None, Some(0)]));
        assert_eq!(said, Err(why.clone()));
        let mut card = Card::new(&sink, 2);
        card.run_blocks(50);
        let shown = report(&mut runner);
        assert_eq!(shown.failed, Some(why));
        assert!(!shown.joined && !shown.playing, "{shown:?}");
        assert!(card.out.iter().all(|s| *s == 0.0));
        runner.stop_all();
        sender.stop();
    }

    /// A tone sent twice (SMPTE ST 2022-7), to two groups from one interface, until stopped;
    /// either leg can be made to fail for a number of packets.
    struct TwoLegs {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        /// The stream as each leg carries it.
        streams: [StreamInfo; 2],
        /// Packets to fail on each leg from the next one on.
        fail: Arc<[AtomicU32; 2]>,
    }

    impl TwoLegs {
        fn start(interface: Ipv4Addr, name: &str, groups: [Ipv4Addr; 2], port: u16) -> TwoLegs {
            let (tx, rx) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let stopping = stop.clone();
            let fail = Arc::new([AtomicU32::new(0), AtomicU32::new(0)]);
            let failing = fail.clone();
            let mut config = SendConfig::new(name, 2);
            config.destination = Some(groups[0]);
            config.port = port;
            let mut second = SecondaryLeg::new(interface);
            second.destination = Some(groups[1]);
            config.secondary = Some(second);
            let thread = std::thread::spawn(move || {
                let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
                let mut session =
                    SendSession::open(interface, config, None, model).expect("the sender opens");
                tx.send(session.stream().clone()).unwrap();
                let mut tone = Tone::new(1000.0, LEVEL_DB, RATE, 2);
                while !stopping.load(Ordering::Relaxed) {
                    for (leg, n) in failing.iter().enumerate() {
                        let n = n.swap(0, Ordering::Relaxed);
                        if n > 0 {
                            session.fail_next_sends_on_leg_for_tests(leg, n);
                        }
                    }
                    session.send_next(&mut tone);
                }
            });
            let first = rx.recv().expect("the sender started");
            let second = StreamInfo {
                destination: groups[1],
                ..first.clone()
            };
            TwoLegs {
                stop,
                thread: Some(thread),
                streams: [first, second],
                fail,
            }
        }

        fn fail(&self, leg: usize, packets: u32) {
            self.fail[leg].store(packets, Ordering::Relaxed);
        }
    }

    impl Drop for TwoLegs {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn join_both(first: &StreamInfo, second: &StreamInfo) -> Action {
        Action::Join {
            id: 1,
            stream: first.clone(),
            second: Some(second.clone()),
            wait_for_ptp_ms: 0,
            stream_clock: true,
        }
    }

    /// Renders until subscription 1's report holds `what`; the report.
    fn until_report(
        runner: &mut Runner,
        card: &mut Card,
        what: &str,
        done: impl Fn(&Report) -> bool,
    ) -> Report {
        let began = Instant::now();
        loop {
            let now = report(runner);
            if done(&now) {
                return now;
            }
            assert!(began.elapsed() < DEADLINE, "never {what}: {now:?}");
            card.run();
        }
    }

    fn played(active: [bool; 2]) -> impl Fn(&Report) -> bool {
        let state = |on| {
            if on {
                PathState::Active
            } else {
                PathState::Silent
            }
        };
        let paths = active.map(state);
        move |r| r.second_path == SecondPath::Played { paths }
    }

    /// An address no machine has (TEST-NET-1): an interface that cannot be used.
    const NOWHERE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    #[test]
    fn a_second_path_refused_at_join_is_tried_again_until_it_is_taken() {
        let Some(interface) = interface() else { return };
        let groups = [
            Ipv4Addr::new(239, 69, 251, 45),
            Ipv4Addr::new(239, 69, 251, 46),
        ];
        let sender = TwoLegs::start(interface, "anyway-route runner later path", groups, 5145);
        let [first, second] = sender.streams.clone();
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        // The second network's interface has no address yet.
        runner.set_second_interface(Some(NOWHERE));
        runner.set_second_retry_ms(200, 400);
        runner
            .apply(&join_both(&first, &second), Some(vec![Some(0), None]))
            .unwrap();
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        let refused = report(&mut runner);
        assert!(
            matches!(refused.second_path, SecondPath::NotPlayed(_)),
            "{refused:?}"
        );
        // Tried again and refused again: the wait doubles, to its longest.
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(1_000) {
            card.run();
            report(&mut runner);
        }
        assert_eq!(runner.held[&1].retry_wait_ns, 400_000_000);
        assert!(matches!(
            report(&mut runner).second_path,
            SecondPath::NotPlayed(_)
        ));
        // Its address comes: both paths are taken at the next try, with no new join.
        runner.set_second_interface(None);
        until_report(&mut runner, &mut card, "both paths", played([true, true]));
        assert_eq!(runner.held[&1].session.as_ref().unwrap().leg_count(), 2);
        assert_eq!(runner.held[&1].retry_at_ns, None);
        runner.stop_all();
    }

    #[test]
    fn the_second_path_alone_plays_when_the_first_cannot_be_joined() {
        let Some(interface) = interface() else { return };
        let groups = [
            Ipv4Addr::new(239, 69, 251, 47),
            Ipv4Addr::new(239, 69, 251, 48),
        ];
        let sender = TwoLegs::start(interface, "anyway-route runner second alone", groups, 5147);
        let [first, second] = sender.streams.clone();
        let sink = TestSink::new(2, RATE);
        // The first network's interface cannot be used; the second's can.
        let mut runner = Runner::new(NOWHERE, opener(&sink));
        runner.set_second_interface(Some(interface));
        runner
            .apply(&join_both(&first, &second), Some(vec![Some(0), None]))
            .unwrap();
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        let alone = until_report(
            &mut runner,
            &mut card,
            "the second path bringing it",
            played([false, true]),
        );
        assert_eq!(alone.failed, None);
        let held = &runner.held[&1];
        assert!(held.only_second && held.second_refused.is_some());
        assert!(held.retry_at_ns.is_some(), "both are tried again");
        runner.stop_all();
    }

    #[test]
    fn two_paths_are_played_as_one_and_either_failing_loses_nothing() {
        let Some(interface) = interface() else { return };
        let groups = [
            Ipv4Addr::new(239, 69, 251, 41),
            Ipv4Addr::new(239, 69, 251, 42),
        ];
        let sender = TwoLegs::start(interface, "anyway-route runner two paths", groups, 5141);
        let [first, second] = sender.streams.clone();
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        runner
            .apply(&join_both(&first, &second), Some(vec![Some(0), None]))
            .unwrap();
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        until_report(&mut runner, &mut card, "both paths", played([true, true]));
        let begun = report(&mut runner);
        let packets = |r: &Report| r.packet_age_ms.is_some();
        assert!(packets(&begun));

        // The second path fails for 300 packets (300 ms), then the first does: each time the
        // other brings every packet, so nothing is lost and nothing is heard.
        for leg in [1, 0] {
            sender.fail(leg, 300);
            let mut down = [true, true];
            down[leg] = false;
            until_report(&mut runner, &mut card, "one path down", played(down));
            until_report(
                &mut runner,
                &mut card,
                "both paths again",
                played([true, true]),
            );
        }
        card.run_blocks(10);
        let end = report(&mut runner);
        assert_eq!(end.failed, None);
        // Lost, late, gaps played, resyncs: the stream played whole.
        assert_eq!(end.counters, [0, 0, 0, 0], "{end:?}");
        let held = runner.held.get(&1).unwrap();
        let session = held.session.as_ref().unwrap();
        assert_eq!(session.leg_count(), 2);
        for leg in 0..2 {
            let c = session.leg_counts(leg).unwrap();
            assert!(c.packets > 0 && c.first > 0, "leg {leg}: {c:?}");
        }
        // The output never fell silent once playing: no block of 10 ms without the tone.
        let out = Card::channel(&card.out, 0, 2);
        let from = out.iter().position(|s| s.abs() > 0.05).unwrap() + BLOCK;
        for (n, block) in out[from..].chunks(BLOCK).enumerate() {
            assert!(peak(block) > 0.05, "block {n} after the start is silent");
        }
        runner.stop_all();
    }

    #[test]
    fn a_second_path_that_cannot_be_taken_plays_the_first_alone_and_says_why() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner unlike paths",
            Ipv4Addr::new(239, 69, 251, 43),
            5143,
        );
        // A second path of another channel count cannot be one stream with the first.
        let second = StreamInfo {
            destination: Ipv4Addr::new(239, 69, 251, 44),
            channels: 4,
            ..sender.stream.clone()
        };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        runner
            .apply(
                &join_both(&sender.stream, &second),
                Some(vec![Some(0), None]),
            )
            .unwrap();
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        let now = report(&mut runner);
        match &now.second_path {
            SecondPath::NotPlayed(why) => assert!(why.contains("channels"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(now.failed, None);
        assert_eq!(runner.held[&1].session.as_ref().unwrap().leg_count(), 1);
        // A join with no second path reports none.
        runner
            .apply(&join(&sender.stream), Some(vec![Some(0), None]))
            .unwrap();
        assert_eq!(report(&mut runner).second_path, SecondPath::None);
        runner.stop_all();
        sender.stop();
    }

    #[test]
    fn a_join_for_a_subscription_gone_from_the_patch_leaves_nothing() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let stream = unsent(interface, "anyway-route runner gone", 10, 5120);
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        assert_eq!(runner.apply(&join(&stream), None), Ok(()));
        assert!(runner.reports(net::local_now_ns()).is_empty());
    }

    #[test]
    fn an_abandoned_action_leaves_a_state_the_resolver_can_mend() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let stream = unsent(interface, "anyway-route runner abandoned", 11, 5121);
        // A Join that faulted is a failed join: reported, so rule 11 joins it again.
        runner.abandon(&join(&stream), "a fault".to_string());
        let shown = report(&mut runner);
        assert_eq!(shown.failed.as_deref(), Some("a fault"));
        // A Leave that faulted still leaves.
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        runner.abandon(&Action::Leave { id: 1 }, "a fault".to_string());
        assert!(runner.reports(net::local_now_ns()).is_empty());
        // A Refeed that faulted ends the session as failed.
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        runner.abandon(&Action::Refeed { id: 1 }, "a fault".to_string());
        let shown = report(&mut runner);
        assert_eq!(shown.failed.as_deref(), Some("a fault"));
        assert!(!shown.joined);
    }

    /// A stream that names PTP in a domain no clock on a test network serves.
    fn ptp_named(interface: Ipv4Addr) -> StreamInfo {
        StreamInfo {
            ref_clock: RefClock::Ptp {
                grandmaster: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]),
                domain: 123,
            },
            ..unsent(interface, "anyway-route runner ptp note", 12, 5122)
        }
    }

    #[test]
    fn a_held_join_says_the_outputs_the_device_lacks_when_it_starts() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let wait = Action::Join {
            id: 1,
            stream: ptp_named(interface),
            second: None,
            wait_for_ptp_ms: 300,
            stream_clock: false,
        };
        if let Err(e) = runner.apply(&wait, Some(vec![Some(0), None, Some(0)])) {
            eprintln!("{e}: skipped");
            runner.stop_all();
            return;
        }
        assert!(!report(&mut runner).joined, "not held");
        assert!(runner.take_notes().is_empty(), "said before it started");
        let began = Instant::now();
        while !report(&mut runner).joined {
            assert!(began.elapsed() < DEADLINE, "never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            runner.take_notes(),
            vec![(1, "output 3 is not on this device, which has 2".to_string())]
        );
        assert!(runner.take_notes().is_empty(), "said twice");
        runner.stop_all();
    }

    #[test]
    fn a_feed_on_a_smaller_new_sink_says_the_outputs_it_lacks() {
        let Some(interface) = interface() else { return };
        let first = TestSink::new(4, RATE);
        let second = TestSink::new(2, RATE);
        let calls = Arc::new(AtomicUsize::new(0));
        let opener: SinkOpener = {
            let (first, second, calls) = (first.clone(), second.clone(), calls.clone());
            Box::new(move || match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Ok(Box::new(first.clone()) as Box<dyn Sink>),
                _ => Ok(Box::new(second.clone()) as Box<dyn Sink>),
            })
        };
        let mut runner = Runner::new(interface, opener);
        let stream = unsent(interface, "anyway-route runner smaller", 13, 5123);
        runner
            .apply(&join(&stream), Some(vec![Some(0), None, None, Some(0)]))
            .unwrap();
        assert!(runner.take_notes().is_empty());
        first.fail("unplugged");
        // Replaced in the same check: the feed goes onto the new sink at the next report.
        assert!(!runner.check_device());
        assert_eq!(runner.outputs(), Some(2));
        let shown = report(&mut runner);
        assert!(shown.joined && shown.failed.is_none(), "{shown:?}");
        assert_eq!(
            runner.take_notes(),
            vec![(1, "output 4 is not on this device, which has 2".to_string())]
        );
        runner.stop_all();
    }

    #[test]
    fn a_failed_device_is_dropped_at_once_and_opened_again_when_asked() {
        let Some(interface) = interface() else { return };
        let first = TestSink::new(2, RATE);
        let second = TestSink::new(2, RATE);
        let calls = Arc::new(AtomicUsize::new(0));
        let opener: SinkOpener = {
            let (first, second, calls) = (first.clone(), second.clone(), calls.clone());
            Box::new(move || match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Ok(Box::new(first.clone()) as Box<dyn Sink>),
                _ => Ok(Box::new(second.clone()) as Box<dyn Sink>),
            })
        };
        let mut runner = Runner::new(interface, opener);
        assert_eq!(runner.drop_failed(), None, "healthy");
        first.fail("unplugged");
        assert_eq!(runner.drop_failed().as_deref(), Some("unplugged"));
        assert!(!runner.device_present());
        assert_eq!(runner.drop_failed(), None, "said once");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "not opened again by itself"
        );
        assert!(runner.open_if_missing());
        assert!(runner.device_present());
        assert!(!runner.open_if_missing(), "already open");
    }

    #[test]
    fn stopping_waits_for_the_fades_until_the_feeds_are_retired_and_no_longer() {
        let Some(interface) = interface() else { return };
        let mut sender = Sender::start(
            interface,
            "anyway-route runner fade",
            Ipv4Addr::new(239, 69, 251, 14),
            5124,
        );
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        runner
            .apply(&join(&sender.stream), Some(vec![Some(0), Some(1)]))
            .unwrap();
        let mut card = Card::new(&sink, 2);
        until_playing(&mut runner, &mut card);
        // A card renders on: the fade ends and the feed is retired well within the cap.
        let rendering = Arc::new(AtomicBool::new(true));
        let thread = {
            let (rendering, mut card) = (rendering.clone(), Card::new(&sink, 2));
            std::thread::spawn(move || {
                while rendering.load(Ordering::Relaxed) {
                    card.run();
                }
            })
        };
        let began = Instant::now();
        runner.stop_all();
        let took = began.elapsed();
        rendering.store(false, Ordering::Relaxed);
        thread.join().unwrap();
        assert_eq!(sink.feeds(), 0, "stopped before the feed was retired");
        assert!(took < Duration::from_millis(250), "{took:?}");

        // Nothing renders: it gives up at the cap.
        let quiet = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&quiet));
        runner
            .apply(&join(&sender.stream), Some(vec![Some(0), Some(1)]))
            .unwrap();
        let began = Instant::now();
        while runner.reports(net::local_now_ns()).is_empty() || quiet.feeds() == 0 {
            assert!(began.elapsed() < DEADLINE, "no feed");
            std::thread::sleep(Duration::from_millis(5));
        }
        let began = Instant::now();
        runner.stop_all();
        let took = began.elapsed();
        assert!(
            took >= Duration::from_millis(250) && took < Duration::from_millis(400),
            "{took:?}"
        );
        sender.stop();
    }

    #[test]
    fn the_reach_is_the_resamplers_and_longer_for_a_stream_that_is_halved() {
        // At the device's rate nothing is halved: half the kernel's taps.
        assert_eq!(reach_frames(48_000, Some(48_000)), (TAPS / 2) as u32);
        // 96 kHz to 48 kHz is halved once and 192 kHz twice: each reads further ahead, in
        // stream frames, than the kernel alone does.
        let once = reach_frames(96_000, Some(48_000));
        let twice = reach_frames(192_000, Some(48_000));
        assert!(once >= 2 * (TAPS / 2) as u32, "{once}");
        assert!(twice > once, "{twice} {once}");
        assert_eq!(
            once,
            Playout::new(2, 96_000, 48_000).reach_ahead(),
            "the same as the player's own"
        );
        // No sink, no device rate: the kernel's half.
        assert_eq!(reach_frames(96_000, None), (TAPS / 2) as u32);
    }

    #[test]
    fn the_reach_is_made_once_per_device_rate_and_kept() {
        let mut stream = unsent(Ipv4Addr::LOCALHOST, "anyway-route reach", 17, 5127);
        stream.sample_rate = 96_000;
        let mut held = Held::new(&stream, Vec::new(), None, false);
        assert_eq!(held.reach, None);
        let first = held.reach_frames(Some(48_000));
        let own = Playout::new(2, 96_000, 48_000).reach_ahead();
        assert_eq!(first, own);
        assert_eq!(held.reach, Some((48_000, own)), "kept");
        // Asked again: the kept value, even if the field is made to say another (not made anew).
        held.reach = Some((48_000, 7));
        assert_eq!(held.reach_frames(Some(48_000)), 7);
        // A new device rate is made anew and kept.
        assert_eq!(
            held.reach_frames(Some(96_000)),
            Playout::new(2, 96_000, 96_000).reach_ahead()
        );
        assert_eq!(held.reach.map(|r| r.0), Some(96_000));
    }

    #[test]
    fn each_report_comes_with_the_counts_of_its_session_and_feed() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let stream = unsent(interface, "anyway-route runner counts", 16, 5126);
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        assert!(runner.take_samples().is_empty(), "before any report");
        report(&mut runner);
        let first = runner.take_samples();
        assert_eq!(first.len(), 1);
        let (id, sample) = &first[0];
        assert_eq!(*id, 1);
        assert!(sample.session > 0 && sample.feed > 0, "{sample:?}");
        assert_eq!((sample.packets, sample.lost), (0, 0));
        assert_eq!((sample.rate, sample.packet_frames), (RATE, 48));
        // The resampler's reach: half of anyway-stream's taps (a stream at the device's rate is
        // not halved).
        assert_eq!(sample.reach_frames, (TAPS / 2) as u32);
        assert!(runner.take_samples().is_empty(), "taken twice");
        // Joined again: a new session and feed, which count from zero.
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        report(&mut runner);
        let again = runner.take_samples();
        assert_ne!(again[0].1.session, sample.session);
        assert_ne!(again[0].1.feed, sample.feed);
        runner.stop_all();
    }

    #[test]
    fn the_last_counts_on_the_way_down_add_no_feed() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let busy = Arc::new(AtomicUsize::new(1));
        let opener: SinkOpener = {
            let (sink, busy) = (sink.clone(), busy.clone());
            Box::new(move || {
                Ok(Box::new(BusySink {
                    sink: sink.clone(),
                    busy: busy.clone(),
                }) as Box<dyn Sink>)
            })
        };
        let mut runner = Runner::new(interface, opener);
        let stream = unsent(interface, "anyway-route runner way down", 17, 5127);
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        // The sink was busy: a report would add the feed now; the last counts must not.
        let counted = runner.samples();
        assert_eq!(counted.len(), 1);
        assert_eq!(counted[0].1.feed, 0);
        assert_eq!(sink.feeds(), 0, "a feed was added on the way down");
        report(&mut runner);
        assert_eq!(sink.feeds(), 1);
        runner.stop_all();
    }

    #[test]
    fn the_last_counts_on_the_way_down_start_no_held_join() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let wait = Action::Join {
            id: 1,
            stream: ptp_named(interface),
            second: None,
            wait_for_ptp_ms: 50,
            stream_clock: false,
        };
        if let Err(e) = runner.apply(&wait, Some(vec![Some(0), None])) {
            eprintln!("{e}: skipped");
            runner.stop_all();
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
        // Its wait is over, but only reports start it: these counts are read only.
        let counted = runner.samples();
        assert_eq!(counted.len(), 1);
        assert_eq!(counted[0].1.session, 0, "a session was started");
        assert!(runner.held[&1].session.is_none());
        runner.stop_all();
    }

    #[test]
    fn a_report_says_why_a_session_is_on_the_streams_clock() {
        let Some(interface) = interface() else { return };
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        // Asked for: not for want of a lock.
        let stream = unsent(interface, "anyway-route runner why", 15, 5125);
        runner
            .apply(&join(&stream), Some(vec![Some(0), None]))
            .unwrap();
        let shown = report(&mut runner);
        assert_eq!(shown.ptp, Some(false));
        assert_eq!(shown.stream_clock_why, Some(StreamClockWhy::Other));
        assert!(!shown.ptp_usable);
        runner.stop_all();
    }

    /// The PTP clocks asked for: domain, and whether it may serve.
    pub(crate) type Asked = Arc<std::sync::Mutex<Vec<(u8, Serve)>>>;

    /// A PtpStart that starts nothing: it records what it was asked for and fails, so that no
    /// clock is started at all, on any port.
    pub(crate) fn recording_ptp(asked: Asked) -> PtpStart {
        Box::new(move |_, config| {
            asked.lock().unwrap().push((config.domain, config.serve));
            Err(std::io::Error::other("no clock in this test"))
        })
    }

    /// A PtpStart that starts nothing and keeps the whole config it was asked for.
    fn keeping_ptp(asked: Arc<std::sync::Mutex<Vec<PtpConfig>>>) -> PtpStart {
        Box::new(move |_, config| {
            asked.lock().unwrap().push(config);
            Err(std::io::Error::other("no clock in this test"))
        })
    }

    #[test]
    fn the_clock_that_serves_is_paradisos_clock_of_last_resort_and_nothing_more() {
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(Ipv4Addr::new(192, 0, 2, 20), opener(&sink));
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.set_ptp_start(keeping_ptp(asked.clone()));
        runner.keep_serving(Some(0));
        assert!(runner.ptp_service(0).is_err());
        let config = asked.lock().unwrap()[0];
        // Serve only when no other master is heard, on a wired link: never a preferred
        // master (Serve::Prefer, or the older PtpOptions with grandmaster set).
        assert_eq!(config.serve, Serve::IfAlone);
        assert_eq!(config.domain, 0);
        // No identity of its own (one unique to the run), and no time of its own.
        assert!(config.identity.is_none() && config.own_time.is_none());
        // What Paradiso runs for IfAlone is ClockConfig::last_resort (its docs; the mapping
        // itself is private to the service): priority1 and priority2 255, behind any clock.
        let last = anyway_stream::ordinary_clock::ClockConfig::last_resort(
            0,
            anyway_stream::proto::ptp::PortIdentity {
                clock: ClockIdentity([0; 8]),
                port: 1,
            },
            false,
        );
        assert_eq!((last.priority1, last.priority2), (255, 255));
        assert_eq!(anyway_stream::ordinary_clock::LAST_RESORT_PRIORITY, 255);
    }

    #[test]
    fn with_serving_turned_off_every_domain_follows() {
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(Ipv4Addr::new(192, 0, 2, 20), opener(&sink));
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.set_ptp_start(recording_ptp(asked.clone()));
        runner.set_may_serve(false);
        runner.keep_serving(Some(0));
        assert!(runner.ptp_service(0).is_err());
        assert_eq!(*asked.lock().unwrap(), [(0, Serve::Never)]);
    }

    #[test]
    fn a_ptp_traceable_stream_is_timed_in_the_engines_domain() {
        let interface = Ipv4Addr::new(192, 0, 2, 20);
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(interface, opener(&sink));
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.set_ptp_start(recording_ptp(asked.clone()));
        runner.set_domain(7);
        let traceable = StreamInfo {
            ref_clock: RefClock::PtpTraceable,
            ..unsent(interface, "anyway-route runner traceable", 13, 5123)
        };
        // The join fails here (no clock, and nothing to receive on this address).
        let _ = runner.apply(&join(&traceable), Some(vec![Some(0)]));
        assert_eq!(*asked.lock().unwrap(), [(7, Serve::Never)]);
    }

    #[test]
    fn the_send_domain_may_serve_when_alone_and_every_other_domain_follows() {
        let sink = TestSink::new(2, RATE);
        let mut runner = Runner::new(Ipv4Addr::new(192, 0, 2, 20), opener(&sink));
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.set_ptp_start(recording_ptp(asked.clone()));
        // A receive-only engine: every domain follows.
        assert!(runner.ptp_service(0).is_err());
        runner.keep_serving(Some(0));
        assert!(runner.ptp_service(0).is_err());
        assert!(runner.ptp_service(5).is_err());
        runner.keep_serving(None);
        assert!(runner.ptp_service(0).is_err());
        assert_eq!(
            *asked.lock().unwrap(),
            [
                (0, Serve::Never),
                (0, Serve::IfAlone),
                (5, Serve::Never),
                (0, Serve::Never)
            ]
        );
        assert_eq!(
            runner.ptp_service(7).err().as_deref(),
            Some("PTP in domain 7 could not start: no clock in this test")
        );
    }
}
