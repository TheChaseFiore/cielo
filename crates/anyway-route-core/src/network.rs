// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the engine knows of the network beyond its patch, for a controller that draws the whole
//! network from one engine (the routing page): the streams it sees announced, and the other AES70
//! devices it finds by DNS-SD. See
//! docs/aes70.md, "What the engine sees on the network".

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};

use crate::patch::SendStream;

/// At most this many devices found are kept (anyway-control-discovery's `TableLimits::default`).
pub const MAX_ENGINES: usize = 256;

/// One AES70 device found by DNS-SD: where a controller reaches it. DNS-SD does not say which is
/// an Anyway Route engine; a controller tells them by the device manager's model.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct FoundEngine {
    /// Its DNS-SD instance name (its device name; numbered after a conflict).
    pub name: String,
    /// `ws://a.b.c.d:port/path`, from its `_ocaws._tcp` service; empty when it offers none.
    pub ws_url: String,
    /// `a.b.c.d:port`, from its `_oca._tcp` service; empty when it offers none.
    pub address: String,
}

/// At most this many streams are listed.
pub const MAX_STREAMS_SEEN: usize = 256;
/// At most this many announcements are held (the send machine's bound, `MAX_ANNOUNCED`); a new
/// one past it is not held until one held goes.
pub const MAX_ANNOUNCEMENTS_SEEN: usize = crate::send_state::MAX_ANNOUNCED;

/// One stream the engine sees announced, as discovery reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeenStream {
    /// Its session name (SDP `s=`).
    pub name: String,
    /// The address in its description's origin (SDP `o=`).
    pub origin: Ipv4Addr,
    /// The session id in that origin.
    pub session_id: u64,
    /// The address the announcement was heard from.
    pub host: IpAddr,
    /// Where its audio goes.
    pub destination: Ipv4Addr,
    pub port: u16,
    pub channels: u16,
    /// Its encoding as SDP names it (`L24`).
    pub encoding: &'static str,
    /// In hertz.
    pub sample_rate: u32,
    /// The audio in one packet, in microseconds.
    pub packet_time_us: u32,
}

impl SeenStream {
    /// Whether it is one of `sends`: its session id is a send's, at that send's group and port
    /// (the rule by which the send machine tells its own announcement from another origin's).
    pub fn is_one_of(&self, sends: &[SendStream]) -> bool {
        sends.iter().any(|s| {
            s.session_id == self.session_id && s.group == self.destination && s.port == self.port
        })
    }
}

/// The streams seen, by announcement (discovery's key).
#[derive(Clone, Debug, Default)]
pub struct StreamsSeen {
    by_key: BTreeMap<String, Vec<SeenStream>>,
}

impl StreamsSeen {
    /// The streams of the announcement under `key` replace those held under it; a stream of a
    /// name already among them (the same stream's second path, `a=group:DUP`) is not kept.
    /// Returns whether anything changed.
    pub fn announced(&mut self, key: &str, streams: Vec<SeenStream>) -> bool {
        let mut kept: Vec<SeenStream> = Vec::new();
        for s in streams {
            if !kept.iter().any(|k| k.name == s.name) {
                kept.push(s);
            }
        }
        if self.by_key.get(key) == Some(&kept) {
            return false;
        }
        if !self.by_key.contains_key(key) && self.by_key.len() >= MAX_ANNOUNCEMENTS_SEEN {
            return false;
        }
        self.by_key.insert(key.to_string(), kept);
        true
    }

    /// The announcement under `key` went. Returns whether it was held.
    pub fn withdrawn(&mut self, key: &str) -> bool {
        self.by_key.remove(key).is_some()
    }

    /// Every stream held, in the order of name, then host, then destination, at most
    /// `MAX_STREAMS_SEEN`.
    pub fn list(&self) -> Vec<&SeenStream> {
        let mut all: Vec<&SeenStream> = self.by_key.values().flatten().collect();
        all.sort_by(|a, b| {
            (&a.name, a.host, a.destination, a.port, a.session_id).cmp(&(
                &b.name,
                b.host,
                b.destination,
                b.port,
                b.session_id,
            ))
        });
        all.truncate(MAX_STREAMS_SEEN);
        all
    }
}

/// What the engine's PTP clock is doing (the Clock state's Role).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClockRole {
    /// No PTP clock runs in the domain.
    #[default]
    None,
    /// This engine is the grandmaster.
    Leading,
    /// Another clock leads.
    Following,
    /// A clock runs but neither leads nor follows: free-running.
    Alone,
}

/// A clock's quality as an Announce carries it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockQuality {
    pub priority1: u8,
    pub class: u8,
    pub accuracy: u8,
    pub variance: u16,
}

/// The dataset a clock announces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dataset {
    pub quality: ClockQuality,
    pub priority2: u8,
}

/// How arrivals are timestamped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timestamping {
    Software,
    Hardware,
}

/// The engine's PTP clock in its domain, as the extension's Clock shows it; None is unknown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClockState {
    pub domain: u8,
    pub role: ClockRole,
    pub locked: bool,
    /// The leader's clock identity, as `00-1D-C1-FF-FE-12-34-56`.
    pub leader: Option<String>,
    pub leader_quality: Option<ClockQuality>,
    pub own_identity: Option<String>,
    pub own_dataset: Option<Dataset>,
    pub offset_ns: Option<i64>,
    pub jitter_ns: Option<i64>,
    /// The mean path delay to the leader, as measured now, while following.
    pub path_delay_ns: Option<i64>,
    /// offsetScaledLogVariance, measured.
    pub steadiness: Option<u16>,
    pub timestamping: Option<Timestamping>,
}

impl ClockState {
    /// No clock in `domain`.
    pub fn none(domain: u8) -> ClockState {
        ClockState {
            domain,
            ..ClockState::default()
        }
    }

    /// Whether `other` differs in more than the values of the offset, the jitter and the path
    /// delay (whether each is known still counts): what a controller is told of.
    pub fn changed_from(&self, other: &ClockState) -> bool {
        let shape = |c: &ClockState| ClockState {
            offset_ns: c.offset_ns.map(|_| 0),
            jitter_ns: c.jitter_ns.map(|_| 0),
            path_delay_ns: c.path_delay_ns.map(|_| 0),
            ..c.clone()
        };
        shape(self) != shape(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_is_told_of_when_more_than_its_measured_values_change() {
        let a = ClockState {
            role: ClockRole::Following,
            locked: true,
            leader: Some("00-1D-C1-FF-FE-12-34-56".into()),
            jitter_ns: Some(800),
            ..ClockState::none(0)
        };
        let moved = ClockState {
            jitter_ns: Some(1_200),
            ..a.clone()
        };
        assert!(!a.changed_from(&moved), "a new jitter is not a change");
        let unlocked = ClockState {
            locked: false,
            jitter_ns: None,
            ..a.clone()
        };
        assert!(a.changed_from(&unlocked));
        let new_leader = ClockState {
            leader: Some("00-1D-C1-FF-FE-00-00-01".into()),
            ..a.clone()
        };
        assert!(a.changed_from(&new_leader));
        assert!(ClockState::none(0).changed_from(&ClockState::none(1)));
    }

    fn stream(name: &str, host: [u8; 4], group: [u8; 4], session: u64) -> SeenStream {
        SeenStream {
            name: name.into(),
            origin: Ipv4Addr::from(host),
            session_id: session,
            host: IpAddr::V4(Ipv4Addr::from(host)),
            destination: Ipv4Addr::from(group),
            port: 5004,
            channels: 2,
            encoding: "L24",
            sample_rate: 48_000,
            packet_time_us: 1_000,
        }
    }

    fn names(seen: &StreamsSeen) -> Vec<String> {
        seen.list().iter().map(|s| s.name.clone()).collect()
    }

    #[test]
    fn announcements_replace_their_own_streams_and_go_when_withdrawn() {
        let mut seen = StreamsSeen::default();
        assert!(seen.announced(
            "a",
            vec![stream("Studio", [192, 0, 2, 1], [239, 69, 0, 1], 1)]
        ));
        assert!(!seen.announced(
            "a",
            vec![stream("Studio", [192, 0, 2, 1], [239, 69, 0, 1], 1)]
        ));
        assert!(seen.announced(
            "b",
            vec![
                stream("Desk", [192, 0, 2, 2], [239, 69, 0, 2], 2),
                stream("Desk", [192, 0, 2, 2], [239, 70, 0, 2], 2),
                stream("Alpha", [192, 0, 2, 2], [239, 69, 0, 3], 2),
            ]
        ));
        assert_eq!(
            names(&seen),
            ["Alpha", "Desk", "Studio"],
            "a DUP section once"
        );
        assert_eq!(seen.list()[1].destination, Ipv4Addr::new(239, 69, 0, 2));
        assert!(seen.announced(
            "a",
            vec![stream("Studio 2", [192, 0, 2, 1], [239, 69, 0, 1], 1)]
        ));
        assert_eq!(names(&seen), ["Alpha", "Desk", "Studio 2"]);
        assert!(seen.withdrawn("b"));
        assert!(!seen.withdrawn("b"));
        assert_eq!(names(&seen), ["Studio 2"]);
    }

    #[test]
    fn one_name_from_two_hosts_is_listed_twice_in_host_order() {
        let mut seen = StreamsSeen::default();
        seen.announced("x", vec![stream("Mix", [192, 0, 2, 9], [239, 69, 0, 9], 9)]);
        seen.announced("y", vec![stream("Mix", [192, 0, 2, 3], [239, 69, 0, 3], 3)]);
        let hosts: Vec<IpAddr> = seen.list().iter().map(|s| s.host).collect();
        assert_eq!(
            hosts,
            [
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3)),
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9))
            ]
        );
    }

    #[test]
    fn the_list_and_the_announcements_held_are_bounded() {
        let mut seen = StreamsSeen::default();
        for i in 0..MAX_ANNOUNCEMENTS_SEEN as u64 + 10 {
            let group = [239, 69, (i >> 8) as u8, i as u8];
            seen.announced(
                &format!("k{i}"),
                vec![stream(&format!("S{i:05}"), [192, 0, 2, 1], group, i)],
            );
        }
        assert_eq!(seen.by_key.len(), MAX_ANNOUNCEMENTS_SEEN);
        let list = seen.list();
        assert_eq!(list.len(), MAX_STREAMS_SEEN);
        assert_eq!(list[0].name, "S00000");
        // Room comes back when one goes.
        assert!(seen.withdrawn("k0"));
        assert!(seen.announced(
            "new",
            vec![stream("New", [192, 0, 2, 1], [239, 69, 9, 9], 7)]
        ));
    }

    #[test]
    fn a_stream_is_a_sends_by_session_id_group_and_port() {
        let s = stream("Mine", [192, 0, 2, 1], [239, 69, 1, 2], 4242);
        let send = |session: u64, group: [u8; 4], port: u16| SendStream {
            id: 1,
            uid: "0123456789abcdef0123456789abcdef".into(),
            session_id: session,
            name: "Mine".into(),
            enabled: true,
            group: Ipv4Addr::from(group),
            port,
            sources: vec![1, 2],
            format: Default::default(),
        };
        assert!(s.is_one_of(&[send(4242, [239, 69, 1, 2], 5004)]));
        assert!(!s.is_one_of(&[send(4243, [239, 69, 1, 2], 5004)]));
        assert!(!s.is_one_of(&[send(4242, [239, 69, 1, 3], 5004)]));
        assert!(!s.is_one_of(&[send(4242, [239, 69, 1, 2], 5006)]));
        assert!(!s.is_one_of(&[]));
    }
}
