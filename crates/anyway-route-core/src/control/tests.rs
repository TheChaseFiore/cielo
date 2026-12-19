// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The AES70 face, driven as a controller drives it: through bytes, with Peer, against a core
//! on a patch file in a temporary folder.

use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyway_control_device::model::{
    oca_media_transport_application as mta, oca_network_application as na,
    oca_subscription_manager as sm, EventId, MethodId, OcaClassID, OcaClassIdentification,
    OcaCounter, OcaCounterSet, OcaDeviceGenericState, OcaDeviceOperationalState, OcaEvent,
    OcaEventID, OcaIODirection, OcaMap, OcaMediaFrameFormat, OcaMediaStreamCastMode,
    OcaMediaStreamEndpoint, OcaMediaStreamEndpointCommand as Command,
    OcaMediaStreamEndpointState as EpState, OcaMediaStreamEndpointStatus, OcaMediaStreamMode,
    OcaMultiMap, OcaNotificationDeliveryMode, OcaPort, OcaPortID, OcaStatus, PropertyId,
};
use anyway_control_device::ocp1::{decode_pdu, from_bytes, to_bytes, Pdu, PropertyChangedRaw};
use anyway_control_device::testing::Peer;
use anyway_control_device::{Device, Handle};
use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::ptp::ClockIdentity;
use anyway_stream_proto::sdp::{RefClock, StreamInfo};

use super::adaptation::{self, Adaptation};
use super::extension::{
    self, DeviceStateEntry, EngineEntry, Extension, HistoryEntry, SendStateEntry, StateEntry,
    StreamSeenEntry,
};
use super::transport::{self, Transport};
use super::*;
use crate::core::{lock, Core, NewPatch, Shared};
use crate::network::{FoundEngine, SeenStream};
use crate::patch::{MapEntry, Patch, PathEntry, Subscription, SEND_PORT};
use crate::resolve::{Report, SecondPath, Sighting};
use crate::send_state::{Announced, LinkKind, PtpState, SendReport, SendRules};
use crate::store::{Loaded, Store};

struct Dir(PathBuf);
impl Dir {
    fn new(tag: &str) -> Dir {
        let d =
            std::env::temp_dir().join(format!("anyway-route-control-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_file(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn file(&self) -> PathBuf {
        self.0.join("patch.toml")
    }
    /// The folder goes, and a file takes its place, so the patch file cannot be written.
    fn break_it(&self) {
        fs::remove_dir_all(&self.0).unwrap();
        fs::write(&self.0, b"in the way").unwrap();
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_file(&self.0);
    }
}

fn open(d: &Dir) -> Shared {
    Arc::new(Mutex::new(Core::open(
        Store::at(d.file()),
        None,
        "Anyway Route test",
        None,
        (1..=4).map(|n| format!("Out {n}")).collect(),
        true,
        0,
        1_000,
    )))
}

fn saved(d: &Dir) -> Patch {
    match Store::at(d.file()).load() {
        Loaded::Patch(p) => p,
        _ => panic!("no patch in the file"),
    }
}

type Handles = (Handle<Transport>, Handle<Extension>);

/// A device for the core, its clock fixed, with a controller connected: the device, the
/// transport's and the extension's object numbers, the controller and the handles.
fn face(core: &Shared) -> (Device, u32, u32, Peer, Handles) {
    let Face {
        mut device,
        transport,
        extension,
    } = build(core.clone(), Arc::new(|| (5, 5_000)));
    let peer = Peer::connect(&mut device);
    (
        device,
        transport.ono(),
        extension.ono(),
        peer,
        (transport, extension),
    )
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

fn out(n: u16) -> OcaPortID {
    OcaPortID {
        direction: OcaIODirection::Output,
        index: n,
    }
}

/// An input endpoint for a stream, its map given as (stream channel, output) pairs.
fn endpoint(name: &str, map: &[(u16, u16)], set: u16) -> OcaMediaStreamEndpoint {
    OcaMediaStreamEndpoint {
        id_internal: 0,
        id_external: Vec::new(),
        direction: OcaIODirection::Input,
        user_label: format!("{name} label"),
        network_assignment_i_ds: Vec::new(),
        stream_mode_capability_i_ds: Vec::new(),
        clock_o_no: 0,
        channel_map_dynamic: true,
        channel_map: OcaMultiMap(map.iter().map(|&(c, o)| (c, out(o))).collect()),
        alignment_level: 0.0,
        current_stream_mode: transport::no_stream_mode(),
        security_type: anyway_control_device::model::OcaSecurityType::None,
        stream_cast_mode: anyway_control_device::model::OcaMediaStreamCastMode::Unknown,
        adaptation_data: adaptation::write(&Adaptation {
            name: name.to_string(),
            identity: None,
            sdp: None,
        }),
        redundant_set_id: set,
    }
}

fn add(
    p: &mut Peer,
    dev: &mut Device,
    t: u32,
    ep: &OcaMediaStreamEndpoint,
    state: EpState,
) -> Result<OcaMediaStreamEndpoint, OcaStatus> {
    p.call(dev, t, mta::ADD_ENDPOINT, &(ep.clone(), state))
        .map(|(e,)| e)
}

fn get_endpoints(p: &mut Peer, dev: &mut Device, t: u32) -> Vec<OcaMediaStreamEndpoint> {
    let (all,): (Vec<OcaMediaStreamEndpoint>,) = p.call(dev, t, mta::GET_ENDPOINTS, &()).unwrap();
    all
}

fn status(p: &mut Peer, dev: &mut Device, t: u32, id: u32) -> EpState {
    let (s,): (OcaMediaStreamEndpointStatus,) =
        p.call(dev, t, mta::GET_ENDPOINT_STATUS, &(id,)).unwrap();
    s.state
}

fn command(p: &mut Peer, dev: &mut Device, t: u32, id: u32, c: Command) -> Result<(), OcaStatus> {
    p.call(dev, t, mta::APPLY_ENDPOINT_COMMAND, &(id, c))
}

/// The map in the file, sorted, as (output, channel).
fn map_of(patch: &Patch, id: u32) -> Vec<(u16, u16)> {
    let mut m: Vec<(u16, u16)> = patch
        .get(id)
        .unwrap()
        .map
        .iter()
        .map(|e| (e.output, e.channel))
        .collect();
    m.sort();
    m
}

fn sub(id: u32, name: &str, map: &[(u16, u16)], sdp: Option<String>) -> Subscription {
    Subscription {
        id,
        label: format!("label {id}"),
        name: name.to_string(),
        identity: None,
        enabled: true,
        last_ptp: false,
        redundant_set: 0,
        map: map
            .iter()
            .map(|&(output, channel)| MapEntry { output, channel })
            .collect(),
        paths: vec![PathEntry { endpoint: id, sdp }],
    }
}

fn subscribe(p: &mut Peer, dev: &mut Device, emitter: u32, event: EventId) {
    let () = p
        .call(
            dev,
            anyway_control_device::model::object_numbers::SUBSCRIPTION_MANAGER,
            sm::ADD_SUBSCRIPTION2,
            &(
                OcaEvent {
                    emitter_o_no: emitter,
                    event_id: OcaEventID {
                        def_level: event.level,
                        event_index: event.index,
                    },
                },
                OcaNotificationDeliveryMode::Normal,
                Vec::<u8>::new(),
            ),
        )
        .unwrap();
}

const CHANGED: EventId = EventId { level: 1, index: 1 };

/// The (emitter, event, data) of every notification sent to a controller since it last looked.
fn notified(p: &mut Peer, dev: &mut Device) -> Vec<(u32, EventId, Vec<u8>)> {
    p.poll(dev);
    let mut all = Vec::new();
    for pdu in p.take_notifications() {
        if let Pdu::Notifications2(ns) = decode_pdu(&pdu).unwrap().pdu {
            for n in ns {
                all.push((n.emitter, n.event, n.data.to_vec()));
            }
        }
    }
    all
}

/// The properties whose change one emitter notified, in order.
fn changed(all: &[(u32, EventId, Vec<u8>)], emitter: u32) -> Vec<PropertyId> {
    all.iter()
        .filter(|(e, ev, _)| *e == emitter && *ev == CHANGED)
        .map(|(_, _, data)| PropertyChangedRaw::parse(data).unwrap().property)
        .collect()
}

#[test]
fn the_ports_are_the_patch_outputs() {
    let d = Dir::new("ports");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let (ports,): (Vec<OcaPort>,) = p.call(&mut dev, t, mta::GET_PORTS, &()).unwrap();
    let want: Vec<OcaPort> = (1..=4)
        .map(|n| OcaPort {
            owner: t,
            id: out(n),
            role: format!("Out {n}"),
        })
        .collect();
    assert_eq!(ports, want);
    let (name,): (String,) = p.call(&mut dev, t, mta::GET_PORT_NAME, &(out(3),)).unwrap();
    assert_eq!(name, "Out 3");
    for missing in [
        out(0),
        out(5),
        OcaPortID {
            direction: OcaIODirection::Input,
            index: 1,
        },
    ] {
        let got: Result<(String,), _> = p.call(&mut dev, t, mta::GET_PORT_NAME, &(missing,));
        assert_eq!(got, Err(OcaStatus::ParameterOutOfRange));
    }
    let (per_channel,): (u16,) = p
        .call(&mut dev, t, mta::GET_MAX_PORTS_PER_CHANNEL, &())
        .unwrap();
    assert_eq!(per_channel, 1);
    let (channels,): (u16,) = p
        .call(&mut dev, t, mta::GET_MAX_CHANNELS_PER_ENDPOINT, &())
        .unwrap();
    // One number for both directions: a subscription's 64 (a send takes 8).
    assert_eq!(channels, 64);
}

#[test]
fn the_transport_is_streams_in_the_root_block_and_the_rest_is_not_implemented() {
    let d = Dir::new("label");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let (label,): (String,) = p.call(&mut dev, t, na::GET_LABEL, &()).unwrap();
    assert_eq!(label, "Streams");
    let (owner,): (u32,) = p.call(&mut dev, t, na::GET_OWNER, &()).unwrap();
    assert_eq!(owner, 100);
    let path: (Vec<String>, Vec<u32>) = p.call(&mut dev, t, na::GET_PATH, &()).unwrap();
    assert_eq!(path, (vec!["Streams".to_string()], vec![t]));
    let (role,): (String,) = p
        .call(&mut dev, t, MethodId { level: 1, index: 5 }, &())
        .unwrap();
    assert_eq!(role, "Streams");
    let got: Result<(), _> = p.call(&mut dev, t, na::SET_LABEL, &("x".to_string(),));
    assert_eq!(got, Err(OcaStatus::NotImplemented));
    let got: Result<(OcaPortID,), _> = p.call(
        &mut dev,
        t,
        mta::ADD_PORT,
        &("x".to_string(), OcaIODirection::Output),
    );
    assert_eq!(got, Err(OcaStatus::NotImplemented));
}

#[test]
fn an_added_endpoint_is_in_the_file_and_in_get_endpoints() {
    let d = Dir::new("added");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let sdp = stream("Stream A").to_sdp();
    let mut ep = endpoint("Stream A", &[(1, 2), (1, 3), (2, 1)], 0);
    ep.adaptation_data = adaptation::write(&Adaptation {
        name: "Stream A".into(),
        identity: Some("unit-7".into()),
        sdp: Some(sdp.clone()),
    });
    let got = add(&mut p, &mut dev, t, &ep, EpState::Running).unwrap();
    assert_eq!(got.id_internal, 1);
    assert_eq!(got.id_external, b"unit-7".to_vec());
    assert_eq!(got.direction, OcaIODirection::Input);
    assert_eq!(got.user_label, "Stream A label");
    assert!(got.channel_map_dynamic);
    assert_eq!(
        got.channel_map,
        OcaMultiMap(vec![(1, out(2)), (1, out(3)), (2, out(1))])
    );
    assert_eq!(got.adaptation_data, ep.adaptation_data);
    assert_eq!(got.redundant_set_id, 0);
    assert_eq!(got.current_stream_mode.sampling_rate, 48_000.0);
    assert_eq!(got.current_stream_mode.channel_count, 2);

    let file = saved(&d);
    assert_eq!(file.subscriptions.len(), 1);
    let s = &file.subscriptions[0];
    assert_eq!(
        (s.id, s.name.as_str(), s.label.as_str()),
        (1, "Stream A", "Stream A label")
    );
    assert_eq!(s.identity.as_deref(), Some("unit-7"));
    assert!(s.enabled);
    assert_eq!(s.paths[0].sdp.as_deref(), Some(sdp.as_str()));
    assert_eq!(map_of(&file, 1), [(1, 2), (2, 1), (3, 1)]);

    assert_eq!(get_endpoints(&mut p, &mut dev, t), vec![got.clone()]);
    let (one,): (OcaMediaStreamEndpoint,) =
        p.call(&mut dev, t, mta::GET_ENDPOINT, &(1u32,)).unwrap();
    assert_eq!(one, got);
    let none: Result<(OcaMediaStreamEndpoint,), _> =
        p.call(&mut dev, t, mta::GET_ENDPOINT, &(9u32,));
    assert_eq!(none, Err(OcaStatus::ParameterOutOfRange));

    // Without a description the stream mode is the empty one; the external ID can carry the identity.
    let mut b = endpoint("Stream B", &[], 0);
    b.id_external = b"unit-8".to_vec();
    let got = add(&mut p, &mut dev, t, &b, EpState::Ready).unwrap();
    assert_eq!(got.id_internal, 2);
    assert_eq!(got.current_stream_mode, transport::no_stream_mode());
    assert_eq!(got.id_external, b"unit-8".to_vec());
    assert_eq!(
        saved(&d).subscriptions[1].identity.as_deref(),
        Some("unit-8")
    );
}

#[test]
fn an_endpoint_on_an_unknown_port_is_refused_and_not_stored() {
    let d = Dir::new("unknown-port");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let mut input_port = endpoint("Stream A", &[], 0);
    input_port.channel_map = OcaMultiMap(vec![(
        1,
        OcaPortID {
            direction: OcaIODirection::Input,
            index: 1,
        },
    )]);
    for ep in [
        endpoint("Stream A", &[(1, 5)], 0),
        endpoint("Stream A", &[(1, 1), (2, 0)], 0),
        input_port,
        // Channel 0, a channel past 64, and one output fed twice.
        endpoint("Stream A", &[(0, 1)], 0),
        endpoint("Stream A", &[(65, 1)], 0),
        endpoint("Stream A", &[(1, 1), (2, 1)], 0),
    ] {
        assert_eq!(
            add(&mut p, &mut dev, t, &ep, EpState::Running),
            Err(OcaStatus::ParameterOutOfRange),
            "{:?}",
            ep.channel_map
        );
    }
    assert!(saved(&d).subscriptions.is_empty());
    assert!(get_endpoints(&mut p, &mut dev, t).is_empty());
}

#[test]
fn an_output_endpoint_on_output_ports_is_refused() {
    let d = Dir::new("output");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let mut ep = endpoint("Stream A", &[(1, 1)], 0);
    ep.direction = OcaIODirection::Output;
    assert_eq!(
        add(&mut p, &mut dev, t, &ep, EpState::Running),
        Err(OcaStatus::ParameterOutOfRange)
    );
    assert!(saved(&d).subscriptions.is_empty());
}

#[test]
fn an_endpoint_without_a_stream_name_is_a_parameter_error() {
    let d = Dir::new("no-name");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    for data in [
        b"v=0\r\n".to_vec(),
        b"anyway-route-stream 1\nname: \n".to_vec(),
        Vec::new(),
    ] {
        let mut ep = endpoint("Stream A", &[(1, 1)], 0);
        ep.adaptation_data = data;
        assert_eq!(
            add(&mut p, &mut dev, t, &ep, EpState::Running),
            Err(OcaStatus::ParameterError)
        );
    }
    let mut ep = endpoint("Stream A", &[(1, 1)], 0);
    ep.id_external = vec![0xff];
    assert_eq!(
        add(&mut p, &mut dev, t, &ep, EpState::Running),
        Err(OcaStatus::ParameterError)
    );
    assert!(saved(&d).subscriptions.is_empty());
}

#[test]
fn a_second_endpoint_in_a_redundant_set_is_a_second_path() {
    let d = Dir::new("second");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let first = add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 7),
        EpState::Running,
    )
    .unwrap();
    assert_eq!((first.id_internal, first.redundant_set_id), (1, 7));
    let sdp_b = stream("Stream A").to_sdp();
    // Its own map, label and initial status are not used: the subscription's stand.
    let mut second = endpoint("Stream A", &[(2, 3)], 7);
    second.user_label = "Other label".into();
    second.adaptation_data = adaptation::write(&Adaptation {
        name: "Stream A".into(),
        identity: None,
        sdp: Some(sdp_b.clone()),
    });
    let got = add(&mut p, &mut dev, t, &second, EpState::NotReady).unwrap();
    assert_eq!(got.user_label, "Stream A label");
    assert!(saved(&d).subscriptions[0].enabled);
    assert_eq!(map_of(&saved(&d), 1), [(1, 1)]);
    assert_eq!((got.id_internal, got.redundant_set_id), (2, 7));
    assert_eq!(got.channel_map, OcaMultiMap(vec![(1, out(1))]));
    assert_eq!(got.adaptation_data, second.adaptation_data);

    let file = saved(&d);
    assert_eq!(file.subscriptions.len(), 1);
    let paths = &file.subscriptions[0].paths;
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[1].endpoint, 2);
    assert_eq!(paths[1].sdp.as_deref(), Some(sdp_b.as_str()));
    assert_eq!(file.subscriptions[0].redundant_set, 7);
    let ids: Vec<u32> = get_endpoints(&mut p, &mut dev, t)
        .iter()
        .map(|e| e.id_internal)
        .collect();
    assert_eq!(ids, [1, 2]);
    // Its description can be read, so it is played with the first: it reads as the
    // subscription does (Missing, so Ready).
    assert_eq!(status(&mut p, &mut dev, t, 2), EpState::Ready);
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Ready);
    let (statuses,): (OcaMap<u32, OcaMediaStreamEndpointStatus>,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_STATUSES, &())
        .unwrap();
    let states: Vec<(u32, EpState)> = statuses.0.iter().map(|(id, s)| (*id, s.state)).collect();
    assert_eq!(states, [(1, EpState::Ready), (2, EpState::Ready)]);

    // The set has both its paths: a third endpoint in it is refused, and nothing is stored.
    let before = saved(&d);
    assert_eq!(
        add(
            &mut p,
            &mut dev,
            t,
            &endpoint("Stream A", &[(1, 2)], 7),
            EpState::Running,
        ),
        Err(OcaStatus::ParameterOutOfRange)
    );
    assert_eq!(saved(&d), before);

    // Deleting the second path leaves the subscription with its first.
    let () = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(2u32,)).unwrap();
    let file = saved(&d);
    assert_eq!(file.subscriptions[0].paths.len(), 1);
    assert_eq!(file.subscriptions.len(), 1);
    let ids: Vec<u32> = get_endpoints(&mut p, &mut dev, t)
        .iter()
        .map(|e| e.id_internal)
        .collect();
    assert_eq!(ids, [1]);
}

#[test]
fn a_second_path_naming_another_stream_is_refused() {
    let d = Dir::new("second-other");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 7),
        EpState::Running,
    )
    .unwrap();
    let before = saved(&d);
    assert_eq!(
        add(
            &mut p,
            &mut dev,
            t,
            &endpoint("Stream B", &[(1, 1)], 7),
            EpState::Running,
        ),
        Err(OcaStatus::ParameterError)
    );
    assert_eq!(saved(&d), before);
}

#[test]
fn stop_and_disconnect_disables_and_connect_and_start_enables() {
    let d = Dir::new("enable");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Ready);

    command(&mut p, &mut dev, t, 1, Command::StopAndDisconnect).unwrap();
    assert!(!saved(&d).subscriptions[0].enabled);
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::NotReady);
    command(&mut p, &mut dev, t, 1, Command::ConnectAndStart).unwrap();
    assert!(saved(&d).subscriptions[0].enabled);
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Ready);

    for (c, enabled) in [
        (Command::Disconnect, false),
        (Command::Connect, true),
        (Command::Stop, false),
        (Command::Start, true),
        (Command::Stop, false),
        (Command::SetReady, true),
        (Command::Stop, false),
        (Command::None, false),
    ] {
        command(&mut p, &mut dev, t, 1, c).unwrap();
        assert_eq!(saved(&d).subscriptions[0].enabled, enabled, "{c:?}");
    }
    assert_eq!(
        command(&mut p, &mut dev, t, 9, Command::ConnectAndStart),
        Err(OcaStatus::ParameterOutOfRange)
    );

    // Added NotReady: stored disabled.
    let got = add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream B", &[], 0),
        EpState::NotReady,
    )
    .unwrap();
    assert!(!saved(&d).get(got.id_internal).unwrap().enabled);
    assert_eq!(
        status(&mut p, &mut dev, t, got.id_internal),
        EpState::NotReady
    );
}

#[test]
fn a_new_map_replaces_the_old_one_and_takes_outputs() {
    let d = Dir::new("map");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1), (2, 2)], 0),
        EpState::Running,
    )
    .unwrap();
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream B", &[(1, 3)], 0),
        EpState::Running,
    )
    .unwrap();
    let new_map = OcaMultiMap(vec![(1, out(2)), (2, out(3))]);
    let () = p
        .call(
            &mut dev,
            t,
            mta::SET_ENDPOINT_CHANNEL_MAP,
            &(2u32, new_map.clone()),
        )
        .unwrap();
    let file = saved(&d);
    assert_eq!(map_of(&file, 2), [(2, 1), (3, 2)]);
    assert_eq!(map_of(&file, 1), [(1, 1)]);
    let all = get_endpoints(&mut p, &mut dev, t);
    assert_eq!(all[0].channel_map, OcaMultiMap(vec![(1, out(1))]));
    assert_eq!(all[1].channel_map, new_map);
    let bad: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_CHANNEL_MAP,
        &(2u32, OcaMultiMap(vec![(1u16, out(9))])),
    );
    assert_eq!(bad, Err(OcaStatus::ParameterOutOfRange));
    let unknown: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_CHANNEL_MAP,
        &(9u32, OcaMultiMap(vec![(1u16, out(1))])),
    );
    assert_eq!(unknown, Err(OcaStatus::ParameterOutOfRange));
    assert_eq!(map_of(&saved(&d), 2), [(2, 1), (3, 2)]);
}

#[test]
fn the_label_and_the_adaptation_data_are_set_in_the_file() {
    let d = Dir::new("label-data");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    let () = p
        .call(
            &mut dev,
            t,
            mta::SET_ENDPOINT_USER_LABEL,
            &(1u32, "Stage".to_string()),
        )
        .unwrap();
    assert_eq!(saved(&d).subscriptions[0].label, "Stage");
    let sdp = stream("Stream Z").to_sdp();
    let data = adaptation::write(&Adaptation {
        name: "Stream Z".into(),
        identity: None,
        sdp: Some(sdp.clone()),
    });
    let () = p
        .call(
            &mut dev,
            t,
            mta::SET_ENDPOINT_ADAPTATION_DATA,
            &(1u32, data.clone()),
        )
        .unwrap();
    let s = saved(&d).subscriptions[0].clone();
    assert_eq!(s.name, "Stream Z");
    assert_eq!(s.paths[0].sdp.as_deref(), Some(sdp.as_str()));
    assert_eq!(get_endpoints(&mut p, &mut dev, t)[0].adaptation_data, data);
    let bad: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_ADAPTATION_DATA,
        &(1u32, b"nonsense".to_vec()),
    );
    assert_eq!(bad, Err(OcaStatus::ParameterError));
    let unknown: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_USER_LABEL,
        &(9u32, "x".to_string()),
    );
    assert_eq!(unknown, Err(OcaStatus::ParameterOutOfRange));
}

#[test]
fn a_deleted_endpoint_is_gone_from_the_file() {
    let d = Dir::new("delete");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    let () = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(1u32,)).unwrap();
    assert!(saved(&d).subscriptions.is_empty());
    assert!(get_endpoints(&mut p, &mut dev, t).is_empty());
    let again: Result<(), _> = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(1u32,));
    assert_eq!(again, Err(OcaStatus::ParameterOutOfRange));
}

fn report(counters: [u64; 4]) -> Report {
    Report {
        joined: false,
        packet_age_ms: None,
        playing: false,
        ptp: None,
        ptp_locked: false,
        ptp_usable: false,
        stream_clock_why: None,
        grandmaster_changed: false,
        failed: None,
        delay_ms: None,
        counters,
        second_path: SecondPath::None,
    }
}

#[test]
fn counters_come_from_the_state_and_a_reset_keeps_an_offset() {
    let d = Dir::new("counters");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    lock(&core).report(10, 10_000, 1, report([3, 1, 0, 2]));
    let (set,): (OcaCounterSet,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER_SET, &(1u32,))
        .unwrap();
    assert_eq!(set.id, 1u32.to_be_bytes().to_vec());
    let roles: Vec<&str> = set.counters.iter().map(|c| c.role.as_str()).collect();
    assert_eq!(
        roles,
        ["Lost packets", "Late packets", "Gaps played", "Resyncs"]
    );
    let values: Vec<u64> = set.counters.iter().map(|c| c.value).collect();
    assert_eq!(values, [3, 1, 0, 2]);
    let ids: Vec<u16> = set.counters.iter().map(|c| c.id).collect();
    assert_eq!(ids, [1, 2, 3, 4]);
    let (lost,): (OcaCounter,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER, &(1u32, 1u16))
        .unwrap();
    assert_eq!(lost.value, 3);
    let bad: Result<(OcaCounter,), _> =
        p.call(&mut dev, t, mta::GET_ENDPOINT_COUNTER, &(1u32, 5u16));
    assert_eq!(bad, Err(OcaStatus::ParameterOutOfRange));
    let unknown: Result<(OcaCounterSet,), _> =
        p.call(&mut dev, t, mta::GET_ENDPOINT_COUNTER_SET, &(9u32,));
    assert_eq!(unknown, Err(OcaStatus::ParameterOutOfRange));

    let () = p
        .call(&mut dev, t, mta::RESET_ENDPOINT_COUNTER_SET, &(1u32, 0u16))
        .unwrap();
    let (lost,): (OcaCounter,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER, &(1u32, 1u16))
        .unwrap();
    assert_eq!(lost.value, 0);
    lock(&core).report(11, 11_000, 1, report([5, 1, 0, 2]));
    let (sets,): (OcaMap<u32, OcaCounterSet>,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER_SETS, &())
        .unwrap();
    assert_eq!(sets.0.len(), 1);
    let values: Vec<u64> = sets.0[0].1.counters.iter().map(|c| c.value).collect();
    assert_eq!(values, [2, 0, 0, 0]);
    // The offset is not in the file.
    assert_eq!(saved(&d), *lock(&core).patch());
}

#[test]
fn an_edit_that_cannot_be_saved_answers_device_error() {
    let d = Dir::new("not-saved");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    let before = lock(&core).patch().clone();
    d.break_it();
    assert_eq!(
        add(
            &mut p,
            &mut dev,
            t,
            &endpoint("Stream B", &[(1, 2)], 0),
            EpState::Running
        ),
        Err(OcaStatus::DeviceError)
    );
    assert_eq!(
        command(&mut p, &mut dev, t, 1, Command::StopAndDisconnect),
        Err(OcaStatus::DeviceError)
    );
    let label: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_USER_LABEL,
        &(1u32, "Stage".to_string()),
    );
    assert_eq!(label, Err(OcaStatus::DeviceError));
    let map: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_CHANNEL_MAP,
        &(1u32, OcaMultiMap(vec![(1u16, out(2))])),
    );
    assert_eq!(map, Err(OcaStatus::DeviceError));
    let deleted: Result<(), _> = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(1u32,));
    assert_eq!(deleted, Err(OcaStatus::DeviceError));
    assert_eq!(*lock(&core).patch(), before);
    assert_eq!(get_endpoints(&mut p, &mut dev, t).len(), 1);
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Ready);
}

#[test]
fn subscribers_are_told_of_endpoints_statuses_and_history() {
    let d = Dir::new("told");
    let core = open(&d);
    let (mut dev, t, x, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, t, CHANGED);
    subscribe(&mut p, &mut dev, x, CHANGED);
    subscribe(&mut p, &mut dev, x, extension::EVENT_HISTORY_ADDED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);

    // An edit and a state change, through the core.
    lock(&core)
        .add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    lock(&core).found(
        2,
        2_000,
        Sighting {
            stream: stream("Stream A"),
            key: "sap 192.0.2.10 1".to_string(),
            identity: None,
            second: None,
        },
    );
    assert!(lock(&core).has_notices());
    assert!(
        notified(&mut p, &mut dev).is_empty(),
        "nothing before announce"
    );
    announce(&mut dev, handles, &core);
    assert!(!lock(&core).has_notices());
    let all = notified(&mut p, &mut dev);
    let on_transport = changed(&all, t);
    assert!(
        on_transport.contains(&mta::PROP_ENDPOINTS),
        "{on_transport:?}"
    );
    assert!(
        on_transport.contains(&mta::PROP_ENDPOINT_STATUSES),
        "{on_transport:?}"
    );
    assert_eq!(changed(&all, x), [extension::PROP_STATES]);
    let lines: Vec<HistoryEntry> = all
        .iter()
        .filter(|(e, ev, _)| *e == x && *ev == extension::EVENT_HISTORY_ADDED)
        .map(|(_, _, data)| from_bytes(data).unwrap())
        .collect();
    let want: Vec<HistoryEntry> = lock(&core)
        .history()
        .since(0)
        .into_iter()
        .filter(|e| e.unix_ms >= 1_000 && e.subscription == 1)
        .map(|e| HistoryEntry {
            seq: e.seq,
            unix_ms: e.unix_ms,
            endpoint: e.subscription,
            line: e.line,
        })
        .collect();
    assert!(!want.is_empty());
    assert_eq!(lines, want);

    // Told once: a second announce has nothing to say.
    announce(&mut dev, handles, &core);
    assert!(notified(&mut p, &mut dev).is_empty());
}

#[test]
fn a_controllers_own_edit_is_announced_once() {
    let d = Dir::new("once");
    let core = open(&d);
    let (mut dev, t, _, mut p, handles) = face(&core);
    let mut other = Peer::connect(&mut dev);
    subscribe(&mut p, &mut dev, t, CHANGED);
    subscribe(&mut other, &mut dev, t, CHANGED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);
    notified(&mut other, &mut dev);

    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    let own = notified(&mut p, &mut dev);
    let seen = notified(&mut other, &mut dev);
    for got in [&own, &seen] {
        let props = changed(got, t);
        assert_eq!(props, [mta::PROP_ENDPOINTS], "{props:?}");
    }
    let raw = PropertyChangedRaw::parse(&own[0].2).unwrap();
    let list: Vec<OcaMediaStreamEndpoint> = from_bytes(raw.value).unwrap();
    assert_eq!(list, get_endpoints(&mut p, &mut dev, t));

    // The core still has the edit's notice; announce raises the statuses only.
    assert!(lock(&core).has_notices());
    announce(&mut dev, handles, &core);
    let after = changed(&notified(&mut p, &mut dev), t);
    assert_eq!(after, [mta::PROP_ENDPOINT_STATUSES]);

    // A change made by local code is announced.
    lock(&core).set_label(3, 3_000, 1, "Stage".into()).unwrap();
    announce(&mut dev, handles, &core);
    assert_eq!(
        changed(&notified(&mut p, &mut dev), t),
        [mta::PROP_ENDPOINTS]
    );
}

#[test]
fn get_states_and_get_history_decode() {
    let d = Dir::new("states");
    let core = open(&d);
    let (mut dev, _, x, mut p, _) = face(&core);
    {
        let mut c = lock(&core);
        c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
            .unwrap();
        let mut b = sub(2, "Stream B", &[(2, 1)], None);
        b.identity = Some("unit-9".into());
        b.enabled = false;
        c.add(1, 1_000, b).unwrap();
        c.add_path(1, 1_000, 1, None).unwrap();
        c.report(
            2,
            2_000,
            1,
            Report {
                packet_age_ms: Some(500),
                delay_ms: Some(2.5),
                ..report([0; 4])
            },
        );
    }
    let (states,): (Vec<StateEntry>,) = p.call(&mut dev, x, extension::GET_STATES, &()).unwrap();
    assert_eq!(
        states,
        [
            StateEntry {
                endpoint: 1,
                fine: 1,
                flags: 32,
                name: "Stream A".into(),
                identity: String::new(),
                last_heard_unix_ms: 1_500,
                delay_ms: 2.5,
            },
            StateEntry {
                endpoint: 2,
                fine: 0,
                flags: 0,
                name: "Stream B".into(),
                identity: "unit-9".into(),
                last_heard_unix_ms: 0,
                delay_ms: 0.0,
            },
        ]
    );
    // The wire layout: id, state, flags, name, identity, last heard, delay.
    #[rustfmt::skip]
    let want: &[u8] = &[
        0, 0, 0, 2,                     // endpoint 2
        0,                              // Disabled
        0, 0,                           // no flags
        0, 8, b'S', b't', b'r', b'e', b'a', b'm', b' ', b'B',
        0, 6, b'u', b'n', b'i', b't', b'-', b'9',
        0, 0, 0, 0, 0, 0, 0, 0,         // never heard
        0, 0, 0, 0,                     // no delay
    ];
    assert_eq!(to_bytes(&states[1]).unwrap(), want);

    let (lines,): (Vec<HistoryEntry>,) = p
        .call(&mut dev, x, extension::GET_HISTORY, &(2u16,))
        .unwrap();
    let newest = lock(&core).history().newest(2);
    assert_eq!(lines.len(), 2);
    assert!(lines[0].seq > lines[1].seq);
    for (got, e) in lines.iter().zip(&newest) {
        assert_eq!(
            (got.seq, got.unix_ms, got.endpoint, got.line.as_str()),
            (e.seq, e.unix_ms, e.subscription, e.line.as_str())
        );
    }
    let (all,): (Vec<HistoryEntry>,) = p
        .call(&mut dev, x, extension::GET_HISTORY, &(u16::MAX,))
        .unwrap();
    assert_eq!(all.len(), lock(&core).history().since(0).len());
    let none: Result<(Vec<HistoryEntry>,), _> = p.call(&mut dev, x, extension::GET_HISTORY, &());
    assert_eq!(none, Err(OcaStatus::ParameterError));
}

#[test]
fn a_subscription_with_no_state_yet_reads_missing() {
    let state = extension::state_entry(&sub(4, "Stream D", &[], None), None);
    assert_eq!((state.endpoint, state.fine, state.flags), (4, 1, 0));
}

#[test]
fn the_extension_has_a_proprietary_class_id_and_is_an_agent() {
    let d = Dir::new("class");
    let core = open(&d);
    let (mut dev, _, x, mut p, _) = face(&core);
    let (id,): (OcaClassIdentification,) = p
        .call(&mut dev, x, MethodId { level: 1, index: 1 }, &())
        .unwrap();
    let o = ORGANISATION_ID;
    assert_eq!(
        id.class_id,
        OcaClassID(vec![
            1,
            2,
            0xFFFF,
            u16::from(o[0]),
            (u16::from(o[1]) << 8) | u16::from(o[2]),
            1
        ])
    );
    assert_eq!(id.class_version, 4);
    assert_eq!(dev.tree().role(x), Some("Anyway Route"));
    let (label,): (String,) = p
        .call(&mut dev, x, MethodId { level: 2, index: 1 }, &())
        .unwrap();
    assert_eq!(label, "Anyway Route");
    let none: Result<(), _> = p.call(
        &mut dev,
        x,
        MethodId {
            level: 3,
            index: 15,
        },
        &(),
    );
    assert_eq!(none, Err(OcaStatus::BadMethod));
}

fn seen(name: &str, host: [u8; 4], group: [u8; 4], session: u64) -> SeenStream {
    SeenStream {
        name: name.into(),
        origin: Ipv4Addr::from(host),
        session_id: session,
        host: std::net::IpAddr::V4(Ipv4Addr::from(host)),
        destination: Ipv4Addr::from(group),
        port: SEND_PORT,
        channels: 2,
        encoding: "L24",
        sample_rate: 48_000,
        packet_time_us: 1_000,
    }
}

fn streams_seen(p: &mut Peer, dev: &mut Device, x: u32) -> Vec<StreamSeenEntry> {
    let (list,): (Vec<StreamSeenEntry>,) =
        p.call(dev, x, extension::GET_STREAMS_SEEN, &()).unwrap();
    list
}

#[test]
fn the_streams_seen_are_read_and_raised_with_the_engines_own_marked() {
    let d = Dir::new("streams-seen");
    let core = open_sending(&d);
    let (mut dev, t, x, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, x, CHANGED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);
    assert!(streams_seen(&mut p, &mut dev, x).is_empty());

    lock(&core).seen_announced(
        "sap 192.0.2.20 7",
        vec![seen("Studio", [192, 0, 2, 20], [239, 69, 3, 4], 7)],
    );
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    assert_eq!(changed(&all, x), [extension::PROP_STREAMS_SEEN]);
    let studio = StreamSeenEntry {
        name: "Studio".into(),
        origin: "192.0.2.20".into(),
        session_id: 7,
        host: "192.0.2.20".into(),
        destination: format!("239.69.3.4:{SEND_PORT}"),
        channels: 2,
        encoding: "L24".into(),
        sample_rate: 48_000,
        packet_time_us: 1_000,
        own: false,
    };
    assert_eq!(
        streams_seen(&mut p, &mut dev, x),
        std::slice::from_ref(&studio)
    );
    let raised = all
        .iter()
        .find(|(e, ev, _)| *e == x && *ev == CHANGED)
        .map(|(_, _, data)| PropertyChangedRaw::parse(data).unwrap())
        .unwrap();
    let list: Vec<StreamSeenEntry> = from_bytes(raised.value).unwrap();
    assert_eq!(list, std::slice::from_ref(&studio), "raised with the list");

    // The same again is not raised again.
    lock(&core).seen_announced(
        "sap 192.0.2.20 7",
        vec![seen("Studio", [192, 0, 2, 20], [239, 69, 3, 4], 7)],
    );
    announce(&mut dev, handles, &core);
    assert!(changed(&notified(&mut p, &mut dev), x).is_empty());

    // A send of this engine, heard announced, is its own: by session id, group and port.
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1, 2]),
        EpState::Running,
    )
    .unwrap();
    let mine = saved(&d).sends[0].clone();
    lock(&core).seen_announced(
        "sap 192.0.2.10 mine",
        vec![SeenStream {
            destination: mine.group,
            ..seen("Stage mix", [192, 0, 2, 10], [0, 0, 0, 0], mine.session_id)
        }],
    );
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    assert!(changed(&all, x).contains(&extension::PROP_STREAMS_SEEN));
    let list = streams_seen(&mut p, &mut dev, x);
    let own: Vec<(&str, bool)> = list.iter().map(|s| (s.name.as_str(), s.own)).collect();
    assert_eq!(own, [("Stage mix", true), ("Studio", false)]);

    // Withdrawn, it goes.
    lock(&core).seen_withdrawn("sap 192.0.2.20 7");
    announce(&mut dev, handles, &core);
    assert!(changed(&notified(&mut p, &mut dev), x).contains(&extension::PROP_STREAMS_SEEN));
    let names: Vec<String> = streams_seen(&mut p, &mut dev, x)
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["Stage mix"]);
}

#[test]
fn the_engines_found_are_read_and_raised_and_the_web_url_is_read() {
    let d = Dir::new("engines");
    let core = open(&d);
    let (mut dev, _, x, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, x, CHANGED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);
    let engines = |p: &mut Peer, dev: &mut Device| -> Vec<EngineEntry> {
        let (list,): (Vec<EngineEntry>,) = p.call(dev, x, extension::GET_ENGINES, &()).unwrap();
        list
    };
    assert!(engines(&mut p, &mut dev).is_empty());
    let (url,): (String,) = p.call(&mut dev, x, extension::GET_WEB_URL, &()).unwrap();
    assert_eq!(url, "", "no web listener");

    let kitchen = FoundEngine {
        name: "Kitchen".into(),
        ws_url: "ws://192.0.2.11:8080/".into(),
        address: "192.0.2.11:65000".into(),
    };
    lock(&core).set_engines(vec![kitchen.clone()]);
    announce(&mut dev, handles, &core);
    assert_eq!(
        changed(&notified(&mut p, &mut dev), x),
        [extension::PROP_ENGINES]
    );
    assert_eq!(
        engines(&mut p, &mut dev),
        [EngineEntry {
            name: "Kitchen".into(),
            ws_url: "ws://192.0.2.11:8080/".into(),
            address: "192.0.2.11:65000".into(),
        }]
    );
    // The same list again is not raised; an empty one is.
    lock(&core).set_engines(vec![kitchen]);
    announce(&mut dev, handles, &core);
    assert!(changed(&notified(&mut p, &mut dev), x).is_empty());
    lock(&core).set_engines(Vec::new());
    announce(&mut dev, handles, &core);
    assert_eq!(
        changed(&notified(&mut p, &mut dev), x),
        [extension::PROP_ENGINES]
    );

    lock(&core).set_web_url("http://192.0.2.10:8080/".into());
    let (url,): (String,) = p.call(&mut dev, x, extension::GET_WEB_URL, &()).unwrap();
    assert_eq!(url, "http://192.0.2.10:8080/");
}

#[test]
fn adaptation_data_round_trips_and_rejects_other_text() {
    for a in [
        Adaptation {
            name: "Stream A".into(),
            identity: None,
            sdp: None,
        },
        Adaptation {
            name: " Stage left: 1 ".into(),
            identity: Some("unit-7".into()),
            sdp: None,
        },
        Adaptation {
            name: "Stream A".into(),
            identity: Some("unit-7".into()),
            sdp: Some(stream("Stream A").to_sdp()),
        },
        Adaptation {
            name: "Stream A".into(),
            identity: None,
            sdp: Some("v=0\r\ns=Stream A\r\n".into()),
        },
    ] {
        assert_eq!(adaptation::parse(&adaptation::write(&a)), Ok(a.clone()));
    }
    assert_eq!(
        adaptation::write(&Adaptation {
            name: "Stream A".into(),
            identity: Some("unit-7".into()),
            sdp: Some("v=0\r\n".into()),
        }),
        b"anyway-route-stream 1\nname: Stream A\nidentity: unit-7\n\nv=0\r\n".to_vec()
    );
    // Header lines may end in CRLF.
    assert_eq!(
        adaptation::parse(b"anyway-route-stream 1\r\nname: Stream A\r\n"),
        Ok(Adaptation {
            name: "Stream A".into(),
            identity: None,
            sdp: None,
        })
    );
    for bad in [
        &b""[..],
        b"\xff\xfe",
        b"v=0\r\ns=Stream A\r\n",
        b"anyway-route-stream 2\nname: Stream A\n",
        b"anyway-route-stream 1\n",
        b"anyway-route-stream 1\nname: \n",
        b"anyway-route-stream 1\nidentity: x\nname: Stream A\n",
        b"anyway-route-stream 1\nname: Stream A\ncolour: blue\n",
        b"anyway-route-stream 1\nname: Stream A\nidentity: x\nidentity: y\n",
        b"anyway-route-stream 1\nname: Stream A\nidentity: \n",
    ] {
        assert!(
            adaptation::parse(bad).is_err(),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn text_over_the_limits_is_refused_and_not_stored() {
    use crate::patch::{MAX_SDP, MAX_TEXT};
    let d = Dir::new("limits");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let long = "x".repeat(MAX_TEXT + 1);
    let data = |name: &str, identity: Option<&str>, sdp: Option<String>| {
        adaptation::write(&Adaptation {
            name: name.into(),
            identity: identity.map(str::to_string),
            sdp,
        })
    };
    let ok = endpoint("Stream A", &[(1, 1)], 0);
    let mut cases: Vec<(&str, OcaMediaStreamEndpoint, OcaStatus)> = Vec::new();
    let mut e = ok.clone();
    e.adaptation_data = data(&long, None, None);
    cases.push(("name", e, OcaStatus::ParameterOutOfRange));
    let mut e = ok.clone();
    e.user_label = long.clone();
    cases.push(("label", e, OcaStatus::ParameterOutOfRange));
    let mut e = ok.clone();
    e.adaptation_data = data("Stream A", Some(&long), None);
    cases.push(("identity", e, OcaStatus::ParameterOutOfRange));
    let mut e = ok.clone();
    e.id_external = long.clone().into_bytes();
    cases.push(("external id", e, OcaStatus::ParameterOutOfRange));
    let mut e = ok.clone();
    e.adaptation_data = data("Stream A", None, Some("v".repeat(MAX_SDP + 1)));
    cases.push(("sdp", e, OcaStatus::ParameterOutOfRange));
    let mut e = ok.clone();
    e.adaptation_data = data("Stream\tA", None, None);
    cases.push(("name with a tab", e, OcaStatus::ParameterError));
    let mut e = ok.clone();
    e.adaptation_data = data("Stream\rA", None, None);
    cases.push(("name with a carriage return", e, OcaStatus::ParameterError));
    let mut e = ok.clone();
    e.user_label = "Two\nlines".into();
    cases.push(("label with a newline", e, OcaStatus::ParameterError));
    let mut e = ok.clone();
    e.id_external = b"unit\n7".to_vec();
    cases.push(("identity with a newline", e, OcaStatus::ParameterError));
    for (what, e, want) in cases {
        assert_eq!(
            add(&mut p, &mut dev, t, &e, EpState::Running),
            Err(want),
            "{what}"
        );
        assert!(saved(&d).subscriptions.is_empty(), "{what}");
    }

    // At the limits it is taken; edits past them are refused and change nothing.
    let mut e = ok.clone();
    let most = "\u{1F3B5}".repeat(MAX_TEXT);
    e.user_label = most.clone();
    e.adaptation_data = data(&most, Some(&most), Some("v".repeat(MAX_SDP)));
    add(&mut p, &mut dev, t, &e, EpState::Running).unwrap();
    let before = saved(&d);
    let label: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_USER_LABEL,
        &(1u32, long.clone()),
    );
    assert_eq!(label, Err(OcaStatus::ParameterOutOfRange));
    let label: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_USER_LABEL,
        &(1u32, "a\nb".to_string()),
    );
    assert_eq!(label, Err(OcaStatus::ParameterError));
    let source: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_ADAPTATION_DATA,
        &(1u32, data("Stream A", None, Some("v".repeat(MAX_SDP + 1)))),
    );
    assert_eq!(source, Err(OcaStatus::ParameterOutOfRange));
    let source: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_ADAPTATION_DATA,
        &(1u32, data(&long, None, None)),
    );
    assert_eq!(source, Err(OcaStatus::ParameterOutOfRange));
    assert_eq!(saved(&d), before);
}

/// The largest patch the limits allow: 32 subscriptions, each with two paths, every text at
/// MAX_TEXT four-byte characters, every description MAX_SDP bytes, 64 outputs each fed. Per
/// endpoint: label 1020 bytes, external ID 1020, adaptation data (name 1020, identity 1020,
/// description 4096, about 40 of header), map 64 x 5, about 70 of fixed fields: about 8.6 KB;
/// 64 endpoints: about 550 KB, well under anyway-control-device's 1 MiB queue and PDU limits.
#[test]
fn the_largest_patch_answers_get_endpoints_under_a_mebibyte() {
    use crate::patch::{MAX_SDP, MAX_SUBSCRIPTIONS, MAX_TEXT};
    let d = Dir::new("largest");
    let most = "\u{1F3B5}".repeat(MAX_TEXT);
    let core = Arc::new(Mutex::new(Core::open(
        Store::at(d.file()),
        None,
        "Anyway Route test",
        None,
        (0..64).map(|_| most.clone()).collect(),
        true,
        0,
        1_000,
    )));
    let (mut dev, t, _, mut p, _) = face(&core);
    {
        let mut c = lock(&core);
        for n in 0..MAX_SUBSCRIPTIONS as u32 {
            let id = c.patch().next_id();
            let mut s = sub(id, &most, &[], Some("v".repeat(MAX_SDP)));
            s.label = most.clone();
            s.identity = Some(most.clone());
            // Each fed from every output it can have: the last one added takes them all.
            if n == MAX_SUBSCRIPTIONS as u32 - 1 {
                s.map = (1..=64)
                    .map(|o| MapEntry {
                        output: o,
                        channel: 1,
                    })
                    .collect();
            }
            c.add(1, 1_000, s).unwrap();
            c.add_path(1, 1_000, id, Some("v".repeat(MAX_SDP))).unwrap();
        }
    }
    let all = get_endpoints(&mut p, &mut dev, t);
    assert_eq!(all.len(), 2 * MAX_SUBSCRIPTIONS);
    let bytes = to_bytes(&all).unwrap().len();
    // Generous for the maps: as if every endpoint had all 64 outputs.
    let worst = bytes + 2 * MAX_SUBSCRIPTIONS * 64 * 5;
    assert!(worst < 640 * 1024, "{worst} bytes");
}

#[test]
fn an_endpoint_whose_stream_has_too_many_channels_is_refused_and_not_stored() {
    let d = Dir::new("wide");
    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let wide = StreamInfo {
        channels: transport::MAX_CHANNELS + 1,
        ..stream("Stream W")
    };
    let mut ep = endpoint("Stream W", &[(1, 1)], 0);
    ep.adaptation_data = adaptation::write(&Adaptation {
        name: "Stream W".into(),
        identity: None,
        sdp: Some(wide.to_sdp()),
    });
    let got = add(&mut p, &mut dev, t, &ep, EpState::Ready);
    assert_eq!(got.err(), Some(OcaStatus::ParameterOutOfRange));
    assert!(saved(&d).subscriptions.is_empty());
    // Nor can an endpoint be pointed at one.
    let ep = add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Ready,
    )
    .unwrap();
    let data = adaptation::write(&Adaptation {
        name: "Stream W".into(),
        identity: None,
        sdp: Some(wide.to_sdp()),
    });
    let got: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_ADAPTATION_DATA,
        &(ep.id_internal, data),
    );
    assert_eq!(got, Err(OcaStatus::ParameterOutOfRange));
    assert_eq!(saved(&d).get(ep.id_internal).unwrap().name, "Stream A");
    // At the most, it is taken.
    let most = StreamInfo {
        channels: transport::MAX_CHANNELS,
        ..stream("Stream M")
    };
    let mut ep = endpoint("Stream M", &[(1, 2)], 0);
    ep.adaptation_data = adaptation::write(&Adaptation {
        name: "Stream M".into(),
        identity: None,
        sdp: Some(most.to_sdp()),
    });
    assert!(add(&mut p, &mut dev, t, &ep, EpState::Ready).is_ok());
}

#[test]
fn a_device_name_set_over_aes70_is_saved_in_the_patch() {
    use anyway_control_device::model::object_numbers::DEVICE_MANAGER;
    let d = Dir::new("device-name");
    let core = open(&d);
    let (mut dev, _, _, mut p, _) = face(&core);
    let get = MethodId { level: 3, index: 4 };
    let set = MethodId { level: 3, index: 5 };
    let (name,): (String,) = p.call(&mut dev, DEVICE_MANAGER, get, &()).unwrap();
    assert_eq!(name, "Anyway Route test");
    let done: Result<(), _> = p.call(&mut dev, DEVICE_MANAGER, set, &("Stage left".to_string(),));
    assert_eq!(done, Ok(()));
    let (name,): (String,) = p.call(&mut dev, DEVICE_MANAGER, get, &()).unwrap();
    assert_eq!(name, "Stage left");
    assert_eq!(saved(&d).name, "Stage left");
    assert_eq!(lock(&core).patch().name, "Stage left");
    let core = lock(&core);
    let last = core.history().newest(1).pop().expect("a history line");
    assert_eq!(
        last.line,
        "the engine is now named \"Stage left\" (was \"Anyway Route test\"); saved"
    );
}

#[test]
fn a_device_name_the_patch_cannot_hold_is_refused_and_not_saved() {
    use anyway_control_device::model::object_numbers::DEVICE_MANAGER;
    let d = Dir::new("device-name-bad");
    let core = open(&d);
    let (mut dev, _, _, mut p, _) = face(&core);
    let get = MethodId { level: 3, index: 4 };
    let set = MethodId { level: 3, index: 5 };
    for (bad, status) in [
        ("", OcaStatus::ParameterError),
        ("   ", OcaStatus::ParameterError),
        ("two\nlines", OcaStatus::ParameterError),
    ] {
        let got: Result<(), _> = p.call(&mut dev, DEVICE_MANAGER, set, &(bad.to_string(),));
        assert_eq!(got, Err(status), "{bad:?}");
    }
    let long: Result<(), _> = p.call(&mut dev, DEVICE_MANAGER, set, &("x".repeat(256),));
    assert_eq!(long, Err(OcaStatus::ParameterOutOfRange));
    // The manager's other settable items are not Anyway Route's.
    let role: Result<(), _> = p.call(
        &mut dev,
        DEVICE_MANAGER,
        MethodId { level: 3, index: 8 },
        &("Monitor".to_string(),),
    );
    assert_eq!(role, Err(OcaStatus::NotImplemented));
    let (name,): (String,) = p.call(&mut dev, DEVICE_MANAGER, get, &()).unwrap();
    assert_eq!(name, "Anyway Route test");
    assert_eq!(saved(&d).name, "Anyway Route test");
}

#[test]
fn a_device_name_that_cannot_be_saved_answers_device_error_and_is_not_kept() {
    use anyway_control_device::model::object_numbers::DEVICE_MANAGER;
    let d = Dir::new("device-name-not-saved");
    let core = open(&d);
    let (mut dev, _, _, mut p, _) = face(&core);
    let get = MethodId { level: 3, index: 4 };
    let set = MethodId { level: 3, index: 5 };
    d.break_it();
    let got: Result<(), _> = p.call(&mut dev, DEVICE_MANAGER, set, &("Stage left".to_string(),));
    assert_eq!(got, Err(OcaStatus::DeviceError));
    let (name,): (String,) = p.call(&mut dev, DEVICE_MANAGER, get, &()).unwrap();
    assert_eq!(name, "Anyway Route test");
    assert_eq!(lock(&core).patch().name, "Anyway Route test");
}

#[test]
fn setting_the_device_name_it_already_has_writes_no_history() {
    use anyway_control_device::model::object_numbers::DEVICE_MANAGER;
    let d = Dir::new("device-name-same");
    let core = open(&d);
    let (mut dev, _, _, mut p, _) = face(&core);
    let set = MethodId { level: 3, index: 5 };
    let before = lock(&core).history().newest(1);
    let got: Result<(), _> = p.call(
        &mut dev,
        DEVICE_MANAGER,
        set,
        &("Anyway Route test".to_string(),),
    );
    assert_eq!(got, Ok(()));
    assert_eq!(lock(&core).history().newest(1), before);
}

#[test]
fn the_extensions_label_cannot_be_set() {
    let d = Dir::new("ext-label");
    let core = open(&d);
    let (mut dev, _, x, mut p, _) = face(&core);
    let set = MethodId { level: 2, index: 2 };
    let refused: Result<(), _> = p.call(&mut dev, x, set, &("Other".to_string(),));
    assert_eq!(refused, Err(OcaStatus::NotImplemented));
    let (label,): (String,) = p
        .call(&mut dev, x, MethodId { level: 2, index: 1 }, &())
        .unwrap();
    assert_eq!(label, "Anyway Route");
}

#[test]
fn get_history_answers_at_most_256_kib_and_pages_back_by_sequence() {
    let d = Dir::new("history-pages");
    let core = open(&d);
    {
        let mut c = lock(&core);
        for i in 0..1000u32 {
            c.say(
                10_000 + u64::from(i),
                i % 5,
                format!("{i:04} {}", "z".repeat(2_000)),
            );
        }
    }
    let (mut dev, _, x, mut p, _) = face(&core);
    let (first,): (Vec<HistoryEntry>,) = p
        .call(&mut dev, x, extension::GET_HISTORY, &(u16::MAX,))
        .unwrap();
    let size = to_bytes(&first).unwrap().len();
    assert!(size <= 256 * 1024, "{size}");
    assert!(first.len() > 100 && first.len() < 1000, "{}", first.len());
    assert!(first[0].line.starts_with("0999 "), "newest first");
    // Page back: lines older than the oldest one answered.
    let before = first.last().unwrap().seq;
    let (next,): (Vec<HistoryEntry>,) = p
        .call(&mut dev, x, extension::GET_HISTORY, &(u16::MAX, before))
        .unwrap();
    assert_eq!(next[0].seq, before - 1);
    assert!(to_bytes(&next).unwrap().len() <= 256 * 1024);
    let (two,): (Vec<HistoryEntry>,) = p
        .call(&mut dev, x, extension::GET_HISTORY, &(2u16, before))
        .unwrap();
    assert_eq!(
        two.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [before - 1, before - 2]
    );
}

#[test]
fn a_name_conflict_is_flag_64() {
    let s = sub(1, "Stream A", &[(1, 1)], None);
    let state = crate::resolve::State {
        fine: crate::resolve::Fine::Receiving,
        flags: crate::resolve::Flags {
            name_conflict: true,
            ..Default::default()
        },
        last_heard_unix_ms: None,
        delay_ms: None,
        counters: [0; 4],
    };
    assert_eq!(extension::state_entry(&s, Some(&state)).flags, 64);
}

#[test]
fn resyncing_is_flag_512() {
    let s = sub(1, "Stream A", &[(1, 1)], None);
    let state = crate::resolve::State {
        fine: crate::resolve::Fine::Receiving,
        flags: crate::resolve::Flags {
            resyncing: true,
            ..Default::default()
        },
        last_heard_unix_ms: None,
        delay_ms: None,
        counters: [0, 0, 0, 40],
    };
    let entry = extension::state_entry(&s, Some(&state));
    assert_eq!((entry.fine, entry.flags), (3, 512), "receiving, resyncing");
}

// The send side: sends as output endpoints, the inputs as input ports.

/// A core on a new patch with four outputs and ten inputs, and no default send (no computer
/// name is given).
fn open_sending_with(d: &Dir, rules: SendRules) -> Shared {
    Arc::new(Mutex::new(Core::open_with(
        Store::at(d.file()),
        None,
        NewPatch {
            name: "Anyway Route test".into(),
            device: None,
            outputs: (1..=4).map(|n| format!("Out {n}")).collect(),
            input_device: Some("Example Input".into()),
            inputs: (1..=10).map(|n| format!("In {n}")).collect(),
            send_name: String::new(),
        },
        rules,
        true,
        0,
        1_000,
    )))
}

fn open_sending(d: &Dir) -> Shared {
    open_sending_with(d, SendRules::default())
}

fn input(n: u16) -> OcaPortID {
    OcaPortID {
        direction: OcaIODirection::Input,
        index: n,
    }
}

/// An output endpoint, its map given as (stream channel, port).
fn send_ep_map(name: &str, map: &[(u16, OcaPortID)]) -> OcaMediaStreamEndpoint {
    OcaMediaStreamEndpoint {
        direction: OcaIODirection::Output,
        user_label: name.to_string(),
        channel_map: OcaMultiMap(map.to_vec()),
        adaptation_data: Vec::new(),
        ..endpoint("unused", &[], 0)
    }
}

/// An output endpoint carrying these inputs, in this order.
fn send_ep(name: &str, sources: &[u16]) -> OcaMediaStreamEndpoint {
    let map: Vec<(u16, OcaPortID)> = (1..).zip(sources).map(|(k, &s)| (k, input(s))).collect();
    send_ep_map(name, &map)
}

fn send_states(p: &mut Peer, dev: &mut Device, x: u32) -> Vec<SendStateEntry> {
    let (all,): (Vec<SendStateEntry>,) = p.call(dev, x, extension::GET_SEND_STATES, &()).unwrap();
    all
}

fn device_states(p: &mut Peer, dev: &mut Device, x: u32) -> Vec<DeviceStateEntry> {
    let (all,): (Vec<DeviceStateEntry>,) =
        p.call(dev, x, extension::GET_DEVICE_STATES, &()).unwrap();
    all
}

fn full_status(p: &mut Peer, dev: &mut Device, t: u32, id: u32) -> OcaMediaStreamEndpointStatus {
    let (s,): (OcaMediaStreamEndpointStatus,) =
        p.call(dev, t, mta::GET_ENDPOINT_STATUS, &(id,)).unwrap();
    s
}

fn destination(core: &Shared, id: u32) -> String {
    let c = lock(core);
    let s = c.patch().send(id).unwrap();
    format!("{}:{}", s.group, s.port)
}

/// What the runner reports of a send's open path.
fn sent(packets: u64, generation: u64) -> SendReport {
    SendReport {
        open: true,
        sent: packets,
        failed: 0,
        resyncs: 1,
        source_gaps: 2,
        sdp: Some("v=0\r\ns=Stage mix\r\n".into()),
        died: None,
        generation,
    }
}

const DEVICE_MANAGER: u32 = anyway_control_device::model::object_numbers::DEVICE_MANAGER;
const GET_OPERATIONAL_STATE: MethodId = MethodId {
    level: 3,
    index: 23,
};

fn operational_state(p: &mut Peer, dev: &mut Device) -> OcaDeviceOperationalState {
    let (s,): (OcaDeviceOperationalState,) = p
        .call(dev, DEVICE_MANAGER, GET_OPERATIONAL_STATE, &())
        .unwrap();
    s
}

#[test]
fn ports_list_outputs_then_sources() {
    let d = Dir::new("send-ports");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let (ports,): (Vec<OcaPort>,) = p.call(&mut dev, t, mta::GET_PORTS, &()).unwrap();
    let outputs = (1..=4).map(|n| OcaPort {
        owner: t,
        id: out(n),
        role: format!("Out {n}"),
    });
    let inputs = (1..=10).map(|n| OcaPort {
        owner: t,
        id: input(n),
        role: format!("In {n}"),
    });
    assert_eq!(ports, outputs.chain(inputs).collect::<Vec<_>>());
    let (name,): (String,) = p
        .call(&mut dev, t, mta::GET_PORT_NAME, &(input(7),))
        .unwrap();
    assert_eq!(name, "In 7");
    let (name,): (String,) = p.call(&mut dev, t, mta::GET_PORT_NAME, &(out(4),)).unwrap();
    assert_eq!(name, "Out 4");
    for missing in [input(0), input(11), out(5)] {
        let got: Result<(String,), _> =
            p.call(&mut dev, t, mta::GET_PORT_NAME, &(missing.clone(),));
        assert_eq!(got, Err(OcaStatus::ParameterOutOfRange), "{missing:?}");
    }
}

#[test]
fn max_endpoint_counts_are_16_outputs_and_32_inputs() {
    let d = Dir::new("send-counts");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    // The model's order: MaxOutputCount, then MaxInputCount.
    let counts: (u16, u16) = p
        .call(&mut dev, t, mta::GET_MAX_ENDPOINT_COUNTS, &())
        .unwrap();
    assert_eq!(counts, (16, 32));
}

#[test]
fn an_output_endpoint_is_added_with_its_pick_and_saved() {
    let d = Dir::new("send-added");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let got = add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[3, 1, 7]),
        EpState::Running,
    )
    .unwrap();
    let file = saved(&d);
    assert_eq!(file.sends.len(), 1);
    let s = &file.sends[0];
    assert_eq!(
        (s.id, s.name.as_str(), s.sources.as_slice(), s.enabled),
        (1, "Stage mix", &[3, 1, 7][..], true)
    );
    assert_eq!(s.port, SEND_PORT);
    assert_eq!(got.id_internal, 1);
    assert_eq!(got.id_external, s.uid.as_bytes().to_vec());
    assert_eq!(got.direction, OcaIODirection::Output);
    assert_eq!(got.user_label, "Stage mix");
    assert!(got.channel_map_dynamic);
    assert_eq!(
        got.channel_map,
        OcaMultiMap(vec![(1, input(3)), (2, input(1)), (3, input(7))])
    );
    assert_eq!(
        got.current_stream_mode,
        OcaMediaStreamMode {
            frame_format: OcaMediaFrameFormat::RTP,
            encoding_type: "L24".into(),
            sampling_rate: 48_000.0,
            channel_count: 3,
            packet_time: 0.001,
        }
    );
    assert_eq!(got.stream_cast_mode, OcaMediaStreamCastMode::Multicast);
    assert_eq!(got.redundant_set_id, 0);
    // Not open yet: no description.
    assert_eq!(
        String::from_utf8(got.adaptation_data.clone()).unwrap(),
        format!(
            "anyway-route-send 1\nname: Stage mix\nidentity: {}\ngroup: {}:{SEND_PORT}\n",
            s.uid, s.group
        )
    );
    assert_eq!(get_endpoints(&mut p, &mut dev, t), vec![got.clone()]);
    let (one,): (OcaMediaStreamEndpoint,) =
        p.call(&mut dev, t, mta::GET_ENDPOINT, &(1u32,)).unwrap();
    assert_eq!(one, got);
    // No network yet.
    assert_eq!(
        full_status(&mut p, &mut dev, t, 1),
        OcaMediaStreamEndpointStatus {
            state: EpState::Ready,
            error_code: 0
        }
    );

    // NotReady stores it disabled; a map given out of channel order is the same pick; an
    // input may be carried twice.
    let ep = send_ep_map("Desk", &[(2, input(5)), (1, input(4)), (3, input(4))]);
    let b = add(&mut p, &mut dev, t, &ep, EpState::NotReady).unwrap();
    assert_eq!(b.id_internal, 2);
    let file = saved(&d);
    assert_eq!(file.sends[1].sources, [4, 5, 4]);
    assert!(!file.sends[1].enabled);
    assert_eq!(status(&mut p, &mut dev, t, 2), EpState::NotReady);
    // Its group is its own.
    assert_ne!(file.sends[0].group, file.sends[1].group);
}

#[test]
fn an_output_map_with_a_gap_a_repeat_or_nine_channels_is_refused() {
    use crate::patch::MAX_TEXT;
    let d = Dir::new("send-refused");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    let nine: Vec<u16> = (1..=9).collect();
    for (ep, want) in [
        (
            send_ep_map("A", &[(1, input(1)), (3, input(2))]),
            OcaStatus::ParameterOutOfRange,
        ),
        (
            send_ep_map("A", &[(1, input(1)), (1, input(2))]),
            OcaStatus::ParameterOutOfRange,
        ),
        (send_ep("A", &nine), OcaStatus::ParameterOutOfRange),
        (send_ep("A", &[]), OcaStatus::ParameterOutOfRange),
        (
            send_ep_map("A", &[(0, input(1))]),
            OcaStatus::ParameterOutOfRange,
        ),
        (send_ep("A", &[11]), OcaStatus::ParameterOutOfRange),
        (send_ep("A", &[0]), OcaStatus::ParameterOutOfRange),
        (
            send_ep_map("A", &[(1, out(1))]),
            OcaStatus::ParameterOutOfRange,
        ),
        (send_ep("", &[1]), OcaStatus::ParameterError),
        (send_ep("two\nlines", &[1]), OcaStatus::ParameterError),
        (
            send_ep(&"x".repeat(MAX_TEXT + 1), &[1]),
            OcaStatus::ParameterOutOfRange,
        ),
        // A send has no second path.
        (
            OcaMediaStreamEndpoint {
                redundant_set_id: 3,
                ..send_ep("A", &[1])
            },
            OcaStatus::ParameterOutOfRange,
        ),
    ] {
        assert_eq!(
            add(&mut p, &mut dev, t, &ep, EpState::Running),
            Err(want),
            "{:?} {:?}",
            ep.user_label,
            ep.channel_map
        );
    }
    assert!(saved(&d).sends.is_empty());
    assert!(get_endpoints(&mut p, &mut dev, t).is_empty());

    // Eight channels is the most; a name another send has is refused.
    let eight: Vec<u16> = (1..=8).collect();
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Send 1", &eight),
        EpState::Running,
    )
    .unwrap();
    assert_eq!(
        add(
            &mut p,
            &mut dev,
            t,
            &send_ep("Send 1", &[2]),
            EpState::Running
        ),
        Err(OcaStatus::ParameterError)
    );
    for n in 2..=16 {
        add(
            &mut p,
            &mut dev,
            t,
            &send_ep(&format!("Send {n}"), &[1]),
            EpState::Running,
        )
        .unwrap();
    }
    assert_eq!(
        add(
            &mut p,
            &mut dev,
            t,
            &send_ep("Send 17", &[1]),
            EpState::Running
        ),
        Err(OcaStatus::BufferOverflow)
    );
    assert_eq!(saved(&d).sends.len(), 16);
}

#[test]
fn a_send_renamed_by_its_label_is_saved() {
    let d = Dir::new("send-renamed");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1, 2]),
        EpState::Running,
    )
    .unwrap();
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Desk", &[3]),
        EpState::Running,
    )
    .unwrap();
    let before = saved(&d).sends[0].clone();
    let label = |p: &mut Peer, dev: &mut Device, name: &str| -> Result<(), OcaStatus> {
        p.call(
            dev,
            t,
            mta::SET_ENDPOINT_USER_LABEL,
            &(1u32, name.to_string()),
        )
    };
    label(&mut p, &mut dev, "Front of house").unwrap();
    let after = saved(&d).sends[0].clone();
    // Only the name changes: the address, uid and session stay.
    assert_eq!(
        after,
        crate::patch::SendStream {
            name: "Front of house".into(),
            ..before.clone()
        }
    );
    assert_eq!(
        get_endpoints(&mut p, &mut dev, t)[0].user_label,
        "Front of house"
    );
    assert_eq!(label(&mut p, &mut dev, ""), Err(OcaStatus::ParameterError));
    assert_eq!(
        label(&mut p, &mut dev, "Desk"),
        Err(OcaStatus::ParameterError)
    );
    assert_eq!(saved(&d).sends[0].name, "Front of house");

    // The map sets the pick.
    let map = |p: &mut Peer, dev: &mut Device, m: Vec<(u16, OcaPortID)>| -> Result<(), OcaStatus> {
        p.call(
            dev,
            t,
            mta::SET_ENDPOINT_CHANNEL_MAP,
            &(1u32, OcaMultiMap(m)),
        )
    };
    map(
        &mut p,
        &mut dev,
        vec![(1, input(9)), (2, input(2)), (3, input(4))],
    )
    .unwrap();
    assert_eq!(saved(&d).sends[0].sources, [9, 2, 4]);
    assert_eq!(
        get_endpoints(&mut p, &mut dev, t)[0].channel_map,
        OcaMultiMap(vec![(1, input(9)), (2, input(2)), (3, input(4))])
    );
    for bad in [
        vec![(1, input(1)), (3, input(2))],
        vec![],
        (1..=9).map(|k| (k, input(k))).collect(),
        vec![(1, input(11))],
        vec![(1, out(1))],
    ] {
        assert_eq!(
            map(&mut p, &mut dev, bad.clone()),
            Err(OcaStatus::ParameterOutOfRange),
            "{bad:?}"
        );
    }
    assert_eq!(saved(&d).sends[0].sources, [9, 2, 4]);

    // The adaptation data of a send is the engine's.
    let data: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_ADAPTATION_DATA,
        &(1u32, b"anyway-route-send 1\nname: X\n".to_vec()),
    );
    assert_eq!(data, Err(OcaStatus::ParameterError));

    // Commands enable and disable it.
    command(&mut p, &mut dev, t, 1, Command::StopAndDisconnect).unwrap();
    assert!(!saved(&d).sends[0].enabled);
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::NotReady);
    command(&mut p, &mut dev, t, 1, Command::ConnectAndStart).unwrap();
    assert!(saved(&d).sends[0].enabled);
    command(&mut p, &mut dev, t, 1, Command::None).unwrap();
    assert_eq!(
        command(&mut p, &mut dev, t, 9, Command::None),
        Err(OcaStatus::ParameterOutOfRange)
    );
    assert_eq!(
        command(&mut p, &mut dev, t, 9, Command::Start),
        Err(OcaStatus::ParameterOutOfRange)
    );
    let unknown: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_USER_LABEL,
        &(9u32, "X".to_string()),
    );
    assert_eq!(unknown, Err(OcaStatus::ParameterOutOfRange));

    // Deleted, it is gone.
    let () = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(1u32,)).unwrap();
    assert_eq!(saved(&d).sends.len(), 1);
    assert_eq!(get_endpoints(&mut p, &mut dev, t).len(), 1);
    let again: Result<(), _> = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(1u32,));
    assert_eq!(again, Err(OcaStatus::ParameterOutOfRange));
}

#[test]
fn send_and_device_states_are_read_and_raised() {
    let d = Dir::new("send-states");
    let core = open_sending(&d);
    let (mut dev, t, x, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, t, CHANGED);
    subscribe(&mut p, &mut dev, x, CHANGED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);
    assert!(send_states(&mut p, &mut dev, x).is_empty());
    assert!(device_states(&mut p, &mut dev, x).is_empty());

    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1, 2]),
        EpState::Running,
    )
    .unwrap();
    // The controller's own edit is raised at once; the states with announce.
    assert_eq!(
        changed(&notified(&mut p, &mut dev), t),
        [mta::PROP_ENDPOINTS]
    );
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    assert_eq!(changed(&all, t), [mta::PROP_ENDPOINT_STATUSES]);
    assert_eq!(
        changed(&all, x),
        [extension::PROP_SEND_STATES, extension::PROP_DEVICE_STATES]
    );
    let uid = saved(&d).sends[0].uid.clone();
    let at = destination(&core, 1);
    let entry = |fine: u8, flags: u16, sent: u64| SendStateEntry {
        endpoint: 1,
        fine,
        flags,
        name: "Stage mix".into(),
        uid: uid.clone(),
        destination: at.clone(),
        sent,
    };
    // No network yet (4), and no input device: device state 2.
    assert_eq!(send_states(&mut p, &mut dev, x), [entry(4, 0, 0)]);
    assert_eq!(
        device_states(&mut p, &mut dev, x),
        [DeviceStateEntry {
            code: 2,
            text: "no input device".into()
        }]
    );
    // What was raised is what is read.
    let raised: Vec<SendStateEntry> = all
        .iter()
        .filter(|(e, ev, _)| *e == x && *ev == CHANGED)
        .map(|(_, _, data)| PropertyChangedRaw::parse(data).unwrap())
        .find(|r| r.property == extension::PROP_SEND_STATES)
        .map(|r| from_bytes(r.value).unwrap())
        .unwrap();
    assert_eq!(raised, [entry(4, 0, 0)]);
    // The wire layouts.
    #[rustfmt::skip]
    let want: &[u8] = &[
        0, 0, 0, 1,                          // endpoint 1
        4,                                   // NoNetwork
        0, 0,                                // no flags
        0, 9, b'S', b't', b'a', b'g', b'e', b' ', b'm', b'i', b'x',
    ];
    let bytes = to_bytes(&entry(4, 0, 0)).unwrap();
    assert_eq!(&bytes[..want.len()], want);
    let mut tail = vec![0, 32];
    tail.extend(uid.as_bytes());
    tail.extend((at.len() as u16).to_be_bytes());
    tail.extend(at.as_bytes());
    tail.extend(0u64.to_be_bytes());
    assert_eq!(&bytes[want.len()..], tail);
    assert_eq!(
        to_bytes(&DeviceStateEntry {
            code: 2,
            text: "ab".into()
        })
        .unwrap(),
        [0, 2, 0, 2, b'a', b'b']
    );

    // A network, a clock the engine serves itself, an input device: opening, flagged 8.
    {
        let mut c = lock(&core);
        c.send_link(1, 1_000, LinkKind::Wired);
        c.send_clock(1, 1_000, PtpState::Serving);
        c.send_source(1, 1_000, Some(10));
    }
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    assert!(changed(&all, x).contains(&extension::PROP_SEND_STATES));
    assert!(changed(&all, x).contains(&extension::PROP_DEVICE_STATES));
    assert_eq!(send_states(&mut p, &mut dev, x), [entry(2, 8, 0)]);
    assert!(device_states(&mut p, &mut dev, x).is_empty());
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Connected);

    // Packets leave: sending (1), the count read; the description is in the adaptation data.
    lock(&core).send_report(2, 2_000, 1, sent(5, 1));
    announce(&mut dev, handles, &core);
    assert_eq!(send_states(&mut p, &mut dev, x), [entry(1, 8, 5)]);
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Running);
    let data = String::from_utf8(
        get_endpoints(&mut p, &mut dev, t)[0]
            .adaptation_data
            .clone(),
    )
    .unwrap();
    assert!(
        data.ends_with(&format!("group: {at}\n\nv=0\r\ns=Stage mix\r\n")),
        "{data:?}"
    );

    // Another origin announces at its address: conflict (10), ErrorHalt 4, nothing moves.
    lock(&core).send_announced(
        3,
        3_000,
        Announced {
            key: "sap other".into(),
            session_id: 4242,
            group: saved(&d).sends[0].group,
            port: SEND_PORT,
        },
    );
    announce(&mut dev, handles, &core);
    assert!(changed(&notified(&mut p, &mut dev), x).contains(&extension::PROP_SEND_STATES));
    assert_eq!(send_states(&mut p, &mut dev, x), [entry(10, 0, 5)]);
    assert_eq!(
        full_status(&mut p, &mut dev, t, 1),
        OcaMediaStreamEndpointStatus {
            state: EpState::ErrorHalt,
            error_code: transport::ERROR_SEND_CONFLICT,
        }
    );
    assert_eq!(destination(&core, 1), at);

    // The person re-picks: a new address, saved, raised, and the send opens there.
    let (new,): (String,) = p
        .call(&mut dev, x, extension::REPICK_SEND_GROUP, &(1u32,))
        .unwrap();
    assert_ne!(new, at);
    assert_eq!(destination(&core, 1), new);
    let s = &saved(&d).sends[0];
    assert_eq!(format!("{}:{}", s.group, s.port), new);
    let raised = notified(&mut p, &mut dev);
    assert_eq!(changed(&raised, x), [extension::PROP_SEND_STATES]);
    let states = send_states(&mut p, &mut dev, x);
    assert_eq!(
        (states[0].fine, states[0].destination.as_str()),
        (2, new.as_str())
    );
    announce(&mut dev, handles, &core);
    let after = notified(&mut p, &mut dev);
    assert!(changed(&after, t).contains(&mta::PROP_ENDPOINTS));
    assert!(changed(&after, t).contains(&mta::PROP_ENDPOINT_STATUSES));
    assert_eq!(status(&mut p, &mut dev, t, 1), EpState::Connected);
    // Only a send is re-picked.
    let got: Result<(String,), _> = p.call(&mut dev, x, extension::REPICK_SEND_GROUP, &(9u32,));
    assert_eq!(got, Err(OcaStatus::ParameterOutOfRange));
    let got: Result<(String,), _> = p.call(&mut dev, x, extension::REPICK_SEND_GROUP, &());
    assert_eq!(got, Err(OcaStatus::ParameterError));

    // A network that is not wired, Wi-Fi not allowed: needs wired (3), device state 1.
    lock(&core).send_link(4, 4_000, LinkKind::Wireless);
    announce(&mut dev, handles, &core);
    assert_eq!(send_states(&mut p, &mut dev, x)[0].fine, 3);
    assert_eq!(
        device_states(&mut p, &mut dev, x),
        [DeviceStateEntry {
            code: 1,
            text: "needs a wired network".into()
        }]
    );
    // Told once.
    notified(&mut p, &mut dev);
    announce(&mut dev, handles, &core);
    assert!(notified(&mut p, &mut dev).is_empty());
}

#[test]
fn a_send_on_a_network_that_is_not_wired_is_flagged_high_latency_when_allowed() {
    let d = Dir::new("send-wifi");
    let rules = SendRules {
        allow_wifi: true,
        ..SendRules::default()
    };
    let core = open_sending_with(&d, rules);
    let (mut dev, t, x, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1]),
        EpState::Running,
    )
    .unwrap();
    {
        let mut c = lock(&core);
        c.send_source(1, 1_000, Some(10));
        c.send_link(1, 1_000, LinkKind::Wireless);
    }
    let s = &send_states(&mut p, &mut dev, x)[0];
    // Opening, high latency (1) on its own clock (2).
    assert_eq!((s.fine, s.flags), (2, 1 | 2));
    assert!(device_states(&mut p, &mut dev, x).is_empty());
    // Packets failing to leave: 4.
    let mut r = sent(0, 1);
    r.failed = 3;
    lock(&core).send_report(2, 2_000, 1, r);
    assert_eq!(send_states(&mut p, &mut dev, x)[0].flags, 1 | 2 | 4);
}

#[test]
fn operational_state_follows_device_states() {
    use anyway_control_device::model::oca_device_manager as dm;
    let d = Dir::new("send-operational");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, DEVICE_MANAGER, CHANGED);
    let normal = OcaDeviceOperationalState {
        generic: OcaDeviceGenericState::NormalOperation,
        details: Vec::new(),
    };
    assert_eq!(operational_state(&mut p, &mut dev), normal);

    // An enabled send and no input device: Fault, code 2.
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1]),
        EpState::Running,
    )
    .unwrap();
    notified(&mut p, &mut dev);
    announce(&mut dev, handles, &core);
    assert_eq!(
        changed(&notified(&mut p, &mut dev), DEVICE_MANAGER),
        [dm::PROP_OPERATIONAL_STATE]
    );
    assert_eq!(
        operational_state(&mut p, &mut dev),
        OcaDeviceOperationalState {
            generic: OcaDeviceGenericState::Fault,
            details: vec![0, 2],
        }
    );
    // Both at once, in code order.
    lock(&core).send_link(1, 1_000, LinkKind::Wireless);
    announce(&mut dev, handles, &core);
    assert_eq!(
        operational_state(&mut p, &mut dev).details,
        vec![0, 1, 0, 2]
    );
    // None: normal again, raised.
    {
        let mut c = lock(&core);
        c.send_link(2, 2_000, LinkKind::Wired);
        c.send_source(2, 2_000, Some(10));
    }
    notified(&mut p, &mut dev);
    announce(&mut dev, handles, &core);
    assert_eq!(
        changed(&notified(&mut p, &mut dev), DEVICE_MANAGER),
        [dm::PROP_OPERATIONAL_STATE]
    );
    assert_eq!(operational_state(&mut p, &mut dev), normal);

    // A device built on a core already in a device state shows it before any announce.
    lock(&core).send_source(3, 3_000, None);
    let (mut dev2, _, _, mut p2, _) = face(&core);
    assert_eq!(
        operational_state(&mut p2, &mut dev2),
        OcaDeviceOperationalState {
            generic: OcaDeviceGenericState::Fault,
            details: vec![0, 2],
        }
    );
}

#[test]
fn a_controllers_send_edits_survive_a_restart() {
    let d = Dir::new("send-restart");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &endpoint("Stream A", &[(1, 1)], 0),
        EpState::Running,
    )
    .unwrap();
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1, 2]),
        EpState::Running,
    )
    .unwrap();
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Desk", &[3]),
        EpState::Running,
    )
    .unwrap();
    let () = p
        .call(
            &mut dev,
            t,
            mta::SET_ENDPOINT_USER_LABEL,
            &(2u32, "Front of house".to_string()),
        )
        .unwrap();
    let () = p
        .call(
            &mut dev,
            t,
            mta::SET_ENDPOINT_CHANNEL_MAP,
            &(2u32, OcaMultiMap(vec![(1u16, input(6)), (2, input(5))])),
        )
        .unwrap();
    command(&mut p, &mut dev, t, 3, Command::Stop).unwrap();
    let x = lock(&core).patch().clone();
    let before = get_endpoints(&mut p, &mut dev, t);
    // Subscriptions first, then sends.
    let ids: Vec<(u32, OcaIODirection)> = before
        .iter()
        .map(|e| (e.id_internal, e.direction))
        .collect();
    assert_eq!(
        ids,
        [
            (1, OcaIODirection::Input),
            (2, OcaIODirection::Output),
            (3, OcaIODirection::Output)
        ]
    );
    drop((dev, p, core));

    let core = open(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    assert_eq!(get_endpoints(&mut p, &mut dev, t), before);
    let after = lock(&core).patch().clone();
    assert_eq!(after.sends, x.sends);
    assert_eq!(after.sends[0].name, "Front of house");
    assert_eq!(after.sends[0].sources, [6, 5]);
    assert!(!after.sends[1].enabled);
    assert_eq!(status(&mut p, &mut dev, t, 3), EpState::NotReady);
}

#[test]
fn send_counters_are_sent_failed_resyncs_and_source_gaps() {
    let d = Dir::new("send-counters");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1]),
        EpState::Running,
    )
    .unwrap();
    {
        let mut c = lock(&core);
        c.send_link(1, 1_000, LinkKind::Wired);
        c.send_clock(1, 1_000, PtpState::Following);
        c.send_source(1, 1_000, Some(10));
        let mut r = sent(7, 1);
        r.failed = 1;
        c.send_report(2, 2_000, 1, r);
    }
    let (set,): (OcaCounterSet,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER_SET, &(1u32,))
        .unwrap();
    assert_eq!(set.id, 1u32.to_be_bytes().to_vec());
    let roles: Vec<&str> = set.counters.iter().map(|c| c.role.as_str()).collect();
    assert_eq!(
        roles,
        ["Sent packets", "Failed packets", "Resyncs", "Source gaps"]
    );
    let values: Vec<u64> = set.counters.iter().map(|c| c.value).collect();
    assert_eq!(values, [7, 1, 1, 2]);
    let (c,): (OcaCounter,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER, &(1u32, 1u16))
        .unwrap();
    assert_eq!(c.value, 7);
    let () = p
        .call(&mut dev, t, mta::RESET_ENDPOINT_COUNTER_SET, &(1u32, 0u16))
        .unwrap();
    lock(&core).send_report(3, 3_000, 1, sent(10, 1));
    let (sets,): (OcaMap<u32, OcaCounterSet>,) = p
        .call(&mut dev, t, mta::GET_ENDPOINT_COUNTER_SETS, &())
        .unwrap();
    let values: Vec<u64> = sets.0[0].1.counters.iter().map(|c| c.value).collect();
    assert_eq!(values, [3, 0, 0, 0]);
    // A new open counts from zero again, and the offset of the reset goes with the old open:
    // the counter rises from there and never falls back, also past the old offset.
    lock(&core).send_report(
        4,
        4_000,
        1,
        SendReport {
            died: Some("gone".into()),
            ..sent(10, 1)
        },
    );
    lock(&core).tick(10_000, 10_000);
    let read = |p: &mut Peer, dev: &mut Device| -> u64 {
        let (c,): (OcaCounter,) = p
            .call(dev, t, mta::GET_ENDPOINT_COUNTER, &(1u32, 1u16))
            .unwrap();
        c.value
    };
    let mut last = 0;
    for (now, packets) in [
        (10_001, 2),
        (10_002, 6),
        (10_003, 7),
        (10_004, 8),
        (10_005, 30),
    ] {
        lock(&core).send_report(now, now, 1, sent(packets, 2));
        let v = read(&mut p, &mut dev);
        assert_eq!(v, packets, "at {packets}");
        assert!(v >= last);
        last = v;
    }
    // Not read between the reopen and the climb past the old offset: the same.
    let () = p
        .call(&mut dev, t, mta::RESET_ENDPOINT_COUNTER_SET, &(1u32, 0u16))
        .unwrap();
    lock(&core).send_report(
        10_006,
        10_006,
        1,
        SendReport {
            died: Some("gone".into()),
            ..sent(30, 2)
        },
    );
    lock(&core).tick(20_000, 20_000);
    lock(&core).send_report(20_001, 20_001, 1, sent(45, 3));
    assert_eq!(read(&mut p, &mut dev), 45);
}

#[test]
fn a_send_edit_that_cannot_be_saved_answers_device_error() {
    let d = Dir::new("send-not-saved");
    let core = open_sending(&d);
    let (mut dev, t, x, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1]),
        EpState::Running,
    )
    .unwrap();
    let before = lock(&core).patch().clone();
    d.break_it();
    assert_eq!(
        add(
            &mut p,
            &mut dev,
            t,
            &send_ep("Desk", &[2]),
            EpState::Running
        ),
        Err(OcaStatus::DeviceError)
    );
    assert_eq!(
        command(&mut p, &mut dev, t, 1, Command::Stop),
        Err(OcaStatus::DeviceError)
    );
    let label: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_USER_LABEL,
        &(1u32, "Other".to_string()),
    );
    assert_eq!(label, Err(OcaStatus::DeviceError));
    let map: Result<(), _> = p.call(
        &mut dev,
        t,
        mta::SET_ENDPOINT_CHANNEL_MAP,
        &(1u32, OcaMultiMap(vec![(1u16, input(2))])),
    );
    assert_eq!(map, Err(OcaStatus::DeviceError));
    let repick: Result<(String,), _> = p.call(&mut dev, x, extension::REPICK_SEND_GROUP, &(1u32,));
    assert_eq!(repick, Err(OcaStatus::DeviceError));
    let deleted: Result<(), _> = p.call(&mut dev, t, mta::DELETE_ENDPOINT, &(1u32,));
    assert_eq!(deleted, Err(OcaStatus::DeviceError));
    assert_eq!(*lock(&core).patch(), before);
}

#[test]
fn renaming_the_device_leaves_the_send_name() {
    let d = Dir::new("send-device-name");
    let core = open_sending(&d);
    let (mut dev, t, _, mut p, _) = face(&core);
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1]),
        EpState::Running,
    )
    .unwrap();
    let set = MethodId { level: 3, index: 5 };
    let () = p
        .call(&mut dev, DEVICE_MANAGER, set, &("Stage left".to_string(),))
        .unwrap();
    assert_eq!(saved(&d).name, "Stage left");
    assert_eq!(saved(&d).sends[0].name, "Stage mix");
    assert_eq!(
        get_endpoints(&mut p, &mut dev, t)[0].user_label,
        "Stage mix"
    );
}

#[test]
fn every_provisional_rule_is_listed_in_the_documentation() {
    let doc = include_str!("../../../../docs/aes70.md");
    let listed = &doc[doc.find("## Provisional").expect("a Provisional section")..];
    for rule in PROVISIONAL {
        assert!(listed.contains(&format!("- {rule}\n")), "{rule}");
    }
}

#[test]
fn a_repick_wakes_the_announcer_and_each_change_is_raised_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let d = Dir::new("send-repick-wake");
    let core = open_sending(&d);
    let (mut dev, t, x, mut p, handles) = face(&core);
    let woken = Arc::new(AtomicUsize::new(0));
    let w = woken.clone();
    dev.with(handles.1, |e, _| {
        e.set_wake(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }))
    });
    add(
        &mut p,
        &mut dev,
        t,
        &send_ep("Stage mix", &[1]),
        EpState::Running,
    )
    .unwrap();
    subscribe(&mut p, &mut dev, t, CHANGED);
    subscribe(&mut p, &mut dev, x, CHANGED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);

    let (new,): (String,) = p
        .call(&mut dev, x, extension::REPICK_SEND_GROUP, &(1u32,))
        .unwrap();
    assert_eq!(woken.load(Ordering::SeqCst), 1);
    let at_once = notified(&mut p, &mut dev);
    assert_eq!(changed(&at_once, x), [extension::PROP_SEND_STATES]);
    // What the wake runs: the endpoints, once, with the new address; the send states not again.
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    let on_t: Vec<_> = changed(&all, t)
        .into_iter()
        .filter(|id| *id == mta::PROP_ENDPOINTS)
        .collect();
    assert_eq!(on_t, [mta::PROP_ENDPOINTS]);
    assert!(changed(&all, x).is_empty(), "{:?}", changed(&all, x));
    let data = String::from_utf8(
        get_endpoints(&mut p, &mut dev, t)[0]
            .adaptation_data
            .clone(),
    )
    .unwrap();
    assert!(data.contains(&format!("group: {new}\n")), "{data:?}");
    announce(&mut dev, handles, &core);
    assert!(notified(&mut p, &mut dev).is_empty());
    // A refused re-pick wakes nothing.
    let _: Result<(String,), _> = p.call(&mut dev, x, extension::REPICK_SEND_GROUP, &(9u32,));
    assert_eq!(woken.load(Ordering::SeqCst), 1);
}

#[test]
fn get_counters_answers_each_subscriptions_counts_since_receiving_and_since_start() {
    let d = Dir::new("counters-ext");
    let core = open(&d);
    let (mut dev, _, x, mut p, _) = face(&core);
    let sample = |packets: u64, lost: u64| crate::dropouts::Sample {
        session: 1,
        packets,
        lost,
        feed: 1,
        resyncs: 1,
        margin_ms: Some(2.0),
        reach_frames: 32,
        rate: 48_000,
        packet_frames: 48,
        ..Default::default()
    };
    {
        let mut c = lock(&core);
        let s = stream("Stream A");
        c.add(1, 1_000, sub(1, "Stream A", &[(1, 1)], Some(s.to_sdp())))
            .unwrap();
        c.add(1, 1_000, sub(2, "Stream B", &[(2, 1)], None))
            .unwrap();
        c.sample(2, 2_000, 1, &sample(10, 0));
        let heard = Report {
            joined: true,
            packet_age_ms: Some(1),
            playing: true,
            ..report([0; 4])
        };
        c.report(2, 2_000, 1, heard);
        c.sample(3, 3_000, 1, &sample(110, 4));
    }
    // After the send side's members (methods 3.3 to 3.5, properties 3.2 and 3.3).
    assert_eq!(extension::GET_COUNTERS, MethodId { level: 3, index: 6 });
    assert_eq!(extension::PROP_COUNTERS, PropertyId { level: 3, index: 4 });
    let (entries,): (Vec<extension::CounterEntry>,) =
        p.call(&mut dev, x, extension::GET_COUNTERS, &()).unwrap();
    assert_eq!(entries.len(), 2);
    let a = &entries[0];
    assert_eq!((a.endpoint, a.receiving_since_unix_ms), (1, 2_000));
    assert_eq!(
        (
            a.since_start.received,
            a.since_start.lost,
            a.since_start.resyncs
        ),
        (110, 4, 1)
    );
    assert_eq!(
        (a.since_receiving.received, a.since_receiving.lost),
        (100, 4)
    );
    // One never sampled reads all zero.
    assert_eq!(
        entries[1],
        extension::CounterEntry {
            endpoint: 2,
            ..Default::default()
        }
    );
    // The wire layout: id, receiving since, then seven u64 since receiving and seven since start.
    let bytes = to_bytes(&entries[1]).unwrap();
    assert_eq!(bytes.len(), 4 + 8 + 7 * 8 + 7 * 8);
    assert_eq!(&bytes[..4], &[0, 0, 0, 2]);
}

#[test]
fn the_clock_is_read_and_raised_when_more_than_its_measured_values_change() {
    use crate::network::{ClockQuality, ClockRole, ClockState, Timestamping};
    use extension::{clock_known as k, ClockEntry};
    let d = Dir::new("clock");
    let core = open(&d);
    let (mut dev, _, x, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, x, CHANGED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);
    let get = |p: &mut Peer, dev: &mut Device| -> ClockEntry {
        let (c,): (ClockEntry,) = p.call(dev, x, extension::GET_CLOCK, &()).unwrap();
        c
    };
    assert_eq!(
        get(&mut p, &mut dev),
        ClockEntry::default(),
        "no clock, domain 0"
    );

    let following = ClockState {
        domain: 0,
        role: ClockRole::Following,
        locked: true,
        leader: Some("00-1D-C1-FF-FE-12-34-56".into()),
        leader_quality: Some(ClockQuality {
            priority1: 128,
            class: 6,
            accuracy: 0x21,
            variance: 0x4e5d,
        }),
        own_identity: Some("02-00-00-FF-FE-00-00-01".into()),
        jitter_ns: Some(812),
        timestamping: Some(Timestamping::Software),
        ..ClockState::none(0)
    };
    lock(&core).set_clock(following.clone());
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    assert_eq!(changed(&all, x), [extension::PROP_CLOCK]);
    let want = ClockEntry {
        domain: 0,
        role: 2,
        locked: true,
        known: k::LEADER_IDENTITY
            | k::LEADER_QUALITY
            | k::OWN_IDENTITY
            | k::JITTER
            | k::TIMESTAMPING,
        leader_identity: "00-1D-C1-FF-FE-12-34-56".into(),
        leader_priority1: 128,
        leader_class: 6,
        leader_accuracy: 0x21,
        leader_variance: 0x4e5d,
        own_identity: "02-00-00-FF-FE-00-00-01".into(),
        jitter_ns: 812,
        timestamping: 1,
        ..ClockEntry::default()
    };
    assert_eq!(get(&mut p, &mut dev), want);
    let raised = all
        .iter()
        .find(|(e, ev, _)| *e == x && *ev == CHANGED)
        .map(|(_, _, data)| PropertyChangedRaw::parse(data).unwrap())
        .unwrap();
    assert_eq!(from_bytes::<ClockEntry>(raised.value).unwrap(), want);

    // A new jitter is read, not raised; losing the lock is raised.
    lock(&core).set_clock(ClockState {
        jitter_ns: Some(1_500),
        ..following.clone()
    });
    announce(&mut dev, handles, &core);
    assert!(changed(&notified(&mut p, &mut dev), x).is_empty());
    assert_eq!(get(&mut p, &mut dev).jitter_ns, 1_500);
    lock(&core).set_clock(ClockState {
        locked: false,
        jitter_ns: None,
        ..following
    });
    announce(&mut dev, handles, &core);
    assert_eq!(
        changed(&notified(&mut p, &mut dev), x),
        [extension::PROP_CLOCK]
    );
    let c = get(&mut p, &mut dev);
    assert!(!c.locked && c.known & k::JITTER == 0 && c.jitter_ns == 0);
}

#[test]
fn alerts_health_clock_history_and_events_are_read_and_raised() {
    use extension::{AlertEntry, ClockPointEntry, EventEntry, HealthEntry};
    let d = Dir::new("health");
    let core = open(&d);
    let (mut dev, _, x, mut p, handles) = face(&core);
    subscribe(&mut p, &mut dev, x, CHANGED);
    subscribe(&mut p, &mut dev, x, extension::EVENT_EVENT_ADDED);
    announce(&mut dev, handles, &core);
    notified(&mut p, &mut dev);

    lock(&core)
        .add(1, 1_000, sub(1, "Stream A", &[(1, 1)], None))
        .unwrap();
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    let events: Vec<EventEntry> = all
        .iter()
        .filter(|(e, ev, _)| *e == x && *ev == extension::EVENT_EVENT_ADDED)
        .map(|(_, _, data)| from_bytes(data).unwrap())
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (events[0].version, events[0].kind, events[0].endpoint),
        (1, 3, 1)
    );
    assert_eq!(events[0].source, "aes70");
    assert_eq!(events[0].text, "subscription \"Stream A\": added");

    // Missing from the start: silence after 5 s, raised as the Alerts property.
    for s in 0..=6u64 {
        lock(&core).tick(s * 1000, 2_000 + s * 1000);
    }
    announce(&mut dev, handles, &core);
    let all = notified(&mut p, &mut dev);
    assert!(changed(&all, x).contains(&extension::PROP_ALERTS));
    let (alerts,): (Vec<AlertEntry>,) = p.call(&mut dev, x, extension::GET_ALERTS, &()).unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(
        (alerts[0].kind, alerts[0].level, alerts[0].endpoint),
        (3, 2, 1)
    );
    assert_eq!(alerts[0].text, "silence: no packets");

    let (health,): (HealthEntry,) = p.call(&mut dev, x, extension::GET_HEALTH, &()).unwrap();
    assert_eq!(health.links.len(), 1);
    assert_eq!(health.links[0].endpoint, 1);
    assert_eq!(health.links[0].grade, 3, "fail");
    assert_eq!(health.links[0].missing_total, 1);
    assert_eq!(health.known, 0, "no clock: nothing known");

    let (points,): (Vec<ClockPointEntry>,) = p
        .call(&mut dev, x, extension::GET_CLOCK_HISTORY, &(3u16,))
        .unwrap();
    assert_eq!(points.len(), 3);
    assert!(points[0].unix_ms > points[1].unix_ms, "newest first");

    let (log,): (Vec<EventEntry>,) = p
        .call(&mut dev, x, extension::GET_EVENTS, &(10u16,))
        .unwrap();
    let kinds: Vec<u16> = log.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [5, 3, 1],
        "alert raised, route added, engine started"
    );
}
