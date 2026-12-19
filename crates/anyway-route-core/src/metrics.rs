// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The engine's metrics in the Prometheus text exposition format (version 0.0.4), for the
//! `/metrics` endpoint. Pure: it reads the core and writes text.
//!
//! Names follow Prometheus's conventions: the prefix `anyway_route_`, base units (seconds),
//! `_total` on counters, `_info` on a series that only carries labels. Labels carry no private
//! data by default: a subscription or send is labelled by its endpoint number
//! (`subscription="3"`), alerts by their kind and level. A stream's name (which people often
//! write their own names into) and the PTP leader's clock identity (often made from a network
//! card's hardware address) are left out unless [`Options::names`] is set, and then only in
//! `anyway_route_subscription_info`, `anyway_route_send_info` and
//! `anyway_route_clock_leader_info`.

use std::fmt::Write as _;

use crate::core::Core;
use crate::dropouts::Counts;
use crate::health::{AlertKind, Level};
use crate::network::ClockRole;
use crate::resolve::Fine;

/// The Content-Type of the answer.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// What the metrics may say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Also give the names of subscriptions and sends, and the leader's identity, as labels.
    pub names: bool,
}

/// A label value as the format writes it: `\`, `"` and line feeds escaped.
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

struct Out(String);

impl Out {
    fn family(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}");
        let _ = writeln!(self.0, "# TYPE {name} {kind}");
    }

    fn sample(&mut self, name: &str, labels: &str, value: impl std::fmt::Display) {
        if labels.is_empty() {
            let _ = writeln!(self.0, "{name} {value}");
        } else {
            let _ = writeln!(self.0, "{name}{{{labels}}} {value}");
        }
    }
}

fn seconds(ns: i64) -> f64 {
    ns as f64 / 1e9
}

fn fine_name(f: Fine) -> &'static str {
    match f {
        Fine::Disabled => "disabled",
        Fine::Missing => "missing",
        Fine::Found => "found",
        Fine::Receiving => "receiving",
        Fine::Conflict => "conflict",
        Fine::FormatMismatch => "format_mismatch",
        Fine::NoOutputDevice => "no_output_device",
        Fine::NoOutputs => "no_outputs",
    }
}

/// One subscription, as the metrics read it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubscriptionSnapshot {
    pub id: u32,
    /// Its stream name; only with [`Options::names`].
    pub name: Option<String>,
    pub enabled: bool,
    pub fine: Option<Fine>,
    /// The grade's number: 0 off (or no point yet), 1 OK, 2 warn, 3 fail.
    pub grade: u8,
    pub counts: Counts,
    pub missing_total: u64,
    pub headroom_ms: Option<f64>,
}

/// One send, as the metrics read it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SendSnapshot {
    pub id: u32,
    /// Its stream name; only with [`Options::names`].
    pub name: Option<String>,
    pub sending: bool,
    pub sent: u64,
}

/// What the metrics say, read from the core in one go (under its lock) so that the text can be
/// written after the lock is let go. Each subscription's summary is worked out once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub role: ClockRole,
    pub locked: bool,
    pub domain: u8,
    pub offset_ns: Option<i64>,
    pub path_delay_ns: Option<i64>,
    pub jitter_ns: Option<i64>,
    /// The leader's identity; only with [`Options::names`].
    pub leader: Option<String>,
    pub leader_changes: u64,
    pub subscriptions: Vec<SubscriptionSnapshot>,
    pub sends: Vec<SendSnapshot>,
    /// Alerts raised now and since the start, in the order of [`AlertKind::ALL`].
    pub alerts_now: [u64; AlertKind::ALL.len()],
    pub alerts_raised: [u64; AlertKind::ALL.len()],
    pub healthy: bool,
}

/// Reads what the metrics say from the core.
pub fn snapshot(core: &Core, options: Options) -> Snapshot {
    let health = core.health();
    let clock = core.clock();
    let names = options.names;
    let subscriptions = core
        .patch()
        .subscriptions
        .iter()
        .map(|s| {
            let summary = health.link_summary(s.id);
            SubscriptionSnapshot {
                id: s.id,
                name: names.then(|| s.name.clone()),
                enabled: s.enabled,
                fine: core.state(s.id).map(|st| st.fine),
                grade: summary
                    .as_ref()
                    .and_then(|l| l.grade)
                    .map_or(0, |g| g.number()),
                counts: core.counters(s.id).unwrap_or_default().since_start,
                missing_total: summary.as_ref().map_or(0, |l| l.missing_total),
                headroom_ms: summary.and_then(|l| l.headroom_ms),
            }
        })
        .collect();
    let sends = core
        .patch()
        .sends
        .iter()
        .map(|s| {
            let st = core.send_state(s.id);
            SendSnapshot {
                id: s.id,
                name: names.then(|| s.name.clone()),
                sending: st.is_some_and(|st| st.fine == crate::send_state::SendFine::Sending),
                sent: st.map_or(0, |st| st.counters[0]),
            }
        })
        .collect();
    let mut snap = Snapshot {
        role: clock.role,
        locked: clock.locked,
        domain: clock.domain,
        offset_ns: clock.offset_ns,
        path_delay_ns: clock.path_delay_ns,
        jitter_ns: clock.jitter_ns,
        leader: clock.leader.clone().filter(|_| names),
        leader_changes: health.clock_summary().leader_changes,
        subscriptions,
        sends,
        healthy: !health.alerts().iter().any(|a| a.level() == Level::Fail),
        ..Snapshot::default()
    };
    for (i, kind) in AlertKind::ALL.into_iter().enumerate() {
        snap.alerts_now[i] = health.alerts().iter().filter(|a| a.kind == kind).count() as u64;
        snap.alerts_raised[i] = health.raised_total(kind);
    }
    snap
}

/// The metrics, as of now: [`snapshot`] then [`format()`].
pub fn render(core: &Core, options: Options) -> String {
    format(&snapshot(core, options))
}

/// A counter family: its name, its help and how its value is read.
type Counter = (&'static str, &'static str, fn(&SubscriptionSnapshot) -> f64);

/// The text of a snapshot.
pub fn format(snap: &Snapshot) -> String {
    let mut o = Out(String::new());

    o.family("anyway_route_info", "gauge", "The engine's version.");
    o.sample(
        "anyway_route_info",
        &format!("version=\"{}\"", escape(env!("CARGO_PKG_VERSION"))),
        1,
    );

    o.family(
        "anyway_route_clock_role",
        "gauge",
        "1 for the PTP clock's role now (none, leading, following, alone), 0 for the others.",
    );
    for (role, name) in [
        (ClockRole::None, "none"),
        (ClockRole::Leading, "leading"),
        (ClockRole::Following, "following"),
        (ClockRole::Alone, "alone"),
    ] {
        o.sample(
            "anyway_route_clock_role",
            &format!("role=\"{name}\""),
            u8::from(snap.role == role),
        );
    }
    o.family(
        "anyway_route_clock_locked",
        "gauge",
        "1 when the PTP clock has a time to give (following and locked, or leading).",
    );
    o.sample("anyway_route_clock_locked", "", u8::from(snap.locked));
    o.family("anyway_route_clock_domain", "gauge", "The PTP domain.");
    o.sample("anyway_route_clock_domain", "", snap.domain);
    for (name, help, value) in [
        (
            "anyway_route_clock_offset_seconds",
            "This clock less the leader's, as measured now.",
            snap.offset_ns,
        ),
        (
            "anyway_route_clock_path_delay_seconds",
            "The mean path delay to the leader, as measured now.",
            snap.path_delay_ns,
        ),
        (
            "anyway_route_clock_jitter_seconds",
            "The scatter (RMS) of the leader's Sync arrivals around the clock's fit.",
            snap.jitter_ns,
        ),
    ] {
        // A value not known is left out, as the format means it to be.
        if let Some(ns) = value {
            o.family(name, "gauge", help);
            o.sample(name, "", seconds(ns));
        }
    }
    o.family(
        "anyway_route_clock_leader_changes_total",
        "counter",
        "Changes of the PTP leader followed since the engine started.",
    );
    o.sample(
        "anyway_route_clock_leader_changes_total",
        "",
        snap.leader_changes,
    );
    if let Some(leader) = &snap.leader {
        o.family(
            "anyway_route_clock_leader_info",
            "gauge",
            "The PTP leader's clock identity.",
        );
        o.sample(
            "anyway_route_clock_leader_info",
            &format!("leader=\"{}\"", escape(leader)),
            1,
        );
    }

    let subs = &snap.subscriptions;
    if subs.iter().any(|s| s.name.is_some()) {
        o.family(
            "anyway_route_subscription_info",
            "gauge",
            "A subscription's stream name.",
        );
        for s in subs {
            if let Some(name) = &s.name {
                o.sample(
                    "anyway_route_subscription_info",
                    &format!("subscription=\"{}\",name=\"{}\"", s.id, escape(name)),
                    1,
                );
            }
        }
    }
    let label = |id: u32| format!("subscription=\"{id}\"");
    if !subs.is_empty() {
        o.family(
            "anyway_route_subscription_enabled",
            "gauge",
            "1 when the subscription is enabled.",
        );
        for s in subs {
            o.sample(
                "anyway_route_subscription_enabled",
                &label(s.id),
                u8::from(s.enabled),
            );
        }
        o.family(
            "anyway_route_subscription_state",
            "gauge",
            "1 for the subscription's fine state now.",
        );
        for s in subs {
            o.sample(
                "anyway_route_subscription_state",
                &format!(
                    "{},state=\"{}\"",
                    label(s.id),
                    fine_name(s.fine.unwrap_or(Fine::Missing))
                ),
                1,
            );
        }
        o.family(
            "anyway_route_subscription_grade",
            "gauge",
            "The link's grade: 0 off, 1 OK, 2 warn, 3 fail.",
        );
        for s in subs {
            o.sample("anyway_route_subscription_grade", &label(s.id), s.grade);
        }
        let counts: [Counter; 8] = [
            (
                "anyway_route_subscription_packets_received_total",
                "Packets taken from the stream since the engine started.",
                |s| s.counts.received as f64,
            ),
            (
                "anyway_route_subscription_packets_lost_total",
                "Packets that never arrived since the engine started.",
                |s| s.counts.lost as f64,
            ),
            (
                "anyway_route_subscription_packets_late_total",
                "Packets that arrived too late to be kept since the engine started.",
                |s| s.counts.late as f64,
            ),
            (
                "anyway_route_subscription_packets_reordered_total",
                "Packets that arrived after a later one since the engine started.",
                |s| s.counts.reordered as f64,
            ),
            (
                "anyway_route_subscription_resyncs_total",
                "Times the playout jumped its position to the stream's since the engine started.",
                |s| s.counts.resyncs as f64,
            ),
            (
                "anyway_route_subscription_dropouts_total",
                "Dropouts (audio not played for 20 ms or more while receiving) since the engine started.",
                |s| s.counts.dropouts as f64,
            ),
            (
                "anyway_route_subscription_dropout_seconds_total",
                "The dropouts' total length since the engine started.",
                |s| s.counts.dropout_ms as f64 / 1000.0,
            ),
            (
                "anyway_route_subscription_missing_total",
                "Times the subscription went missing (no packet for 2 s) since the engine started.",
                |s| s.missing_total as f64,
            ),
        ];
        for (name, help, value) in counts {
            o.family(name, "counter", help);
            for s in subs {
                o.sample(name, &label(s.id), value(s));
            }
        }
        if subs.iter().any(|s| s.headroom_ms.is_some()) {
            o.family(
                "anyway_route_subscription_headroom_seconds",
                "gauge",
                "The tightest headroom over the last 10 s: how much later packets could have come before silence was played.",
            );
            for s in subs {
                if let Some(ms) = s.headroom_ms {
                    o.sample(
                        "anyway_route_subscription_headroom_seconds",
                        &label(s.id),
                        ms / 1000.0,
                    );
                }
            }
        }
    }

    let sends = &snap.sends;
    if !sends.is_empty() {
        if sends.iter().any(|s| s.name.is_some()) {
            o.family("anyway_route_send_info", "gauge", "A send's stream name.");
            for s in sends {
                if let Some(name) = &s.name {
                    o.sample(
                        "anyway_route_send_info",
                        &format!("send=\"{}\",name=\"{}\"", s.id, escape(name)),
                        1,
                    );
                }
            }
        }
        o.family(
            "anyway_route_send_sending",
            "gauge",
            "1 while the send is sending.",
        );
        for s in sends {
            o.sample(
                "anyway_route_send_sending",
                &format!("send=\"{}\"", s.id),
                u8::from(s.sending),
            );
        }
        o.family(
            "anyway_route_send_packets_sent",
            "gauge",
            "Packets sent since the send was last opened, as of its last report.",
        );
        for s in sends {
            o.sample(
                "anyway_route_send_packets_sent",
                &format!("send=\"{}\"", s.id),
                s.sent,
            );
        }
    }

    o.family(
        "anyway_route_alerts",
        "gauge",
        "Alerts raised now, by kind and level.",
    );
    for (i, kind) in AlertKind::ALL.into_iter().enumerate() {
        o.sample(
            "anyway_route_alerts",
            &format!("kind=\"{}\",level=\"{}\"", kind.name(), kind.level().name()),
            snap.alerts_now[i],
        );
    }
    o.family(
        "anyway_route_alerts_raised_total",
        "counter",
        "Alerts raised since the engine started, by kind.",
    );
    for (i, kind) in AlertKind::ALL.into_iter().enumerate() {
        o.sample(
            "anyway_route_alerts_raised_total",
            &format!("kind=\"{}\"", kind.name()),
            snap.alerts_raised[i],
        );
    }
    o.family(
        "anyway_route_healthy",
        "gauge",
        "1 when no alert of level fail is raised.",
    );
    o.sample("anyway_route_healthy", "", u8::from(snap.healthy));
    o.0
}

#[cfg(test)]
mod tests;
