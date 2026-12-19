// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway.local`: one engine on the network also answers to that name, so that
//! `http://anyway.local:8080/` reaches some engine's routing page.
//!
//! Who stands: each engine that serves its page on port 8080 announces it by DNS-SD as an
//! `_http._tcp` service (path `/`) with the TXT key `anyway-route`, under its device name.
//! Every engine browses for those, and so knows the same candidates, itself among them.
//!
//! Who claims ([`Election`]): the candidate whose instance name is lowest (ASCII case aside;
//! DNS-SD keeps instance names distinct on a link, so there is one lowest). It claims only after
//! it has been lowest, with the candidates unchanged, for [`HOLD_DOWN_MS`]: so a start, or a
//! browse that has not heard everyone yet, does not claim at once. An engine holding the name
//! keeps it while it is a candidate, even when a lower one comes: the name moves only when its
//! holder goes, so it does not flap.
//!
//! The holder says so: under `anyway.local` it announces an `_http._tcp` service of its own
//! ([`net::HOLDER_INSTANCE`]), with `anyway-route=holder` and `by=<its candidate name>`. While
//! a holder is announced, no other engine claims, whoever is lowest; when it goes, the lowest
//! claims after [`HOLD_DOWN_MS`]. Two holders at once (two parts of a network joined, or two
//! claims at the same moment) are settled twice over: multicast DNS's own rules (the conflict,
//! below), and here: the holder whose candidate name is higher gives the name up.
//!
//! The claim itself is multicast DNS's (anyway-dns's responder): the name is probed before it
//! is answered (RFC 6762 §8.1), simultaneous probes are settled by the tiebreak (§8.2), and it
//! is announced (§8.3). When another host holds it, the probe meets its answer, a conflict
//! (§9): the engine gives the claim up ([`Election::lost`]) and does not try again until the
//! holders announced then have all gone, or a candidate it knew has gone, or [`RETRY_MS`] have
//! passed. A holder that goes says goodbye for
//! the name (§10.1), and its candidate service goes with it, so the next lowest claims after
//! [`HOLD_DOWN_MS`] and its probes; one that stops without a goodbye is found gone when its
//! records expire (120 s, anyway-dns's `HOST_TTL`).

use std::collections::{BTreeMap, BTreeSet};

/// The name claimed.
pub const NAME: &str = "anyway.local";
/// The port a candidate serves its page on.
pub const PORT: u16 = 8080;
/// The TXT key that makes an `_http._tcp` service a candidate.
pub const TXT_KEY: &str = "anyway-route";
/// How long an engine must be the lowest candidate, the candidates unchanged, before it claims.
pub const HOLD_DOWN_MS: u64 = 3_000;
/// After a claim was lost to another holder: how long before the next try when no candidate
/// has gone meanwhile (for a holder that is not a candidate, which no candidate's leaving
/// frees).
pub const RETRY_MS: u64 = 300_000;
/// How long a holder seen is remembered for a lost claim: one whose goodbye came just before the
/// loss (in the same poll, or while the conflict was being settled) is still what it was lost
/// to. More than the about 1 s multicast DNS takes to settle a conflict.
pub const HOLDER_MEMORY_MS: u64 = 5_000;

/// What the engine is to do about the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Start claiming it (probe, then answer).
    Claim,
    /// Stop answering it (goodbye).
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Not claiming.
    Standing,
    /// Claimed: probing, or answering once won.
    Claiming,
}

/// A claim lost: when, the candidates then, and the holders announced then or within
/// [`HOLDER_MEMORY_MS`] before.
#[derive(Debug)]
struct Lost {
    at: u64,
    candidates: BTreeSet<String>,
    holders: BTreeSet<String>,
}

/// The election, as one engine sees it. Pure: no I/O, no clock but the `now` given.
#[derive(Debug)]
pub struct Election {
    state: State,
    /// This engine's candidate name (lower case), when it stands.
    me: Option<String>,
    /// The other candidates (lower case).
    others: BTreeSet<String>,
    /// The other engines that announce they hold the name: their candidate names (lower case).
    holders: BTreeSet<String>,
    /// When each holder was last seen announced (lower case), for [`HOLDER_MEMORY_MS`].
    holders_seen: BTreeMap<String, u64>,
    /// Since when this engine has been the lowest with these candidates.
    lowest_since: Option<u64>,
    /// The last loss, and the candidates then.
    lost: Option<Lost>,
}

impl Default for Election {
    fn default() -> Self {
        Election::new()
    }
}

impl Election {
    pub fn new() -> Election {
        Election {
            state: State::Standing,
            me: None,
            others: BTreeSet::new(),
            holders: BTreeSet::new(),
            holders_seen: BTreeMap::new(),
            lowest_since: None,
            lost: None,
        }
    }

    /// Whether this engine is claiming the name (probing it, or holding it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn claiming(&self) -> bool {
        self.state == State::Claiming
    }

    /// The candidates as they are now: this engine's own name (None while it does not stand),
    /// the others', and the candidate names of the other engines that announce they hold the
    /// name. Then what to do, as [`Election::tick`].
    pub fn candidates<'a, 'b>(
        &mut self,
        now: u64,
        me: Option<&str>,
        others: impl IntoIterator<Item = &'a str>,
        holders: impl IntoIterator<Item = &'b str>,
    ) -> Option<Act> {
        let me = me.map(str::to_ascii_lowercase);
        let lower = |names: &mut dyn Iterator<Item = &str>| -> BTreeSet<String> {
            names
                .map(str::to_ascii_lowercase)
                .filter(|o| Some(o) != me.as_ref())
                .collect()
        };
        let others = lower(&mut others.into_iter());
        let holders = lower(&mut holders.into_iter());
        for h in &holders {
            self.holders_seen.insert(h.clone(), now);
        }
        self.holders_seen
            .retain(|_, seen| now.saturating_sub(*seen) <= HOLDER_MEMORY_MS);
        if me != self.me || others != self.others || holders != self.holders {
            self.me = me;
            self.others = others;
            self.holders = holders;
            self.lowest_since = None;
        }
        self.tick(now)
    }

    /// The candidates counted, this engine among them when it stands.
    pub fn count(&self) -> usize {
        self.others.len() + usize::from(self.me.is_some())
    }

    /// What to do at `now`.
    pub fn tick(&mut self, now: u64) -> Option<Act> {
        let Some(me) = &self.me else {
            self.lowest_since = None;
            return match self.state {
                State::Claiming => {
                    self.state = State::Standing;
                    Some(Act::Release)
                }
                State::Standing => None,
            };
        };
        if self.state == State::Claiming {
            // Another holder, lower: this one gives the name up, as a lost claim.
            if self.holders.iter().any(|h| h < me) {
                self.lost(now);
                return Some(Act::Release);
            }
            return None;
        }
        if !self.holders.is_empty() {
            self.lowest_since = None;
            return None;
        }
        let lowest = self.others.iter().all(|o| me < o);
        if !lowest {
            self.lowest_since = None;
            return None;
        }
        if self.retry_at().is_some_and(|r| now < r) {
            return None;
        }
        let since = *self.lowest_since.get_or_insert(now);
        if now >= since.saturating_add(HOLD_DOWN_MS) {
            self.state = State::Claiming;
            self.lost = None;
            self.lowest_since = None;
            Some(Act::Claim)
        } else {
            None
        }
    }

    /// The claim met another holder of the name (a conflict, RFC 6762 §9): it is given up.
    pub fn lost(&mut self, now: u64) {
        self.state = State::Standing;
        self.lowest_since = None;
        self.lost = Some(Lost {
            at: now,
            candidates: self.others.clone(),
            // Those announced now, and those whose goodbye came just before.
            holders: self
                .holders_seen
                .iter()
                .filter(|(_, seen)| now.saturating_sub(**seen) <= HOLDER_MEMORY_MS)
                .map(|(h, _)| h.clone())
                .chain(self.holders.iter().cloned())
                .collect(),
        });
    }

    /// Until when a lost claim holds this engine back (None: it does not). It is tried again
    /// once what it lost to is gone: every holder announced then (two halves of a network
    /// rejoined; asked only while none is announced), or one of the candidates then (for a
    /// holder that was not announced), or else after [`RETRY_MS`].
    fn retry_at(&self) -> Option<u64> {
        let lost = self.lost.as_ref()?;
        let holders_gone = !lost.holders.is_empty() && self.holders.is_empty();
        let one_gone = lost.candidates.iter().any(|t| !self.others.contains(t));
        (!holders_gone && !one_gone).then(|| lost.at.saturating_add(RETRY_MS))
    }

    /// When to call [`Election::tick`] next, if nothing changes before: None for never.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn next_deadline(&self) -> Option<u64> {
        if self.state == State::Claiming || self.me.is_none() || !self.holders.is_empty() {
            return None;
        }
        let hold = self.lowest_since.map(|s| s.saturating_add(HOLD_DOWN_MS));
        let retry = self.retry_at();
        match (hold, retry) {
            (Some(h), Some(r)) => Some(h.max(r)),
            (h, None) => h,
            (None, r) => r,
        }
    }
}

/// The election on the network: the candidacy announced, the candidates browsed, the claim
/// made and given up, on a thread of its own.
pub mod net {
    use std::collections::BTreeMap;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use anyway_control_discovery::net::anyway_dns::browser::BrowseEvent;
    use anyway_control_discovery::net::anyway_dns::driver::{Mdns, Registration};
    use anyway_control_discovery::net::anyway_dns::responder::{ResponderEvent, ServiceSpec};
    use anyway_control_discovery::net::anyway_dns::sd::ServiceType;
    use anyway_control_discovery::net::anyway_dns::Txt;

    use anyway_route::core::control::MODEL;

    use super::{Act, Election, NAME, TXT_KEY};

    /// How often the thread looks at what changed.
    const POLL: Duration = Duration::from_millis(100);
    /// The instance name of the service the holder announces under `anyway.local`.
    pub const HOLDER_INSTANCE: &str = "Anyway Route";

    fn http() -> ServiceType {
        ServiceType::new("_http._tcp", "local").expect("a valid service type")
    }

    /// What the thread needs.
    pub struct Setup {
        /// The engine's multicast DNS driver: the candidacy is announced and the candidates
        /// browsed on it.
        pub main: Mdns,
        /// Starts a driver whose host name is `anyway.local`, on the engine's interface only.
        pub start_claim: Box<dyn Fn() -> io::Result<Mdns> + Send>,
        /// The engine's device name, the candidacy's instance name (read again each poll).
        pub name: Box<dyn Fn() -> String + Send>,
        /// Says a line in the engine's history.
        pub say: Box<dyn Fn(String) + Send>,
        /// Told whether the name is held by an engine ([`name_held`]), when that changes.
        pub held: Box<dyn Fn(bool) + Send>,
        /// Whether this engine stands; if not, it only watches for a holder.
        pub stand: bool,
        /// The port the page is served on.
        pub port: u16,
    }

    /// The running election. [`Claimer::stop`] gives the name up (goodbye) and ends it.
    pub struct Claimer {
        stop: Arc<AtomicBool>,
        holding: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Claimer {
        /// Whether this engine answers as `anyway.local` now (its claim won).
        #[cfg_attr(not(test), allow(dead_code))]
        pub fn holding(&self) -> bool {
            self.holding.load(Ordering::Acquire)
        }

        /// Stops: the claim's goodbye is sent (anyway-dns's shutdown) and the thread joined.
        pub fn stop(mut self) {
            self.end();
        }

        fn end(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    impl Drop for Claimer {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// The candidacy's instance name for the device name `device`: the engine's DNS-SD name,
    /// clipped as anyway-control-discovery clips it (at most 63 bytes; the model's name when
    /// the device's is empty), so that a candidate is named as the engine it is.
    fn candidacy_name(device: &str) -> String {
        anyway_control_discovery::instance_name(device, MODEL)
    }

    /// How long after a refusal the candidacy is tried again under the same name.
    const REFUSED_RETRY_MS: u64 = 60_000;

    /// A candidacy the responder refused: under which name, and when.
    #[derive(Debug)]
    struct Refused {
        name: String,
        at: u64,
    }

    /// Whether to register the candidacy under `name`: not while it stands under that name
    /// already, and not again under a name the responder refused within [`REFUSED_RETRY_MS`].
    /// Every refusal is tried again: even BadInstance, which also means "already registered",
    /// as an old registration of the name not yet withdrawn may be.
    fn try_stand(standing: Option<&str>, refused: Option<&Refused>, name: &str, now: u64) -> bool {
        standing != Some(name)
            && refused
                .is_none_or(|r| r.name != name || now >= r.at.saturating_add(REFUSED_RETRY_MS))
    }

    /// Whether `anyway.local` is held by an engine: this one (`holding`), or a holder service
    /// found whose `by=` names a candidate found, as DNS names compare (ASCII case ignored; a
    /// holder no candidate stands for is not taken as an engine's).
    fn name_held(holding: bool, found: &BTreeMap<(String, u32), Seen>) -> bool {
        holding
            || found.values().any(|s| match s {
                Seen::Holder(by) => found
                    .values()
                    .any(|c| matches!(c, Seen::Candidate(n) if n.eq_ignore_ascii_case(by))),
                Seen::Candidate(_) => false,
            })
    }

    /// The candidacy: an `_http._tcp` service with `anyway-route=1`.
    fn stand(main: &Mdns, name: &str, port: u16) -> io::Result<Registration> {
        let mut spec = ServiceSpec::new(name, http(), port);
        spec.txt = Txt::new(["path=/", &format!("{TXT_KEY}=1")]).map_err(io::Error::other)?;
        Ok(main.register(spec)?)
    }

    /// What an `_http._tcp` service seen is to the election.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Seen {
        /// A candidate, by its instance name.
        Candidate(String),
        /// A holder, by its candidate name.
        Holder(String),
    }

    /// Reads a service's TXT: `anyway-route=1`, a candidate; `anyway-route=holder` with
    /// `by=<name>`, a holder; anything else, nothing to the election.
    fn seen(instance: &str, txt: &Txt, port: u16, served: u16) -> Option<Seen> {
        if port != served {
            return None;
        }
        match txt.get(TXT_KEY)?? {
            b"1" => Some(Seen::Candidate(instance.to_string())),
            b"holder" => {
                let by = std::str::from_utf8(txt.get("by")??).ok()?;
                (!by.is_empty()).then(|| Seen::Holder(by.to_string()))
            }
            _ => None,
        }
    }

    /// The claim: a driver named `anyway.local`, with one service so that it claims the name
    /// (anyway-dns claims a host name only once a service is registered).
    struct Claim {
        mdns: Mdns,
        service: Registration,
        won: bool,
    }

    impl Claim {
        fn start(setup: &Setup, me: &str) -> io::Result<Claim> {
            let mdns = (setup.start_claim)()?;
            let mut spec = ServiceSpec::new(HOLDER_INSTANCE, http(), setup.port);
            let txt = ["path=/", &format!("{TXT_KEY}=holder"), &format!("by={me}")];
            spec.txt = Txt::new(txt).map_err(io::Error::other)?;
            let service = match mdns.register(spec) {
                Ok(s) => s,
                Err(e) => {
                    mdns.shutdown();
                    return Err(e.into());
                }
            };
            Ok(Claim {
                mdns,
                service,
                won: false,
            })
        }

        fn give_up(self) {
            drop(self.service);
            self.mdns.shutdown();
        }
    }

    /// Starts the election's thread.
    pub fn start(setup: Setup) -> Claimer {
        let stop = Arc::new(AtomicBool::new(false));
        let holding = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, holding) = (stop.clone(), holding.clone());
            std::thread::Builder::new()
                .name("anyway.local".into())
                .spawn(move || run(setup, &stop, &holding))
                .ok()
        };
        Claimer {
            stop,
            holding,
            thread,
        }
    }

    fn run(setup: Setup, stop: &AtomicBool, holding: &AtomicBool) {
        let say = &setup.say;
        let browse = match setup.main.browse(vec![http()]) {
            Ok(b) => b,
            Err(e) => {
                say(format!(
                    "{NAME}: not claimed: cannot browse for the engines: {e}"
                ));
                return;
            }
        };
        let started = Instant::now();
        let now = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut election = Election::new();
        // Each candidate and holder seen, by its instance name and the interface it was seen on.
        let mut found: BTreeMap<(String, u32), Seen> = BTreeMap::new();
        let mut candidacy: Option<(String, Registration)> = None;
        let mut claim: Option<Claim> = None;
        let mut lost_said = false;
        let mut refused: Option<Refused> = None;
        let mut told: Option<bool> = None;
        while !stop.load(Ordering::Acquire) {
            while let Some(event) = browse.next_event() {
                match event {
                    BrowseEvent::Found(info) | BrowseEvent::Updated(info) => {
                        let key = (info.instance.clone(), info.interface.0);
                        match seen(&info.instance, &info.txt, info.port, setup.port) {
                            Some(s) => {
                                found.insert(key, s);
                            }
                            None => {
                                found.remove(&key);
                            }
                        }
                    }
                    BrowseEvent::Lost {
                        instance,
                        interface,
                        ..
                    } => {
                        found.remove(&(instance, interface.0));
                    }
                    _ => {}
                }
            }
            let name = candidacy_name(&(setup.name)());
            let standing = candidacy.as_ref().map(|(n, _)| n.as_str());
            if setup.stand && try_stand(standing, refused.as_ref(), &name, now()) {
                candidacy = None;
                match stand(&setup.main, &name, setup.port) {
                    Ok(r) => {
                        candidacy = Some((name, r));
                        refused = None;
                    }
                    Err(e) => {
                        // Said once for a name, however often a passing error is met again.
                        if refused.as_ref().is_none_or(|r| r.name != name) {
                            say(format!("{NAME}: not standing as \"{name}\": {e}"));
                        }
                        refused = Some(Refused { name, at: now() });
                    }
                }
            }
            let me = candidacy
                .as_ref()
                .filter(|(_, r)| r.is_live())
                .map(|(_, r)| r.instance());
            let others = found.values().filter_map(|s| match s {
                Seen::Candidate(n) => Some(n.as_str()),
                Seen::Holder(_) => None,
            });
            let holders = found.values().filter_map(|s| match s {
                Seen::Holder(n) => Some(n.as_str()),
                Seen::Candidate(_) => None,
            });
            let act = election.candidates(now(), me.as_deref(), others, holders);
            match act {
                Some(Act::Claim) => match Claim::start(&setup, me.as_deref().unwrap_or_default()) {
                    Ok(c) => claim = Some(c),
                    Err(e) => {
                        say(format!("{NAME}: cannot claim it: {e}"));
                        election.lost(now());
                    }
                },
                Some(Act::Release) => {
                    if let Some(c) = claim.take() {
                        if c.won {
                            say(format!(
                                "no longer answers as {NAME} (another engine holds it too, and is chosen; or this one stopped standing)"
                            ));
                        }
                        c.give_up();
                    }
                    holding.store(false, Ordering::Release);
                }
                None => {}
            }
            let mut lost = false;
            if let Some(c) = claim.as_mut() {
                while let Some(event) = c.service.next_event() {
                    if let ResponderEvent::HostRenamed { .. } = event {
                        lost = true;
                    }
                }
                if !lost && !c.won && c.service.is_live() {
                    c.won = true;
                    lost_said = false;
                    holding.store(true, Ordering::Release);
                    let n = election.count();
                    say(format!(
                        "answers as {NAME} too: http://{NAME}:{}/ (chosen among {n} {} serving the page on that port)",
                        setup.port,
                        if n == 1 { "engine" } else { "engines" }
                    ));
                }
            }
            if lost {
                if let Some(c) = claim.take() {
                    c.give_up();
                }
                holding.store(false, Ordering::Release);
                election.lost(now());
                if !lost_said {
                    lost_said = true;
                    say(format!(
                        "{NAME} is answered by another host (RFC 6762 §9): not claimed; tried again when an engine goes"
                    ));
                }
            }
            let held = name_held(holding.load(Ordering::Acquire), &found);
            if told != Some(held) {
                told = Some(held);
                (setup.held)(held);
            }
            std::thread::sleep(POLL);
        }
        if let Some(c) = claim.take() {
            c.give_up();
        }
        holding.store(false, Ordering::Release);
        drop(candidacy);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn txt(strings: &[&str]) -> Txt {
            Txt::new(strings.iter().copied()).unwrap()
        }

        #[test]
        fn the_candidacy_is_named_as_dns_sd_names_the_engine() {
            let long = "a".repeat(64);
            let name = candidacy_name(&long);
            assert!(!name.is_empty() && name.len() <= 63, "{name}");
            assert_eq!(name, anyway_control_discovery::instance_name(&long, MODEL));
            assert_eq!(candidacy_name("  "), MODEL, "an empty name: the model's");
            assert_eq!(candidacy_name("Desk"), "Desk");
        }

        #[test]
        fn a_refused_candidacy_is_tried_again_after_a_while_whatever_the_error() {
            let r = Refused {
                name: "Desk".into(),
                at: 1_000,
            };
            assert!(try_stand(None, None, "Desk", 0));
            assert!(
                !try_stand(Some("Desk"), None, "Desk", 0),
                "standing already"
            );
            assert!(try_stand(Some("Desk"), None, "Stage", 0), "renamed");
            // A passing error (the driver stopping, too many services), or BadInstance (which
            // also means an old registration of the name not yet withdrawn): again after a
            // while, and at once under another name.
            assert!(!try_stand(
                None,
                Some(&r),
                "Desk",
                1_000 + REFUSED_RETRY_MS - 1
            ));
            assert!(try_stand(None, Some(&r), "Desk", 1_000 + REFUSED_RETRY_MS));
            assert!(try_stand(None, Some(&r), "Stage", 1_001), "renamed");
        }

        #[test]
        fn the_name_is_held_by_this_engine_or_by_a_holder_found_as_a_candidate() {
            let found = |seen: &[Seen]| -> BTreeMap<(String, u32), Seen> {
                seen.iter()
                    .enumerate()
                    .map(|(i, s)| ((format!("{i}"), 1), s.clone()))
                    .collect()
            };
            assert!(name_held(true, &found(&[])));
            assert!(!name_held(false, &found(&[])));
            let desk = [Seen::Candidate("Desk".into()), Seen::Holder("desk".into())];
            assert!(name_held(false, &found(&desk)));
            // A holder no candidate stands for: not an engine found.
            let ghost = [Seen::Candidate("Desk".into()), Seen::Holder("Ghost".into())];
            assert!(!name_held(false, &found(&ghost)));
        }

        #[test]
        fn a_service_is_a_candidate_a_holder_or_nothing_by_its_txt_and_port() {
            let candidate = txt(&["path=/", "anyway-route=1"]);
            assert_eq!(
                seen("Desk", &candidate, 8080, 8080),
                Some(Seen::Candidate("Desk".into()))
            );
            assert_eq!(seen("Desk", &candidate, 9000, 8080), None, "another port");
            let holder = txt(&["path=/", "anyway-route=holder", "by=Desk"]);
            assert_eq!(
                seen(HOLDER_INSTANCE, &holder, 8080, 8080),
                Some(Seen::Holder("Desk".into()))
            );
            for other in [
                txt(&["path=/"]),
                txt(&["anyway-route"]),
                txt(&["anyway-route=2"]),
                txt(&["anyway-route=holder"]),
                txt(&["anyway-route=holder", "by="]),
            ] {
                assert_eq!(seen("x", &other, 8080, 8080), None, "{other:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lowest_candidate_claims_after_the_hold_down_and_no_other_does() {
        let mut low = Election::new();
        let mut high = Election::new();
        assert_eq!(low.candidates(0, Some("Desk"), ["stage"], []), None);
        assert_eq!(high.candidates(0, Some("Stage"), ["desk"], []), None);
        assert_eq!(low.tick(HOLD_DOWN_MS - 1), None);
        assert_eq!(low.next_deadline(), Some(HOLD_DOWN_MS));
        assert_eq!(low.tick(HOLD_DOWN_MS), Some(Act::Claim));
        assert!(low.claiming());
        for t in [HOLD_DOWN_MS, 10 * HOLD_DOWN_MS, RETRY_MS * 2] {
            assert_eq!(high.tick(t), None, "never the higher one");
        }
        assert!(!high.claiming());
    }

    #[test]
    fn names_compare_without_regard_to_ascii_case() {
        let mut e = Election::new();
        e.candidates(0, Some("b"), ["A"], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), None, "A is lower than b");
        let mut e = Election::new();
        e.candidates(0, Some("a"), ["B"], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn a_change_of_candidates_starts_the_hold_down_again() {
        let mut e = Election::new();
        e.candidates(0, Some("desk"), ["stage"], []);
        e.tick(2_000);
        // Another, higher, found: still lowest, but counted again from now.
        assert_eq!(
            e.candidates(2_500, Some("desk"), ["stage", "studio"], []),
            None
        );
        assert_eq!(e.tick(2_500 + HOLD_DOWN_MS - 1), None);
        assert_eq!(e.tick(2_500 + HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn an_engine_alone_claims() {
        let mut e = Election::new();
        assert_eq!(e.candidates(0, Some("desk"), [], []), None);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn an_engine_that_does_not_stand_never_claims_and_a_holder_that_stops_standing_releases() {
        let mut e = Election::new();
        assert_eq!(e.candidates(0, None, ["stage"], []), None);
        assert_eq!(e.tick(RETRY_MS * 2), None);
        e.candidates(0, Some("desk"), [], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
        assert_eq!(e.candidates(5_000, None, [], []), Some(Act::Release));
        assert!(!e.claiming());
        assert_eq!(e.tick(6_000), None, "released once");
    }

    #[test]
    fn a_holder_keeps_the_name_when_a_lower_candidate_comes() {
        let mut e = Election::new();
        e.candidates(0, Some("stage"), [], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
        assert_eq!(e.candidates(10_000, Some("stage"), ["desk"], []), None);
        assert!(e.claiming(), "no flap");
        assert_eq!(e.tick(RETRY_MS * 2), None);
    }

    #[test]
    fn a_lost_claim_is_tried_again_only_when_a_candidate_goes_or_after_the_retry() {
        // "desk" came after "stage" took the name: desk is lowest, claims, and loses.
        let mut desk = Election::new();
        desk.candidates(0, Some("desk"), ["stage"], []);
        assert_eq!(desk.tick(HOLD_DOWN_MS), Some(Act::Claim));
        desk.lost(4_000);
        assert!(!desk.claiming());
        for t in [4_000 + HOLD_DOWN_MS, 60_000, 4_000 + RETRY_MS - 1] {
            assert_eq!(desk.tick(t), None, "at {t}");
        }
        // A new candidate is no reason to try again.
        assert_eq!(
            desk.candidates(70_000, Some("desk"), ["stage", "studio"], []),
            None
        );
        assert_eq!(desk.tick(70_000 + HOLD_DOWN_MS), None);
        // The holder goes: claimed after the hold-down.
        assert_eq!(desk.candidates(80_000, Some("desk"), ["studio"], []), None);
        assert_eq!(desk.tick(80_000 + HOLD_DOWN_MS - 1), None);
        assert_eq!(desk.tick(80_000 + HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn a_lost_claim_with_no_candidate_gone_is_tried_again_after_the_retry() {
        let mut e = Election::new();
        e.candidates(0, Some("desk"), ["stage"], []);
        e.tick(HOLD_DOWN_MS);
        e.lost(4_000);
        assert_eq!(e.next_deadline(), Some(4_000 + RETRY_MS));
        assert_eq!(e.tick(4_000 + RETRY_MS - 1), None);
        assert_eq!(e.tick(4_000 + RETRY_MS), None, "the hold-down starts now");
        assert_eq!(e.tick(4_000 + RETRY_MS + HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn its_own_name_among_the_others_is_not_counted_twice() {
        let mut e = Election::new();
        e.candidates(0, Some("Desk"), ["desk", "stage"], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn no_one_claims_while_a_holder_is_announced_and_the_lowest_does_once_it_goes() {
        // "stage" holds (it was first); "desk", lower, came after.
        let mut desk = Election::new();
        assert_eq!(desk.candidates(0, Some("desk"), ["stage"], ["stage"]), None);
        for t in (0..2 * RETRY_MS).step_by(1_000) {
            assert_eq!(desk.tick(t), None, "at {t}");
        }
        assert_eq!(desk.next_deadline(), None);
        // The holder gives the name up (its goodbye), still a candidate.
        let at = 2 * RETRY_MS;
        assert_eq!(desk.candidates(at, Some("desk"), ["stage"], []), None);
        assert_eq!(desk.tick(at + HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn of_two_holders_the_higher_gives_the_name_up() {
        let (mut desk, mut stage) = (Election::new(), Election::new());
        desk.candidates(0, Some("desk"), [], []);
        stage.candidates(0, Some("stage"), [], []);
        assert_eq!(desk.tick(HOLD_DOWN_MS), Some(Act::Claim));
        assert_eq!(stage.tick(HOLD_DOWN_MS), Some(Act::Claim));
        // Each now hears the other (two parts of a network joined).
        let t = 10_000;
        assert_eq!(desk.candidates(t, Some("desk"), ["stage"], ["stage"]), None);
        assert_eq!(
            stage.candidates(t, Some("stage"), ["desk"], ["desk"]),
            Some(Act::Release)
        );
        assert!(desk.claiming() && !stage.claiming());
        assert_eq!(
            stage.tick(t + RETRY_MS * 2),
            None,
            "the holder is announced"
        );
    }

    #[test]
    fn its_own_holder_service_is_not_another_holder() {
        let mut e = Election::new();
        e.candidates(0, Some("desk"), [], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
        assert_eq!(e.candidates(5_000, Some("desk"), [], ["Desk"]), None);
        assert!(e.claiming());
        assert_eq!(e.count(), 1);
    }

    #[test]
    fn two_halves_rejoining_leave_the_name_with_the_lowest_within_the_hold_down() {
        // Each half elected a holder: "lo" (lower) and "up".
        let (mut l, mut h) = (Election::new(), Election::new());
        l.candidates(0, Some("lo"), [], []);
        h.candidates(0, Some("up"), [], []);
        assert_eq!(l.tick(HOLD_DOWN_MS), Some(Act::Claim));
        assert_eq!(h.tick(HOLD_DOWN_MS), Some(Act::Claim));
        // They rejoin. h hears l's holder service and gives the name up (the rule here); l's
        // probe meanwhile loses on the records' data (multicast DNS's rule), h still holding.
        let t = 60_000;
        assert_eq!(
            h.candidates(t, Some("up"), ["lo"], ["lo"]),
            Some(Act::Release)
        );
        l.candidates(t, Some("lo"), ["up"], ["up"]);
        l.lost(t);
        // h's holder service goes (its goodbye): l is lowest, and the holder it lost to has
        // gone, so it claims after the hold-down, not after RETRY_MS.
        let gone = t + 500;
        assert_eq!(l.candidates(gone, Some("lo"), ["up"], []), None);
        assert_eq!(h.candidates(gone, Some("up"), ["lo"], []), None);
        assert_eq!(l.next_deadline(), Some(gone + HOLD_DOWN_MS));
        assert_eq!(l.tick(gone + HOLD_DOWN_MS - 1), None);
        assert_eq!(l.tick(gone + HOLD_DOWN_MS), Some(Act::Claim));
        assert_eq!(h.tick(gone + 10 * HOLD_DOWN_MS), None, "h is not lowest");
    }

    #[test]
    fn a_holders_goodbye_just_before_the_loss_still_counts_as_the_holder_lost_to() {
        // As above, but l applies h's goodbye before its own loss (one poll drains both).
        let mut l = Election::new();
        l.candidates(0, Some("lo"), [], []);
        assert_eq!(l.tick(HOLD_DOWN_MS), Some(Act::Claim));
        let t = 60_000;
        l.candidates(t, Some("lo"), ["up"], ["up"]);
        l.candidates(t + 100, Some("lo"), ["up"], []);
        l.lost(t + 150);
        // "up" was seen as a holder 50 ms before: it is what the claim was lost to, and it has
        // gone, so l claims after the hold-down.
        assert_eq!(l.tick(t + 200), None);
        assert_eq!(l.next_deadline(), Some(t + 200 + HOLD_DOWN_MS));
        assert_eq!(l.tick(t + 200 + HOLD_DOWN_MS), Some(Act::Claim));
    }

    #[test]
    fn a_holder_seen_longer_ago_than_holder_memory_is_not_what_the_claim_was_lost_to() {
        let mut l = Election::new();
        l.candidates(0, Some("lo"), [], []);
        assert_eq!(l.tick(HOLD_DOWN_MS), Some(Act::Claim));
        let t = 60_000;
        l.candidates(t, Some("lo"), ["up"], ["up"]);
        l.candidates(t + 100, Some("lo"), ["up"], []);
        let late = t + HOLDER_MEMORY_MS + 1;
        l.lost(late);
        assert_eq!(
            l.tick(late + 10 * HOLD_DOWN_MS),
            None,
            "waits for the retry"
        );
        assert_eq!(l.next_deadline(), Some(late + RETRY_MS));
    }

    #[test]
    fn a_claim_lost_to_an_unseen_holder_still_waits_for_a_candidate_to_go_or_the_retry() {
        let mut e = Election::new();
        e.candidates(0, Some("desk"), ["stage"], []);
        assert_eq!(e.tick(HOLD_DOWN_MS), Some(Act::Claim));
        e.lost(4_000);
        // No holder was seen when it was lost: none going is no sign.
        assert_eq!(e.candidates(5_000, Some("desk"), ["stage"], []), None);
        assert_eq!(e.tick(5_000 + HOLD_DOWN_MS), None);
    }

    #[test]
    fn a_handover_on_stop_takes_the_hold_down_and_no_more() {
        // Three engines; "a" holds. "a" stops: its service goes. "b" is now lowest and claims
        // HOLD_DOWN_MS later; "c" never does.
        let (mut b, mut c) = (Election::new(), Election::new());
        b.candidates(0, Some("b"), ["a", "c"], ["a"]);
        c.candidates(0, Some("c"), ["a", "b"], ["a"]);
        for t in (0..60_000).step_by(100) {
            assert_eq!((b.tick(t), c.tick(t)), (None, None));
        }
        let gone = 60_000;
        assert_eq!(b.candidates(gone, Some("b"), ["c"], []), None);
        assert_eq!(c.candidates(gone, Some("c"), ["b"], []), None);
        let mut claimed = None;
        for t in (gone..gone + 10_000).step_by(100) {
            if b.tick(t) == Some(Act::Claim) {
                claimed.get_or_insert(t);
            }
            assert_eq!(c.tick(t), None);
        }
        assert_eq!(claimed, Some(gone + HOLD_DOWN_MS));
    }
}

/// The election on multicast DNS, on loopback (anyway-dns's test network: a group and port of
/// the test's own, nothing sent off the machine). Two engines on one address announce the same
/// A record for `anyway.local`, which is no conflict (RFC 6762 §9): the conflict itself is
/// checked on a real network (two addresses), not here.
#[cfg(test)]
mod net_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use anyway_dns::browser::BrowseEvent;
    use anyway_dns::driver::{Mdns, MdnsConfig, TestNetwork};
    use anyway_dns::sd::ServiceType;
    use anyway_dns::Name;

    use super::net::{start, Claimer, Setup, HOLDER_INSTANCE};
    use super::*;

    fn network() -> TestNetwork {
        // A port of this test's own: the process id keeps two runs apart.
        let port = 40_000 + (std::process::id() % 20_000) as u16;
        TestNetwork {
            group: "239.255.70.71".parse().unwrap(),
            port,
        }
    }

    fn driver(host: &str) -> Mdns {
        let mut config = MdnsConfig::default();
        config.host = Some(Name::new(host).unwrap());
        Mdns::start_for_test(config, network()).expect("multicast DNS on loopback")
    }

    /// An engine named `name`, standing or only watching; `held` follows what it is told.
    fn engine(
        name: String,
        lines: &Arc<Mutex<Vec<String>>>,
        stand: bool,
        held: &Arc<AtomicBool>,
    ) -> Claimer {
        let lines = lines.clone();
        let held = held.clone();
        let short: String = name.chars().take(8).collect();
        start(Setup {
            start_claim: Box::new(|| {
                let mut config = MdnsConfig::default();
                config.host = Some(Name::new(NAME).unwrap());
                Mdns::start_for_test(config, network())
            }),
            main: driver(&format!("{short}-main.local")),
            name: Box::new(move || name.clone()),
            say: Box::new(move |l| lines.lock().unwrap().push(format!("{short}: {l}"))),
            held: Box::new(move |h| held.store(h, Ordering::Release)),
            stand,
            port: PORT,
        })
    }

    fn until(limit: Duration, mut done: impl FnMut() -> bool) -> Option<Duration> {
        let t = Instant::now();
        while t.elapsed() < limit {
            if done() {
                return Some(t.elapsed());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    #[test]
    fn one_engine_answers_as_anyway_local_and_the_next_takes_over_when_it_stops() {
        if anyway_route::discover::loopback().is_none() {
            return;
        }
        let lines = Arc::new(Mutex::new(Vec::new()));
        let flag = || Arc::new(AtomicBool::new(false));
        let (a_held, b_held, w_held) = (flag(), flag(), flag());
        let a = engine("engine-a".into(), &lines, true, &a_held);
        // A name longer than DNS-SD's 63 bytes stands under its clipped form.
        let b = engine(format!("engine-b{}", "x".repeat(60)), &lines, true, &b_held);
        // An engine that serves the page on another port only watches.
        let w = engine("engine-0".into(), &lines, false, &w_held);
        let won = until(Duration::from_secs(15), || a.holding());
        assert!(
            won.is_some(),
            "the lowest claims: {:?}",
            lines.lock().unwrap()
        );
        // The other stands by; the watcher (lowest by name, but not standing) never claims.
        std::thread::sleep(Duration::from_millis(2 * HOLD_DOWN_MS));
        assert!(a.holding() && !b.holding(), "{:?}", lines.lock().unwrap());
        assert!(!w.holding());
        // Each is told the name is held: a by its own claim, b and the watcher by a's holder.
        let told = until(Duration::from_secs(5), || {
            a_held.load(Ordering::Acquire)
                && b_held.load(Ordering::Acquire)
                && w_held.load(Ordering::Acquire)
        });
        assert!(told.is_some(), "{:?}", lines.lock().unwrap());

        // A third party sees one holder's service, on anyway.local.
        let observer = driver("observer.local");
        let browse = observer
            .browse(vec![ServiceType::new("_http._tcp", "local").unwrap()])
            .unwrap();
        let mut hosts = Vec::new();
        until(Duration::from_secs(5), || {
            while let Some(e) = browse.next_event() {
                if let BrowseEvent::Found(info) = e {
                    if info.instance == HOLDER_INSTANCE {
                        hosts.push(info.host.to_string());
                    }
                }
            }
            !hosts.is_empty()
        });
        assert_eq!(hosts.len(), 1, "{hosts:?}");
        assert!(
            hosts[0].trim_end_matches('.').eq_ignore_ascii_case(NAME),
            "{hosts:?}"
        );

        // The holder stops (goodbye): the other claims after the hold-down and its probes.
        a.stop();
        let over = until(Duration::from_secs(15), || b.holding());
        let over = over.unwrap_or_else(|| panic!("handed over: {:?}", lines.lock().unwrap()));
        assert!(
            over < Duration::from_millis(HOLD_DOWN_MS + 3_000),
            "{over:?}"
        );
        let said = lines.lock().unwrap().clone();
        assert!(
            said.iter()
                .any(|l| l.starts_with("engine-b: answers as anyway.local too")),
            "{said:?}"
        );
        assert!(!said.iter().any(|l| l.contains("not standing")), "{said:?}");
        // No engine holds it: the watcher is told so.
        b.stop();
        let gone = until(Duration::from_secs(10), || !w_held.load(Ordering::Acquire));
        assert!(gone.is_some(), "{:?}", lines.lock().unwrap());
        w.stop();
        observer.shutdown();
    }
}
