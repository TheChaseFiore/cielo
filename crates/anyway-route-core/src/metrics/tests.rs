// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use std::path::PathBuf;

use super::*;
use crate::network::ClockState;
use crate::patch::{MapEntry, PathEntry, Subscription};
use crate::store::Store;

struct Dir(PathBuf);
impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "anyway-route-core-metrics-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn core(d: &Dir) -> Core {
    let mut c = Core::open(
        Store::at(d.0.join("patch.toml")),
        None,
        "Metrics test",
        None,
        vec!["Out 1".into(), "Out 2".into()],
        true,
        0,
        1_000,
    );
    c.add(
        1,
        1_000,
        Subscription {
            id: 1,
            label: "label 1".into(),
            name: "Alice's \"desk\"".into(),
            identity: None,
            enabled: true,
            last_ptp: true,
            redundant_set: 0,
            map: vec![MapEntry {
                output: 1,
                channel: 1,
            }],
            paths: vec![PathEntry {
                endpoint: 1,
                sdp: None,
            }],
        },
    )
    .unwrap();
    c.set_clock(ClockState {
        role: ClockRole::Following,
        locked: true,
        leader: Some("00-1D-C1-FF-FE-12-34-56".into()),
        jitter_ns: Some(1_500),
        path_delay_ns: Some(42_000),
        ..ClockState::none(0)
    });
    for s in 0..=6u64 {
        c.tick(s * 1000, 1_000 + s * 1000);
    }
    c
}

/// Every line is a comment or `name{labels} value`, every family has HELP and TYPE first,
/// and every name has the prefix.
fn check_format(text: &str) {
    let mut typed = std::collections::BTreeSet::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let (name, kind) = rest.split_once(' ').unwrap();
            assert!(["gauge", "counter"].contains(&kind), "{line}");
            assert!(
                typed.insert(name.to_string()),
                "one TYPE per family: {name}"
            );
            continue;
        }
        if line.starts_with("# HELP ") {
            continue;
        }
        let name_end = line.find(['{', ' ']).unwrap();
        let name = &line[..name_end];
        assert!(name.starts_with("anyway_route_"), "{line}");
        assert!(typed.contains(name), "a sample before its TYPE: {line}");
        let value = line.rsplit(' ').next().unwrap();
        assert!(value.parse::<f64>().is_ok(), "{line}");
    }
}

#[test]
fn the_metrics_are_in_the_text_format_with_no_names_by_default() {
    let d = Dir::new("plain");
    let c = core(&d);
    let text = render(&c, Options::default());
    check_format(&text);
    assert!(text.contains("anyway_route_clock_locked 1\n"));
    assert!(text.contains("anyway_route_clock_role{role=\"following\"} 1\n"));
    assert!(text.contains("anyway_route_clock_path_delay_seconds 0.000042\n"));
    assert!(text.contains("anyway_route_clock_jitter_seconds 0.0000015\n"));
    assert!(
        !text.contains("anyway_route_clock_offset_seconds"),
        "not known: left out"
    );
    assert!(text.contains("anyway_route_subscription_packets_lost_total{subscription=\"1\"} 0\n"));
    assert!(
        text.contains("anyway_route_subscription_state{subscription=\"1\",state=\"missing\"} 1\n")
    );
    assert!(text.contains("anyway_route_alerts{kind=\"silence\",level=\"fail\"} 1\n"));
    assert!(text.contains("anyway_route_alerts_raised_total{kind=\"silence\"} 1\n"));
    assert!(text.contains("anyway_route_subscription_missing_total{subscription=\"1\"} 1\n"));
    assert!(text.contains("anyway_route_healthy 0\n"));
    assert!(!text.contains("Alice"), "no stream name");
    assert!(!text.contains("00-1D"), "no clock identity");
}

#[test]
fn names_are_given_only_when_asked_for_and_escaped() {
    let d = Dir::new("names");
    let c = core(&d);
    let text = render(&c, Options { names: true });
    check_format(&text);
    assert!(text.contains(
        "anyway_route_subscription_info{subscription=\"1\",name=\"Alice's \\\"desk\\\"\"} 1\n"
    ));
    assert!(text.contains("anyway_route_clock_leader_info{leader=\"00-1D-C1-FF-FE-12-34-56\"} 1\n"));
    assert_eq!(escape("a\\b\nc\""), "a\\\\b\\nc\\\"");
}
