// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The engine without hardware: a test sink rendered by the test, a tone source for its sends,
//! a patch file in a temporary folder, real streams sent on the first network interface, and
//! Core edits made directly.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_control_device::model::object_numbers::SUBSCRIPTION_MANAGER;
use anyway_control_device::model::{
    oca_media_transport_application as mta, oca_subscription_manager as sm, EventId, MethodId,
    OcaEvent, OcaEventID, OcaIODirection, OcaMediaStreamCastMode, OcaMediaStreamEndpoint,
    OcaMediaStreamEndpointCommand as EpCommand, OcaMediaStreamEndpointState as EpState,
    OcaMediaStreamEndpointStatus, OcaMultiMap, OcaNotificationDeliveryMode, OcaPortID,
    OcaSecurityType, OcaStatus, PropertyId,
};
use anyway_control_device::ocp1::{
    decode_pdu, encode_pdu, Command, Framer, Params, Pdu, PropertyChangedRaw,
};
use anyway_route::core::control::adaptation::{self, Adaptation};
use anyway_route::core::control::{self, extension, transport};
use anyway_route::core::core::{lock, Core, Shared};
use anyway_route::core::core::{NewPatch, NewSend};
use anyway_route::core::patch::{MapEntry, PathEntry, Subscription};
use anyway_route::core::resolve::Fine;
use anyway_route::core::send_state::{SendClock, SendFine, SendRules};
use anyway_route::core::store::Store;
use anyway_route::discover::{self, Discover, SapOnly};
use anyway_route::engine::{Clock, Engine, EngineOptions};
use anyway_route::runner::{Runner, SinkOpener};
use anyway_route::send_runner::{SendPath, SessionSends};
use anyway_route::sink::{Sink, TestSink};
use anyway_route::source::{tone_hz, tone_level_db, SoundSource, ToneSource};
use anyway_stream::browse::{Lookup, SessionKey, StreamEvent};
use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::sap::{self, SapPacket};
use anyway_stream::proto::sdp::{Sdp, StreamInfo};
use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession};
use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};
use anyway_stream_audio::{AddError, FeedConfig, FeedId, PlayerStats};

const RATE: u32 = 48_000;
/// 10 ms.
const BLOCK: usize = 480;
const OUTPUTS: usize = 4;
const LEVEL_DB: f64 = -20.0;
const DEADLINE: Duration = Duration::from_secs(10);

/// The interface every test here opens sockets on: loopback (127.0.0.1), never a real
/// interface; None, with a message on stderr, where multicast out of loopback is not heard.
fn interface() -> Option<Ipv4Addr> {
    discover::loopback()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d =
            std::env::temp_dir().join(format!("anyway-route-engine-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn core(&self, device_present: bool) -> Shared {
        Arc::new(Mutex::new(Core::open(
            Store::at(self.0.join("patch.toml")),
            None,
            "Anyway Route test",
            None,
            (1..=OUTPUTS).map(|n| format!("Out {n}")).collect(),
            device_present,
            0,
            unix_ms(),
        )))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Subscription 1 to `name`, output 3 from stream channel 1.
fn sub(name: &str, sdp: Option<String>) -> Subscription {
    Subscription {
        id: 1,
        label: "Desk".to_string(),
        name: name.to_string(),
        identity: None,
        enabled: true,
        last_ptp: false,
        redundant_set: 0,
        map: vec![MapEntry {
            output: 3,
            channel: 1,
        }],
        paths: vec![PathEntry { endpoint: 1, sdp }],
    }
}

/// A tone on both channels of a stream, sent from its own thread until stopped. It can be told
/// to lose packets (built, timed and counted as sent, then not handed to the network, as a
/// network that lost them) or to restart.
struct Sender {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    stream: StreamInfo,
    /// Packets to lose from the next one on.
    drops: Arc<AtomicU64>,
    /// Restart after this many ms without sending (0 = none asked).
    restart_ms: Arc<AtomicU64>,
}

impl Sender {
    fn start(interface: Ipv4Addr, name: &str, group: Ipv4Addr, port: u16) -> Sender {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let drops = Arc::new(AtomicU64::new(0));
        let to_drop = drops.clone();
        let restart_ms = Arc::new(AtomicU64::new(0));
        let to_restart = restart_ms.clone();
        let mut config = SendConfig::new(name, 2);
        config.destination = Some(group);
        config.port = port;
        let thread = std::thread::spawn(move || {
            let open = |config: SendConfig| {
                let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
                SendSession::open(interface, config, None, model).expect("the sender opens")
            };
            let mut session = open(config.clone());
            tx.send(session.stream().clone()).unwrap();
            let mut tone = Tone::new(1000.0, LEVEL_DB, RATE, 2);
            while !stopping.load(Ordering::Relaxed) {
                for _ in 0..to_drop.swap(0, Ordering::Relaxed) {
                    session.drop_next_packet_for_tests();
                }
                let pause = to_restart.swap(0, Ordering::Relaxed);
                if pause > 0 {
                    // The same stream from a new session: a new SSRC and sequence base, the
                    // announcement left up for the new one to replace.
                    session.leave_announced();
                    drop(session);
                    std::thread::sleep(Duration::from_millis(pause));
                    session = open(config.clone());
                }
                session.send_next(&mut tone);
            }
        });
        let stream = rx.recv().expect("the sender started");
        Sender {
            stop,
            thread: Some(thread),
            stream,
            drops,
            restart_ms,
        }
    }

    /// Loses the next `n` packets.
    fn lose(&self, n: u64) {
        self.drops.store(n, Ordering::Relaxed);
    }

    /// Stops sending for `ms`, then sends the stream again from a new session.
    fn restart_after(&self, ms: u64) {
        self.restart_ms.store(ms, Ordering::Relaxed);
    }

    /// Stops sending; the announcement is withdrawn as the session drops.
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
    out: Vec<f32>,
}

impl Card {
    fn new(sink: &TestSink) -> Card {
        Card {
            sink: sink.clone(),
            began: Instant::now(),
            blocks: 0,
            out: Vec::new(),
        }
    }

    /// Renders the blocks now due, waiting a moment if none is.
    fn run(&mut self) {
        let due = self.began.elapsed().as_millis() as u64 / 10;
        if due <= self.blocks {
            std::thread::sleep(Duration::from_millis(2));
        }
        while self.blocks < due {
            let block = self.sink.render(BLOCK);
            self.out.extend(block);
            self.blocks += 1;
        }
    }

    /// Renders until `what` holds, for at most `limit`.
    fn until(&mut self, limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
        let began = Instant::now();
        while !done() {
            assert!(began.elapsed() < limit, "{what}: not within {limit:?}");
            self.run();
        }
    }

    /// Renders 200 ms more, and checks that this output (1-based) plays the tone and the others
    /// nothing.
    fn assert_heard_on(&mut self, output: usize) {
        let start = self.out.len();
        while self.out.len() < start + 20 * BLOCK * OUTPUTS {
            self.run();
        }
        let last = &self.out[start + 10 * BLOCK * OUTPUTS..];
        let peak = |channel: usize, samples: &[f32]| {
            samples
                .iter()
                .skip(channel)
                .step_by(OUTPUTS)
                .fold(0.0f32, |p, s| p.max(s.abs()))
        };
        let level = 20.0 * f64::from(peak(output - 1, last)).log10();
        assert!(
            (level - LEVEL_DB).abs() < 1.0,
            "output {output} at {level:.2} dBFS"
        );
        for silent in (0..OUTPUTS).filter(|c| *c != output - 1) {
            assert_eq!(peak(silent, &self.out), 0.0, "output {}", silent + 1);
        }
    }
}

fn opener(sink: &TestSink) -> SinkOpener {
    let sink = sink.clone();
    Box::new(move || Ok(Box::new(sink.clone()) as Box<dyn Sink>))
}

fn fine(core: &Shared) -> Option<Fine> {
    lock(core).state(1).map(|s| s.fine)
}

fn lines(core: &Shared) -> Vec<String> {
    lock(core)
        .history()
        .newest(1000)
        .into_iter()
        .filter(|e| e.subscription == 1)
        .map(|e| e.line)
        .collect()
}

fn options(interface: Ipv4Addr, lookup: Lookup) -> EngineOptions {
    // Multicast discovery is SAP alone on the interface given: Paradiso's own browser would also
    // open port 5353 for RAVENNA, which no test may. A Dns lookup sends nothing to a group.
    let discovery = matches!(lookup, Lookup::Multicast).then(SapOnly::starter);
    EngineOptions {
        interface,
        lookup,
        discovery,
        tick_ms: 50,
        clock: Clock::new(),
        sends: SendRules::default(),
    }
}

/// A send path with no input device, for an engine that only receives.
fn no_sends(interface: Ipv4Addr) -> Box<dyn SendPath> {
    Box::new(SessionSends::new(
        interface,
        Box::new(|| Err("no input device in this test".to_string())),
    ))
}

/// A DNS server address on this machine where nothing answers: discovery finds nothing.
fn silent_dns() -> (UdpSocket, Lookup) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = socket.local_addr().unwrap().port();
    let lookup = Lookup::Dns {
        server: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        domain: "anyway-route.test".to_string(),
    };
    (socket, lookup)
}

#[test]
fn a_subscription_added_while_running_is_heard() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("added");
    let core = dir.core(true);
    let sink = TestSink::new(OUTPUTS, RATE);
    let notified = Arc::new(AtomicUsize::new(0));
    let count = notified.clone();
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        no_sends(interface),
        options(interface, Lookup::Multicast),
        Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .expect("the engine starts");
    let name = "anyway-route engine added";
    let mut sender = Sender::start(interface, name, Ipv4Addr::new(239, 69, 252, 1), 5121);

    lock(&core)
        .add(engine.now_ms(), unix_ms(), sub(name, None))
        .unwrap();
    let mut card = Card::new(&sink);
    card.until(DEADLINE, "receiving", || {
        fine(&core) == Some(Fine::Receiving)
    });
    card.assert_heard_on(3);
    assert!(
        notified.load(Ordering::Relaxed) > 0,
        "notify was never called"
    );
    // The description found was remembered.
    assert!(lock(&core).patch().subscriptions[0].paths[0].sdp.is_some());

    engine.stop();
    sender.stop();
}

#[test]
fn the_sender_stopping_is_missing_and_starting_again_is_heard() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("missing");
    let core = dir.core(true);
    let name = "anyway-route engine missing";
    let (group, port) = (Ipv4Addr::new(239, 69, 252, 2), 5122);
    lock(&core).add(0, unix_ms(), sub(name, None)).unwrap();
    let sink = TestSink::new(OUTPUTS, RATE);
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        no_sends(interface),
        options(interface, Lookup::Multicast),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let mut sender = Sender::start(interface, name, group, port);
    let mut card = Card::new(&sink);
    card.until(DEADLINE, "receiving", || {
        fine(&core) == Some(Fine::Receiving)
    });

    sender.stop();
    card.until(Duration::from_secs(4), "missing", || {
        fine(&core) == Some(Fine::Missing)
    });

    let mut sender = Sender::start(interface, name, group, port);
    card.until(DEADLINE, "receiving again", || {
        fine(&core) == Some(Fine::Receiving)
    });
    card.assert_heard_on(3);
    let said = lines(&core);
    assert!(said.iter().any(|l| l.contains("missing")), "{said:?}");
    assert!(
        said.iter().any(|l| l.contains("receiving again")),
        "{said:?}"
    );
    // The silence before "missing" was a dropout, said once; then the counts so far.
    let gaps: Vec<&String> = said
        .iter()
        .filter(|l| l.starts_with("dropout: ") && l.contains("until it stopped receiving"))
        .collect();
    assert_eq!(gaps.len(), 1, "{said:?}");
    assert!(
        said.iter()
            .any(|l| l.starts_with("stopped receiving after ")),
        "{said:?}"
    );
    let counted = lock(&core).counters(1).expect("counted");
    assert!(counted.since_receiving.received > 0, "{counted:?}");
    assert!(
        counted.since_start.received > counted.since_receiving.received,
        "{counted:?}"
    );
    assert!(counted.since_start.dropouts >= 1, "{counted:?}");

    engine.stop();
    sender.stop();
    let said = lines(&core);
    assert!(
        said.iter()
            .any(|l| l.starts_with("the engine is stopping: since it started, ")),
        "{said:?}"
    );
}

#[test]
fn a_restarted_engine_plays_before_discovery_speaks() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("restart");
    let name = "anyway-route engine restart";
    let mut sender = Sender::start(interface, name, Ipv4Addr::new(239, 69, 252, 3), 5123);
    {
        let core = dir.core(true);
        lock(&core).add(0, unix_ms(), sub(name, None)).unwrap();
        let sink = TestSink::new(OUTPUTS, RATE);
        let engine = Engine::start(
            core.clone(),
            Runner::new(interface, opener(&sink)),
            no_sends(interface),
            options(interface, Lookup::Multicast),
            Box::new(|| {}),
        )
        .expect("the engine starts");
        let mut card = Card::new(&sink);
        card.until(DEADLINE, "receiving", || {
            fine(&core) == Some(Fine::Receiving)
        });
        engine.stop();
        assert!(lock(&core).patch().subscriptions[0].paths[0].sdp.is_some());
    }

    // A new engine on the same file, where discovery finds nothing.
    let core = dir.core(true);
    let (_dns, lookup) = silent_dns();
    let sink = TestSink::new(OUTPUTS, RATE);
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        no_sends(interface),
        options(interface, lookup),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let mut card = Card::new(&sink);
    card.until(DEADLINE, "receiving from the stored description", || {
        fine(&core) == Some(Fine::Receiving)
    });
    card.assert_heard_on(3);
    let said = lines(&core);
    assert!(
        said.iter()
            .any(|l| l.contains("joining the last known description")),
        "{said:?}"
    );

    engine.stop();
    sender.stop();
}

#[test]
fn no_device_then_a_device() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("no-device");
    let name = "anyway-route engine device";
    let mut sender = Sender::start(interface, name, Ipv4Addr::new(239, 69, 252, 4), 5124);
    let core = dir.core(false);
    lock(&core)
        .add(0, unix_ms(), sub(name, Some(sender.stream.to_sdp())))
        .unwrap();
    let sink = TestSink::new(OUTPUTS, RATE);
    let there = Arc::new(AtomicBool::new(false));
    let opener: SinkOpener = {
        let (sink, there) = (sink.clone(), there.clone());
        Box::new(move || match there.load(Ordering::Relaxed) {
            true => Ok(Box::new(sink.clone()) as Box<dyn Sink>),
            false => Err("no such device".to_string()),
        })
    };
    let (_dns, lookup) = silent_dns();
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener),
        no_sends(interface),
        options(interface, lookup),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let mut card = Card::new(&sink);
    card.until(DEADLINE, "no output device", || {
        fine(&core) == Some(Fine::NoOutputDevice)
    });

    there.store(true, Ordering::Relaxed);
    card.until(DEADLINE, "receiving once the device is there", || {
        fine(&core) == Some(Fine::Receiving)
    });
    card.assert_heard_on(3);
    let said = lines(&core);
    assert!(said.iter().any(|l| l == "no output device"), "{said:?}");
    let engine_said: Vec<String> = lock(&core)
        .history()
        .newest(1000)
        .into_iter()
        .filter(|e| e.subscription == 0)
        .map(|e| e.line)
        .collect();
    assert!(
        engine_said.iter().any(|l| l.contains("no such device")),
        "{engine_said:?}"
    );

    engine.stop();
    sender.stop();
}

const CHANGED: EventId = EventId { level: 1, index: 1 };

/// A controller on a real TCP connection, writing and reading OCP.1 bytes.
struct Controller {
    stream: TcpStream,
    framer: Framer,
    next_handle: u32,
    /// The properties whose change was notified, with the object that changed.
    changes: Vec<(u32, PropertyId)>,
}

impl Controller {
    fn connect(addr: SocketAddr) -> Controller {
        let stream = TcpStream::connect(addr).expect("the face accepts");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Controller {
            stream,
            framer: Framer::default(),
            next_handle: 1,
            changes: Vec::new(),
        }
    }

    fn call<P: Params, R: Params>(
        &mut self,
        ono: u32,
        method: MethodId,
        params: &P,
    ) -> Result<R, OcaStatus> {
        let handle = self.next_handle;
        self.next_handle += 1;
        let mut buf = Vec::new();
        let command = Command::with_params(handle, ono, method, params, &mut buf).unwrap();
        let mut pdu = Vec::new();
        encode_pdu(
            &Pdu::Commands {
                response_required: true,
                messages: vec![command],
            },
            &mut pdu,
        )
        .unwrap();
        self.stream.write_all(&pdu).unwrap();
        let mut bytes = [0u8; 4096];
        let asked = Instant::now();
        loop {
            assert!(
                asked.elapsed() < DEADLINE,
                "the face did not answer method {}.{} within {DEADLINE:?}",
                method.level,
                method.index
            );
            while let Some(pdu) = self.framer.next_pdu().unwrap() {
                let responses = match decode_pdu(&pdu).unwrap().pdu {
                    Pdu::Responses(responses) => responses,
                    Pdu::Notifications2(ns) => {
                        for n in ns.iter().filter(|n| n.event == CHANGED) {
                            let raw = PropertyChangedRaw::parse(n.data).unwrap();
                            self.changes.push((n.emitter, raw.property));
                        }
                        continue;
                    }
                    _ => continue,
                };
                if let Some(r) = responses.iter().find(|r| r.handle == handle) {
                    let status = r.oca_status().unwrap();
                    if status != OcaStatus::OK {
                        return Err(status);
                    }
                    return Ok(r.params::<R>().unwrap());
                }
            }
            let n = self.stream.read(&mut bytes).expect("the face answers");
            assert!(n > 0, "the face closed the connection");
            self.framer.push(&bytes[..n]);
        }
    }

    /// Subscribes to an object's property changes.
    fn subscribe(&mut self, ono: u32) {
        let event = OcaEvent {
            emitter_o_no: ono,
            event_id: OcaEventID {
                def_level: CHANGED.level,
                event_index: CHANGED.index,
            },
        };
        let () = self
            .call(
                SUBSCRIPTION_MANAGER,
                sm::ADD_SUBSCRIPTION2,
                &(event, OcaNotificationDeliveryMode::Normal, Vec::<u8>::new()),
            )
            .unwrap();
    }

    fn status(&mut self, transport: u32, id: u32) -> EpState {
        let (s,): (OcaMediaStreamEndpointStatus,) = self
            .call(transport, mta::GET_ENDPOINT_STATUS, &(id,))
            .unwrap();
        s.state
    }
}

/// An engine that is stopped within DEADLINE or the test fails, saying so: stopping joins the
/// engine's thread, which waits for its sends to be withdrawn. It stops the engine when dropped
/// too, so a test that fails does not wait on it for ever either.
struct BoundedEngine(Option<Engine>);

impl BoundedEngine {
    fn new(engine: Engine) -> BoundedEngine {
        BoundedEngine(Some(engine))
    }

    fn stop(self) {}
}

impl Drop for BoundedEngine {
    fn drop(&mut self) {
        let Some(engine) = self.0.take() else { return };
        let (done, stopped) = mpsc::channel();
        std::thread::spawn(move || {
            drop(engine);
            let _ = done.send(());
        });
        if stopped.recv_timeout(DEADLINE).is_err() {
            let said = format!("the engine did not stop within {DEADLINE:?}");
            if std::thread::panicking() {
                eprintln!("{said}");
            } else {
                panic!("{said}");
            }
        }
    }
}

/// The face served on 127.0.0.1 and the engine, sharing a clock, on one core.
struct Served {
    engine: BoundedEngine,
    server: tokio::task::JoinHandle<io::Result<()>>,
    addr: SocketAddr,
    transport: u32,
    extension: u32,
    sink: TestSink,
    _dns: Option<UdpSocket>,
}

fn serve(rt: &tokio::runtime::Runtime, core: &Shared, interface: Ipv4Addr) -> Served {
    let (dns, lookup) = silent_dns();
    let mut served = serve_with(
        rt,
        core,
        interface,
        no_sends(interface),
        lookup,
        SendRules::default(),
    );
    served._dns = Some(dns);
    served
}

fn serve_with(
    rt: &tokio::runtime::Runtime,
    core: &Shared,
    interface: Ipv4Addr,
    sends: Box<dyn SendPath>,
    lookup: Lookup,
    rules: SendRules,
) -> Served {
    let clock = Clock::new();
    let face = control::build(core.clone(), Arc::new(move || clock.now()));
    let transport = face.transport.ono();
    let extension = face.extension.ono();
    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let (server, notify) = rt
        .block_on(control::serve(face, core.clone(), local))
        .expect("the face binds");
    let addr = server.local_addr();
    let server = rt.spawn(server.run());
    let sink = TestSink::new(OUTPUTS, RATE);
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        sends,
        EngineOptions {
            clock,
            sends: rules,
            ..options(interface, lookup)
        },
        notify,
    )
    .expect("the engine starts");
    Served {
        engine: BoundedEngine::new(engine),
        server,
        addr,
        transport,
        extension,
        sink,
        _dns: None,
    }
}

#[test]
fn patched_over_tcp_and_heard() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("tcp");
    let name = "anyway-route engine tcp";
    let mut sender = Sender::start(interface, name, Ipv4Addr::new(239, 69, 252, 7), 5127);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();

    let core = dir.core(true);
    let served = serve(&rt, &core, interface);
    let mut controller = Controller::connect(served.addr);
    let t = served.transport;
    controller.subscribe(t);
    let endpoint = OcaMediaStreamEndpoint {
        id_internal: 0,
        id_external: Vec::new(),
        direction: OcaIODirection::Input,
        user_label: "Desk".to_string(),
        network_assignment_i_ds: Vec::new(),
        stream_mode_capability_i_ds: Vec::new(),
        clock_o_no: 0,
        channel_map_dynamic: true,
        channel_map: OcaMultiMap(vec![(
            1,
            OcaPortID {
                direction: OcaIODirection::Output,
                index: 2,
            },
        )]),
        alignment_level: 0.0,
        current_stream_mode: transport::no_stream_mode(),
        security_type: OcaSecurityType::None,
        stream_cast_mode: OcaMediaStreamCastMode::Unknown,
        adaptation_data: adaptation::write(&Adaptation {
            name: name.to_string(),
            identity: None,
            sdp: Some(sender.stream.to_sdp()),
        }),
        redundant_set_id: 0,
    };
    let (added,): (OcaMediaStreamEndpoint,) = controller
        .call(t, mta::ADD_ENDPOINT, &(endpoint, EpState::Running))
        .unwrap();
    assert_eq!(added.id_internal, 1);
    let mut card = Card::new(&served.sink);
    card.until(DEADLINE, "running, as AES70 says", || {
        controller.status(t, 1) == EpState::Running
    });
    card.assert_heard_on(2);
    // The engine's notify woke the face: the statuses were announced.
    card.until(DEADLINE, "the statuses announced", || {
        controller.status(t, 1);
        controller
            .changes
            .contains(&(t, mta::PROP_ENDPOINT_STATUSES))
    });
    assert!(controller.changes.contains(&(t, mta::PROP_ENDPOINTS)));
    served.engine.stop();
    served.server.abort();
    drop(controller);
    drop(core);

    // The engine and the face again, on the same file, with no further command.
    let core = dir.core(true);
    let served = serve(&rt, &core, interface);
    let mut controller = Controller::connect(served.addr);
    let t = served.transport;
    let mut card = Card::new(&served.sink);
    card.until(DEADLINE, "running again, as AES70 says", || {
        controller.status(t, 1) == EpState::Running
    });
    card.assert_heard_on(2);
    assert_eq!(fine(&core), Some(Fine::Receiving));

    served.engine.stop();
    served.server.abort();
    sender.stop();
}

/// A test sink whose first add panics.
struct PanickySink {
    sink: TestSink,
    armed: Arc<AtomicBool>,
}

impl Sink for PanickySink {
    fn channels(&self) -> usize {
        self.sink.channels()
    }
    fn rate(&self) -> u32 {
        self.sink.rate()
    }
    fn add(&mut self, config: FeedConfig) -> Result<(FeedId, Arc<PlayerStats>), AddError> {
        if self.armed.swap(false, Ordering::Relaxed) {
            panic!("a test fault");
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
fn a_fault_in_a_pass_is_said_and_the_engine_carries_on() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("fault");
    let name = "anyway-route engine fault";
    let mut sender = Sender::start(interface, name, Ipv4Addr::new(239, 69, 252, 5), 5125);
    let core = dir.core(true);
    let sink = TestSink::new(OUTPUTS, RATE);
    let armed = Arc::new(AtomicBool::new(true));
    let opener: SinkOpener = {
        let (sink, armed) = (sink.clone(), armed.clone());
        Box::new(move || {
            Ok(Box::new(PanickySink {
                sink: sink.clone(),
                armed: armed.clone(),
            }) as Box<dyn Sink>)
        })
    };
    let (_dns, lookup) = silent_dns();
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener),
        no_sends(interface),
        options(interface, lookup),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    lock(&core)
        .add(
            engine.now_ms(),
            unix_ms(),
            sub(name, Some(sender.stream.to_sdp())),
        )
        .unwrap();
    let mut card = Card::new(&sink);
    let fault_said = || {
        lock(&core)
            .history()
            .newest(1000)
            .iter()
            .any(|e| e.subscription == 1 && e.line.contains("a test fault"))
    };
    card.until(DEADLINE, "the fault said", fault_said);

    // The join that faulted is a failed join: the resolver joins it again, with no help.
    card.until(DEADLINE, "receiving after the fault", || {
        fine(&core) == Some(Fine::Receiving)
    });
    card.assert_heard_on(3);

    engine.stop();
    sender.stop();
}

#[test]
fn an_output_given_to_another_subscription_falls_silent_at_once() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("refeed");
    let name = "anyway-route engine refeed";
    let mut sender = Sender::start(interface, name, Ipv4Addr::new(239, 69, 252, 6), 5126);
    let core = dir.core(true);
    let sink = TestSink::new(OUTPUTS, RATE);
    let (_dns, lookup) = silent_dns();
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        no_sends(interface),
        options(interface, lookup),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let mut x = sub(name, Some(sender.stream.to_sdp()));
    x.map.insert(
        0,
        MapEntry {
            output: 2,
            channel: 1,
        },
    );
    lock(&core).add(engine.now_ms(), unix_ms(), x).unwrap();
    let mut card = Card::new(&sink);
    card.until(DEADLINE, "receiving", || {
        fine(&core) == Some(Fine::Receiving)
    });

    // Output 3 goes to a subscription whose stream does not exist.
    let mut y = sub("anyway-route engine nobody", None);
    y.id = 2;
    y.paths[0].endpoint = 2;
    lock(&core).add(engine.now_ms(), unix_ms(), y).unwrap();
    let output = |samples: &[f32], n: usize| -> Vec<f32> {
        samples
            .iter()
            .skip(n - 1)
            .step_by(OUTPUTS)
            .copied()
            .collect()
    };
    let began = Instant::now();
    let mut from = card.out.len();
    loop {
        assert!(began.elapsed() < DEADLINE, "output 3 never fell silent");
        card.run();
        let new = &card.out[from..];
        if new.len() >= BLOCK * OUTPUTS {
            if output(new, 3).iter().all(|s| *s == 0.0) {
                break;
            }
            from = card.out.len();
        }
    }
    let start = card.out.len();
    while card.out.len() < start + 50 * BLOCK * OUTPUTS {
        card.run();
    }
    let after = &card.out[start..];
    assert!(
        output(after, 3).iter().all(|s| *s == 0.0),
        "output 3 sounds"
    );
    let last = output(&after[40 * BLOCK * OUTPUTS..], 2);
    let peak = last.iter().fold(0.0f32, |p, s| p.max(s.abs()));
    let level = 20.0 * f64::from(peak).log10();
    assert!(
        (level - LEVEL_DB).abs() < 1.0,
        "output 2 at {level:.2} dBFS"
    );
    assert_eq!(fine(&core), Some(Fine::Receiving));
    assert_eq!(lock(&core).state(2).map(|s| s.fine), Some(Fine::Missing));

    engine.stop();
    sender.stop();
}

fn engine_lines(core: &Shared) -> Vec<String> {
    lock(core)
        .history()
        .since(0)
        .into_iter()
        .filter(|e| e.subscription == 0)
        .map(|e| e.line)
        .collect()
}

#[test]
fn a_device_that_fails_is_said_lost_at_once_and_said_opened_again() {
    let Some(interface) = interface() else { return };
    let dir = Dir::new("device-lost");
    let core = dir.core(true);
    let nobody = "anyway-route engine nobody";
    let sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 {interface}\r\ns={nobody}\r\nc=IN IP4 239.69.252.9/32\r\nt=0 0\r\n\
         m=audio 5129 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n"
    );
    lock(&core)
        .add(0, unix_ms(), sub(nobody, Some(sdp)))
        .unwrap();
    let first = TestSink::new(OUTPUTS, RATE);
    let second = TestSink::new(OUTPUTS, RATE);
    let calls = Arc::new(AtomicUsize::new(0));
    let opener: SinkOpener = {
        let (first, second, calls) = (first.clone(), second.clone(), calls.clone());
        Box::new(move || match calls.fetch_add(1, Ordering::Relaxed) {
            0 => Ok(Box::new(first.clone()) as Box<dyn Sink>),
            _ => Ok(Box::new(second.clone()) as Box<dyn Sink>),
        })
    };
    let (_dns, lookup) = silent_dns();
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener),
        no_sends(interface),
        options(interface, lookup),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let began = Instant::now();
    while fine(&core) == Some(Fine::NoOutputDevice) || fine(&core).is_none() {
        assert!(began.elapsed() < DEADLINE, "never joined");
        std::thread::sleep(Duration::from_millis(10));
    }
    first.fail("unplugged");
    let failed = Instant::now();
    while fine(&core) != Some(Fine::NoOutputDevice) {
        assert!(
            failed.elapsed() < Duration::from_millis(1_000),
            "a dead device shown alive: {:?}",
            fine(&core)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let said = engine_lines(&core);
    assert!(
        said.iter()
            .any(|l| l.contains("lost") && l.contains("unplugged")),
        "{said:?}"
    );
    while fine(&core) == Some(Fine::NoOutputDevice) {
        assert!(failed.elapsed() < DEADLINE, "never opened again");
        std::thread::sleep(Duration::from_millis(20));
    }
    let said = engine_lines(&core);
    assert!(said.iter().any(|l| l.contains("opened again")), "{said:?}");
    engine.stop();
}

// The send side: an engine sending from a tone source of four inputs (input k at -6k dBFS), on
// loopback, with the start options that send on any link on the engine's own clock,
// so that the tests need neither a wired network nor a PTP master.

/// Sends on any link, timed by the engine's own clock.
const ANY_LINK: SendRules = SendRules {
    allow_wifi: true,
    clock: SendClock::Own,
};
const INPUTS: usize = 4;

/// A core whose patch has four inputs and no default send, opened with ANY_LINK.
fn send_core(dir: &Dir) -> Shared {
    Arc::new(Mutex::new(Core::open_with(
        Store::at(dir.0.join("patch.toml")),
        None,
        NewPatch {
            name: "Anyway Route send test".to_string(),
            device: None,
            outputs: (1..=OUTPUTS).map(|n| format!("Out {n}")).collect(),
            input_device: None,
            inputs: (1..=INPUTS).map(|n| format!("In {n}")).collect(),
            send_name: String::new(),
        },
        ANY_LINK,
        true,
        0,
        unix_ms(),
    )))
}

fn tone_sends(interface: Ipv4Addr) -> Box<dyn SendPath> {
    let tone = ToneSource::new(INPUTS);
    Box::new(SessionSends::new(
        interface,
        Box::new(move || Ok(Box::new(tone.clone()) as Box<dyn SoundSource>)),
    ))
}

/// An engine that sends, and looks for streams with multicast (to see conflicts).
fn start_sender(core: &Shared, interface: Ipv4Addr) -> Engine {
    let sink = TestSink::new(OUTPUTS, RATE);
    Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        tone_sends(interface),
        EngineOptions {
            sends: ANY_LINK,
            ..options(interface, Lookup::Multicast)
        },
        Box::new(|| {}),
    )
    .expect("the engine starts")
}

fn send_fine(core: &Shared, id: u32) -> Option<SendFine> {
    lock(core).send_state(id).map(|s| s.fine)
}

/// Waits, without a card to render, until `what` holds.
fn wait(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < limit, "{what}: not within {limit:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What SAP shows on the interface, as a receiver sees it.
struct Watcher {
    browser: SapOnly,
    events: Vec<StreamEvent>,
    /// Every event seen since the log was last cleared, taken or not.
    log: Vec<StreamEvent>,
}

impl Watcher {
    fn start(interface: Ipv4Addr) -> Watcher {
        Watcher {
            browser: SapOnly::start(interface).expect("SAP"),
            events: Vec::new(),
            log: Vec::new(),
        }
    }

    /// Polls until an event `matches`; returns it.
    fn until(&mut self, what: &str, mut matches: impl FnMut(&StreamEvent) -> bool) -> StreamEvent {
        let began = Instant::now();
        loop {
            if let Some(i) = self.events.iter().position(&mut matches) {
                let found = self.events.remove(i);
                self.events.drain(..i);
                return found;
            }
            self.events.clear();
            assert!(
                began.elapsed() < DEADLINE,
                "{what}: not within {DEADLINE:?}"
            );
            self.browser.poll(&mut self.events).unwrap();
            self.log.extend(self.events.iter().cloned());
        }
    }

    /// Everything seen in `wait`.
    fn during(&mut self, wait: Duration) -> Vec<StreamEvent> {
        let mut seen = std::mem::take(&mut self.events);
        let began = Instant::now();
        while began.elapsed() < wait {
            let from = seen.len();
            self.browser.poll(&mut seen).unwrap();
            self.log.extend(seen[from..].iter().cloned());
        }
        seen
    }
}

/// The key a receiver knows a send's session by.
fn key_of(interface: Ipv4Addr, session_id: u64) -> SessionKey {
    SessionKey::Sap {
        origin: interface.into(),
        session_id,
    }
}

fn found_at(event: &StreamEvent, key: &SessionKey) -> Option<StreamInfo> {
    match event {
        StreamEvent::Found { stream, key: k, .. } if k == key => Some(stream.clone()),
        _ => None,
    }
}

fn is_lost(event: &StreamEvent, key: &SessionKey) -> bool {
    matches!(event, StreamEvent::Lost { key: k, .. } if k == key)
}

/// Adds an enabled send of `sources` named `name`; returns (id, session id, group).
fn add_send(core: &Shared, now_ms: u64, name: &str, sources: Vec<u16>) -> (u32, u64, Ipv4Addr) {
    let mut core = lock(core);
    let id = core
        .add_send(
            now_ms,
            unix_ms(),
            NewSend {
                name: name.to_string(),
                sources,
                enabled: true,
            },
        )
        .unwrap();
    let s = core.patch().send(id).unwrap().clone();
    (id, s.session_id, s.group)
}

/// The level of each output over the last 100 ms of 200 ms more rendered, in dBFS.
fn output_levels(card: &mut Card) -> Vec<f64> {
    let start = card.out.len();
    while card.out.len() < start + 20 * BLOCK * OUTPUTS {
        card.run();
    }
    let last = &card.out[start + 10 * BLOCK * OUTPUTS..];
    (0..OUTPUTS)
        .map(|c| {
            let peak = last
                .iter()
                .skip(c)
                .step_by(OUTPUTS)
                .fold(0.0f32, |p, s| p.max(s.abs()));
            20.0 * f64::from(peak).log10()
        })
        .collect()
}

#[test]
fn a_send_is_announced_as_stored_and_a_second_engine_hears_its_inputs_in_the_order_picked() {
    let Some(interface) = interface() else { return };
    let mut watcher = Watcher::start(interface);
    let dir = Dir::new("send-heard");
    let core = send_core(&dir);
    let sender = start_sender(&core, interface);
    let name = "anyway-route engine send heard";
    let (id, session_id, group) = add_send(&core, sender.now_ms(), name, vec![3, 1]);
    wait(DEADLINE, "sending", || {
        send_fine(&core, id) == Some(SendFine::Sending)
    });
    let key = key_of(interface, session_id);
    let event = watcher.until("announced", |e| found_at(e, &key).is_some());
    let stream = found_at(&event, &key).unwrap();
    assert_eq!(stream.name, name);
    assert_eq!(stream.session_id, session_id);
    assert_eq!((stream.destination, stream.port), (group, 5004));
    assert_eq!(stream.channels, 2);
    assert!(lock(&core).send_state(id).unwrap().sdp.is_some());

    // A second engine subscribes by name: stream channel 1 to output 1, channel 2 to output 2.
    let other = Dir::new("send-hearer");
    let hearer = other.core(true);
    let sink = TestSink::new(OUTPUTS, RATE);
    let receiving = Engine::start(
        hearer.clone(),
        Runner::new(interface, opener(&sink)),
        no_sends(interface),
        options(interface, Lookup::Multicast),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let mut both = sub(name, None);
    both.map = vec![
        MapEntry {
            output: 1,
            channel: 1,
        },
        MapEntry {
            output: 2,
            channel: 2,
        },
    ];
    lock(&hearer)
        .add(receiving.now_ms(), unix_ms(), both)
        .unwrap();
    let mut card = Card::new(&sink);
    card.until(DEADLINE, "receiving the send", || {
        fine(&hearer) == Some(Fine::Receiving)
    });
    let levels = output_levels(&mut card);
    // Channel 1 carries input 3 (-18 dBFS), channel 2 input 1 (-6 dBFS).
    assert!((levels[0] - tone_level_db(2)).abs() < 1.0, "{levels:?}");
    assert!((levels[1] - tone_level_db(0)).abs() < 1.0, "{levels:?}");
    assert!(levels[2] == f64::NEG_INFINITY && levels[3] == f64::NEG_INFINITY);

    receiving.stop();
    sender.stop();
    // Stopping the engine withdraws the send.
    watcher.until("withdrawn at the stop", |e| is_lost(e, &key));
}

#[test]
fn a_rename_keeps_the_session_and_a_disable_withdraws_it() {
    let Some(interface) = interface() else { return };
    let mut watcher = Watcher::start(interface);
    let dir = Dir::new("send-rename");
    let core = send_core(&dir);
    let engine = start_sender(&core, interface);
    let (id, session_id, group) = add_send(
        &core,
        engine.now_ms(),
        "anyway-route engine send name",
        vec![1, 2],
    );
    let key = key_of(interface, session_id);
    watcher.until("announced", |e| found_at(e, &key).is_some());

    watcher.log.clear();
    lock(&core)
        .rename_send(
            engine.now_ms(),
            unix_ms(),
            id,
            "anyway-route engine send renamed".into(),
        )
        .unwrap();
    let event = watcher.until("announced under the new name", |e| {
        found_at(e, &key).is_some_and(|s| s.name == "anyway-route engine send renamed")
    });
    let stream = found_at(&event, &key).unwrap();
    assert_eq!((stream.session_id, stream.destination), (session_id, group));
    watcher.during(Duration::from_millis(1_500));
    assert!(
        !watcher.log.iter().any(|e| is_lost(e, &key)),
        "the rename withdrew the session: {:?}",
        watcher.log
    );
    wait(DEADLINE, "sending again", || {
        send_fine(&core, id) == Some(SendFine::Sending)
    });

    lock(&core)
        .set_send_enabled(engine.now_ms(), unix_ms(), id, false)
        .unwrap();
    // Withdrawn at once, not left to time out.
    let began = Instant::now();
    watcher.until("withdrawn", |e| is_lost(e, &key));
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(send_fine(&core, id), Some(SendFine::Disabled));
    engine.stop();
}

#[test]
fn another_origin_at_a_sends_address_stops_it_and_a_repick_sends_it_at_a_new_one() {
    let Some(interface) = interface() else { return };
    let mut watcher = Watcher::start(interface);
    let dir = Dir::new("send-conflict");
    let core = send_core(&dir);
    let engine = start_sender(&core, interface);
    let (id, session_id, group) = add_send(
        &core,
        engine.now_ms(),
        "anyway-route engine send clash",
        vec![1],
    );
    let key = key_of(interface, session_id);
    watcher.until("announced", |e| found_at(e, &key).is_some());
    wait(DEADLINE, "sending", || {
        send_fine(&core, id) == Some(SendFine::Sending)
    });

    // Another stream, under another session id, at the send's group and port.
    let mut rival = Sender::start(interface, "anyway-route engine send rival", group, 5004);
    assert_ne!(rival.stream.session_id, session_id);
    wait(DEADLINE, "in conflict", || {
        send_fine(&core, id) == Some(SendFine::Conflict)
    });
    watcher.until("the send withdrawn", |e| is_lost(e, &key));
    let said: Vec<String> = lock(&core)
        .history()
        .newest(1000)
        .into_iter()
        .filter(|e| e.subscription == id)
        .map(|e| e.line)
        .collect();
    assert!(said.iter().any(|l| l.contains("conflict")), "{said:?}");

    let moved = lock(&core)
        .repick_send_group(engine.now_ms(), unix_ms(), id)
        .unwrap();
    assert_ne!(moved, group);
    wait(DEADLINE, "sending at the new address", || {
        send_fine(&core, id) == Some(SendFine::Sending)
    });
    let event = watcher.until("announced at the new address", |e| {
        found_at(e, &key).is_some_and(|s| s.destination == moved)
    });
    assert_eq!(found_at(&event, &key).unwrap().session_id, session_id);
    rival.stop();
    engine.stop();
}

#[test]
fn a_restarted_engine_sends_the_same_session_to_the_same_address() {
    let Some(interface) = interface() else { return };
    let mut watcher = Watcher::start(interface);
    let dir = Dir::new("send-restart");
    let (id, session_id, group) = {
        let core = send_core(&dir);
        let engine = start_sender(&core, interface);
        let added = add_send(
            &core,
            engine.now_ms(),
            "anyway-route engine send again",
            vec![2],
        );
        wait(DEADLINE, "sending", || {
            send_fine(&core, added.0) == Some(SendFine::Sending)
        });
        engine.stop();
        added
    };
    let key = key_of(interface, session_id);
    watcher.until("withdrawn at the stop", |e| is_lost(e, &key));

    // The engine again, on the same file, with no further command.
    let core = send_core(&dir);
    let engine = start_sender(&core, interface);
    let event = watcher.until("announced again", |e| found_at(e, &key).is_some());
    let stream = found_at(&event, &key).unwrap();
    assert_eq!(
        (stream.session_id, stream.destination, stream.port),
        (session_id, group, 5004)
    );
    wait(DEADLINE, "sending", || {
        send_fine(&core, id) == Some(SendFine::Sending)
    });
    engine.stop();
}

// A send heard end to end, as strictly as the engine is run for real: Wi-Fi not allowed and the
// engine's own clock, controlled over AES70 and received by a Paradiso session that reads what
// the engine sent.
//
// Every test here is on the loopback interface (127.0.0.1), none on a real interface (a test that
// sent to a multicast group on the machine's own network would be heard by whatever is on it).
// These four also keep Wi-Fi not allowed, which no real interface could be relied on to meet. The
// engine treats an address in 127.0.0.0/8 as wired by rule (macOS does not say what kind of link
// loopback is), and multicast sent out of loopback is heard on it on Linux, which is where these
// tests run. GitHub's macOS runners do not deliver multicast to the sender's own machine, so the
// four are on the macOS skip list of .github/workflows/ci.yml, as the other tests that hear
// their own multicast are. Where loopback multicast is not available they skip, saying so; where
// it is, and they cannot send or hear, they fail, saying what was not heard.

/// Wi-Fi not allowed, the engine's own clock (no PTP master is needed).
const STRICT: SendRules = SendRules {
    allow_wifi: false,
    clock: SendClock::Own,
};

/// A core whose patch has four inputs, the send name given ("" makes no default send), opened
/// with STRICT.
fn strict_core(dir: &Dir, send_name: &str) -> Shared {
    Arc::new(Mutex::new(Core::open_with(
        Store::at(dir.0.join("patch.toml")),
        None,
        NewPatch {
            name: "Anyway Route send test".to_string(),
            device: None,
            outputs: (1..=OUTPUTS).map(|n| format!("Out {n}")).collect(),
            input_device: None,
            inputs: (1..=INPUTS).map(|n| format!("In {n}")).collect(),
            send_name: send_name.to_string(),
        },
        STRICT,
        true,
        0,
        unix_ms(),
    )))
}

/// The face and an engine that sends from a tone source on loopback.
fn serve_sender(rt: &tokio::runtime::Runtime, core: &Shared) -> Served {
    let lo = Ipv4Addr::LOCALHOST;
    serve_with(rt, core, lo, tone_sends(lo), Lookup::Multicast, STRICT)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// AddEndpoint of an output endpoint named `name` whose stream channel k carries input
/// `sources[k]` (from 1), enabled. Returns the endpoint's ID.
fn add_send_over_aes70(
    controller: &mut Controller,
    transport: u32,
    name: &str,
    sources: &[u16],
) -> u32 {
    let endpoint = OcaMediaStreamEndpoint {
        id_internal: 0,
        id_external: Vec::new(),
        direction: OcaIODirection::Output,
        user_label: name.to_string(),
        network_assignment_i_ds: Vec::new(),
        stream_mode_capability_i_ds: Vec::new(),
        clock_o_no: 0,
        channel_map_dynamic: true,
        channel_map: OcaMultiMap(
            sources
                .iter()
                .enumerate()
                .map(|(k, &input)| {
                    (
                        k as u16 + 1,
                        OcaPortID {
                            direction: OcaIODirection::Input,
                            index: input,
                        },
                    )
                })
                .collect(),
        ),
        alignment_level: 0.0,
        current_stream_mode: transport::no_stream_mode(),
        security_type: OcaSecurityType::None,
        stream_cast_mode: OcaMediaStreamCastMode::Unknown,
        adaptation_data: Vec::new(),
        redundant_set_id: 0,
    };
    let (added,): (OcaMediaStreamEndpoint,) = controller
        .call(transport, mta::ADD_ENDPOINT, &(endpoint, EpState::Running))
        .unwrap();
    added.id_internal
}

/// What GetEndpoint says a send announces: the description in its adaptation data, once open.
fn endpoint_sdp(controller: &mut Controller, transport: u32, id: u32) -> Option<String> {
    let (endpoint,): (OcaMediaStreamEndpoint,) = controller
        .call(transport, mta::GET_ENDPOINT, &(id,))
        .unwrap();
    let text = String::from_utf8(endpoint.adaptation_data).unwrap();
    assert!(text.starts_with("anyway-route-send 1\n"), "{text}");
    text.split_once("\n\n").map(|(_, sdp)| sdp.to_string())
}

/// Waits until the send is Running as AES70 says, and returns its description.
fn running_sdp(controller: &mut Controller, transport: u32, id: u32) -> String {
    wait(DEADLINE, "the send running", || {
        controller.status(transport, id) == EpState::Running
    });
    endpoint_sdp(controller, transport, id).expect("a running send has its description")
}

/// Joins a described stream the way a receiver does, on the stream's own timing.
fn receive(sdp: &str) -> ReceiveSession {
    let stream = Sdp::parse(sdp).expect("the SDP parses").streams().remove(0);
    // `ReceiveOptions` is `#[non_exhaustive]`: start from its default.
    let mut options = ReceiveOptions::default();
    options.stream_clock = true;
    ReceiveSession::start(Ipv4Addr::LOCALHOST, &stream, None, options)
        .expect("the stream is joined")
}

/// 200 ms of the received audio of `channels` channels, read 100 ms behind the newest frame once 1.5 s have arrived:
/// each channel's level in dBFS (from its RMS, so that it does not depend on where the peaks
/// fall) and its pitch in Hz (from its rising zero crossings).
fn heard(session: &ReceiveSession, channels: usize) -> Vec<(f64, f64)> {
    const FRAMES: usize = 9_600;
    let mut reader = session.reader();
    wait(DEADLINE, "audio arriving", || reader.head().is_some());
    let first = reader.head().unwrap();
    wait(DEADLINE, "1.5 s of audio", || {
        reader
            .head()
            .is_some_and(|head| head.wrapping_sub(first) as i32 >= 72_000)
    });
    let head = reader.head().unwrap();
    let mut audio = vec![0f32; FRAMES * channels];
    reader.read(head.wrapping_sub(FRAMES as u32 + 4_800), &mut audio);
    (0..channels)
        .map(|c| {
            let samples: Vec<f64> = audio
                .iter()
                .skip(c)
                .step_by(channels)
                .map(|s| f64::from(*s))
                .collect();
            let rms = (samples.iter().map(|s| s * s).sum::<f64>() / samples.len() as f64).sqrt();
            let level = 20.0 * (rms * std::f64::consts::SQRT_2).log10();
            let rising = samples
                .windows(2)
                .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
                .count();
            (level, rising as f64 / (FRAMES as f64 / f64::from(RATE)))
        })
        .collect()
}

/// What SAP carries on the interface, read raw: whether a deletion went by, and for which
/// session, not only whether a receiver's directory dropped it.
struct SapTap {
    socket: UdpSocket,
    /// (deletion, session id) of each packet seen, in order.
    seen: Vec<(bool, u64)>,
}

impl SapTap {
    fn start(interface: Ipv4Addr) -> SapTap {
        let socket = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true).expect("SAP");
        SapTap {
            socket,
            seen: Vec::new(),
        }
    }

    /// Reads what has arrived: until the socket has nothing more (it waits 50 ms for it), or
    /// for 100 ms, so that a steady stream of other announcements cannot keep it here.
    fn poll(&mut self) {
        let mut buf = [0u8; 2048];
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(100) {
            let Ok((n, _)) = self.socket.recv_from(&mut buf) else {
                break;
            };
            let Ok(packet) = SapPacket::parse(&buf[..n]) else {
                continue;
            };
            if let Ok(sdp) = Sdp::parse(packet.payload) {
                self.seen.push((packet.deletion, sdp.origin.session_id));
            }
        }
    }

    fn deleted(&self, session_id: u64) -> bool {
        self.seen.contains(&(true, session_id))
    }

    fn announced(&self, session_id: u64) -> bool {
        self.seen.contains(&(false, session_id))
    }
}

/// The checks of one received channel: its level (dBFS) and pitch (Hz) are those of input
/// `port` (from 0) of the tone source, to within 0.5 dB and 10 Hz.
fn assert_carries(channel: usize, got: (f64, f64), port: u16) {
    let (level, hz) = got;
    assert!(
        (level - tone_level_db(port)).abs() <= 0.5 && (hz - tone_hz(port)).abs() <= 10.0,
        "channel {} is {level:.2} dBFS at {hz:.0} Hz; input {} is {:.0} dBFS at {:.0} Hz",
        channel + 1,
        port + 1,
        tone_level_db(port),
        tone_hz(port)
    );
}

#[test]
fn a_send_is_heard_in_its_channel_order() {
    let Some(_) = interface() else { return };
    let dir = Dir::new("send-order");
    let core = strict_core(&dir, "");
    let rt = runtime();
    let served = serve_sender(&rt, &core);
    let mut controller = Controller::connect(served.addr);
    let t = served.transport;
    // Stream channel 1 carries input 3 and channel 2 input 1 (inputs count from 1; the tone
    // source's ports from 0, so these are its ports 2 and 0: -18 dBFS at 2000 Hz, and -6 dBFS
    // at 1000 Hz, so that a swap or a duplicated input cannot pass).
    let id = add_send_over_aes70(
        &mut controller,
        t,
        "anyway-route engine send in order",
        &[3, 1],
    );
    let sdp = running_sdp(&mut controller, t, id);
    assert_eq!(Sdp::parse(&sdp).unwrap().streams()[0].channels, 2);
    let session = receive(&sdp);
    let got = heard(&session, 2);
    assert_carries(0, got[0], 2);
    assert_carries(1, got[1], 0);
    // Both the level and the pitch of the two inputs differ, so a swap shows in either.
    assert!((tone_level_db(2) - tone_level_db(0)).abs() > 6.0);
    assert!((tone_hz(2) - tone_hz(0)).abs() > 500.0);
    drop(session);
    served.engine.stop();
    served.server.abort();
}

/// The origin's session id and version, and the group and port, of a description.
fn identity_of(sdp: &str) -> (u64, u64, Ipv4Addr, u16) {
    let parsed = Sdp::parse(sdp).expect("the SDP parses");
    let stream = parsed.streams().remove(0);
    (
        parsed.origin.session_id,
        parsed.origin.session_version,
        stream.destination,
        stream.port,
    )
}

#[test]
fn a_restarted_engine_sends_with_the_same_session_and_group() {
    let Some(_) = interface() else { return };
    let dir = Dir::new("send-restart-strict");
    let rt = runtime();
    let name = "anyway-route engine send restarted";
    let (before, stored) = {
        let core = strict_core(&dir, "");
        let served = serve_sender(&rt, &core);
        let mut controller = Controller::connect(served.addr);
        let t = served.transport;
        let id = add_send_over_aes70(&mut controller, t, name, &[2, 4]);
        let sdp = running_sdp(&mut controller, t, id);
        let stored = lock(&core).patch().send(id).unwrap().clone();
        served.engine.stop();
        served.server.abort();
        (identity_of(&sdp), (id, stored))
    };
    let (id, stored) = stored;
    assert_eq!(before.0, stored.session_id);
    assert_eq!((before.2, before.3), (stored.group, stored.port));

    // The engine again, on the same file, with no command: it sends by itself.
    let core = strict_core(&dir, "");
    let served = serve_sender(&rt, &core);
    let mut controller = Controller::connect(served.addr);
    let t = served.transport;
    let sdp = running_sdp(&mut controller, t, id);
    let after = identity_of(&sdp);
    // The SDP version may rise (it is the time of the open); the session and the address do not.
    assert_eq!(
        (after.0, after.2, after.3),
        (before.0, before.2, before.3),
        "{before:?} then {after:?}"
    );
    assert!(after.1 >= before.1, "{before:?} then {after:?}");
    // And it is heard: input 2 on channel 1, input 4 on channel 2.
    let session = receive(&sdp);
    let got = heard(&session, 2);
    assert_carries(0, got[0], 1);
    assert_carries(1, got[1], 3);
    drop(session);
    served.engine.stop();
    served.server.abort();
}

#[test]
fn a_disabled_send_is_withdrawn() {
    a_send_is_withdrawn_by("send-withdrawn", false);
}

#[test]
fn a_deleted_send_is_withdrawn() {
    a_send_is_withdrawn_by("send-deleted", true);
}

/// A send that is heard is disabled (Stop over AES70) or deleted (DeleteEndpoint): a SAP
/// deletion goes out within 2 s, the receiver's directory drops it and the packets stop.
fn a_send_is_withdrawn_by(tag: &str, delete: bool) {
    let Some(lo) = interface() else { return };
    let mut tap = SapTap::start(lo);
    let mut watcher = Watcher::start(lo);
    let dir = Dir::new(tag);
    let core = strict_core(&dir, "");
    let rt = runtime();
    let served = serve_sender(&rt, &core);
    let mut controller = Controller::connect(served.addr);
    let t = served.transport;
    let id = add_send_over_aes70(
        &mut controller,
        t,
        "anyway-route engine send withdrawn",
        &[1, 2],
    );
    let sdp = running_sdp(&mut controller, t, id);
    let (session_id, ..) = identity_of(&sdp);
    let key = key_of(lo, session_id);
    watcher.until("announced", |e| found_at(e, &key).is_some());
    tap.poll();
    assert!(tap.announced(session_id) && !tap.deleted(session_id));
    let session = receive(&sdp);
    heard(&session, 2);
    let reader = session.reader();
    let moving = reader.head().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_ne!(reader.head(), Some(moving), "no packets were arriving");

    if delete {
        let () = controller.call(t, mta::DELETE_ENDPOINT, &(id,)).unwrap();
    } else {
        let () = controller
            .call(t, mta::APPLY_ENDPOINT_COMMAND, &(id, EpCommand::Stop))
            .unwrap();
    }
    let began = Instant::now();
    // A SAP deletion goes out, within 2 s, as the packets stop: not left to time out.
    while !tap.deleted(session_id) {
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "no SAP deletion for the session within {:?}; seen {:?}",
            began.elapsed(),
            tap.seen
        );
        tap.poll();
    }
    watcher.until("the receiver's directory drops it", |e| is_lost(e, &key));
    if delete {
        assert!(lock(&core).patch().send(id).is_none() && send_fine(&core, id).is_none());
    } else {
        assert_eq!(controller.status(t, id), EpState::NotReady);
        assert_eq!(send_fine(&core, id), Some(SendFine::Disabled));
    }
    // The packets have stopped: the newest frame received stands still.
    std::thread::sleep(Duration::from_millis(300));
    let stopped = reader.head();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        reader.head(),
        stopped,
        "packets still arriving after the withdrawal"
    );
    drop(session);
    served.engine.stop();
    served.server.abort();
}

/// A version 1 patch file: receiving only.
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

#[test]
fn a_new_store_sends_the_default_stream_at_once() {
    let Some(_) = interface() else { return };
    let lo = Ipv4Addr::LOCALHOST;
    let mut watcher = Watcher::start(lo);
    let dir = Dir::new("send-default");
    let name = "anyway-route engine default send";
    // A store made for the first time, with the computer's name and the inputs known, holds one
    // enabled send of inputs 1 and 2.
    let core = strict_core(&dir, name);
    let (id, session_id) = {
        let core = lock(&core);
        assert_eq!(core.patch().sends.len(), 1);
        let send = &core.patch().sends[0];
        assert!(send.enabled && send.sources == [1, 2] && send.name == name);
        (send.id, send.session_id)
    };
    // At start, the engine opens it and announces it, without a command, within 2 s (its own
    // clock needs nothing to lock to).
    let began = Instant::now();
    let engine = BoundedEngine::new(
        Engine::start(
            core.clone(),
            Runner::new(lo, opener(&TestSink::new(OUTPUTS, RATE))),
            tone_sends(lo),
            EngineOptions {
                sends: STRICT,
                ..options(lo, Lookup::Multicast)
            },
            Box::new(|| {}),
        )
        .expect("the engine starts"),
    );
    let key = key_of(lo, session_id);
    let event = watcher.until("announced", |e| found_at(e, &key).is_some());
    wait(DEADLINE, "sending", || {
        send_fine(&core, id) == Some(SendFine::Sending)
    });
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "the default send took {:?}",
        began.elapsed()
    );
    assert_eq!(found_at(&event, &key).unwrap().name, name);
    // It carries inputs 1 and 2, in that order.
    let sdp = lock(&core).send_state(id).unwrap().sdp.clone().unwrap();
    let session = receive(&sdp);
    let got = heard(&session, 2);
    assert_carries(0, got[0], 0);
    assert_carries(1, got[1], 1);
    drop(session);
    engine.stop();

    // A store migrated from version 1 is not given one (the ruling on the first open item: an
    // existing patch is not made to send by itself).
    let old = Dir::new("send-migrated");
    std::fs::write(old.0.join("patch.toml"), VERSION_1_FILE).unwrap();
    let migrated = strict_core(&old, name);
    assert!(lock(&migrated).patch().sends.is_empty());
    let engine = BoundedEngine::new(
        Engine::start(
            migrated.clone(),
            Runner::new(lo, opener(&TestSink::new(OUTPUTS, RATE))),
            tone_sends(lo),
            EngineOptions {
                sends: STRICT,
                ..options(lo, Lookup::Multicast)
            },
            Box::new(|| {}),
        )
        .expect("the engine starts"),
    );
    std::thread::sleep(Duration::from_millis(2_500));
    {
        let core = lock(&migrated);
        assert!(core.patch().sends.is_empty(), "a send was made");
        assert!(core.send_state(2).is_none() && core.send_state(1).is_none());
        assert_eq!(core.patch().version, 2);
    }
    engine.stop();
    let saved = std::fs::read_to_string(old.0.join("patch.toml")).unwrap();
    assert!(
        saved.contains("version = 2") && !saved.contains("[[send]]"),
        "{saved}"
    );
}

/// Starts an engine on a core, sending from a tone source on loopback.
fn start_on(core: &Shared) -> io::Result<Engine> {
    let lo = Ipv4Addr::LOCALHOST;
    Engine::start(
        core.clone(),
        Runner::new(lo, opener(&TestSink::new(OUTPUTS, RATE))),
        tone_sends(lo),
        EngineOptions {
            sends: STRICT,
            ..options(lo, Lookup::Multicast)
        },
        Box::new(|| {}),
    )
}

#[test]
fn a_second_engine_on_one_store_is_refused() {
    let Some(_) = interface() else { return };
    let dir = Dir::new("send-two-engines");
    let store = dir.0.join("patch.toml");
    let first =
        start_on(&strict_core(&dir, "anyway-route engine twice")).expect("the first starts");
    let first = BoundedEngine::new(first);
    // The same store, in the same process: two engines would send one session id to one group
    // and never see it as a clash.
    let refused = match start_on(&strict_core(&dir, "anyway-route engine twice")) {
        Ok(_) => panic!("a second engine started on the store"),
        Err(e) => e.to_string(),
    };
    assert!(
        refused.contains(store.to_str().unwrap()) && refused.contains("already"),
        "{refused}"
    );
    // Another store is free, and this one is free again once the first has stopped.
    let other = Dir::new("send-two-engines-other");
    BoundedEngine::new(start_on(&strict_core(&other, "")).expect("another store starts")).stop();
    first.stop();
    BoundedEngine::new(
        start_on(&strict_core(&dir, "anyway-route engine twice")).expect("free again"),
    )
    .stop();
}

// Loss and dropouts on loopback: a sender that loses a known number of packets (Paradiso's
// drop_next_packet_for_tests) or restarts, an engine that receives it with no discovery (the
// stored description), and what its history and GetCounters say.

/// A served engine receiving `sender` as subscription 1 on output 3, rendered by `card`, and
/// past the start of its playout: a thousand packets received since it began receiving.
struct Receiving {
    served: Served,
    controller: Controller,
    card: Card,
    core: Shared,
    _dir: Dir,
    _rt: tokio::runtime::Runtime,
}

/// What the core has counted for subscription 1 since the engine started.
fn counted(core: &Shared) -> Option<anyway_route::core::dropouts::Counts> {
    lock(core).counters(1).map(|c| c.since_start)
}

impl Receiving {
    fn start(interface: Ipv4Addr, tag: &str, sender: &Sender) -> Receiving {
        let dir = Dir::new(tag);
        let rt = runtime();
        let core = dir.core(true);
        let sdp = sender.stream.to_sdp();
        lock(&core)
            .add(0, unix_ms(), sub(&sender.stream.name, Some(sdp)))
            .unwrap();
        let served = serve(&rt, &core, interface);
        let controller = Controller::connect(served.addr);
        let mut card = Card::new(&served.sink);
        card.until(DEADLINE, "receiving", || {
            fine(&core) == Some(Fine::Receiving)
        });
        card.assert_heard_on(3);
        card.until(DEADLINE, "a thousand packets received", || {
            counted(&core).is_some_and(|c| c.received >= 1_000)
        });
        Receiving {
            served,
            controller,
            card,
            core,
            _dir: dir,
            _rt: rt,
        }
    }

    fn dropouts(&self) -> Vec<String> {
        lines(&self.core)
            .into_iter()
            .filter(|l| l.starts_with("dropout: "))
            .collect()
    }

    /// Subscription 1's counts, as GetCounters answers over AES70.
    fn counters(&mut self) -> extension::CounterEntry {
        let (entries,): (Vec<extension::CounterEntry>,) = self
            .controller
            .call(self.served.extension, extension::GET_COUNTERS, &())
            .unwrap();
        entries
            .into_iter()
            .find(|e| e.endpoint == 1)
            .expect("subscription 1 counted")
    }
}

/// The audio in `packets` of `stream`, in ms.
fn packets_ms(stream: &StreamInfo, packets: u64) -> u64 {
    packets * u64::from(stream.frames_per_packet) * 1_000 / u64::from(stream.sample_rate)
}

/// What the engine said and counted around a trouble put in a stream it receives: the dropout
/// lines and its counts after, and when the trouble was put in (ms since 1970).
struct Outcome {
    stream: StreamInfo,
    said: Vec<String>,
    counted: extension::CounterEntry,
    trouble_unix_ms: u64,
}

/// How long after `done` holds the engine is watched for a line more: a dropout's line is said
/// at the engine pass (50 ms) whose sample ends the gap, so a second line would be said well
/// within it.
const AFTER_DONE: Duration = Duration::from_secs(1);

/// Puts `trouble` into a stream the engine is receiving, then renders until `done` holds and
/// the stream is received (at most twice DEADLINE), and AFTER_DONE more.
fn after(
    tag: &str,
    group: Ipv4Addr,
    port: u16,
    trouble: impl FnOnce(&Sender),
    done: impl Fn(&Receiving) -> bool,
) -> Option<Outcome> {
    let interface = interface()?;
    let name = format!("anyway-route engine {tag}");
    let sender = Sender::start(interface, &name, group, port);
    let mut engine = Receiving::start(interface, tag, &sender);
    assert!(engine.dropouts().is_empty(), "{:?}", lines(&engine.core));
    let trouble_unix_ms = unix_ms();
    trouble(&sender);
    let began = Instant::now();
    while !(done(&engine) && fine(&engine.core) == Some(Fine::Receiving)) {
        assert!(
            began.elapsed() < 2 * DEADLINE,
            "{tag}: not done within {:?}: {:?}",
            2 * DEADLINE,
            lines(&engine.core)
        );
        engine.card.run();
    }
    let more = Instant::now();
    while more.elapsed() < AFTER_DONE {
        engine.card.run();
    }
    let counted = engine.counters();
    Some(Outcome {
        stream: sender.stream.clone(),
        said: engine.dropouts(),
        counted,
        trouble_unix_ms,
    })
}

/// Loses `n` packets of a stream the engine is receiving; done once the loss is counted and,
/// if `said`, a dropout line is said.
fn lose_packets(tag: &str, group: Ipv4Addr, port: u16, n: u64, said: bool) -> Option<Outcome> {
    let outcome = after(
        tag,
        group,
        port,
        |sender| sender.lose(n),
        |engine| {
            counted(&engine.core).is_some_and(|c| c.lost >= n)
                && (!said || !engine.dropouts().is_empty())
        },
    )?;
    // The lengths below take 1 ms packets.
    assert_eq!(packets_ms(&outcome.stream, 1), 1, "1 ms packets");
    Some(outcome)
}

/// A dropout line taken apart: its length in ms, as written; when it began, as written and in
/// ms since 1970; and the line with the length written `{len}` and the time `{at}`.
struct Line {
    ms: u64,
    at: String,
    at_unix_ms: u64,
    pattern: String,
}

/// Days from 1970-01-01 to a date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "2026-12-13T14:47:00.000Z" in ms since 1970.
fn rfc3339_ms(t: &str) -> u64 {
    let n = |a: usize, b: usize| t[a..b].parse::<i64>().expect(t);
    assert_eq!((t.len(), &t[10..11], &t[23..]), (24, "T", "Z"), "{t}");
    let days = days_from_civil(n(0, 4), n(5, 7), n(8, 10));
    let ms = ((days * 24 + n(11, 13)) * 60 + n(14, 16)) * 60_000 + n(17, 19) * 1_000 + n(20, 23);
    ms as u64
}

fn parse_line(line: &str) -> Line {
    let rest = line.strip_prefix("dropout: ").expect(line);
    let (len, rest) = rest.split_once(" without audio from ").expect(line);
    let at = &rest[..24];
    let ms = match len.strip_suffix(" ms") {
        Some(ms) => ms.parse().expect(line),
        None => {
            let s: f64 = len.strip_suffix(" s").expect(line).parse().expect(line);
            (s * 1_000.0).round() as u64
        }
    };
    Line {
        ms,
        at: at.to_string(),
        at_unix_ms: rfc3339_ms(at),
        pattern: format!("dropout: {{len}} without audio from {{at}}{}", &rest[24..]),
    }
}

/// The one dropout line said: whole, but for its length (within `ms` inclusive) and its start
/// (from 1 s before the trouble was put in to 5 s after).
fn assert_one_line(out: &Outcome, ms: std::ops::RangeInclusive<u64>, pattern: &str) -> Line {
    assert_eq!(out.said.len(), 1, "{:?}", out.said);
    let line = parse_line(&out.said[0]);
    assert_eq!(line.pattern, pattern, "{:?}", out.said);
    assert!(
        ms.contains(&line.ms),
        "{} ms, not {ms:?}: {:?}",
        line.ms,
        out.said
    );
    let t = out.trouble_unix_ms;
    assert!(
        (t - 1_000..=t + 5_000).contains(&line.at_unix_ms),
        "began at {}, the trouble at {t}: {:?}",
        line.at,
        out.said
    );
    line
}

#[test]
fn a_known_loss_is_said_exactly_in_the_history_and_by_get_counters() {
    let group = Ipv4Addr::new(239, 69, 252, 30);
    let Some(out) = lose_packets("known loss", group, 5150, 300, true) else {
        return;
    };
    let line = assert_one_line(
        &out,
        300..=300,
        "dropout: {len} without audio from {at}, 300 packets lost",
    );
    assert_eq!(
        out.said[0],
        format!(
            "dropout: 300 ms without audio from {}, 300 packets lost",
            line.at
        )
    );
    assert_eq!(out.counted.since_start.lost, 300, "{:?}", out.counted);
    assert_eq!(out.counted.since_receiving.lost, 300, "{:?}", out.counted);
    assert_eq!(out.counted.since_start.dropouts, 1, "{:?}", out.counted);
}

// The dropout rule on loopback (docs/aes70.md, "Dropouts in the history"): gaps of 10 ms,
// 25 ms, 1.3 s and 3 s put in a stream as lost packets, and a sender that restarts. One line
// each, and none for the 10 ms gap. Each test has its own engine and stream: at most one
// dropout line is said every 10 s.

#[test]
fn a_gap_of_10_ms_is_counted_but_not_said() {
    let group = Ipv4Addr::new(239, 69, 252, 31);
    let Some(out) = lose_packets("gap 10 ms", group, 5151, 10, false) else {
        return;
    };
    assert!(out.said.is_empty(), "{:?}", out.said);
    assert_eq!(out.counted.since_start.lost, 10, "{:?}", out.counted);
    assert_eq!(out.counted.since_start.dropouts, 0, "{:?}", out.counted);
}

#[test]
fn a_gap_of_25_ms_is_one_line() {
    let group = Ipv4Addr::new(239, 69, 252, 32);
    let Some(out) = lose_packets("gap 25 ms", group, 5152, 25, true) else {
        return;
    };
    // The loss fits the gap: its length is the audio lost, exactly.
    let line = assert_one_line(
        &out,
        25..=25,
        "dropout: {len} without audio from {at}, 25 packets lost",
    );
    assert_eq!(
        out.said[0],
        format!(
            "dropout: 25 ms without audio from {}, 25 packets lost",
            line.at
        )
    );
    assert_eq!(out.counted.since_start.lost, 25, "{:?}", out.counted);
    assert_eq!(out.counted.since_start.dropouts, 1, "{:?}", out.counted);
}

#[test]
fn a_gap_of_1_3_s_is_one_line() {
    let group = Ipv4Addr::new(239, 69, 252, 33);
    let Some(out) = lose_packets("gap 1300 ms", group, 5153, 1_300, true) else {
        return;
    };
    let line = assert_one_line(
        &out,
        1_300..=1_300,
        "dropout: {len} without audio from {at}, 1300 packets lost",
    );
    assert_eq!(
        out.said[0],
        format!(
            "dropout: 1.30 s without audio from {}, 1300 packets lost",
            line.at
        )
    );
    assert_eq!(out.counted.since_start.lost, 1_300, "{:?}", out.counted);
    assert_eq!(out.counted.since_start.dropouts, 1, "{:?}", out.counted);
}

#[test]
fn a_gap_of_3_s_is_one_line_until_it_stopped_receiving() {
    let group = Ipv4Addr::new(239, 69, 252, 34);
    let Some(out) = lose_packets("gap 3000 ms", group, 5154, 3_000, true) else {
        return;
    };
    // Missing after about 2 s without packets: the dropout is said then, once, measured as
    // the silence played until then (so not the whole 3 s), with no loss count: the packets
    // lost are counted when the stream returns.
    assert_one_line(
        &out,
        1_500..=3_000,
        "dropout: {len} without audio from {at}, until it stopped receiving",
    );
    assert_eq!(out.counted.since_start.lost, 3_000, "{:?}", out.counted);
    assert_eq!(out.counted.since_start.dropouts, 1, "{:?}", out.counted);
}

#[test]
fn a_sender_restart_is_one_line_saying_so() {
    let Some(out) = after(
        "sender restart",
        Ipv4Addr::new(239, 69, 252, 35),
        5155,
        |sender| sender.restart_after(200),
        |engine| !engine.dropouts().is_empty(),
    ) else {
        return;
    };
    // 200 ms stopped, the new session's opening, and the 50 packets Paradiso takes from a new
    // sender before it follows it, less what the measure misses: with nothing lost, only the
    // silence played past the newest frame is measured, which reads short by up to the link
    // offset (docs/aes70.md, "A pause with nothing lost reads short"). 171 ms was seen.
    assert_one_line(
        &out,
        100..=1_000,
        "dropout: {len} without audio from {at}, the sender restarted",
    );
    // A restart is not loss.
    assert_eq!(out.counted.since_start.lost, 0, "{:?}", out.counted);
    assert_eq!(out.counted.since_start.dropouts, 1, "{:?}", out.counted);
}

// Two paths (SMPTE ST 2022-7) on loopback: a stream sent twice, to two groups, and a
// subscription with a second path; either path failing is ridden through.

/// A tone sent twice, to two groups from one interface, until dropped; either leg can be made
/// to fail for a number of packets, as a network gone away.
struct TwoLegs {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// The stream as each leg carries it.
    streams: [StreamInfo; 2],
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

#[test]
fn a_subscription_on_two_paths_rides_through_either_failing() {
    let Some(interface) = interface() else { return };
    let groups = [
        Ipv4Addr::new(239, 69, 252, 40),
        Ipv4Addr::new(239, 69, 252, 41),
    ];
    let sender = TwoLegs::start(interface, "anyway-route engine two paths", groups, 5160);
    let [first, second] = sender.streams.clone();
    let dir = Dir::new("two-paths");
    let rt = runtime();
    let core = dir.core(true);
    lock(&core)
        .add(0, unix_ms(), sub(&first.name, Some(first.to_sdp())))
        .unwrap();
    assert_eq!(
        lock(&core).add_path(0, unix_ms(), 1, Some(second.to_sdp())),
        Ok(2)
    );
    let served = serve(&rt, &core, interface);
    let mut controller = Controller::connect(served.addr);
    let mut card = Card::new(&served.sink);
    card.until(DEADLINE, "receiving", || {
        fine(&core) == Some(Fine::Receiving)
    });
    card.assert_heard_on(3);
    let flags = || lock(&core).state(1).unwrap().flags;
    assert!(!flags().second_path_not_played, "{:?}", lines(&core));
    assert_eq!(controller.status(served.transport, 2), EpState::Running);

    // Each path in turn fails for 2 s, longer than PATH_DOWN_MS: said down, and back, with the
    // other bringing every packet meanwhile.
    for (leg, down, endpoint) in [(1, "path 2 down", 2), (0, "path 1 down", 1)] {
        sender.fail(leg, 2_000);
        let is_down = |core: &Shared| {
            let f = lock(core).state(1).unwrap().flags;
            [f.first_path_down, f.second_path_down][leg]
        };
        card.until(DEADLINE, down, || is_down(&core));
        assert!(
            lines(&core).iter().any(|l| l.contains(down)),
            "{:?}",
            lines(&core)
        );
        assert_eq!(fine(&core), Some(Fine::Receiving));
        // The endpoint of the path that is down waits (Ready); the other's is the
        // subscription's, which still receives.
        assert_eq!(
            controller.status(served.transport, endpoint),
            EpState::Ready
        );
        let other = 3 - endpoint;
        assert_eq!(controller.status(served.transport, other), EpState::Running);
        card.until(DEADLINE, "back", || !is_down(&core));
        let back = format!("path {} back", leg + 1);
        assert!(
            lines(&core).iter().any(|l| l.contains(&back)),
            "{:?}",
            lines(&core)
        );
    }
    let counted = counted(&core).unwrap();
    assert_eq!(counted.lost, 0, "{counted:?}");
    assert_eq!(counted.dropouts, 0, "{counted:?}");
    assert!(
        !lines(&core).iter().any(|l| l.starts_with("dropout: ")),
        "{:?}",
        lines(&core)
    );
    drop(controller);
    served.engine.stop();
}

#[test]
fn a_second_path_announced_at_a_new_group_is_followed_and_stored() {
    let Some(interface) = interface() else { return };
    let groups = [
        Ipv4Addr::new(239, 69, 252, 42),
        Ipv4Addr::new(239, 69, 252, 43),
    ];
    let sender = TwoLegs::start(interface, "anyway-route engine moved path", groups, 5162);
    let [first, second] = sender.streams.clone();
    // The second path as stored before the sender moved it: another group.
    let stale = StreamInfo {
        destination: Ipv4Addr::new(239, 69, 252, 44),
        ..second.clone()
    };
    let dir = Dir::new("moved-path");
    let rt = runtime();
    let core = dir.core(true);
    lock(&core)
        .add(0, unix_ms(), sub(&first.name, Some(first.to_sdp())))
        .unwrap();
    lock(&core)
        .add_path(0, unix_ms(), 1, Some(stale.to_sdp()))
        .unwrap();
    let served = serve_with(
        &rt,
        &core,
        interface,
        no_sends(interface),
        Lookup::Multicast,
        SendRules::default(),
    );
    let mut card = Card::new(&served.sink);
    card.until(DEADLINE, "receiving", || {
        fine(&core) == Some(Fine::Receiving)
    });
    // The sender's announcement (one description, two sections) names the second path's
    // group now: it is joined there, and stored once it brings the stream.
    let stored_second = |core: &Shared| {
        lock(core).patch().subscriptions[0].paths[1]
            .sdp
            .as_deref()
            .and_then(|t| Sdp::parse(t).ok())
            .and_then(|d| d.streams().into_iter().next())
            .map(|s| s.destination)
    };
    card.until(2 * DEADLINE, "the new group stored", || {
        stored_second(&core) == Some(groups[1])
    });
    card.until(DEADLINE, "both paths bring it", || {
        let f = lock(&core).state(1).unwrap().flags;
        !f.second_path_down && !f.first_path_down && !f.second_path_not_played
    });
    // And in the file (saved at most once a second per subscription).
    let file = dir.0.join("patch.toml");
    card.until(DEADLINE, "the file holds the new group", || {
        std::fs::read_to_string(&file).is_ok_and(|t| t.contains("239.69.252.43"))
    });
    served.engine.stop();
}

/// The watchdog's view: the pass goes round many times a second while the engine runs, and the
/// thread is marked ended once it is stopped.
#[test]
fn the_heartbeat_is_fresh_while_running_and_the_thread_is_marked_ended_at_stop() {
    let dir = Dir::new("heartbeat");
    let core = dir.core(true);
    let sink = TestSink::new(OUTPUTS, RATE);
    let (_dns, lookup) = silent_dns();
    let interface = Ipv4Addr::LOCALHOST;
    let engine = Engine::start(
        core.clone(),
        Runner::new(interface, opener(&sink)),
        no_sends(interface),
        options(interface, lookup),
        Box::new(|| {}),
    )
    .expect("the engine starts");
    let beat = engine.heartbeat();
    // Longer than the beat's age may be at the end: it went round after the start.
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(beat.alive());
    assert!(
        beat.age_ms() < 2_000,
        "the pass last went round {} ms ago",
        beat.age_ms()
    );
    engine.stop();
    assert!(!beat.alive(), "the thread ended");
}
