// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;

use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::ptp::ClockIdentity;
use anyway_stream_proto::sdp::{RefClock, StreamInfo};

use super::*;
use crate::health::AlertKind;
use crate::patch::{Format, PathEntry, SEND_PORT};
use crate::resolve::{Fine, SecondPath};
use crate::send_state::{Close, SendClock, SendFine, RETRY_MS, STALL_MS};

struct Dir(PathBuf);
impl Dir {
    fn new(tag: &str) -> Dir {
        let d =
            std::env::temp_dir().join(format!("anyway-route-core-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn file(&self) -> PathBuf {
        self.0.join("patch.toml")
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_file(&self.0);
    }
}

fn stream(name: &str) -> StreamInfo {
    StreamInfo {
        name: name.to_string(),
        origin: Ipv4Addr::new(192, 0, 2, 10),
        session_id: 1,
        session_version: 1,
        destination: "239.69.1.1".parse().unwrap(),
        port: 5004,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: 48,
        ref_clock: RefClock::Ptp {
            grandmaster: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]),
            domain: 0,
        },
        media_clock_offset: Some(0),
        source: None,
    }
}

fn sub(id: u32, name: &str, map: &[(u16, u16)], stored: Option<&StreamInfo>) -> Subscription {
    Subscription {
        id,
        label: format!("label {id}"),
        name: name.to_string(),
        identity: None,
        enabled: true,
        last_ptp: true,
        redundant_set: 0,
        map: map
            .iter()
            .map(|&(output, channel)| MapEntry { output, channel })
            .collect(),
        paths: vec![PathEntry {
            endpoint: id,
            sdp: stored.map(StreamInfo::to_sdp),
        }],
    }
}

fn open(d: &Dir) -> Core {
    Core::open(
        Store::at(d.file()),
        None,
        "Anyway Route test",
        None,
        (1..=4).map(|n| format!("Out {n}")).collect(),
        true,
        0,
        1_000,
    )
}

fn saved(d: &Dir) -> Patch {
    match Store::at(d.file()).load() {
        Loaded::Patch(p) => p,
        _ => panic!("no patch in the file"),
    }
}

fn sighting(name: &str) -> Sighting {
    Sighting {
        stream: stream(name),
        key: "sap 192.0.2.10 1".to_string(),
        identity: None,
        second: None,
    }
}

fn heard(age: u64) -> Report {
    Report {
        joined: true,
        packet_age_ms: Some(age),
        playing: true,
        ptp: Some(true),
        ptp_locked: true,
        ptp_usable: true,
        stream_clock_why: None,
        grandmaster_changed: false,
        failed: None,
        delay_ms: Some(2.0),
        counters: [0; 4],
        second_path: SecondPath::None,
    }
}

#[test]
fn an_add_is_in_the_file_before_it_returns() {
    let d = Dir::new("add");
    let mut c = open(&d);
    assert_eq!(c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None)), Ok(1));
    assert_eq!(saved(&d), *c.patch());
    assert_eq!(saved(&d).subscriptions.len(), 1);
    assert!(c.take_notices().contains(&Notice::Endpoints));
}

#[test]
fn a_failed_save_changes_nothing() {
    let d = Dir::new("fail");
    let mut c = open(&d);
    c.take_notices();
    let before = c.patch().clone();
    // The folder goes, and a file takes its place, so the patch file cannot be made.
    fs::remove_dir_all(&d.0).unwrap();
    fs::write(&d.0, b"in the way").unwrap();
    let st = stream("Stream A");
    let got = c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&st)));
    assert!(matches!(got, Err(Refused::NotSaved(_))), "{got:?}");
    assert_eq!(*c.patch(), before);
    assert!(c.take_actions().is_empty());
    assert!(c.take_notices().is_empty());
    assert!(c.state(1).is_none());
}

/// Every edit shares one path through the save; each is refused whole when the save fails.
#[test]
fn a_failed_save_changes_nothing_for_every_edit() {
    type Edit = fn(&mut Core) -> Result<(), Refused>;
    let edits: [(&str, Edit); 8] = [
        ("add", |c| {
            c.add(9, 9_000, sub(4, "Stream C", &[(1, 1)], None))
                .map(|_| ())
        }),
        ("remove", |c| c.remove(9, 9_000, 1)),
        ("set_map", |c| {
            c.set_map(
                9,
                9_000,
                2,
                vec![MapEntry {
                    output: 1,
                    channel: 1,
                }],
            )
        }),
        ("set_enabled", |c| c.set_enabled(9, 9_000, 1, false)),
        ("set_label", |c| c.set_label(9, 9_000, 1, "Desk".into())),
        ("set_source", |c| {
            c.set_source(9, 9_000, 1, "Stream Z".into(), None)
        }),
        ("add_path", |c| c.add_path(9, 9_000, 1, None).map(|_| ())),
        ("remove_path", |c| c.remove_path(9, 9_000, 3)),
    ];
    for (name, edit) in edits {
        let d = Dir::new(&format!("every-{name}"));
        let mut c = open(&d);
        c.add(
            1,
            1_000,
            sub(1, "Stream A", &[(1, 1)], Some(&stream("Stream A"))),
        )
        .unwrap();
        c.add(
            1,
            1_000,
            sub(2, "Stream B", &[(2, 1)], Some(&stream("Stream B"))),
        )
        .unwrap();
        // Endpoint 3: a second path of subscription 2, for remove_path.
        c.add_path(1, 1_000, 2, None).unwrap();
        c.take_actions();
        c.take_notices();
        let patch = c.patch().clone();
        let states = (c.state(1).cloned(), c.state(2).cloned());
        fs::remove_dir_all(&d.0).unwrap();
        fs::write(&d.0, b"in the way").unwrap();
        let got = edit(&mut c);
        assert!(matches!(got, Err(Refused::NotSaved(_))), "{name}: {got:?}");
        assert_eq!(*c.patch(), patch, "{name}");
        assert!(c.take_actions().is_empty(), "{name}");
        assert!(c.take_notices().is_empty(), "{name}");
        assert_eq!((c.state(1).cloned(), c.state(2).cloned()), states, "{name}");
    }
}

/// The stream is announced again on another port by its announcer: it moved.
/// The stream moves to another port, and its packets arrive there (resolver rule 7: a move is
/// remembered once they do).
fn move_to(c: &mut Core, now: u64, unix: u64, port: u16) {
    let mut s = sighting("Stream A");
    s.stream.port = port;
    c.found(now, unix, s);
    c.report(now, unix, 1, heard(1));
}

fn unsaved_lines(c: &Core) -> usize {
    c.history()
        .since(0)
        .iter()
        .filter(|e| e.line.contains("could not be saved"))
        .count()
}

fn break_folder(d: &Dir) {
    let _ = fs::remove_dir_all(&d.0);
    fs::write(&d.0, b"in the way").unwrap();
}

fn mend_folder(d: &Dir) {
    fs::remove_file(&d.0).unwrap();
    fs::create_dir_all(&d.0).unwrap();
}

#[test]
fn a_remember_that_cannot_be_saved_is_kept_in_memory_and_said_once() {
    let d = Dir::new("remember-fail");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    c.take_actions();
    break_folder(&d);
    c.found(2, 1_001, sighting("Stream A"));
    assert_eq!(
        c.patch().get(1).unwrap().paths[0].sdp,
        Some(stream("Stream A").to_sdp())
    );
    assert!(matches!(c.take_actions()[0], Action::Join { id: 1, .. }));
    assert_eq!(unsaved_lines(&c), 1);
    // The stream moves: another Remember, another failed save, no second line.
    move_to(&mut c, 1_002, 1_002, 5006);
    assert_eq!(
        c.patch().get(1).unwrap().paths[0].sdp,
        Some({
            let mut s = stream("Stream A");
            s.port = 5006;
            s.to_sdp()
        })
    );
    assert_eq!(unsaved_lines(&c), 1);
}

#[test]
fn saving_again_is_said_and_a_new_failure_is_said_again() {
    let d = Dir::new("remember-recover");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    break_folder(&d);
    c.found(2, 1_001, sighting("Stream A"));
    assert_eq!(unsaved_lines(&c), 1);
    mend_folder(&d);
    move_to(&mut c, 1_002, 1_002, 5006);
    let again = |c: &Core| {
        c.history()
            .since(0)
            .iter()
            .filter(|e| e.line.contains("being saved again"))
            .count()
    };
    assert_eq!(again(&c), 1);
    assert_eq!(saved(&d), *c.patch());
    break_folder(&d);
    move_to(&mut c, 2_003, 1_003, 5008);
    assert_eq!(unsaved_lines(&c), 2);
}

#[test]
fn an_unreadable_patch_starts_empty_and_says_so() {
    let d = Dir::new("bad");
    fs::write(d.file(), b"this is [not toml").unwrap();
    let mut c = open(&d);
    assert!(c.patch().subscriptions.is_empty());
    let newest = c.history().newest(5);
    assert!(
        newest.iter().any(|e| e.line.contains("could not be read")),
        "{newest:?}"
    );
    // And it stands as an alert of level fail, for the page.
    let alert = &c.health().alerts()[0];
    assert_eq!(alert.kind, AlertKind::PatchUnreadable);
    assert_eq!(alert.level(), crate::health::Level::Fail);
    assert!(alert.text.contains("cannot parse"), "{}", alert.text);
    let got = c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None));
    assert!(matches!(got, Err(Refused::NotSaved(_))), "{got:?}");
    assert!(c.patch().subscriptions.is_empty());
    assert_eq!(fs::read(d.file()).unwrap(), b"this is [not toml");
}

#[test]
fn a_damaged_patch_is_read_from_its_previous_copy_set_aside_and_saved_again() {
    let d = Dir::new("recover");
    {
        let mut c = open(&d);
        c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
            .unwrap();
        // The second save leaves the first subscription in .previous.
        c.add(2, 2_000, sub(2, "Stream B", &[(2, 1)], None))
            .unwrap();
    }
    fs::write(d.file(), b"version = 2\n[[damaged").unwrap();
    let mut c = open(&d);
    let names: Vec<&str> = c
        .patch()
        .subscriptions
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["Stream A"], "the previous copy's patch");
    let lines: Vec<String> = c.history().since(0).into_iter().map(|e| e.line).collect();
    let said = lines
        .iter()
        .find(|l| l.starts_with("the patch file could not be read"))
        .unwrap_or_else(|| panic!("{lines:?}"));
    assert!(
        said.contains("patch.toml.previous") && said.contains("damaged"),
        "{said}"
    );
    assert_eq!(
        fs::read(d.0.join("patch.toml.damaged")).unwrap(),
        b"version = 2\n[[damaged"
    );
    assert_eq!(saved(&d), *c.patch(), "the file is whole again");
    let alert = &c.health().alerts()[0];
    assert_eq!(alert.kind, AlertKind::PatchRecovered);
    assert!(c.take_notices().contains(&Notice::Alerts));
    // Changes are taken and saved again.
    assert_eq!(c.add(3, 3_000, sub(3, "Stream C", &[(3, 1)], None)), Ok(3));
    assert_eq!(saved(&d), *c.patch());
}

fn open_in(d: &Dir, mode: Mode) -> Core {
    Core::open(
        Store::at(d.file()).with_mode(mode),
        None,
        "Anyway Route test",
        None,
        (1..=4).map(|n| format!("Out {n}")).collect(),
        true,
        0,
        1_000,
    )
}

#[test]
fn a_pinned_patch_refuses_changes_and_writes_nothing() {
    let d = Dir::new("pinned");
    open(&d)
        .add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    let before = fs::read(d.file()).unwrap();
    fs::remove_file(d.0.join("patch.toml.previous")).unwrap();
    let mut c = open_in(&d, Mode::Pinned);
    let alert = &c.health().alerts()[0];
    assert_eq!(alert.kind, AlertKind::Pinned);
    assert_eq!(
        alert.level(),
        crate::health::Level::Info,
        "a choice, not a fault"
    );
    let got = c.add(2, 2_000, sub(2, "Stream B", &[(2, 1)], None));
    assert_eq!(got, Err(Refused::Pinned));
    assert_eq!(c.remove(2_000, 2_000, 1), Err(Refused::Pinned));
    assert_eq!(c.patch().subscriptions.len(), 1);
    assert_eq!(fs::read(d.file()).unwrap(), before);
    assert!(!d.0.join("patch.toml.previous").exists());
}

#[test]
fn a_read_only_patch_takes_changes_in_memory_only() {
    let d = Dir::new("readonly");
    open(&d)
        .add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    let before = fs::read(d.file()).unwrap();
    fs::remove_file(d.0.join("patch.toml.previous")).unwrap();
    let mut c = open_in(&d, Mode::ReadOnly);
    assert_eq!(c.health().alerts()[0].kind, AlertKind::ChangesNotKept);
    assert_eq!(c.add(2, 2_000, sub(2, "Stream B", &[(2, 1)], None)), Ok(2));
    assert_eq!(c.patch().subscriptions.len(), 2);
    assert_eq!(fs::read(d.file()).unwrap(), before, "nothing written");
    assert!(!d.0.join("patch.toml.previous").exists());
}

#[test]
fn a_pinned_engine_with_only_the_previous_copy_runs_on_it() {
    let d = Dir::new("pinned-prev");
    {
        let mut c = open(&d);
        c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
            .unwrap();
        c.add(2, 2_000, sub(2, "Stream B", &[(2, 1)], None))
            .unwrap();
    }
    fs::remove_file(d.file()).unwrap();
    let prev = fs::read(d.0.join("patch.toml.previous")).unwrap();
    let Loaded::Patch(held) = Store::at(d.0.join("patch.toml.previous")).load() else {
        panic!("the previous copy reads");
    };
    let c = open_in(&d, Mode::Pinned);
    assert_eq!(
        c.patch().subscriptions.len(),
        1,
        "the previous copy's patch"
    );
    assert_eq!(*c.patch(), held, "as it is: nothing made up");
    assert!(c
        .health()
        .alerts()
        .iter()
        .any(|a| a.kind == AlertKind::PatchRecovered && a.text.contains("missing")));
    assert!(!d.file().exists(), "nothing written");
    assert_eq!(fs::read(d.0.join("patch.toml.previous")).unwrap(), prev);
}

#[test]
fn a_missing_patch_file_is_read_from_its_previous_copy_and_saved_again() {
    let d = Dir::new("missing");
    {
        let mut c = open(&d);
        c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
            .unwrap();
        c.add(2, 2_000, sub(2, "Stream B", &[(2, 1)], None))
            .unwrap();
    }
    // A recovery cut short: the damaged file set aside, the patch not yet saved again.
    fs::rename(d.file(), d.0.join("patch.toml.damaged")).unwrap();
    let c = open(&d);
    assert_eq!(c.patch().subscriptions.len(), 1);
    assert_eq!(saved(&d), *c.patch(), "the file is whole again");
    let lines: Vec<String> = c.history().since(0).into_iter().map(|e| e.line).collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("missing") && l.contains("no file to set aside")),
        "{lines:?}"
    );
    assert!(!d.0.join("patch.toml.damaged.1").exists());
}

#[test]
fn an_empty_start_leaves_a_damaged_previous_copy_until_a_change() {
    let d = Dir::new("empty-keeps");
    let prev = d.0.join("patch.toml.previous");
    fs::write(&prev, b"version = 2\n[[half").unwrap();
    let mut c = open(&d);
    assert!(c.patch().subscriptions.is_empty());
    assert!(d.file().exists(), "the new patch is saved");
    assert_eq!(fs::read(&prev).unwrap(), b"version = 2\n[[half");
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    assert!(
        matches!(Store::at(prev.clone()).load(), Loaded::Patch(_)),
        "replaced at the first change"
    );
}

#[test]
fn a_patch_edited_by_hand_with_its_checksum_line_loads_with_a_warning() {
    let d = Dir::new("edited");
    open(&d)
        .add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    let text = fs::read_to_string(d.file()).unwrap();
    fs::write(d.file(), text.replacen("Stream A", "Stream Z", 1)).unwrap();
    let c = open(&d);
    assert_eq!(c.patch().subscriptions[0].name, "Stream Z");
    let alert = &c.health().alerts()[0];
    assert_eq!(alert.kind, AlertKind::PatchEdited);
    assert_eq!(alert.level(), crate::health::Level::Warn);
    assert!(alert.text.contains("checksum"), "{}", alert.text);
    assert!(!d.0.join("patch.toml.damaged").exists(), "not damage");
}

#[test]
fn taking_an_output_tells_the_one_that_lost_it() {
    let d = Dir::new("take");
    let st = stream("Stream A");
    let mut first = open(&d);
    first
        .add(1, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&st)))
        .unwrap();
    drop(first);
    // Reopened, the stored description is joined at once.
    let mut c = open(&d);
    assert!(matches!(c.take_actions()[0], Action::Join { id: 1, .. }));
    c.take_notices();
    c.add(5, 1_005, sub(2, "Stream B", &[(1, 1)], None))
        .unwrap();
    assert!(c.patch().get(1).unwrap().map.is_empty());
    assert_eq!(c.state(1).unwrap().fine, Fine::NoOutputs);
    assert_eq!(c.take_actions(), vec![Action::Leave { id: 1 }]);
    assert!(c.take_notices().contains(&Notice::Status(1)));
    assert_eq!(saved(&d), *c.patch());
}

#[test]
fn a_state_change_is_a_history_line_and_two_notices() {
    let d = Dir::new("change");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    c.take_notices();
    let seen = c.history().since(0).len();
    c.found(2, 1_001, sighting("Stream A"));
    assert_eq!(c.state(1).unwrap().fine, Fine::Found);
    let lines = c.history().since(0);
    assert_eq!(lines.len(), seen + 1);
    let line = lines.last().unwrap();
    assert_eq!(line.subscription, 1);
    assert_eq!(
        c.take_notices(),
        vec![Notice::Status(1), Notice::History(line.seq)]
    );
}

#[test]
fn a_remembered_description_is_in_the_file() {
    let d = Dir::new("remember");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    assert!(saved(&d).get(1).unwrap().paths[0].sdp.is_none());
    c.found(2, 1_001, sighting("Stream A"));
    assert_eq!(
        saved(&d).get(1).unwrap().paths[0].sdp,
        Some(stream("Stream A").to_sdp())
    );
    assert_eq!(
        c.patch().get(1).unwrap().paths[0].sdp,
        saved(&d).get(1).unwrap().paths[0].sdp
    );
}

#[test]
fn last_heard_is_kept_here_and_raises_no_notice() {
    let d = Dir::new("heard");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    c.found(2, 1_001, sighting("Stream A"));
    c.report(3, 5_000, 1, heard(40));
    assert_eq!(c.state(1).unwrap().fine, Fine::Receiving);
    assert_eq!(c.state(1).unwrap().last_heard_unix_ms, Some(4_960));
    c.take_notices();
    c.report(4, 6_000, 1, heard(10));
    assert_eq!(c.state(1).unwrap().last_heard_unix_ms, Some(5_990));
    assert!(c.take_notices().is_empty());
}

#[test]
fn a_new_source_forgets_the_unit_and_the_old_description() {
    let d = Dir::new("source");
    let mut c = open(&d);
    let mut s = sub(1, "Stream A", &[(1, 1)], Some(&stream("Stream A")));
    s.identity = Some("unit-1".into());
    c.add(1, 1_000, s).unwrap();
    c.set_source(2, 1_001, 1, "Stream B".into(), None).unwrap();
    let got = saved(&d);
    let s = got.get(1).unwrap();
    assert_eq!((s.name.as_str(), s.identity.as_ref()), ("Stream B", None));
    assert!(s.paths[0].sdp.is_none());
    assert_eq!(
        c.set_source(3, 1_002, 1, String::new(), None),
        Err(Refused::Patch(PatchError::EmptyName))
    );
    assert_eq!(
        c.set_enabled(3, 1_002, 9, false),
        Err(Refused::Patch(PatchError::UnknownId(9)))
    );
}

#[test]
fn remove_and_disable_stop_the_session_and_the_label_changes_only_the_file() {
    let d = Dir::new("edits");
    let st = stream("Stream A");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&st)))
        .unwrap();
    c.add(
        1,
        1_000,
        sub(2, "Stream B", &[(2, 1)], Some(&stream("Stream B"))),
    )
    .unwrap();
    c.take_actions();
    c.set_label(2, 1_001, 1, "Desk".into()).unwrap();
    assert!(c.take_actions().is_empty());
    assert_eq!(saved(&d).get(1).unwrap().label, "Desk");
    c.set_enabled(3, 1_002, 1, false).unwrap();
    assert_eq!(c.state(1).unwrap().fine, Fine::Disabled);
    assert_eq!(c.take_actions(), vec![Action::Leave { id: 1 }]);
    c.remove(4, 1_003, 2).unwrap();
    assert_eq!(c.take_actions(), vec![Action::Leave { id: 2 }]);
    assert!(c.state(2).is_none());
    assert_eq!(saved(&d), *c.patch());
}

#[test]
fn a_poisoned_lock_is_recovered() {
    let d = Dir::new("poison");
    let shared: Shared = Arc::new(Mutex::new(open(&d)));
    let other = shared.clone();
    let _ = std::thread::spawn(move || {
        let _g = other.lock().unwrap();
        panic!("holding the core");
    })
    .join();
    assert!(lock(&shared).patch().subscriptions.is_empty());
}

#[test]
fn has_notices_says_whether_any_wait_without_taking_them() {
    let d = Dir::new("has-notices");
    let mut c = open(&d);
    c.take_notices();
    assert!(!c.has_notices());
    c.say(1_000, 0, "a line");
    assert!(c.has_notices());
    assert!(c.has_notices());
    assert_eq!(c.take_notices().len(), 1);
    assert!(!c.has_notices());
}

#[test]
fn a_new_map_for_a_joined_subscription_refeeds_it() {
    let d = Dir::new("remap-join");
    let mut c = open(&d);
    let st = stream("Stream A");
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&st)))
        .unwrap();
    assert_eq!(c.take_actions().len(), 1);
    c.set_map(
        2,
        2_000,
        1,
        vec![
            MapEntry {
                output: 1,
                channel: 1,
            },
            MapEntry {
                output: 2,
                channel: 2,
            },
        ],
    )
    .unwrap();
    assert_eq!(c.take_actions(), vec![Action::Refeed { id: 1 }]);
}

#[test]
fn losing_an_output_to_another_subscription_refeeds_it() {
    let d = Dir::new("remap-lose");
    let mut c = open(&d);
    c.add(
        1,
        1_000,
        sub(1, "Stream A", &[(1, 1), (2, 2)], Some(&stream("Stream A"))),
    )
    .unwrap();
    c.take_actions();
    c.add(
        2,
        2_000,
        sub(2, "Stream B", &[(2, 1)], Some(&stream("Stream B"))),
    )
    .unwrap();
    let acts = c.take_actions();
    assert!(
        matches!(
            acts.as_slice(),
            [Action::Join { id: 2, .. }, Action::Refeed { id: 1 }]
        ),
        "output 2 leaves subscription 1's feed at once: {acts:?}"
    );
}

#[test]
fn losing_every_output_to_another_subscription_leaves() {
    let d = Dir::new("remap-lose-all");
    let mut c = open(&d);
    c.add(
        1,
        1_000,
        sub(1, "Stream A", &[(2, 2)], Some(&stream("Stream A"))),
    )
    .unwrap();
    c.take_actions();
    c.add(
        2,
        2_000,
        sub(2, "Stream B", &[(2, 1)], Some(&stream("Stream B"))),
    )
    .unwrap();
    let acts = c.take_actions();
    assert!(
        matches!(
            acts.as_slice(),
            [Action::Join { id: 2, .. }, Action::Leave { id: 1 }]
        ),
        "{acts:?}"
    );
    assert_eq!(c.state(1).unwrap().fine, Fine::NoOutputs);
}

#[test]
fn a_second_path_is_saved_flagged_and_removed() {
    let d = Dir::new("path");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    c.take_notices();
    let sdp = stream("Stream A").to_sdp();
    assert_eq!(c.add_path(2, 2_000, 1, Some(sdp.clone())), Ok(2));
    assert_eq!(saved(&d), *c.patch());
    assert_eq!(saved(&d).subscriptions[0].paths[1].sdp, Some(sdp));
    // Its description can be read: it is played with the first, so no flag is up.
    assert!(!c.state(1).unwrap().flags.second_path_not_played);
    assert!(c.take_notices().contains(&Notice::Endpoints));
    assert_eq!(
        c.add_path(3, 3_000, 7, None),
        Err(Refused::Patch(PatchError::UnknownId(7)))
    );

    c.remove_path(4, 4_000, 2).unwrap();
    assert_eq!(saved(&d).subscriptions[0].paths.len(), 1);
    assert!(!c.state(1).unwrap().flags.second_path_not_played);
    assert!(c.take_notices().contains(&Notice::Endpoints));
    assert_eq!(
        c.remove_path(5, 5_000, 2),
        Err(Refused::Patch(PatchError::UnknownId(2)))
    );
    assert_eq!(c.patch().next_id(), 3);

    // A second path with no description it can read is stored, flagged not played, and the
    // flag goes with it.
    assert_eq!(c.add_path(6, 6_000, 1, None), Ok(3));
    assert!(c.state(1).unwrap().flags.second_path_not_played);
    c.remove_path(7, 7_000, 3).unwrap();
    assert!(!c.state(1).unwrap().flags.second_path_not_played);
}

#[test]
fn edits_past_the_text_limits_are_refused_and_remembered_text_that_does_not_fit_is_not_kept() {
    use crate::patch::{MAX_SDP, MAX_TEXT};
    let d = Dir::new("limits");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    let before = c.patch().clone();
    assert_eq!(
        c.set_label(2, 2_000, 1, "x".repeat(MAX_TEXT + 1)),
        Err(Refused::Patch(PatchError::TooLong("label")))
    );
    assert_eq!(
        c.set_label(2, 2_000, 1, "a\nb".into()),
        Err(Refused::Patch(PatchError::BadText("label")))
    );
    assert_eq!(
        c.set_source(2, 2_000, 1, "x".repeat(MAX_TEXT + 1), None),
        Err(Refused::Patch(PatchError::TooLong("name")))
    );
    assert_eq!(
        c.set_source(
            2,
            2_000,
            1,
            "Stream A".into(),
            Some("v".repeat(MAX_SDP + 1))
        ),
        Err(Refused::Patch(PatchError::TooLong("sdp")))
    );
    assert_eq!(*c.patch(), before);
    assert_eq!(saved(&d), before);

    // An identity from the network that the file could not hold is not kept.
    c.found(
        3,
        3_000,
        Sighting {
            identity: Some("unit\n7".into()),
            ..sighting("Stream A")
        },
    );
    assert_eq!(c.patch().subscriptions[0].identity, None);
    let mut file = saved(&d);
    assert!(file.validate().is_ok());
}

#[test]
fn a_source_set_again_without_a_description_keeps_the_stored_one() {
    let d = Dir::new("same-source");
    let mut c = open(&d);
    let st = stream("Stream A");
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&st)))
        .unwrap();
    c.set_source(2, 1_001, 1, "Stream A".into(), None).unwrap();
    assert_eq!(c.patch().get(1).unwrap().paths[0].sdp, Some(st.to_sdp()));
    assert_eq!(saved(&d).get(1).unwrap().paths[0].sdp, Some(st.to_sdp()));
    // A new name without one does forget it.
    c.set_source(3, 1_002, 1, "Stream B".into(), None).unwrap();
    assert_eq!(c.patch().get(1).unwrap().paths[0].sdp, None);
}

#[test]
fn remembered_values_of_one_subscription_are_saved_at_most_once_a_second() {
    let d = Dir::new("remember-rate");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    let version = |v: u64| {
        let mut s = sighting("Stream A");
        s.stream.session_version = v;
        s
    };
    let in_file = |d: &Dir| saved(d).get(1).unwrap().paths[0].sdp.clone();
    let sdp = |v: u64| Some(version(v).stream.to_sdp());
    c.found(1_000, 2_000, version(1));
    assert_eq!(in_file(&d), sdp(1), "the first is saved at once");
    // A flood of new versions: memory has the newest, the file waits.
    for v in 2..=9 {
        c.found(1_000 + v * 50, 2_000, version(v));
        c.tick(1_000 + v * 50, 2_000);
    }
    assert_eq!(c.patch().get(1).unwrap().paths[0].sdp, sdp(9));
    assert_eq!(in_file(&d), sdp(1));
    c.tick(1_999, 2_000);
    assert_eq!(in_file(&d), sdp(1));
    // A second after the last save, the newest is saved.
    c.tick(2_000, 2_000);
    assert_eq!(in_file(&d), sdp(9));
    assert_eq!(saved(&d), *c.patch());
}

#[test]
fn a_device_given_is_saved_with_a_history_line_and_the_same_one_changes_nothing() {
    let d = Dir::new("device");
    let mut c = open(&d);
    assert_eq!(c.patch().device, None);
    c.set_device(1_000, Some("Example Interface".into()))
        .unwrap();
    assert_eq!(saved(&d).device.as_deref(), Some("Example Interface"));
    let newest = c.history().newest(1);
    assert!(newest[0].line.contains("Example Interface"), "{newest:?}");
    let lines = c.history().since(0).len();
    c.set_device(1_001, Some("Example Interface".into()))
        .unwrap();
    assert_eq!(c.history().since(0).len(), lines);
    // Text it cannot hold is refused, and nothing changes.
    let refused = c.set_device(1_002, Some("bad\nname".into()));
    assert!(matches!(refused, Err(Refused::Patch(_))), "{refused:?}");
    assert_eq!(saved(&d).device.as_deref(), Some("Example Interface"));
}

// Sends.

const VERSION_1_FILE: &str = r#"version = 1
name = "Example Engine"
outputs = ["Out 1", "Out 2"]
last_id = 1

[[subscription]]
id = 1
label = "Desk"
name = "Example Stream"
enabled = true
last_ptp = false
redundant_set = 0

[[subscription.path]]
endpoint = 1
"#;

fn new_patch(inputs: usize) -> NewPatch {
    NewPatch {
        name: "Anyway Route test".into(),
        device: None,
        outputs: (1..=4).map(|n| format!("Out {n}")).collect(),
        input_device: Some("Example Input".into()),
        inputs: (1..=inputs).map(|n| format!("In {n}")).collect(),
        send_name: "example-host".into(),
    }
}

fn open_sends(d: &Dir, inputs: usize) -> Core {
    Core::open_with(
        Store::at(d.file()),
        None,
        new_patch(inputs),
        SendRules::default(),
        true,
        0,
        1_000,
    )
}

fn new_send(name: &str, sources: &[u16]) -> NewSend {
    NewSend {
        name: name.into(),
        sources: sources.to_vec(),
        enabled: true,
    }
}

#[test]
fn a_new_store_gets_one_default_send_of_inputs_1_and_2() {
    let d = Dir::new("default2");
    let c = open_sends(&d, 4);
    let p = c.patch();
    assert_eq!(p.version, 2);
    assert_eq!(p.input_device.as_deref(), Some("Example Input"));
    assert_eq!(p.inputs, vec!["In 1", "In 2", "In 3", "In 4"]);
    assert_eq!(p.sends.len(), 1);
    let s = &p.sends[0];
    assert_eq!(
        (s.id, s.name.as_str(), s.sources.clone()),
        (1, "example-host", vec![1, 2])
    );
    assert!(s.enabled);
    assert_eq!(s.port, SEND_PORT);
    assert_eq!(s.format, Format::default());
    assert_eq!(s.uid.len(), 32);
    assert!((1..=u64::from(u32::MAX)).contains(&s.session_id));
    assert!(s.group.octets()[..2] == [239, 69]);
    assert_eq!(p.last_id, 1);
    assert_eq!(saved(&d), *p);
    assert!(c
        .history()
        .since(0)
        .iter()
        .any(|e| e.line.contains("default send")));
}

#[test]
fn a_new_store_with_one_input_sends_input_1_and_with_none_makes_no_send() {
    let d = Dir::new("default1");
    let c = open_sends(&d, 1);
    assert_eq!(c.patch().sends.len(), 1);
    assert_eq!(c.patch().sends[0].sources, vec![1]);

    let d = Dir::new("default0");
    let c = open_sends(&d, 0);
    assert!(c.patch().sends.is_empty());
    assert_eq!(c.patch().last_id, 0);
    assert!(c
        .history()
        .since(0)
        .iter()
        .any(|e| e.line.contains("no input") && e.line.contains("no send")));
    assert!(saved(&d).sends.is_empty());
}

#[test]
fn a_version_1_file_gets_no_default_send() {
    let d = Dir::new("v1core");
    fs::write(d.file(), VERSION_1_FILE).unwrap();
    let mut c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty());
    assert_eq!(c.patch().version, 2);
    assert_eq!(c.patch().subscriptions.len(), 1);
    assert!(c.patch().inputs.is_empty());
    assert!(c
        .history()
        .since(0)
        .iter()
        .any(|e| e.line.contains("version 1")));
    // The file is still version 1 until something is saved.
    assert_eq!(fs::read_to_string(d.file()).unwrap(), VERSION_1_FILE);
    c.set_label(1, 1_000, 1, "Desk 2".into()).unwrap();
    assert_eq!(saved(&d).version, 2);
    assert_eq!(
        fs::read_to_string(d.0.join("patch.toml.previous")).unwrap(),
        VERSION_1_FILE
    );
    assert!(saved(&d).sends.is_empty());
}

#[test]
fn a_deleted_default_send_is_not_made_again() {
    let d = Dir::new("nodefaultagain");
    let mut c = open_sends(&d, 2);
    c.remove_send(1, 1_000, 1).unwrap();
    assert!(c.patch().sends.is_empty());
    drop(c);
    let mut c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty());
    // And the id is not given again.
    assert_eq!(c.add_send(2, 2_000, new_send("Again", &[1])), Ok(2));
}

#[test]
fn uid_session_and_group_survive_a_restart_and_every_edit_but_a_rename_leaves_the_name() {
    let d = Dir::new("survive");
    let c = open_sends(&d, 4);
    let first = c.patch().sends[0].clone();
    drop(c);
    let mut c = open_sends(&d, 4);
    assert_eq!(c.patch().sends[0], first);
    c.set_send_enabled(1, 1_000, 1, false).unwrap();
    c.set_send_sources(2, 1_000, 1, vec![4, 3]).unwrap();
    let s = &saved(&d).sends[0];
    assert_eq!((s.enabled, s.sources.clone()), (false, vec![4, 3]));
    assert_eq!(
        (&s.uid, s.session_id, s.group, &s.name),
        (&first.uid, first.session_id, first.group, &first.name)
    );
    c.rename_send(3, 1_000, 1, "Renamed".into()).unwrap();
    let s = &saved(&d).sends[0];
    assert_eq!(
        (&s.uid, s.session_id, s.group),
        (&first.uid, first.session_id, first.group)
    );
    assert_eq!(s.name, "Renamed");
}

#[test]
fn renaming_the_engine_leaves_send_names_alone() {
    let d = Dir::new("renameengine");
    let mut c = open_sends(&d, 2);
    c.set_name(1_000, "Another engine".into()).unwrap();
    assert_eq!(c.patch().name, "Another engine");
    assert_eq!(c.patch().sends[0].name, "example-host");
    assert_eq!(saved(&d).sends[0].name, "example-host");
}

#[test]
fn a_seventeenth_send_is_refused() {
    let d = Dir::new("seventeen");
    let mut c = open_sends(&d, 2);
    for n in 2..=16u32 {
        assert_eq!(
            c.add_send(1, 1_000, new_send(&format!("s{n}"), &[1])),
            Ok(n)
        );
    }
    let before = c.patch().clone();
    assert_eq!(
        c.add_send(1, 1_000, new_send("s17", &[1])),
        Err(Refused::Patch(PatchError::TooManySends))
    );
    assert_eq!(*c.patch(), before);
    assert_eq!(saved(&d), before);
}

#[test]
fn sources_keep_their_order_and_nine_unknown_or_none_are_refused() {
    let d = Dir::new("sources");
    let mut c = open_sends(&d, 12);
    let id = c
        .add_send(1, 1_000, new_send("Ordered", &[3, 1, 2]))
        .unwrap();
    assert_eq!(c.patch().send(id).unwrap().sources, vec![3, 1, 2]);
    assert_eq!(saved(&d).send(id).unwrap().sources, vec![3, 1, 2]);
    let before = c.patch().clone();
    let nine: Vec<u16> = (1..=9).collect();
    assert_eq!(
        c.set_send_sources(1, 1_000, id, nine.clone()),
        Err(PatchError::BadSources.into())
    );
    assert_eq!(
        c.set_send_sources(1, 1_000, id, vec![]),
        Err(PatchError::BadSources.into())
    );
    assert_eq!(
        c.set_send_sources(1, 1_000, id, vec![1, 13]),
        Err(PatchError::UnknownSource(13).into())
    );
    assert_eq!(
        c.add_send(1, 1_000, new_send("Nine", &nine)),
        Err(PatchError::BadSources.into())
    );
    assert_eq!(
        c.add_send(1, 1_000, new_send("None", &[])),
        Err(PatchError::BadSources.into())
    );
    assert_eq!(
        c.add_send(1, 1_000, new_send("Zero", &[0])),
        Err(PatchError::UnknownSource(0).into())
    );
    assert_eq!(*c.patch(), before);
}

#[test]
fn two_sends_never_share_a_group_session_or_name() {
    let d = Dir::new("distinct");
    let mut c = open_sends(&d, 2);
    for n in 0..14 {
        c.add_send(1, 1_000, new_send(&format!("s{n}"), &[1]))
            .unwrap();
    }
    let sends = &c.patch().sends;
    for (i, a) in sends.iter().enumerate() {
        for b in &sends[..i] {
            assert_ne!(a.uid, b.uid);
            assert_ne!(a.session_id, b.session_id);
            assert_ne!(a.group, b.group);
            assert_ne!(a.name, b.name);
        }
    }
    assert_eq!(
        c.add_send(1, 1_000, new_send("example-host", &[1])),
        Err(Refused::Patch(PatchError::DuplicateSendName))
    );
    c.remove_send(1, 1_000, 2).unwrap();
    assert_eq!(
        c.rename_send(1, 1_000, 3, "example-host".into()),
        Err(Refused::Patch(PatchError::DuplicateSendName))
    );
    // The name it already has changes nothing.
    assert_eq!(c.rename_send(1, 1_000, 3, "s1".into()), Ok(()));
}

#[test]
fn send_and_subscription_ids_never_meet() {
    let d = Dir::new("ids");
    let mut c = open_sends(&d, 2);
    assert_eq!(c.patch().sends[0].id, 1);
    let id = c.patch().next_id();
    assert_eq!(c.add(1, 1_000, sub(id, "Stream A", &[], None)), Ok(2));
    assert_eq!(c.add_send(1, 1_000, new_send("Second", &[1])), Ok(3));
    let id = c.patch().next_id();
    assert_eq!(c.add(1, 1_000, sub(id, "Stream B", &[], None)), Ok(4));
    c.remove_send(1, 1_000, 3).unwrap();
    c.remove(1, 1_000, 4).unwrap();
    assert_eq!(c.add_send(1, 1_000, new_send("Third", &[1])), Ok(5));
    // A subscription cannot be added on a send's id.
    assert!(c.add(1, 1_000, sub(5, "Stream C", &[], None)).is_err());
}

#[test]
fn a_failed_save_changes_nothing_for_every_send_edit() {
    type Edit = fn(&mut Core) -> Result<(), Refused>;
    let edits: [(&str, Edit); 7] = [
        ("add_send", |c| {
            c.add_send(9, 9_000, new_send("New", &[1])).map(|_| ())
        }),
        ("remove_send", |c| c.remove_send(9, 9_000, 1)),
        ("enable", |c| c.set_send_enabled(9, 9_000, 1, false)),
        ("rename", |c| c.rename_send(9, 9_000, 1, "New".into())),
        ("sources", |c| c.set_send_sources(9, 9_000, 1, vec![2])),
        ("input_device", |c| c.set_input_device(9_000, None)),
        ("inputs", |c| c.set_inputs(0, 9_000, vec!["x".into()])),
    ];
    for (name, edit) in edits {
        let d = Dir::new(&format!("sendfail-{name}"));
        let mut c = open_sends(&d, 2);
        if name == "inputs" {
            c.patch.inputs.clear();
            c.patch.sends.clear();
        }
        c.take_notices();
        let patch = c.patch().clone();
        fs::remove_dir_all(&d.0).unwrap();
        fs::write(&d.0, b"in the way").unwrap();
        let got = edit(&mut c);
        assert!(matches!(got, Err(Refused::NotSaved(_))), "{name}: {got:?}");
        assert_eq!(*c.patch(), patch, "{name}");
        assert!(c.take_notices().is_empty(), "{name}");
    }
}

#[test]
fn a_send_edit_is_a_notice_and_the_unknown_send_is_refused() {
    let d = Dir::new("sendnotice");
    let mut c = open_sends(&d, 2);
    c.take_notices();
    c.set_send_enabled(1, 1_000, 1, false).unwrap();
    assert!(c.take_notices().contains(&Notice::Sends));
    assert_eq!(
        c.set_send_enabled(1, 1_000, 99, true),
        Err(PatchError::UnknownId(99).into())
    );
    assert_eq!(
        c.remove_send(1, 1_000, 99),
        Err(PatchError::UnknownId(99).into())
    );
    assert!(c.take_notices().is_empty());
    assert!(c.rename_send(1, 1_000, 1, String::new()).is_err());
    assert!(c.rename_send(1, 1_000, 1, "tab\there".into()).is_err());
}

#[test]
fn inputs_are_set_only_while_empty_and_the_input_device_is_saved() {
    let d = Dir::new("inputs");
    let mut c = open_sends(&d, 0);
    assert_eq!(c.set_inputs(0, 1_000, vec![]), Ok(()));
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()])
        .unwrap();
    assert_eq!(saved(&d).inputs, vec!["In 1", "In 2"]);
    assert_eq!(
        c.set_inputs(0, 1_000, vec!["Other".into()]),
        Err(PatchError::InputsFixed.into())
    );
    // The same names again change nothing.
    assert_eq!(
        c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()]),
        Ok(())
    );
    assert_eq!(c.set_input_device(1_000, Some("Mic".into())), Ok(()));
    assert_eq!(saved(&d).input_device.as_deref(), Some("Mic"));
    let seen = c.history().since(0).len();
    assert_eq!(c.set_input_device(1_000, Some("Mic".into())), Ok(()));
    assert_eq!(c.history().since(0).len(), seen);
    assert!(c.set_input_device(1_000, Some("a\nb".into())).is_err());
    assert!(c.set_inputs(0, 1_000, vec![]).is_err());
}

#[test]
fn a_newer_version_is_unreadable() {
    let d = Dir::new("v3");
    let text = fs::read_to_string(open_sends_path(&d))
        .unwrap()
        .replace("version = 2", "version = 3");
    fs::write(d.file(), &text).unwrap();
    let mut c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty());
    assert!(c
        .history()
        .newest(5)
        .iter()
        .any(|e| e.line.contains("could not be read")));
    assert!(c.set_send_enabled(1, 1_000, 1, false).is_err());
    assert_eq!(fs::read_to_string(d.file()).unwrap(), text);
}

fn open_sends_path(d: &Dir) -> PathBuf {
    drop(open_sends(d, 2));
    d.file()
}

fn named_without_inputs(send_name: &str) -> NewPatch {
    NewPatch {
        input_device: None,
        inputs: Vec::new(),
        send_name: send_name.into(),
        ..new_patch(0)
    }
}

fn open_new(d: &Dir, new: NewPatch) -> Core {
    Core::open_with(
        Store::at(d.file()),
        None,
        new,
        SendRules::default(),
        true,
        0,
        1_000,
    )
}

fn says_about_inputs(c: &Core) -> usize {
    c.history()
        .since(0)
        .iter()
        .filter(|e| e.line.contains("input"))
        .count()
}

#[test]
fn a_new_store_opened_with_no_inputs_gets_no_send_says_nothing_and_stays_undecided() {
    let d = Dir::new("undecided");
    let c = open(&d);
    assert!(c.patch().sends.is_empty());
    assert!(!c.patch().default_send_decided);
    assert_eq!(says_about_inputs(&c), 0);
    assert!(fs::read_to_string(d.file())
        .unwrap()
        .contains("default_send_decided = false"));
    drop(c);
    let c = open(&d);
    assert!(!c.patch().default_send_decided);
    assert!(!saved(&d).default_send_decided);
    assert_eq!(says_about_inputs(&c), 0);
}

#[test]
fn the_default_send_appears_when_inputs_are_set_later_exactly_once() {
    let d = Dir::new("later");
    let mut c = open_new(&d, named_without_inputs("example-host"));
    assert!(c.patch().sends.is_empty() && !c.patch().default_send_decided);
    c.take_notices();
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into(), "In 3".into()])
        .unwrap();
    assert_eq!(c.patch().sends.len(), 1);
    let s = c.patch().sends[0].clone();
    assert_eq!(
        (s.name.as_str(), s.sources.clone(), s.id),
        ("example-host", vec![1, 2], 1)
    );
    assert!(c.patch().default_send_decided);
    assert!(c.take_notices().contains(&Notice::Sends));
    assert_eq!(saved(&d), *c.patch());
    // Again, and after a reload, there is still one.
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into(), "In 3".into()])
        .unwrap();
    drop(c);
    let c = open_new(&d, named_without_inputs("example-host"));
    assert_eq!(c.patch().sends, vec![s]);
}

#[test]
fn a_store_made_without_inputs_gets_its_default_send_when_a_later_open_knows_them() {
    let d = Dir::new("laterstart");
    drop(open(&d));
    let c = open_sends(&d, 2);
    assert_eq!(c.patch().sends.len(), 1);
    assert_eq!(c.patch().sends[0].sources, vec![1, 2]);
    assert_eq!(c.patch().inputs, vec!["In 1", "In 2"]);
    assert_eq!(c.patch().input_device.as_deref(), Some("Example Input"));
    assert!(saved(&d).default_send_decided);
    assert_eq!(saved(&d).sends.len(), 1);
}

#[test]
fn a_deleted_default_send_stays_deleted_when_inputs_arrive_later_and_across_reloads() {
    let d = Dir::new("deletedlater");
    let mut c = open_new(&d, named_without_inputs("example-host"));
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()])
        .unwrap();
    c.remove_send(1, 1_000, 1).unwrap();
    drop(c);
    let mut c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty());
    assert!(c.patch().default_send_decided);
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()])
        .unwrap();
    assert!(c.patch().sends.is_empty());
    drop(c);
    assert!(open_sends(&d, 2).patch().sends.is_empty());
}

#[test]
fn a_migrated_store_never_gets_a_default_send() {
    let d = Dir::new("migratednever");
    fs::write(d.file(), VERSION_1_FILE).unwrap();
    let mut c = open_sends(&d, 2);
    assert!(c.patch().default_send_decided);
    c.set_label(1, 1_000, 1, "Desk 2".into()).unwrap();
    assert!(saved(&d).default_send_decided);
    drop(c);
    let c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty());
    assert!(d.0.join("patch.toml.v1").exists());
}

#[test]
fn inputs_known_but_empty_decide_with_one_history_line() {
    let d = Dir::new("knownempty");
    let c = open_sends(&d, 0);
    assert!(c.patch().default_send_decided);
    assert_eq!(says_about_inputs(&c), 1);
    assert!(saved(&d).default_send_decided);
    drop(c);
    assert_eq!(says_about_inputs(&open_sends(&d, 0)), 0);

    // Told later, with the same effect, once.
    let d = Dir::new("knownemptylater");
    let mut c = open_new(&d, named_without_inputs("example-host"));
    c.set_inputs(0, 1_000, vec![]).unwrap();
    c.set_inputs(0, 1_000, vec![]).unwrap();
    assert!(c.patch().default_send_decided && c.patch().sends.is_empty());
    assert_eq!(says_about_inputs(&c), 1);
    assert!(saved(&d).default_send_decided);
}

fn history_lines(c: &Core) -> Vec<String> {
    c.history()
        .since(0)
        .iter()
        .map(|e| e.line.clone())
        .collect()
}

/// A temporary that is a folder makes every save of the patch fail, as root too.
fn block_saves(d: &Dir) {
    fs::create_dir_all(d.0.join("patch.toml.tmp")).unwrap();
}

fn allow_saves(d: &Dir) {
    fs::remove_dir(d.0.join("patch.toml.tmp")).unwrap();
}

#[test]
fn a_send_added_by_a_person_before_the_name_is_known_means_no_default_send() {
    let d = Dir::new("personfirst");
    let mut c = open_new(
        &d,
        NewPatch {
            send_name: String::new(),
            ..named_without_inputs("")
        },
    );
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()])
        .unwrap();
    assert!(c.patch().sends.is_empty() && !c.patch().default_send_decided);
    c.add_send(1, 1_000, new_send("Mine", &[2])).unwrap();
    drop(c);
    let c = open_sends(&d, 2);
    assert_eq!(c.patch().sends.len(), 1);
    assert_eq!(c.patch().sends[0].name, "Mine");
    assert!(c.patch().default_send_decided);
    assert!(saved(&d).default_send_decided);
    assert!(!history_lines(&c).iter().any(|l| l.contains("default send")));
}

#[test]
fn a_default_send_that_cannot_be_made_leaves_the_store_undecided_and_says_so() {
    let mut p = Patch::new("x", None, vec![]);
    p.inputs = vec!["In 1".into()];
    // The id counter is at its top, so no send can be added: not reachable through the
    // Core's edits (the settle step runs only with no send, and a name that is clean).
    p.last_id = u32::MAX;
    let lines = settle_default_send(&mut p, "host", true, &BTreeSet::new(), pick_start);
    assert!(!p.default_send_decided && p.sends.is_empty());
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("could not be made"), "{lines:?}");
}

#[test]
fn a_failed_save_at_open_leaves_memory_as_the_disk_and_the_next_start_makes_the_one_send() {
    // A new store.
    let d = Dir::new("openfail");
    block_saves(&d);
    let c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty() && !c.patch().default_send_decided);
    let lines = history_lines(&c);
    assert!(
        lines.iter().any(|l| l.contains("could not be saved")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("made the default send")),
        "{lines:?}"
    );
    drop(c);
    allow_saves(&d);
    let c = open_sends(&d, 2);
    assert_eq!(c.patch().sends.len(), 1);
    let first = c.patch().sends[0].clone();
    drop(c);
    assert_eq!(open_sends(&d, 2).patch().sends, vec![first]);

    // A store waiting for its inputs.
    let d = Dir::new("openfail2");
    drop(open(&d));
    block_saves(&d);
    let mut c = open_sends(&d, 2);
    assert!(c.patch().sends.is_empty() && !c.patch().default_send_decided);
    assert!(history_lines(&c)
        .iter()
        .any(|l| l.contains("could not be saved")));
    assert!(saved(&d).sends.is_empty());
    allow_saves(&d);
    // The next set_inputs (the same names are adopted only by a start): a start does it.
    drop(c);
    c = open_sends(&d, 2);
    assert_eq!(c.patch().sends.len(), 1);
    assert_eq!(saved(&d).sends, c.patch().sends);
}

#[test]
fn the_history_names_the_send_that_was_made() {
    let d = Dir::new("named");
    let c = open_sends(&d, 2);
    let s = &c.patch().sends[0];
    let lines = history_lines(&c);
    let line = lines
        .iter()
        .find(|l| l.contains("made the default send"))
        .unwrap();
    assert!(line.contains(&format!("\"{}\"", s.name)), "{line}");
    assert!(line.contains(&s.group.to_string()), "{line}");
}

#[test]
fn stored_inputs_keep_their_device_when_a_later_start_names_another() {
    let d = Dir::new("keepdevice");
    // Inputs known, name not: undecided, with a device and one input.
    let mut c = open_new(
        &d,
        NewPatch {
            input_device: Some("Device A".into()),
            inputs: vec!["Only".into()],
            send_name: String::new(),
            ..new_patch(0)
        },
    );
    assert!(!c.patch().default_send_decided);
    c.take_notices();
    drop(c);
    let c = open_new(
        &d,
        NewPatch {
            input_device: Some("Device B".into()),
            ..new_patch(3)
        },
    );
    assert_eq!(c.patch().input_device.as_deref(), Some("Device A"));
    assert_eq!(c.patch().inputs, vec!["Only"]);
    assert_eq!(c.patch().sends[0].sources, vec![1]);
}

#[test]
fn a_version_1_file_whose_copy_path_is_taken_says_so() {
    let d = Dir::new("v1taken");
    fs::write(d.0.join("patch.toml.v1"), b"not ours").unwrap();
    fs::write(d.file(), VERSION_1_FILE).unwrap();
    let mut c = open_sends(&d, 2);
    let lines = history_lines(&c);
    let line = lines.iter().find(|l| l.contains("version 1")).unwrap();
    assert!(
        line.contains("already exists") && !line.contains("kept as patch.toml.previous and"),
        "{line}"
    );
    c.set_label(1, 1_000, 1, "x".into()).unwrap();
    assert_eq!(fs::read(d.0.join("patch.toml.v1")).unwrap(), b"not ours");
}

// The send machine, held by the core.

/// A wired network, a PTP master followed, and an input device of two inputs.
fn ready_to_send(c: &mut Core, now_ms: u64) {
    c.send_link(now_ms, 1_000, LinkKind::Wired);
    c.send_clock(now_ms, 1_000, PtpState::Following);
    c.send_source(now_ms, 1_000, Some(2));
}

fn send_opens(acts: &[SendAction]) -> Vec<u32> {
    acts.iter()
        .filter_map(|a| match a {
            SendAction::Open { spec } => Some(spec.id),
            _ => None,
        })
        .collect()
}

#[test]
fn the_default_send_opens_once_the_network_clock_and_inputs_are_there() {
    let d = Dir::new("sendopens");
    let mut c = open_sends(&d, 2);
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::NoNetwork);
    assert!(c.take_send_actions().is_empty());
    c.take_notices();
    ready_to_send(&mut c, 10);
    let acts = c.take_send_actions();
    assert_eq!(send_opens(&acts), vec![1]);
    let SendAction::Open { spec } = &acts[0] else {
        panic!("{acts:?}");
    };
    let s = &c.patch().sends[0];
    assert_eq!(
        (spec.session_id, spec.group, spec.port, &spec.name),
        (s.session_id, s.group, s.port, &s.name)
    );
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::Opening);
    let notices = c.take_notices();
    assert!(notices.contains(&Notice::SendStatus(1)));
    assert!(history_lines(&c).iter().any(|l| l.contains("opening to")));
    c.send_report(
        20,
        1_000,
        1,
        SendReport {
            open: true,
            sent: 3,
            failed: 0,
            resyncs: 0,
            source_gaps: 0,
            sdp: None,
            died: None,
            generation: 1,
        },
    );
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::Sending);
}

#[test]
fn send_edits_reach_the_send_machine_and_only_open_close_and_resync_reach_the_runner() {
    let d = Dir::new("sendedits");
    let mut c = open_sends(&d, 2);
    ready_to_send(&mut c, 0);
    c.take_send_actions();
    c.rename_send(1, 1_000, 1, "Lectern".into()).unwrap();
    let acts = c.take_send_actions();
    assert_eq!(
        acts[0],
        SendAction::Close {
            id: 1,
            how: Close::LeaveAnnounced
        }
    );
    assert_eq!(send_opens(&acts), vec![1]);
    c.set_send_enabled(2, 1_000, 1, false).unwrap();
    assert_eq!(
        c.take_send_actions(),
        vec![SendAction::Close {
            id: 1,
            how: Close::Withdraw
        }]
    );
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::Disabled);
    let id = c.add_send(3, 1_000, new_send("Booth", &[2])).unwrap();
    assert_eq!(send_opens(&c.take_send_actions()), vec![id]);
    c.set_send_sources(4, 1_000, id, vec![1]).unwrap();
    assert_eq!(send_opens(&c.take_send_actions()), vec![id]);
    c.send_clock_changed(5, 1_000, ClockChange::Stepped);
    assert_eq!(c.take_send_actions(), vec![SendAction::Resync { id }]);
    c.remove_send(6, 1_000, id).unwrap();
    assert_eq!(
        c.take_send_actions(),
        vec![SendAction::Close {
            id,
            how: Close::Withdraw
        }]
    );
    assert!(c.send_state(id).is_none());
    // A refused edit tells the machine nothing.
    assert!(c.rename_send(7, 1_000, 1, String::new()).is_err());
    assert!(c.take_send_actions().is_empty());
}

#[test]
fn the_device_states_are_a_notice_and_a_line() {
    let d = Dir::new("senddevice");
    let mut c = open_sends(&d, 2);
    // At start the machine knows no input device, and a send is enabled.
    assert_eq!(c.device_states(), &[DeviceState::NoInputDevice]);
    assert!(c.take_notices().contains(&Notice::Device));
    c.send_source(0, 1_000, Some(2));
    assert!(c.device_states().is_empty());
    assert!(c.take_notices().contains(&Notice::Device));
    c.send_link(0, 1_000, LinkKind::Wireless);
    assert_eq!(c.device_states(), &[DeviceState::NeedsWiredNetwork]);
    assert!(c.take_notices().contains(&Notice::Device));
    assert!(history_lines(&c)
        .iter()
        .any(|l| l.contains("needs a wired network to send")));
    // Told again, nothing.
    c.send_link(0, 1_000, LinkKind::Wireless);
    assert!(c.take_notices().is_empty());
}

#[test]
fn the_core_tick_drives_the_send_stall_and_retry() {
    let d = Dir::new("sendtick");
    let mut c = open_sends(&d, 2);
    ready_to_send(&mut c, 0);
    c.take_send_actions();
    // A stall is judged from the runner's reports: flat ones, a pass apart, over STALL_MS.
    for t in (0..=STALL_MS).step_by(100) {
        c.tick(t, 1_000);
        c.send_report(
            t,
            1_000,
            1,
            SendReport {
                open: true,
                sent: 0,
                failed: 0,
                resyncs: 0,
                source_gaps: 0,
                sdp: None,
                died: None,
                generation: 1,
            },
        );
    }
    assert_eq!(
        c.take_send_actions(),
        vec![SendAction::Close {
            id: 1,
            how: Close::LeaveAnnounced
        }]
    );
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::Failed);
    c.tick(STALL_MS + RETRY_MS, 1_000);
    assert_eq!(send_opens(&c.take_send_actions()), vec![1]);
}

#[test]
fn the_send_rules_are_start_options_never_stored() {
    let d = Dir::new("sendrules");
    drop(open_sends(&d, 2));
    let before = fs::read(d.file()).unwrap();
    let rules = SendRules {
        allow_wifi: true,
        ..SendRules::default()
    };
    let mut c = Core::open_with(
        Store::at(d.file()),
        None,
        new_patch(2),
        rules,
        true,
        0,
        1_000,
    );
    c.send_source(0, 1_000, Some(2));
    c.send_link(0, 1_000, LinkKind::Wireless);
    let acts = c.take_send_actions();
    let SendAction::Open { spec } = &acts[0] else {
        panic!("{acts:?}");
    };
    assert_eq!(spec.clock, SendClock::Own);
    assert!(c.send_state(1).unwrap().flags.high_latency);
    drop(c);
    assert_eq!(fs::read(d.file()).unwrap(), before);
}

#[test]
fn a_default_send_made_when_inputs_arrive_is_told_to_the_send_machine() {
    let d = Dir::new("sendlate");
    let mut c = open_new(&d, named_without_inputs("example-host"));
    assert!(c.patch().sends.is_empty());
    ready_to_send(&mut c, 0);
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()])
        .unwrap();
    let id = c.patch().sends[0].id;
    assert_eq!(c.send_state(id).unwrap().fine, SendFine::Opening);
    assert_eq!(send_opens(&c.take_send_actions()), vec![id]);
}

fn announcement(key: &str, session_id: u64, group: Ipv4Addr) -> Announced {
    Announced {
        key: key.into(),
        session_id,
        group,
        port: SEND_PORT,
    }
}

#[test]
fn a_repicked_group_is_saved_free_of_announcements_and_reopens_the_send() {
    let d = Dir::new("repick");
    let mut c = open_sends(&d, 2);
    ready_to_send(&mut c, 0);
    c.take_send_actions();
    let old = c.patch().send(1).unwrap().clone();
    // Another origin takes the send's group and port: Conflict, and the address stays.
    c.send_announced(1, 1_000, announcement("sap other", 99, old.group));
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::Conflict);
    assert_eq!(c.patch().send(1).unwrap().group, old.group);
    for (i, n) in (1..=50u8).enumerate() {
        c.send_announced(
            1,
            1_000,
            announcement(
                &format!("k{i}"),
                200 + i as u64,
                Ipv4Addr::new(239, 69, 7, n),
            ),
        );
    }
    c.take_send_actions();
    c.take_notices();

    let group = c.repick_send_group(2, 2_000, 1).unwrap();
    assert_ne!(group, old.group);
    assert!(c.sends.announced_groups().iter().all(|g| *g != group));
    let file = saved(&d);
    let s = file.send(1).unwrap();
    // Only the group changes: uid, session, name, port and sources stay.
    assert_eq!(
        *s,
        SendStream {
            group,
            ..old.clone()
        }
    );
    assert_eq!(c.send_state(1).unwrap().fine, SendFine::Opening);
    let acts = c.take_send_actions();
    assert_eq!(send_opens(&acts), vec![1]);
    let SendAction::Open { spec } = acts
        .iter()
        .find(|a| matches!(a, SendAction::Open { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!((spec.group, spec.port), (group, SEND_PORT));
    assert!(c.take_notices().contains(&Notice::Sends));
    assert!(c.history().newest(5).iter().any(
        |e| e.subscription == 1 && e.line.contains(&format!("now sent to {group}:{SEND_PORT}"))
    ));

    // An unknown send, and a save that fails, change nothing.
    assert_eq!(
        c.repick_send_group(3, 3_000, 9),
        Err(Refused::Patch(PatchError::UnknownId(9)))
    );
    let before = c.patch().clone();
    break_folder(&d);
    assert!(matches!(
        c.repick_send_group(3, 3_000, 1),
        Err(Refused::NotSaved(_))
    ));
    assert_eq!(*c.patch(), before);
}

#[test]
fn a_new_send_is_given_a_group_no_announcement_uses() {
    let d = Dir::new("newgroup");
    let mut c = open_sends(&d, 2);
    // The default send has 239.69.x.y somewhere; announce the first 200 groups of the range.
    for i in 0..200u32 {
        let g = Ipv4Addr::new(239, 69, (i / 254) as u8, (i % 254) as u8 + 1);
        c.send_announced(
            0,
            1_000,
            announcement(&format!("k{i}"), 500 + u64::from(i), g),
        );
    }
    let taken = c.sends.announced_groups();
    assert_eq!(taken.len(), 200);
    // Picked from the start of the range, the first group past them that no send has.
    let s = make_send(c.patch(), new_send("Send", &[1]), &taken, &mut || 0);
    let default = c.patch().sends[0].group;
    let want = if default == Ipv4Addr::new(239, 69, 0, 201) {
        Ipv4Addr::new(239, 69, 0, 202)
    } else {
        Ipv4Addr::new(239, 69, 0, 201)
    };
    assert_eq!(s.group, want);
    // Through the core, with its own random start.
    for n in 0..10 {
        let id = c
            .add_send(1, 1_000, new_send(&format!("Send {n}"), &[1]))
            .unwrap();
        assert!(!taken.contains(&c.patch().send(id).unwrap().group));
    }
}

/// The groups 239.69.0.1 to 239.69.0.n, announced by other origins.
fn announce_first_groups(c: &mut Core, n: u8) {
    for i in 1..=n {
        let g = Ipv4Addr::new(239, 69, 0, i);
        c.send_announced(
            0,
            1_000,
            announcement(&format!("first {i}"), 900 + u64::from(i), g),
        );
    }
}

/// With the pick started at the range's first group, the first group past 239.69.0.1-5 that
/// no send has.
fn first_free_past_five(c: &Core) -> Ipv4Addr {
    (6..=20)
        .map(|n| Ipv4Addr::new(239, 69, 0, n))
        .find(|g| !c.patch().sends.iter().any(|s| s.group == *g))
        .unwrap()
}

#[test]
fn a_repick_from_a_fixed_start_passes_over_the_announced_groups() {
    let d = Dir::new("repick-fixed");
    let mut c = open_sends(&d, 2);
    c.set_random(|| 0);
    announce_first_groups(&mut c, 5);
    let want = first_free_past_five(&c);
    assert_eq!(c.repick_send_group(1, 1_000, 1).unwrap(), want);
    assert_eq!(saved(&d).send(1).unwrap().group, want);
}

#[test]
fn a_send_added_from_a_fixed_start_passes_over_the_announced_groups() {
    let d = Dir::new("add-fixed");
    let mut c = open_sends(&d, 2);
    c.set_random(|| 0);
    announce_first_groups(&mut c, 5);
    let want = first_free_past_five(&c);
    let id = c.add_send(1, 1_000, new_send("Desk", &[1])).unwrap();
    assert_eq!(c.patch().send(id).unwrap().group, want);
}

#[test]
fn a_default_send_made_when_inputs_arrive_passes_over_the_announced_groups() {
    let d = Dir::new("default-fixed");
    let mut c = open_new(&d, named_without_inputs("example-host"));
    c.set_random(|| 0);
    announce_first_groups(&mut c, 5);
    c.set_inputs(0, 1_000, vec!["In 1".into(), "In 2".into()])
        .unwrap();
    assert_eq!(c.patch().sends[0].group, Ipv4Addr::new(239, 69, 0, 6));
}

fn counted(packets: u64) -> Sample {
    Sample {
        session: 1,
        packets,
        feed: 1,
        margin_ms: Some(2.0),
        reach_frames: 32,
        rate: 48_000,
        packet_frames: 48,
        ..Sample::default()
    }
}

fn said(c: &Core, id: u32) -> Vec<String> {
    c.history()
        .since(0)
        .into_iter()
        .filter(|e| e.subscription == id)
        .map(|e| e.line)
        .collect()
}

#[test]
fn receive_counts_are_kept_and_said_when_it_stops_receiving_and_at_stop() {
    let d = Dir::new("counts");
    let s = stream("Stream A");
    let mut c = open(&d);
    c.add(0, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&s)))
        .unwrap();
    c.sample(100, 1_100, 1, &counted(0));
    c.report(100, 1_100, 1, heard(1));
    assert_eq!(c.state(1).unwrap().fine, Fine::Receiving);
    c.sample(2_100, 3_100, 1, &counted(2_000));
    c.report(2_100, 3_100, 1, heard(1));
    let counts = c.counters(1).expect("counted");
    assert_eq!(counts.since_receiving.received, 2_000);
    assert_eq!(counts.receiving_since_unix_ms, Some(1_100));
    // Counts for a subscription not in the patch are not kept.
    c.sample(2_100, 3_100, 9, &counted(5));
    assert_eq!(c.counters(9), None);

    c.set_enabled(2_200, 3_200, 1, false).unwrap();
    assert_eq!(
        said(&c, 1).last().map(String::as_str),
        Some(
            "stopped receiving after 2 s: 2000 packets received, 0 lost, 0 late, 0 reordered, \
             0 resyncs; no dropouts"
        )
    );
    c.stopping(2_300, 3_300);
    assert_eq!(
        said(&c, 1).last().map(String::as_str),
        Some(
            "the engine is stopping: since it started, 2000 packets received, 0 lost, 0 late, \
             0 reordered, 0 resyncs; no dropouts"
        )
    );
}

#[test]
fn a_stop_folded_into_the_rate_limit_is_said_by_a_tick_once_its_time_is_up() {
    let d = Dir::new("folded-stop");
    let s = stream("Stream A");
    let mut c = open(&d);
    c.add(0, 1_000, sub(1, "Stream A", &[(1, 1)], Some(&s)))
        .unwrap();
    let mut packets = 0;
    let mut run = |c: &mut Core, at: u64| {
        c.sample(at, 1_000 + at, 1, &counted(packets));
        c.report(at, 1_000 + at, 1, heard(1));
        packets += 1_000;
        c.sample(at + 1_000, 2_000 + at, 1, &counted(packets));
        c.report(at + 1_000, 2_000 + at, 1, heard(1));
        c.set_enabled(at + 1_100, 2_100 + at, 1, false).unwrap();
        c.set_enabled(at + 1_200, 2_200 + at, 1, true).unwrap();
    };
    run(&mut c, 100);
    run(&mut c, 2_000);
    let stops = |c: &Core| {
        said(c, 1)
            .iter()
            .filter(|l| l.starts_with("stopped receiving"))
            .count()
    };
    assert_eq!(stops(&c), 1);
    c.tick(9_000, 10_000);
    assert_eq!(stops(&c), 1);
    c.tick(12_000, 13_000);
    assert_eq!(stops(&c), 2, "{:?}", said(&c, 1));
}

fn history_for(c: &Core, id: u32) -> Vec<String> {
    c.history()
        .since(0)
        .iter()
        .filter(|e| e.subscription == id)
        .map(|e| e.line.clone())
        .collect()
}

#[test]
fn a_stream_left_out_is_said_for_the_engine_and_for_a_subscription_of_that_name_only() {
    let d = Dir::new("left-out");
    let mut c = open(&d);
    c.add(0, 1_000, sub(1, "Rack", &[(1, 1)], None)).unwrap();
    c.add(0, 1_000, sub(2, "Other", &[(2, 1)], None)).unwrap();
    c.take_actions();
    let before = c.state(1).unwrap().clone();

    c.left_out(2_000, "Rack", "\"Rack\" (port 5004) left out: too big");

    assert_eq!(
        history_for(&c, 0),
        ["\"Rack\" (port 5004) left out: too big"]
    );
    assert_eq!(
        history_for(&c, 1),
        [
            "missing",
            "not received: \"Rack\" (port 5004) left out: too big"
        ]
    );
    assert_eq!(history_for(&c, 2), ["missing"]);
    // It is not a stream found: nothing is joined and the state is what it was.
    assert!(c.take_actions().is_empty());
    assert_eq!(c.state(1).unwrap(), &before);
    assert_eq!(c.state(1).unwrap().fine, Fine::Missing);
}

#[test]
fn the_same_stream_left_out_again_is_said_once() {
    let d = Dir::new("left-out-twice");
    let mut c = open(&d);
    c.add(0, 1_000, sub(1, "Rack", &[(1, 1)], None)).unwrap();
    c.left_out(2_000, "Rack", "why");
    c.left_out(3_000, "Rack", "why");
    assert_eq!(history_for(&c, 0), ["why"]);
    assert_eq!(history_for(&c, 1), ["missing", "not received: why"]);
}

#[test]
fn a_stream_left_out_is_said_with_no_subscription_to_hear_it() {
    let d = Dir::new("left-out-none");
    let mut c = open(&d);
    c.left_out(2_000, "Rack", "why");
    assert_eq!(history_for(&c, 0), ["why"]);
}

#[test]
fn a_left_out_name_with_control_characters_cannot_forge_a_line() {
    let d = Dir::new("left-out-control");
    let mut c = open(&d);
    c.left_out(2_000, "Rack\n", "\"Rack\u{1b}[2J\" left out");
    assert!(history_for(&c, 0)[0].chars().all(|ch| !ch.is_control()));
}

#[test]
fn the_event_log_says_the_start_the_patch_file_and_each_change_with_its_source() {
    use crate::event_log::{Kind as EventKind, RouteChange, Source};
    let d = Dir::new("event-log");
    {
        let mut c = open(&d);
        let kinds: Vec<u16> = c.events().newest(10).map(|e| e.kind.number()).collect();
        assert_eq!(kinds, [1], "a new patch: only the start");
        c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
            .unwrap();
        c.set_enabled(2, 1_001, 1, false).unwrap();
        c.set_source(3, 1_002, 1, "Stream B".into(), None).unwrap();
        let e: Vec<_> = c.events().newest(3).cloned().collect();
        assert_eq!(e[0].source, Source::Aes70);
        assert_eq!(e[0].endpoint, 1);
        assert_eq!(
            e[0].kind,
            EventKind::RouteChanged {
                change: RouteChange::SourceSet,
                what: "subscription \"Stream B\"".into()
            }
        );
        assert!(matches!(
            e[1].kind,
            EventKind::RouteChanged {
                change: RouteChange::Disabled,
                ..
            }
        ));
        assert!(c.take_notices().contains(&Notice::Event(e[0].seq)));
        // A refused edit is not an event.
        let before = c.events().len();
        assert!(c.set_enabled(4, 1_003, 99, true).is_err());
        assert_eq!(c.events().len(), before);
        c.remove(5, 1_004, 1).unwrap();
        let last = c.events().newest(1).next().unwrap().clone();
        assert_eq!(last.kind.text(), "subscription \"Stream B\": removed");
        c.add(6, 1_005, sub(2, "Stream C", &[(1, 1)], None))
            .unwrap();
        c.stopping(7, 1_006);
        assert_eq!(
            c.events().newest(1).next().unwrap().kind,
            EventKind::EngineStopping
        );
    }
    // Opened again: what the file holds is said as loaded from it.
    let c = open(&d);
    let e: Vec<_> = c.events().newest(10).collect();
    assert_eq!(e.len(), 2);
    assert_eq!(e[0].source, Source::PatchFile);
    assert_eq!(
        e[0].kind.text(),
        "subscription \"Stream C\": in the patch file"
    );
    assert_eq!(e[1].kind, EventKind::EngineStarted);
}

#[test]
fn an_alert_is_a_history_line_an_event_and_a_notice() {
    let d = Dir::new("alert");
    let mut c = open(&d);
    c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    c.take_notices();
    // Never found: missing from the start, so silence after 5 s.
    for s in 0..=7u64 {
        c.tick(s * 1000, 1_000 + s * 1000);
    }
    let alerts = c.health().alerts().to_vec();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].endpoint, 1);
    let notices = c.take_notices();
    assert!(notices.contains(&Notice::Alerts));
    assert!(c
        .history()
        .since(0)
        .iter()
        .any(|l| l.subscription == 1 && l.line == "alert: silence: no packets"));
    let event = c.events().newest(1).next().unwrap();
    assert_eq!(event.kind.number(), 5);
    // Disabled: cleared at once, said both ways.
    c.set_enabled(8_000, 9_000, 1, false).unwrap();
    c.tick(9_000, 10_000);
    assert!(c.health().alerts().is_empty());
    assert!(c
        .history()
        .since(0)
        .iter()
        .any(|l| l.line == "alert cleared: silence: no packets"));
}

#[test]
fn a_leader_change_is_a_notice_and_a_full_patch_keeps_the_start_in_the_log() {
    use crate::network::{ClockRole, ClockState};
    use crate::patch::MAX_SUBSCRIPTIONS;
    let d = Dir::new("leader-notice");
    {
        let mut c = open(&d);
        let leader = |id: &str| ClockState {
            role: ClockRole::Following,
            locked: true,
            leader: Some(id.into()),
            ..ClockState::none(0)
        };
        c.set_clock(leader("00-1D-C1-FF-FE-12-34-56"));
        c.tick(0, 1_000);
        c.set_clock(leader("00-1D-C1-FF-FE-00-00-01"));
        c.tick(1_000, 2_000);
        c.take_notices();
        c.set_clock(leader("00-1D-C1-FF-FE-12-34-56"));
        c.tick(2_000, 3_000);
        assert!(
            c.take_notices().contains(&Notice::Alerts),
            "the alert's text changed"
        );
        for id in 1..=MAX_SUBSCRIPTIONS as u32 {
            c.add(3, 4_000, sub(id, &format!("Stream {id}"), &[], None))
                .unwrap();
        }
    }
    let c = open(&d);
    let e: Vec<_> = c.events().newest(crate::event_log::EVENT_LOG_LEN).collect();
    assert_eq!(e.len(), MAX_SUBSCRIPTIONS + 1);
    assert_eq!(
        e.last().unwrap().kind,
        crate::event_log::Kind::EngineStarted
    );
}
