// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! DNS-SD for `anyway-route run`, with anyway-control-discovery: the engine announces its AES70
//! listeners (OCP.1 over TCP as `_oca._tcp`, the web listener as `_ocaws._tcp`) under its device
//! name, and browses for the other AES70 devices on the network. `--no-announce` turns both off.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyway_control_discovery::net::anyway_dns::driver::MdnsConfig;
use anyway_control_discovery::net::{
    announce_server, Announcement, AnnouncementEnd, AnnouncementState, AnywayEngine, BrowseOptions,
    DeviceBrowser, DeviceEvent, EngineError, ServerAnnounceOptions, SkipReason,
};
use anyway_control_discovery::{DeviceRecord, Transport};
use anyway_control_net::device::{DeviceHandle, Server};
use anyway_route::core::network::{FoundEngine, MAX_ENGINES};
use tokio::sync::watch;

/// What is said, as a history line of the engine.
pub type Say = Arc<dyn Fn(String) + Send + Sync>;

/// This engine's own instance name, as its announcement holds it: `None` while that is not
/// known yet (the browse holds its list until it is, so the engine never lists itself),
/// `Some(None)` when it is known that none is held (every listener skipped, or the
/// announcement ended).
pub type Own = Option<Option<String>>;

/// The multicast DNS engine and this engine's own instance name. Dropped, it stops multicast
/// DNS for every handle (see `Drop`).
pub struct Dnssd {
    pub engine: AnywayEngine,
    own: Arc<watch::Sender<Own>>,
    say: Say,
}

impl Dnssd {
    /// Starts multicast DNS (anyway-dns, beside the system's responder); the error says why it
    /// could not.
    pub fn start(say: Say) -> Result<Dnssd, String> {
        let engine = AnywayEngine::start(MdnsConfig::default()).map_err(|e| e.to_string())?;
        Ok(Dnssd {
            engine,
            own: Arc::new(watch::channel(None).0),
            say,
        })
    }

    /// Announces `server`'s listeners under its device name, followed as it changes; dropped,
    /// the services are withdrawn. Says what it is announced as, and what could not be.
    /// Must be called in a tokio runtime, before the server runs.
    pub fn announce(&self, server: &Server, handle: &DeviceHandle) -> Announcement {
        let announcement = announce_server(
            &self.engine,
            server,
            handle,
            ServerAnnounceOptions::default(),
        );
        tokio::spawn(report(
            announcement.subscribe(),
            self.own.clone(),
            self.say.clone(),
        ));
        announcement
    }

    /// Browses for AES70 devices; `told` gets the list each time it changes (this engine left
    /// out), and it is said who comes and goes.
    pub fn browse(
        &self,
        told: impl FnMut(Vec<FoundEngine>, Origins) + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let browser = DeviceBrowser::start(&self.engine, BrowseOptions::default());
        tokio::spawn(browse(
            browser,
            self.own.subscribe(),
            self.say.clone(),
            told,
        ))
    }
}

/// The announcement's and the browse's threads hold clones of the multicast DNS engine and end
/// on their own time, which may be after the program has ended, their goodbyes unsent: so the
/// Dnssd, dropped, stops the engine for every handle (`Mdns::shutdown`: the goodbyes are sent,
/// for at most anyway-dns's `SHUTDOWN_LIMIT`, 1.5 s, and its thread joined). It blocks that
/// long: drop the last Dnssd off the runtime.
impl Drop for Dnssd {
    fn drop(&mut self) {
        self.engine.mdns().shutdown();
    }
}

/// Follows an announcement: says the name each time it is won, and why it ended if not closed.
/// `own` is the name once live, and known to be none when every listener is skipped; once the
/// announcement ends it is not known (a restarted server announces again: until that is known,
/// the browse holds its list).
async fn report(
    mut state: watch::Receiver<AnnouncementState>,
    own: Arc<watch::Sender<Own>>,
    say: Say,
) {
    let mut said: Option<String> = None;
    let mut skipped_said = false;
    loop {
        let s = state.borrow_and_update().clone();
        if !skipped_said && !s.skipped.is_empty() {
            skipped_said = true;
            for skipped in &s.skipped {
                let l = &skipped.listener;
                say(skipped_line(l.transport, l.addr, &skipped.reason));
            }
        }
        if s.live && s.instance != said {
            if let Some(name) = &s.instance {
                say(format!("announced by DNS-SD as \"{name}\""));
            }
            said = s.instance.clone();
            own.send_replace(Some(said.clone()));
        } else if !s.live && s.services.is_empty() && !s.skipped.is_empty() {
            // Nothing to announce: no instance of this engine can be found.
            own.send_if_modified(|o| o.is_none() && o.insert(None).is_none());
        }
        if s.stopped {
            // Closed by its owner: a restarted server announces again, so the own name is not
            // known until then. Ended otherwise (its thread panicked, the engine refused): no
            // other announcement comes, and nothing of this engine is announced.
            let closed = matches!(s.ended, None | Some(AnnouncementEnd::Closed));
            own.send_replace(if closed { None } else { Some(None) });
            if let Some(why) = ended_line(s.ended.as_ref()) {
                say(why);
            }
            return;
        }
        if state.changed().await.is_err() {
            own.send_replace(None);
            return;
        }
    }
}

/// What is said when an announcement ends: nothing when its owner closed it.
fn ended_line(ended: Option<&AnnouncementEnd>) -> Option<String> {
    let why = match ended? {
        AnnouncementEnd::Closed => return None,
        AnnouncementEnd::Engine(e) => e.to_string(),
        AnnouncementEnd::Panicked(text) => format!("its thread panicked: {text}"),
        _ => "it ended".to_string(),
    };
    Some(format!("no longer announced by DNS-SD: {why}"))
}

/// What is said of a listener not announced: which, and why.
fn skipped_line(transport: Transport, addr: SocketAddr, reason: &SkipReason) -> String {
    let kind = match transport {
        Transport::Tcp => "OCP.1 over TCP",
        Transport::WebSocket => "the WebSocket",
        _ => "a listener",
    };
    format!("not announced by DNS-SD: {kind} on {addr}: {reason}")
}

/// Where the browse's events come from: a `DeviceBrowser`, or a test's.
pub trait Events: Send {
    fn next(&mut self) -> impl Future<Output = Result<DeviceEvent, EngineError>> + Send;
}

impl Events for DeviceBrowser {
    fn next(&mut self) -> impl Future<Output = Result<DeviceEvent, EngineError>> + Send {
        DeviceBrowser::next(self)
    }
}

/// The browse: the devices held, and the list told each time it changes, but not before this
/// engine's own name is known. When the browse ends, an empty list is told: nothing found is
/// kept that would not be kept up to date.
async fn browse(
    mut events: impl Events,
    mut own: watch::Receiver<Own>,
    say: Say,
    mut told: impl FnMut(Vec<FoundEngine>, Origins),
) {
    let mut held: BTreeMap<String, DeviceRecord> = BTreeMap::new();
    let mut last: Vec<FoundEngine> = Vec::new();
    let mut last_origins = Origins::default();
    loop {
        tokio::select! {
            event = events.next() => match event {
                Ok(DeviceEvent::Found(r) | DeviceEvent::Updated(r)) => {
                    held.insert(r.instance().to_string(), r);
                }
                Ok(DeviceEvent::Lost { instance }) => {
                    held.remove(&instance);
                }
                // An event this version does not know: nothing to do.
                Ok(_) => continue,
                Err(e) => {
                    say(format!("DNS-SD: no longer browsing: {e}"));
                    if !last.is_empty() {
                        for line in comings_and_goings(&last, &[]) {
                            say(line);
                        }
                    }
                    if !last.is_empty() || last_origins != Origins::default() {
                        told(Vec::new(), Origins::default());
                    }
                    return;
                }
            },
            changed = own.changed() => if changed.is_err() {
                return;
            },
        }
        let Some(me) = own.borrow().clone() else {
            continue;
        };
        let list = engines(&held, me.as_deref());
        let found_origins = origins(&held, me.as_deref());
        if list != last || found_origins != last_origins {
            for line in comings_and_goings(&last, &list) {
                say(line);
            }
            told(list.clone(), found_origins.clone());
            last = list;
            last_origins = found_origins;
        }
    }
}

/// What is said when the list changes: each device found, each found before that is now at
/// other addresses (a service added or withdrawn, or moved), and each gone.
fn comings_and_goings(before: &[FoundEngine], after: &[FoundEngine]) -> Vec<String> {
    let mut lines = Vec::new();
    for e in after {
        if before.contains(e) {
            continue;
        }
        let at = [e.ws_url.as_str(), e.address.as_str()]
            .into_iter()
            .filter(|a| !a.is_empty())
            .collect::<Vec<_>>()
            .join(" and ");
        if before.iter().any(|b| b.name == e.name) {
            lines.push(format!("DNS-SD: \"{}\" is now at {at}", e.name));
        } else {
            lines.push(format!("found by DNS-SD: \"{}\" at {at}", e.name));
        }
    }
    for e in before {
        if !after.iter().any(|a| a.name == e.name) {
            lines.push(format!("gone from DNS-SD: \"{}\"", e.name));
        }
    }
    lines
}

/// The devices held, in the order of name, but this engine's own instance (names that differ
/// only in ASCII case are one, as anyway-control-discovery holds them), at most `MAX_ENGINES`.
pub fn engines(held: &BTreeMap<String, DeviceRecord>, own: Option<&str>) -> Vec<FoundEngine> {
    let mut list: Vec<FoundEngine> = held
        .values()
        .filter(|r| own.is_none_or(|own| !r.instance().eq_ignore_ascii_case(own)))
        .map(found_engine)
        .collect();
    list.sort();
    list.truncate(MAX_ENGINES);
    list
}

/// The origins of the pages the devices found serve, for the web listener's list of pages that
/// may open its WebSocket: for each device but this engine, in the order of name, at each of
/// its WebSocket ways (`_ocaws._tcp`), `http://<address>:<port>` for each address, then
/// `http://<host>:<port>` for the host its SRV record names, and `http://<computer>.local:<port>`
/// when that host is anyway-dns's name for the computer (`<computer>-mdns.local`, or
/// `<computer>-mdns-<n>.local` after a conflict): the name the engine prints for its page, which
/// the computer's own responder answers. A name that is not ASCII is skipped (no IDNA conversion
/// here) and said in `skipped`. An address or host that is not of the local network by the web
/// listener's `Host` rule, or is loopback or `localhost` ([`found_address`], [`found_name`]), is
/// left out and said in `refused`: DNS-SD is answered by any host on the link, and such a page
/// is not an engine's on the local network.
pub fn origins(held: &BTreeMap<String, DeviceRecord>, own: Option<&str>) -> Origins {
    let mut out = Origins::default();
    let push = |o: String, out: &mut Origins| {
        if !out.list.contains(&o) {
            out.list.push(o);
        }
    };
    let refuse = |o: String, instance: &str, out: &mut Origins| {
        let o = format!("{o} (of \"{instance}\")");
        if !out.refused.contains(&o) {
            out.refused.push(o);
        }
    };
    for r in held
        .values()
        .filter(|r| own.is_none_or(|own| !r.instance().eq_ignore_ascii_case(own)))
    {
        for way in r
            .ways()
            .iter()
            .filter(|w| w.transport() == Transport::WebSocket)
        {
            let port = way.port();
            for a in way.addresses() {
                let o = match a {
                    IpAddr::V4(a) => format!("http://{a}:{port}"),
                    IpAddr::V6(a) => format!("http://[{a}]:{port}"),
                };
                if found_address(*a) {
                    push(o, &mut out);
                } else {
                    refuse(o, r.instance(), &mut out);
                }
            }
            let host = way.host().trim_end_matches('.').to_ascii_lowercase();
            if host.is_empty() {
                continue;
            }
            if !host.is_ascii() {
                let s = format!("{host} (of \"{}\")", r.instance());
                if !out.skipped.contains(&s) {
                    out.skipped.push(s);
                }
                continue;
            }
            if !found_name(&host) {
                refuse(format!("http://{host}:{port}"), r.instance(), &mut out);
                continue;
            }
            push(format!("http://{host}:{port}"), &mut out);
            if let Some(computer) = computer_of(&host) {
                push(format!("http://{computer}.local:{port}"), &mut out);
            }
        }
    }
    out
}

/// Whether an address found by DNS-SD may be listed: of the local network by the web
/// listener's `Host` rule (anyway-control-net), loopback aside: 10/8, 172.16/12, 192.168/16
/// (RFC 1918), 169.254/16; fc00::/7, fe80::/10. Not 127/8 nor `::1`: a page at those is the
/// browser's own computer's, which no announcer serves (the Host rule keeps loopback, for this
/// engine's own page). An IPv4-mapped IPv6 address is not (the listener reads no such `Host`).
fn found_address(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => {
            let [a, b, ..] = a.octets();
            a == 10
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && b == 168)
                || (a == 169 && b == 254)
        }
        IpAddr::V6(a) => {
            let first = a.segments()[0];
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// Whether a (lower-case) host name found by DNS-SD may be listed: a name under `.local` (not
/// `.local` itself), by the same rule; not `localhost`, for the same reason as loopback.
fn found_name(name: &str) -> bool {
    name.strip_suffix(".local")
        .is_some_and(|rest| !rest.is_empty())
}

/// Whether the host of an origin (`http://host[:port]`, as the web listener's list takes it)
/// is of the local network by the web listener's `Host` rule itself, loopback and `localhost`
/// included: the rule [`found_address`] and [`found_name`] narrow for pages found.
pub fn origin_host_is_local(origin: &str) -> bool {
    let rest = origin
        .get(7..)
        .filter(|_| origin[..7].eq_ignore_ascii_case("http://"));
    let Some(rest) = rest else {
        return false;
    };
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => rest.split(':').next().unwrap_or_default(),
    };
    let host = host.to_ascii_lowercase();
    match host.parse::<IpAddr>() {
        Ok(a) => a.is_loopback() || found_address(a),
        Err(_) => host == "localhost" || found_name(&host),
    }
}

/// The computer's name in anyway-dns's host name for it: `studio` in `studio-mdns.local` and
/// `studio-mdns-2.local`; None for any other name.
fn computer_of(host: &str) -> Option<&str> {
    let label = host.strip_suffix(".local")?;
    let base = match label.rsplit_once("-mdns-") {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => label.strip_suffix("-mdns")?,
    };
    (!base.is_empty() && !base.contains('.')).then_some(base)
}

/// The origins found ([`origins`]), the names skipped (not ASCII) and the origins refused (not
/// of the local network), each with the instance it is of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origins {
    pub list: Vec<String>,
    pub skipped: Vec<String>,
    pub refused: Vec<String>,
}

/// Where a device is reached: its first WebSocket way and its first TCP way, in
/// anyway-control-discovery's order (`DeviceRecord::candidates`).
pub fn found_engine(record: &DeviceRecord) -> FoundEngine {
    let candidates = record.candidates();
    let first = |transport: Transport| candidates.iter().find(|c| c.transport == transport);
    let host = |address: IpAddr, port: u16| match address {
        IpAddr::V4(a) => format!("{a}:{port}"),
        IpAddr::V6(a) => format!("[{a}]:{port}"),
    };
    FoundEngine {
        name: record.instance().to_string(),
        ws_url: first(Transport::WebSocket)
            .map(|c| {
                let path = c.path.as_deref().unwrap_or("/");
                format!("ws://{}{path}", host(c.address, c.port))
            })
            .unwrap_or_default(),
        address: first(Transport::Tcp)
            .map(|c| host(c.address, c.port))
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_control_discovery::{DeviceTable, Seen, TableLimits, Txt};
    use std::net::Ipv4Addr;

    /// A table holding `name` seen at `address` by each of `ways` (service type, port, path).
    fn record(name: &str, address: [u8; 4], ways: &[(&str, u16, Option<&str>)]) -> DeviceRecord {
        let mut table = DeviceTable::new(TableLimits::default());
        let addresses = [IpAddr::V4(Ipv4Addr::from(address))];
        for (ty, port, path) in ways {
            let transport = Transport::from_service_type(ty).unwrap();
            let txt = Txt::for_service(transport, *path).unwrap().to_strings();
            let txt: Vec<Vec<u8>> = txt.iter().map(|s| s.to_vec()).collect();
            let seen = Seen::new(ty, name, 1, "engine.example.", *port)
                .with_addresses(&addresses)
                .with_txt(&txt);
            table.seen(&seen).unwrap();
        }
        table.get(name).unwrap().clone()
    }

    #[test]
    fn the_origins_of_the_pages_found_are_each_engines_address_host_and_computer_name() {
        let mut table = DeviceTable::new(TableLimits::default());
        for (name, host, address) in [
            ("Kitchen", "kitchen-mdns.local.", [169, 254, 2, 20]),
            ("Studio", "studio-mdns-2.local.", [169, 254, 2, 21]),
            ("Self", "self-mdns.local.", [169, 254, 2, 22]),
            ("Plain", "amp.local.", [169, 254, 2, 23]),
            ("Wide", "ストゥディオ.local.", [169, 254, 2, 24]),
            // Not on the local network: a public SRV target, a public address.
            ("Public", "attacker.example.", [203, 0, 113, 9]),
            ("Rebound", "rebound-mdns.local.", [198, 51, 100, 7]),
            // Loopback: no announcer can serve a page at the browser's own loopback.
            ("Loop", "localhost.", [127, 0, 0, 1]),
        ] {
            let addresses = [IpAddr::V4(Ipv4Addr::from(address))];
            let txt = Txt::for_service(Transport::WebSocket, None)
                .unwrap()
                .to_strings();
            // Loop is seen on a loopback interface, where the table keeps loopback addresses.
            let seen = Seen::new("_ocaws._tcp.local.", name, 1, host, 8080)
                .with_addresses(&addresses)
                .with_txt(&txt)
                .with_loopback_interface(address[0] == 127);
            table.seen(&seen).unwrap();
        }
        // A device with TCP only serves no page.
        let addresses = [IpAddr::V4(Ipv4Addr::new(192, 0, 2, 25))];
        let txt = Txt::for_service(Transport::Tcp, None).unwrap().to_strings();
        table
            .seen(
                &Seen::new("_oca._tcp.local.", "Tcp", 1, "tcp-mdns.local.", 65000)
                    .with_addresses(&addresses)
                    .with_txt(&txt),
            )
            .unwrap();
        let held: BTreeMap<String, DeviceRecord> = table
            .devices()
            .iter()
            .map(|r| (r.instance().to_string(), r.clone()))
            .collect();
        let found = origins(&held, Some("self"));
        assert_eq!(
            found.list,
            [
                "http://169.254.2.20:8080",
                "http://kitchen-mdns.local:8080",
                "http://kitchen.local:8080",
                "http://169.254.2.23:8080",
                "http://amp.local:8080",
                "http://rebound-mdns.local:8080",
                "http://rebound.local:8080",
                "http://169.254.2.21:8080",
                "http://studio-mdns-2.local:8080",
                "http://studio.local:8080",
                "http://169.254.2.24:8080",
            ]
        );
        assert_eq!(
            found.refused,
            [
                "http://127.0.0.1:8080 (of \"Loop\")",
                "http://localhost:8080 (of \"Loop\")",
                "http://203.0.113.9:8080 (of \"Public\")",
                "http://attacker.example:8080 (of \"Public\")",
                "http://198.51.100.7:8080 (of \"Rebound\")",
            ]
        );
        assert_eq!(found.skipped.len(), 1, "{:?}", found.skipped);
        assert!(
            found.skipped[0].ends_with("(of \"Wide\")"),
            "{:?}",
            found.skipped
        );
    }

    #[test]
    fn a_host_found_is_local_by_the_web_listeners_host_rule_but_not_loopback() {
        let v4 = |a: [u8; 4]| IpAddr::V4(Ipv4Addr::from(a));
        let v6 = |s: [u16; 8]| IpAddr::V6(std::net::Ipv6Addr::from(s));
        for a in [
            v4([10, 1, 2, 3]),
            v4([172, 16, 0, 1]),
            v4([172, 31, 255, 254]),
            v4([192, 168, 7, 8]),
            v4([169, 254, 3, 4]),
            v6([0xfc00, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfd12, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfe80, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfebf, 0, 0, 0, 0, 0, 0, 1]),
        ] {
            assert!(found_address(a), "{a}");
        }
        for a in [
            // Loopback: the browser's own, never an announcer's.
            v4([127, 0, 0, 1]),
            v4([127, 1, 2, 3]),
            v6([0, 0, 0, 0, 0, 0, 0, 1]),
            v4([172, 32, 0, 1]),
            v4([100, 64, 0, 1]),
            v4([203, 0, 113, 9]),
            v4([0, 0, 0, 0]),
            v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]),
            v6([0xfec0, 0, 0, 0, 0, 0, 0, 1]),
            // IPv4-mapped: the web listener reads no such Host.
            v6([0, 0, 0, 0, 0, 0xffff, 0x7f00, 1]),
        ] {
            assert!(!found_address(a), "{a}");
        }
        for name in ["studio.local", "a.b.local"] {
            assert!(found_name(name), "{name}");
        }
        for name in [
            ".local",
            "local",
            "localhost",
            "localhost.",
            "a.localhost",
            "attacker.example",
            "",
        ] {
            assert!(!found_name(name), "{name}");
        }
    }

    #[test]
    fn the_computers_name_is_read_from_anyway_dns_host_names_only() {
        assert_eq!(computer_of("studio-mdns.local"), Some("studio"));
        assert_eq!(computer_of("studio-mdns-12.local"), Some("studio"));
        for none in [
            "studio.local",
            "studio-mdns-.local",
            "-mdns.local",
            "a.b-mdns.local",
            "studio-mdns.example",
        ] {
            assert_eq!(computer_of(none), None, "{none}");
        }
    }

    #[test]
    fn a_device_is_given_by_its_websocket_url_and_its_tcp_address() {
        let r = record(
            "Kitchen",
            [192, 0, 2, 20],
            &[
                ("_oca._tcp.local.", 65000, None),
                ("_ocaws._tcp.local.", 8080, None),
            ],
        );
        assert_eq!(
            found_engine(&r),
            FoundEngine {
                name: "Kitchen".into(),
                ws_url: "ws://192.0.2.20:8080/".into(),
                address: "192.0.2.20:65000".into(),
            }
        );
        let tcp_only = record("Amp", [192, 0, 2, 21], &[("_oca._tcp.local.", 65000, None)]);
        assert_eq!(found_engine(&tcp_only).ws_url, "");
        assert_eq!(found_engine(&tcp_only).address, "192.0.2.21:65000");
        let with_path = record(
            "Desk",
            [192, 0, 2, 22],
            &[("_ocaws._tcp.local.", 80, Some("/aes70"))],
        );
        assert_eq!(found_engine(&with_path).ws_url, "ws://192.0.2.22:80/aes70");
        assert_eq!(found_engine(&with_path).address, "");
    }

    #[test]
    fn the_list_is_in_name_order_without_this_engine() {
        let mut held = BTreeMap::new();
        for (name, last) in [("Studio", 10), ("Kitchen", 11), ("Desk", 12)] {
            let r = record(
                name,
                [192, 0, 2, last],
                &[("_oca._tcp.local.", 65000, None)],
            );
            held.insert(name.to_string(), r);
        }
        let names = |own: Option<&str>| -> Vec<String> {
            engines(&held, own).into_iter().map(|e| e.name).collect()
        };
        assert_eq!(names(None), ["Desk", "Kitchen", "Studio"]);
        assert_eq!(names(Some("Studio")), ["Desk", "Kitchen"]);
        assert_eq!(
            names(Some("kitchen")),
            ["Desk", "Studio"],
            "ASCII case aside"
        );
    }

    #[test]
    fn a_listener_not_announced_is_said_with_its_reason() {
        let at = "127.0.0.1:8080".parse().unwrap();
        let line = skipped_line(Transport::WebSocket, at, &SkipReason::NoInterface);
        assert!(
            line.starts_with("not announced by DNS-SD: the WebSocket on 127.0.0.1:8080: "),
            "{line}"
        );
        assert!(line.len() > "not announced by DNS-SD: the WebSocket on 127.0.0.1:8080: ".len());
    }

    #[test]
    fn who_comes_and_goes_is_said() {
        let e = |name: &str, ws: &str, tcp: &str| FoundEngine {
            name: name.into(),
            ws_url: ws.into(),
            address: tcp.into(),
        };
        let before = vec![e("Desk", "", "192.0.2.12:65000")];
        let after = vec![e("Kitchen", "ws://192.0.2.11:8080/", "192.0.2.11:65000")];
        assert_eq!(
            comings_and_goings(&before, &after),
            [
                "found by DNS-SD: \"Kitchen\" at ws://192.0.2.11:8080/ and 192.0.2.11:65000",
                "gone from DNS-SD: \"Desk\""
            ]
        );
        // A device that moves, or adds a service, is said to be at its new addresses, not
        // found again nor gone.
        let moved = vec![e("Desk", "ws://192.0.2.13:8080/", "192.0.2.13:65000")];
        assert_eq!(
            comings_and_goings(&before, &moved),
            ["DNS-SD: \"Desk\" is now at ws://192.0.2.13:8080/ and 192.0.2.13:65000"]
        );
    }

    /// A browse's events, sent by the test; the browse ends (the engine stopped) when the
    /// sender is dropped.
    struct Fake(tokio::sync::mpsc::UnboundedReceiver<DeviceEvent>);

    impl Events for Fake {
        async fn next(&mut self) -> Result<DeviceEvent, EngineError> {
            self.0.recv().await.ok_or(EngineError::Stopped)
        }
    }

    type Lines = Arc<std::sync::Mutex<Vec<String>>>;

    fn sayer() -> (Say, Lines) {
        let lines: Lines = Arc::default();
        let l = lines.clone();
        (Arc::new(move |line| l.lock().unwrap().push(line)), lines)
    }

    /// Lets the spawned tasks run until each is waiting again.
    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    fn tcp(name: &str, last: u8) -> DeviceRecord {
        record(
            name,
            [192, 0, 2, last],
            &[("_oca._tcp.local.", 65000, None)],
        )
    }

    #[tokio::test]
    async fn the_browse_holds_its_list_until_its_own_name_is_known_and_empties_it_when_it_ends() {
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        let (own, own_rx) = watch::channel::<Own>(None);
        let (say, lines) = sayer();
        let lists: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
        let l = lists.clone();
        let task = tokio::spawn(browse(Fake(rx), own_rx, say, move |list, _| {
            l.lock()
                .unwrap()
                .push(list.into_iter().map(|e| e.name).collect())
        }));
        let names = || lists.lock().unwrap().clone();

        events.send(DeviceEvent::Found(tcp("Studio", 10))).unwrap();
        events.send(DeviceEvent::Found(tcp("Kitchen", 11))).unwrap();
        settle().await;
        assert!(
            names().is_empty(),
            "held until the own name is known: it may be one of them"
        );

        own.send_replace(Some(Some("Studio".into())));
        settle().await;
        assert_eq!(names(), [vec!["Kitchen".to_string()]], "itself left out");

        // The same list again is not told.
        events
            .send(DeviceEvent::Updated(tcp("Kitchen", 11)))
            .unwrap();
        settle().await;
        assert_eq!(names().len(), 1);

        events.send(DeviceEvent::Found(tcp("Desk", 12))).unwrap();
        settle().await;
        assert_eq!(names()[1], ["Desk", "Kitchen"]);
        events
            .send(DeviceEvent::Lost {
                instance: "Desk".into(),
            })
            .unwrap();
        settle().await;
        assert_eq!(names()[2], ["Kitchen"]);

        // The announcement restarts: held again until the new one is known.
        own.send_replace(None);
        events.send(DeviceEvent::Found(tcp("Desk", 12))).unwrap();
        settle().await;
        assert_eq!(names().len(), 3);
        own.send_replace(Some(None));
        settle().await;
        assert_eq!(
            names()[3],
            ["Desk", "Kitchen", "Studio"],
            "no own name: all listed"
        );

        drop(events);
        settle().await;
        assert!(task.is_finished());
        assert_eq!(
            names()[4],
            Vec::<String>::new(),
            "an ended browse keeps nothing"
        );
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines.contains(&"DNS-SD: no longer browsing: the mDNS engine has stopped".into()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"gone from DNS-SD: \"Studio\"".into()),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|l| !l.contains("{") && !l.contains("Stopped")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn the_announcement_report_says_the_name_and_why_it_ended() {
        let (state, state_rx) = watch::channel(AnnouncementState::default());
        let own = Arc::new(watch::channel::<Own>(None).0);
        let mut own_rx = own.subscribe();
        let (say, lines) = sayer();
        let task = tokio::spawn(report(state_rx, own.clone(), say));
        settle().await;
        assert_eq!(*own_rx.borrow_and_update(), None, "not known while probing");

        let mut s = AnnouncementState::default();
        s.instance = Some("Studio".into());
        state.send_replace(s.clone());
        settle().await;
        assert_eq!(*own_rx.borrow_and_update(), None, "not live yet");

        s.live = true;
        state.send_replace(s.clone());
        settle().await;
        assert_eq!(*own_rx.borrow_and_update(), Some(Some("Studio".into())));

        // A conflict renames it.
        s.instance = Some("Studio (2)".into());
        state.send_replace(s.clone());
        settle().await;
        assert_eq!(*own_rx.borrow_and_update(), Some(Some("Studio (2)".into())));

        s.live = false;
        s.stopped = true;
        s.ended = Some(AnnouncementEnd::Engine(EngineError::Stopped));
        state.send_replace(s);
        settle().await;
        assert!(task.is_finished());
        assert_eq!(
            *own_rx.borrow_and_update(),
            Some(None),
            "ended, not closed: nothing of this engine is announced, and none will be"
        );
        assert_eq!(
            lines.lock().unwrap().clone(),
            [
                "announced by DNS-SD as \"Studio\"",
                "announced by DNS-SD as \"Studio (2)\"",
                "no longer announced by DNS-SD: the mDNS engine has stopped",
            ]
        );
        assert_eq!(ended_line(Some(&AnnouncementEnd::Closed)), None);
    }

    /// The own name `report` leaves once an announcement, live as "Studio", ends with `ended`.
    async fn own_after(ended: AnnouncementEnd) -> Own {
        let mut s = AnnouncementState::default();
        s.instance = Some("Studio".into());
        s.live = true;
        let (state, state_rx) = watch::channel(s.clone());
        let own = Arc::new(watch::channel::<Own>(None).0);
        let (say, _) = sayer();
        let task = tokio::spawn(report(state_rx, own.clone(), say));
        settle().await;
        assert_eq!(*own.borrow(), Some(Some("Studio".into())));
        s.live = false;
        s.stopped = true;
        s.ended = Some(ended);
        state.send_replace(s);
        settle().await;
        assert!(task.is_finished());
        let after = own.borrow().clone();
        after
    }

    #[tokio::test]
    async fn an_announcement_whose_thread_panicked_leaves_the_list_free_to_go_on() {
        // Panicked: no announcement follows while the server runs on. Known none, so the
        // browse tells its list (it would hold it forever while not known).
        let panicked = own_after(AnnouncementEnd::Panicked("boom".into())).await;
        assert_eq!(panicked, Some(None));
        // Closed by its owner (a server restarting): not known until the next one is live.
        assert_eq!(own_after(AnnouncementEnd::Closed).await, None);

        // And the browse, given "known none" after holding, tells every device.
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        let (own, own_rx) = watch::channel::<Own>(Some(Some("Studio".into())));
        let lists: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
        let l = lists.clone();
        let (say, _) = sayer();
        let _task = tokio::spawn(browse(Fake(rx), own_rx, say, move |list, _| {
            l.lock()
                .unwrap()
                .push(list.into_iter().map(|e| e.name).collect())
        }));
        events.send(DeviceEvent::Found(tcp("Kitchen", 11))).unwrap();
        settle().await;
        own.send_replace(panicked);
        events.send(DeviceEvent::Found(tcp("Desk", 12))).unwrap();
        settle().await;
        assert_eq!(lists.lock().unwrap().last().unwrap(), &["Desk", "Kitchen"]);
    }

    #[test]
    fn a_dnssd_dropped_stops_multicast_dns_for_every_handle() {
        let (say, _) = sayer();
        // Needs a multicast DNS socket (port 5353, shared); where none can be had, nothing to
        // test.
        let Ok(d) = Dnssd::start(say) else {
            eprintln!("multicast DNS could not start here: not tested");
            return;
        };
        let other = d.engine.clone();
        assert!(other.mdns().stats().is_ok(), "running");
        let t = std::time::Instant::now();
        drop(d);
        assert!(
            other.mdns().stats().is_err(),
            "stopped, though a clone is held"
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(3),
            "bounded: {:?}",
            t.elapsed()
        );
    }
}
