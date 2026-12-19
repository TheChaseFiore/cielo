// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The anyway-route program.

use std::collections::BTreeSet;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyway_control_net::device::ListenerKind;
#[cfg(test)]
use anyway_control_net::web::OriginPolicy;
use anyway_control_net::web::{OriginList, WebOptions};
use anyway_route::core::control;
use anyway_route::core::core::{lock, Core, NewPatch, Shared};
use anyway_route::core::patch::Patch;
use anyway_route::core::resolve::RETRY_MS;
use anyway_route::core::send_state::{SendClock, SendRules};
use anyway_route::core::store::{
    adopt_legacy_patch, default_path, legacy_default_path, Loaded, Mode, Store,
};
use anyway_route::engine::{Clock, Engine, EngineOptions};
use anyway_route::runner::{Runner, SinkOpener};
use anyway_route::send_runner::SessionSends;
use anyway_route::sink::{DeviceSink, Sink};
use anyway_route::source::{DeviceSource, SoundSource, SourceOpener};
use anyway_stream::browse::Lookup;
use clap::{Args, Parser, Subcommand};

mod claim;
mod dnssd;
mod interface;
mod metrics;
mod page;
mod supervise;

use interface::InterfaceArg;

/// Where this program's source is: AGPL-3.0-or-later section 13 asks that
/// users who control it over a network are offered the source of the version
/// they use. Anyway Route's control is AES70 only, so the offer is in the start lines
/// of `anyway-route run` and in `--help`. If you change Anyway Route and let others control
/// it, point this at the source of your changed version.
macro_rules! source_url {
    () => {
        "https://github.com/Anyway-Audio/anyway-route"
    };
}
const SOURCE: &str = source_url!();

#[derive(Parser)]
#[command(
    name = "anyway-route",
    version,
    about = "Receives and sends AES67 streams as an AES70 controller patches them",
    after_help = concat!(
        "Anyway Route is part of Anyway Audio, and also runs as `anyway route ...` where the\n",
        "`anyway` command is installed.\n\n",
        "Anyway Route is free software under AGPL-3.0-or-later. Its source: ",
        source_url!()
    )
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Runs the engine and its AES70 server until Ctrl-C
    Run(Box<Run>),
    /// Lists the output and input devices
    Devices,
}

#[derive(Args)]
struct Run {
    /// The network interface that carries the audio, by its IPv4 address or its name (as the
    /// system lists it: `eth0`, `en0`, `Ethernet`); AES70 listens on it too. By name, the
    /// engine takes the interface's address and follows it when it changes (a DHCP renewal, a
    /// link-local fallback), starting again on the new one
    #[arg(long, value_parser = interface::parse)]
    interface: InterfaceArg,
    /// At start, wait this long for the --interface address to be there (a machine starting
    /// before its network), saying so, instead of failing at once; then the program ends with
    /// an error, for a supervisor to start it again. 0: do not wait
    #[arg(long, value_name = "SECONDS", default_value_t = 60)]
    wait_interface: u64,
    /// For tests: the machine's interfaces are read from this file (a name and an IPv4 address
    /// on each line), read again at each look, in place of the system's list.
    #[arg(long, value_name = "FILE", hide = true)]
    interfaces_from: Option<PathBuf>,
    /// End the program (status 70) when the engine's pass, or the loop that serves AES70, has
    /// not gone round for this long, so that a supervisor starts it again. 0: no watchdog
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    watchdog: u64,
    /// The address of the network interface a subscription's second path (SMPTE ST 2022-7)
    /// comes in on, normally on a second network; the --interface address when not given. Not
    /// saved: only for this run
    #[arg(long)]
    second_interface: Option<Ipv4Addr>,
    /// Part of the sound device's name; the patch's device when not given, and saved to the
    /// patch when it differs (the default output when neither names one)
    #[arg(long)]
    device: Option<String>,
    /// Part of the sound input device's name, which the sends are fed from; the patch's input
    /// device when not given, and saved to the patch when it differs (the default input when
    /// neither names one)
    #[arg(long)]
    input_device: Option<String>,
    /// Send on a network that is not wired (Wi-Fi, or a link whose kind is not known), on the
    /// engine's own clock, marked high latency. Not saved: only for this run
    #[arg(long)]
    send_on_wifi: bool,
    /// Time the sends by the engine's own clock, not by PTP; no PTP clock is served. Not
    /// saved: only for this run
    #[arg(long)]
    send_own_clock: bool,
    /// PTP domain: the sends are timed in it, and a received stream that names traceable time
    /// and no domain. Not saved: only for this run
    #[arg(long, visible_alias = "ptp-domain", default_value_t = 0)]
    domain: u8,
    /// Only follow PTP: never serve time, even when sending and no master is heard. Not
    /// saved: only for this run
    #[arg(long)]
    no_serve: bool,
    /// The patch file (the default place for this system when not given)
    #[arg(long, conflicts_with = "state_dir")]
    patch: Option<PathBuf>,
    /// The folder for the engine's state: the patch file (`patch.toml`), its previous copy and
    /// its lock. In place of --patch
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    /// The folder for the history log (`patch.log`), a RAM disk on a small device, say [default:
    /// beside the patch file; none with --read-only or --pinned]
    #[arg(long, value_name = "DIR")]
    log_dir: Option<PathBuf>,
    /// Write nothing beside the patch file: changes are made and used, but kept in memory only,
    /// and lost at a restart (said on the page as an alert)
    #[arg(long, conflicts_with = "pinned")]
    read_only: bool,
    /// The patch file decides: changes from controllers are refused (answered Locked), and
    /// nothing is written beside it. The file must be there
    #[arg(long)]
    pinned: bool,
    /// The AES70 port
    #[arg(long, default_value_t = 65000)]
    port: u16,
    /// Serve the routing page, and AES70 over WebSocket, on this port of the --interface
    /// address (to the local network only) [default: 8080; taken, the engine goes on without
    /// the page]
    #[arg(long, conflicts_with = "no_web")]
    web: Option<u16>,
    /// Serve no routing page, and no AES70 over WebSocket
    #[arg(long)]
    no_web: bool,
    /// Serve the routing page's files from this folder (read once, at start), not the page
    /// built into the program
    #[arg(long, conflicts_with = "no_web")]
    page: Option<PathBuf>,
    /// Also let this page's origin (`http://host[:port]`) open the WebSocket, as an engine's
    /// page found by DNS-SD would: for a page DNS-SD does not find (on loopback, say, or with
    /// --no-announce). May be given more than once. Not saved: only for this run
    #[arg(long, value_name = "ORIGIN", value_parser = allowed_page, conflicts_with = "no_web")]
    allow_page: Vec<String>,
    /// Serve the engine's metrics in the Prometheus text format at /metrics on this port of the
    /// --interface address: read-only, to the local network only. Not served when not given
    #[arg(long, value_name = "PORT")]
    metrics: Option<u16>,
    /// Also give the stream names and the PTP leader's clock identity in the metrics (left out
    /// by default: they may carry private names and hardware addresses)
    #[arg(long, requires = "metrics")]
    metrics_names: bool,
    /// Do not announce the engine by DNS-SD (multicast DNS), nor browse for the other AES70
    /// devices on the network
    #[arg(long)]
    no_announce: bool,
    /// The engine's name, for a new patch
    #[arg(long, default_value = "Anyway Route engine")]
    name: String,
    /// Look for streams by asking this DNS server (ip:port), not with multicast
    #[arg(long, requires = "dns_domain")]
    dns_server: Option<SocketAddrV4>,
    /// The domain whose sessions the DNS server lists
    #[arg(long, requires = "dns_server")]
    dns_domain: Option<String>,
    /// The `--page` folder's files, once read.
    #[arg(skip)]
    page_loaded: std::cell::OnceCell<Result<page::Loaded, String>>,
}

/// An origin given to --allow-page, as the web listener's list takes it (`http://host[:port]`,
/// no path; anyway-control-net's `OriginList` rule).
fn allowed_page(text: &str) -> Result<String, String> {
    OriginList::new()
        .insert(text)
        .map(|_| text.to_string())
        .map_err(|e| format!("not an origin a page has (http://host[:port]): {e}"))
}

/// The lines said at start for the --allow-page origins: one each, with a warning when its
/// host is not of the local network by the web listener's `Host` rule.
fn allow_page_lines(allowed: &[String]) -> Vec<String> {
    allowed
        .iter()
        .map(|o| {
            let line = format!("web: also letting in pages from {o} (--allow-page)");
            if dnssd::origin_host_is_local(o) {
                line
            } else {
                format!(
                    "{line}; warning: its host is not on the local network, so a page served \
                     there (from the internet, say) can control this engine"
                )
            }
        })
        .collect()
}

/// The most origins of engine pages the web listener lets in: the known ones (`known_origins`,
/// three) and, for 84 engines found, their three forms each (address, host, computer name). The
/// page itself opens at most 64.
const ORIGIN_LIMIT: usize = 256;

/// The origins let in whatever DNS-SD finds, first in the list: `anyway.local` on port 8080
/// while it is `held` (by this engine, or by an engine found that announces itself as its
/// holder: the page under that name, served by that engine, opens this engine by address), and
/// this engine's own page by address and by the computer's name, on the port `web` is bound to.
fn known_origins(web: SocketAddr, host: Option<&str>, held: bool) -> Vec<String> {
    let mut known = Vec::new();
    if held {
        known.push(format!("http://{}:{}", claim::NAME, claim::PORT));
    }
    if !web.ip().is_unspecified() {
        known.push(format!("http://{web}"));
    }
    if let Some(host) = host {
        known.push(format!("http://{host}.local:{}", web.port()));
    }
    known
}

/// Sets the web listener's list of the pages let in: the known origins first, then those of the
/// engines found, in one `set_lossy`. Returns what is to be said: each origin left out, in
/// words (the list full, or not an origin), and each name skipped as not ASCII.
fn set_origins(list: &OriginList, known: &[String], found: &dnssd::Origins) -> Vec<String> {
    let refused = list.set_lossy(known.iter().chain(&found.list));
    let mut said = Vec::new();
    let full: Vec<&str> = refused
        .iter()
        .filter(|r| r.list_full())
        .map(|r| r.text())
        .collect();
    if !full.is_empty() {
        said.push(format!(
            "web: the list of engine pages let in is full ({}); left out: {}",
            list.limit().unwrap_or(0),
            full.join(", ")
        ));
    }
    for r in refused.iter().filter(|r| !r.list_full()) {
        said.push(format!(
            "web: not an origin of a page, left out: {:?}",
            r.text()
        ));
    }
    for name in &found.skipped {
        said.push(format!(
            "web: a name that is not ASCII is left out (no IDNA conversion): {name}"
        ));
    }
    for origin in &found.refused {
        said.push(format!("{OFF_NETWORK}{origin}"));
    }
    said
}

/// How a page found off the local network is said (then the origin, and whose).
const OFF_NETWORK: &str = "web: not on the local network, left out: ";

/// The web listener's list of the pages let in, kept from what it is built of: the port the
/// listener is bound to (set again when the server starts again), whether `anyway.local` is
/// held, and the origins DNS-SD found. Each change sets the list again (`set_origins`) and
/// returns what is to be said: a page off the local network once, the rest when it changes.
struct Admit {
    list: OriginList,
    host: Option<String>,
    web: Option<SocketAddr>,
    held: bool,
    /// The origins given to --allow-page, after the known ones.
    allowed: Vec<String>,
    found: dnssd::Origins,
    last: Vec<String>,
    said_off_network: BTreeSet<String>,
}

impl Admit {
    fn new(list: OriginList, host: Option<String>, allowed: Vec<String>) -> Admit {
        Admit {
            list,
            host,
            allowed,
            web: None,
            held: false,
            found: dnssd::Origins::default(),
            last: Vec::new(),
            said_off_network: BTreeSet::new(),
        }
    }

    fn set_web(&mut self, web: Option<SocketAddr>) -> Vec<String> {
        self.web = web;
        self.update()
    }

    fn set_anyway_local(&mut self, held: bool) -> Vec<String> {
        self.held = held;
        self.update()
    }

    fn set_found(&mut self, found: dnssd::Origins) -> Vec<String> {
        self.found = found;
        self.update()
    }

    fn update(&mut self) -> Vec<String> {
        let mut known = self
            .web
            .map(|web| known_origins(web, self.host.as_deref(), self.held))
            .unwrap_or_default();
        known.extend(self.allowed.iter().cloned());
        let (off, rest): (Vec<String>, Vec<String>) = set_origins(&self.list, &known, &self.found)
            .into_iter()
            .partition(|l| l.starts_with(OFF_NETWORK));
        let mut said: Vec<String> = off
            .into_iter()
            .filter(|l| self.said_off_network.insert(l.clone()))
            .collect();
        if rest != self.last {
            said.splice(0..0, rest.iter().cloned());
            self.last = rest;
        }
        said
    }
}

fn lock_admit(admit: &Mutex<Admit>) -> std::sync::MutexGuard<'_, Admit> {
    admit.lock().unwrap_or_else(|p| p.into_inner())
}

/// The port the routing page is served on when `--web` does not say.
const DEFAULT_WEB_PORT: u16 = 8080;

/// Where the engine keeps its state, and what it may write there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Storage {
    patch: PathBuf,
    /// The history log; None for none.
    log: Option<PathBuf>,
    mode: Mode,
}

impl Run {
    /// What the store may write: `--read-only`, `--pinned`, or everything.
    fn mode(&self) -> Mode {
        if self.pinned {
            Mode::Pinned
        } else if self.read_only {
            Mode::ReadOnly
        } else {
            Mode::Normal
        }
    }

    /// The patch file and the history log: `--patch`, else `--state-dir`'s `patch.toml`, else
    /// `default`; the log in `--log-dir`, else beside the patch file, except in a mode that
    /// writes nothing.
    fn storage(&self, default: impl FnOnce() -> PathBuf) -> Storage {
        let patch = match (&self.patch, &self.state_dir) {
            (Some(p), _) => p.clone(),
            (None, Some(d)) => d.join("patch.toml"),
            (None, None) => default(),
        };
        let mode = self.mode();
        let log = match &self.log_dir {
            Some(d) => Some(d.join("patch.log")),
            None if mode == Mode::Normal => Some(log_path(&patch)),
            None => None,
        };
        Storage { patch, log, mode }
    }

    /// The watchdog's limit; None for `--watchdog 0`.
    fn watchdog_limit(&self) -> Option<Duration> {
        (self.watchdog > 0).then(|| Duration::from_secs(self.watchdog))
    }

    /// The web listener's port: `--web`, else [`DEFAULT_WEB_PORT`]; none with `--no-web`.
    fn web_port(&self) -> Option<u16> {
        (!self.no_web).then(|| self.web.unwrap_or(DEFAULT_WEB_PORT))
    }

    /// The port was not asked for: when it is taken, the engine goes on without the page.
    fn web_is_default(&self) -> bool {
        self.web.is_none()
    }

    /// The send machine's start options.
    fn send_rules(&self) -> SendRules {
        SendRules {
            allow_wifi: self.send_on_wifi,
            clock: if self.send_own_clock {
                SendClock::Own
            } else {
                SendClock::Ptp {
                    domain: self.domain,
                }
            },
        }
    }

    /// The web listener's options for `files`: anyway-control-net's rules, and for the pages
    /// that may open the WebSocket, this engine's own and those whose origins are in `list`
    /// (`OriginPolicy::Listed`): the pages of the engines found by DNS-SD, kept up to date as
    /// they come and go (`set_origins`). See docs/aes70.md, "Connecting".
    fn web_options(
        files: &'static [anyway_control_net::web::File],
        list: &OriginList,
    ) -> WebOptions {
        WebOptions::new(files).listed(list.clone())
    }

    /// The page's files and the start lines that say what they are: the page built into the
    /// program, or with `--page` the folder's; nothing with `--no-web`.
    fn page(&self, list: &OriginList) -> Result<(Option<WebOptions>, Vec<String>), String> {
        if self.web_port().is_none() {
            let said = "web: off (--no-web): no routing page";
            return Ok((None, vec![said.to_string()]));
        }
        let Some(dir) = &self.page else {
            let said = "page: the routing page built into this program";
            return Ok((
                Some(Run::web_options(&page::EMBEDDED, list)),
                vec![said.to_string()],
            ));
        };
        // Read once for the program: an engine started again on a new address serves the
        // same files, and the folder's bytes (kept for the program's life) are not read again.
        let loaded = self
            .page_loaded
            .get_or_init(|| page::load(dir))
            .as_ref()
            .map_err(|e| format!("--page: {e}"))?;
        let mut lines = vec![format!(
            "page: {} files from {}",
            loaded.files.len(),
            dir.display()
        )];
        lines.extend(
            loaded
                .left_out
                .iter()
                .map(|l| format!("page: left out {l}")),
        );
        Ok((Some(Run::web_options(loaded.files, list)), lines))
    }

    fn lookup(&self) -> Lookup {
        match (self.dns_server, &self.dns_domain) {
            (Some(server), Some(domain)) => Lookup::Dns {
                server,
                domain: domain.clone(),
            },
            _ => Lookup::Multicast,
        }
    }
}

/// `HH:MM:SS [id] line`, in UTC; the engine's own lines (id 0) are `[engine]`.
fn format_line(unix_ms: u64, id: u32, line: &str) -> String {
    let s = unix_ms / 1000 % 86_400;
    let who = if id == 0 {
        "engine".to_string()
    } else {
        id.to_string()
    };
    format!(
        "{:02}:{:02}:{:02} [{who}] {line}",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

/// The line the program prints when the patch file could not be read, which goes to stderr.
const UNREADABLE: &str = "the patch file could not be read";

/// Prints what the core has said since `seen`, and returns the new last sequence number.
/// Polled, because the history is a list the core adds to and nothing calls back.
fn print_new(core: &Shared, seen: u64) -> u64 {
    let events = lock(core).history().since(seen);
    let mut last = seen;
    for e in events {
        let line = format_line(e.unix_ms, e.subscription, &e.line);
        if e.subscription == 0 && e.line.starts_with(UNREADABLE) {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
        last = e.seq;
    }
    last
}

/// Opens the sound device, to learn its outputs. The sink is handed on to the runner's first
/// open, so the device is not opened twice.
fn probe(device: Option<&str>) -> (Result<DeviceSink, String>, Option<String>) {
    match DeviceSink::open(device) {
        Ok(sink) => {
            let said = format!("device: {}", sink.description());
            (Ok(sink), Some(said))
        }
        Err(e) => (Err(e), None),
    }
}

/// The runner's way of opening the sound device: the probed one first, then fresh opens.
fn opener(first: Option<DeviceSink>, device: Option<String>) -> SinkOpener {
    let mut first = first;
    Box::new(move || match first.take() {
        Some(sink) => Ok(Box::new(sink) as Box<dyn Sink>),
        None => DeviceSink::open(device.as_deref()).map(|s| Box::new(s) as Box<dyn Sink>),
    })
}

/// Opens the input device, to learn its inputs. Handed on to the sends' first open, as the
/// sound device is to the runner's.
fn probe_input(device: Option<&str>) -> Result<DeviceSource, String> {
    DeviceSource::open(device)
}

/// The sends' way of opening the input device: the probed one first, then fresh opens.
fn source_opener(first: Option<DeviceSource>, device: Option<String>) -> SourceOpener {
    let mut first = first;
    Box::new(move || match first.take() {
        Some(source) => Ok(Box::new(source) as Box<dyn SoundSource>),
        None => DeviceSource::open(device.as_deref()).map(|s| Box::new(s) as Box<dyn SoundSource>),
    })
}

/// The name of the default send: the computer's name. On macOS the name the user gave it
/// (`scutil --get ComputerName`), whole; on Linux the host name, up to its first dot;
/// otherwise, or when neither says, "Anyway Route".
fn send_name() -> String {
    #[cfg(target_os = "macos")]
    let name = std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    #[cfg(target_os = "macos")]
    let kind = NameKind::Computer;
    #[cfg(target_os = "linux")]
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
    #[cfg(not(target_os = "macos"))]
    let kind = NameKind::Host;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let name: Option<String> = None;
    computer_name(name.as_deref(), kind)
}

/// The system's host name, as the system's own multicast DNS responder (Avahi, mDNSResponder,
/// Windows) answers for it in `.local`: on Linux the kernel's host name, on macOS its local
/// host name (`scutil --get LocalHostName`), on Windows its own DNS host name
/// (`GetComputerNameExW` with `ComputerNamePhysicalDnsHostname`; `COMPUTERNAME` is the NetBIOS
/// name, cut to 15 characters and in upper case).
fn host_name() -> Option<String> {
    #[cfg(target_os = "linux")]
    return std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
    #[cfg(target_os = "macos")]
    return std::process::Command::new("scutil")
        .args(["--get", "LocalHostName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    #[cfg(windows)]
    return windows_dns_host_name();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    None
}

/// The computer's own DNS host name (its first label, without the domain; on a cluster node
/// the node's, not the cluster virtual server's), by
/// `GetComputerNameExW(ComputerNamePhysicalDnsHostname, ..)`: asked once with no buffer for the
/// size (which counts the terminating null), then into a buffer of that size (the size is then
/// the characters copied, without the null).
#[cfg(windows)]
fn windows_dns_host_name() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };
    let mut size: u32 = 0;
    // SAFETY: a null buffer with a size of 0 is how the size needed is asked for; `size` is a
    // valid u32 for the call to write.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u16; size as usize];
    // SAFETY: `buffer` holds `size` u16s, the size the call is told.
    let ok = unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            buffer.as_mut_ptr(),
            &mut size,
        )
    };
    if ok == 0 {
        return None;
    }
    buffer.truncate(size as usize);
    String::from_utf16(&buffer).ok()
}

/// The first label of a host name, in lower case, when it can be a `.local` name as written
/// (letters, digits and inner hyphens, at most 63 bytes); None otherwise, and the page's link
/// is given by address only.
fn local_name(raw: Option<&str>) -> Option<String> {
    let label = raw?.trim().split('.').next()?.to_ascii_lowercase();
    let plain = label
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let ok = !label.is_empty()
        && label.len() <= 63
        && plain
        && !label.starts_with('-')
        && !label.ends_with('-');
    ok.then_some(label)
}

/// What a system calls the computer. Each system's build makes one of the two.
#[derive(Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
enum NameKind {
    /// A name a person gave it, which may hold dots ("Studio 2.0"): kept whole.
    Computer,
    /// A host name, perhaps with its domain: cut at the first dot.
    Host,
}

/// The computer's name as a send's name, trimmed (a host name up to its first dot); "Anyway Route"
/// when empty.
fn computer_name(said: Option<&str>, kind: NameKind) -> String {
    let said = said.unwrap_or("").trim();
    let name = match kind {
        NameKind::Computer => said,
        NameKind::Host => said.split('.').next().unwrap_or("").trim(),
    };
    if name.is_empty() {
        "Anyway Route".to_string()
    } else {
        name.to_string()
    }
}

/// "In 1" to "In n": the inputs of a new patch.
fn input_names(channels: usize) -> Vec<String> {
    (1..=channels).map(|n| format!("In {n}")).collect()
}

fn devices() -> ExitCode {
    // Rust ignores SIGPIPE, so a closed pipe (`anyway-route devices | head`) would make the listing's
    // println! panic. A listing ends quietly there, as any command-line tool does.
    #[cfg(unix)]
    // SAFETY: signal(2) with SIG_DFL, called once before any other thread is started.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    match anyway_stream_audio::list_devices() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("anyway-route: cannot list the devices: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The core, opened on the patch file: a new patch names its outputs from the device and its
/// inputs from the input device, and gets the default send.
fn open_core(
    run: &Run,
    (device, input_device): (Option<&str>, Option<&str>),
    (store, log): (Store, Option<&Path>),
    (sound, input): (&Result<DeviceSink, String>, &Result<DeviceSource, String>),
    clock: Clock,
) -> Result<Shared, String> {
    let exists = store.path().exists();
    let outputs = match sound {
        Ok(sink) => (1..=sink.channels()).map(|n| format!("Out {n}")).collect(),
        Err(e) if !exists => {
            return Err(format!(
            "the sound device cannot be opened ({e}), and a new patch needs it to know the outputs"
        ))
        }
        Err(_) => Vec::new(),
    };
    let (now_ms, unix_ms) = clock.now();
    let new = NewPatch {
        name: run.name.clone(),
        device: device.map(str::to_string),
        outputs,
        input_device: input_device.map(str::to_string),
        inputs: input
            .as_ref()
            .map_or(Vec::new(), |i| input_names(i.channels())),
        send_name: send_name(),
    };
    Ok(Arc::new(Mutex::new(Core::open_with(
        store,
        log,
        new,
        run.send_rules(),
        sound.is_ok(),
        now_ms,
        unix_ms,
    ))))
}

/// The lines that say where the patch is, what the AES70 address is and what is stored; the
/// page's link by `host`'s `.local` name first, when it is known, then by address.
fn describe_lines(
    core: &Shared,
    path: &std::path::Path,
    bound: Bound,
    host: Option<&str>,
) -> Vec<String> {
    let mut lines = vec![
        format!("patch file: {}", path.display()),
        format!("AES70: {}", bound.tcp),
        format!("source (AGPL-3.0-or-later): {SOURCE}"),
    ];
    if let Some(web) = bound.web {
        let port = web.port();
        if let Some(host) = host {
            lines.push(format!(
                "web: http://{host}.local:{port}/ (the routing page, by this computer's name)"
            ));
        }
        if web.ip().is_unspecified() {
            lines.push(format!(
                "web: on port {port} of every interface (AES70 over WebSocket there too)"
            ));
        } else {
            lines.push(format!(
                "web: http://{web}/ (the routing page by address; AES70 over WebSocket at ws://{web}/)"
            ));
        }
    }
    let core = lock(core);
    for s in &core.patch().subscriptions {
        let map: Vec<String> = s
            .map
            .iter()
            .map(|m| format!("{}:{}", m.channel, m.output))
            .collect();
        lines.push(format!(
            "subscription [{}] {:?} \"{}\" {}{}",
            s.id,
            s.label,
            s.name,
            if map.is_empty() {
                "no outputs".to_string()
            } else {
                format!("channel:output {}", map.join(" "))
            },
            if s.enabled { "" } else { " (disabled)" }
        ));
    }
    for s in &core.patch().sends {
        lines.push(format!(
            "send [{}] \"{}\" inputs {:?} to {}:{}{}",
            s.id,
            s.name,
            s.sources,
            s.group,
            s.port,
            if s.enabled { "" } else { " (disabled)" }
        ));
    }
    lines
}

/// What the program says at start: the device lines and `describe_lines` first, then the history
/// the core has made so far (what opening the patch and adopting the devices said). A patch that
/// could not be read is said at once, on stderr, before anything else.
struct StartReport {
    stderr: Vec<String>,
    stdout: Vec<String>,
    /// The last history sequence number covered.
    seen: u64,
}

fn start_report(core: &Shared, described: Vec<String>) -> StartReport {
    let events = lock(core).history().since(0);
    let mut report = StartReport {
        stderr: Vec::new(),
        stdout: described,
        seen: 0,
    };
    for e in events {
        let line = format_line(e.unix_ms, e.subscription, &e.line);
        if e.subscription == 0 && e.line.starts_with(UNREADABLE) {
            report.stderr.push(line);
        } else {
            report.stdout.push(line);
        }
        report.seen = e.seq;
    }
    report
}

/// Asks for a stop at the first Ctrl-C, or when the terminal closes or the program is told to
/// end (SIGTERM, SIGHUP); a second one, while stopping, ends the program at once.
fn on_ctrl_c() -> Result<Arc<AtomicBool>, ctrlc::Error> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    ctrlc::set_handler(move || {
        if flag.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
    })?;
    Ok(stop)
}

/// The history log: the patch path with the extension log.
fn log_path(patch: &Path) -> PathBuf {
    patch.with_extension("log")
}

/// The device the patch file names, if it can be read and names one.
fn stored_device(patch: &Path) -> Option<String> {
    match Store::at(patch.to_path_buf()).load() {
        Loaded::Patch(p) | Loaded::Recovered(p, _) => p.device,
        Loaded::Absent | Loaded::Unreadable(_) => None,
    }
}

/// The input device the patch file names, if it can be read and names one.
fn stored_input_device(patch: &Path) -> Option<String> {
    match Store::at(patch.to_path_buf()).load() {
        Loaded::Patch(p) | Loaded::Recovered(p, _) => p.input_device,
        Loaded::Absent | Loaded::Unreadable(_) => None,
    }
}

/// The device to open: the one given, else the one the patch names.
fn device_to_open(given: Option<&str>, stored: Option<&str>) -> Option<String> {
    given.or(stored).map(str::to_string)
}

/// A device given that is not the patch's is saved to it, with a history line.
fn adopt_device(core: &Shared, given: Option<&str>, unix_ms: u64) {
    let Some(given) = given else { return };
    let mut core = lock(core);
    if core.patch().device.as_deref() != Some(given) {
        if let Err(e) = core.set_device(unix_ms, Some(given.to_string())) {
            core.say(
                unix_ms,
                0,
                format!("the sound device \"{given}\" is used but could not be saved: {e:?}"),
            );
        }
    }
}

/// An input device given that is not the patch's is saved to it, with a history line.
fn adopt_input_device(core: &Shared, given: Option<&str>, unix_ms: u64) {
    let Some(given) = given else { return };
    let mut core = lock(core);
    if core.patch().input_device.as_deref() != Some(given) {
        if let Err(e) = core.set_input_device(unix_ms, Some(given.to_string())) {
            core.say(
                unix_ms,
                0,
                format!("the sound input device \"{given}\" is used but could not be saved: {e:?}"),
            );
        }
    }
}

/// A running AES70 server.
type Running = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

/// Keeps the AES70 server up: when it ends by itself the audio goes on, a line says so, and it
/// is served again every `retry` on the same address until it listens, which is said too. Ends
/// when `stop` is set; its caller aborts it at shutdown.
async fn keep_serving<F, Fut>(
    mut running: Running,
    mut start: F,
    say: impl Fn(String),
    stop: Arc<AtomicBool>,
    addr: String,
    retry: Duration,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::io::Result<Running>>,
{
    loop {
        let ended = running.await;
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let why = match ended {
            Ok(()) => String::new(),
            Err(e) => format!(": {e}"),
        };
        say(format!(
            "the AES70 server stopped{why}; the audio goes on; serving again every {} s",
            retry.as_secs()
        ));
        let mut failure_said = false;
        running = loop {
            tokio::time::sleep(retry).await;
            if stop.load(Ordering::SeqCst) {
                return;
            }
            match start().await {
                Ok(r) => {
                    say(format!("the AES70 server is back on {addr}"));
                    break r;
                }
                Err(e) if !failure_said => {
                    failure_said = true;
                    say(format!("the AES70 server cannot listen on {addr} yet: {e}"));
                }
                Err(_) => {}
            }
        };
    }
}

/// Where the AES70 server listens: OCP.1 over TCP, and the web listener unless `--no-web`.
#[derive(Clone)]
struct Listening {
    tcp: SocketAddr,
    web: Option<(SocketAddr, WebOptions)>,
    /// The web port was not asked for (`--web`): when it cannot be bound, the engine goes on
    /// without it.
    web_optional: bool,
}

impl Listening {
    /// What `cannot listen on` names.
    fn shown(&self) -> String {
        match &self.web {
            None => self.tcp.to_string(),
            Some((web, _)) => format!("{} and {web}", self.tcp),
        }
    }
}

/// The addresses the server got (a port 0 asked for is the system's choice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bound {
    tcp: SocketAddr,
    web: Option<SocketAddr>,
}

/// The page's address for the web listener bound at `web`: the address and the port it is
/// bound to (with `--web 0`, the port the system gave). Empty for none, and when it is bound
/// to every interface (`--interface 0.0.0.0`): which address reaches it is not known.
fn page_url(web: Option<SocketAddr>) -> String {
    web.filter(|w| !w.ip().is_unspecified())
        .map(|w| format!("http://{w}/"))
        .unwrap_or_default()
}

/// Builds the control face and serves it; the engine's notices go to it through `slot`. With
/// `dnssd`, the server's listeners are announced while it runs.
async fn start_server(
    core: &Shared,
    clock: Clock,
    listening: &Listening,
    slot: &NotifySlot,
    dnssd: Option<&dnssd::Dnssd>,
) -> std::io::Result<(Running, Bound)> {
    let face = control::build(core.clone(), Arc::new(move || clock.now()));
    let listen = control::Listen {
        tcp: listening.tcp,
        web: listening.web.clone(),
    };
    let served = control::serve_on(face, core.clone(), listen).await?;
    let bound = Bound {
        tcp: served.server.local_addr(),
        web: served
            .server
            .bound()
            .iter()
            .find(|b| b.kind == ListenerKind::WebSocket)
            .map(|b| b.addr),
    };
    // The extension's WebURL: the page's address as bound. Set again at each start: a server
    // started again after it stopped may be bound to another port (--web 0), and the sessions
    // that could have been told of it ended with the server that stopped.
    lock(core).set_web_url(page_url(bound.web));
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(served.notify);
    let announcement = dnssd.map(|d| d.announce(&served.server, &served.handle));
    let run = served.server.run();
    Ok((
        Box::pin(async move {
            let ended = run.await;
            // Withdrawn when the server stops, or when this is dropped at shutdown.
            drop(announcement);
            ended
        }),
        bound,
    ))
}

/// The anyway.local election (see `claim`), when this engine announces itself by DNS-SD and
/// serves the page: it stands when it serves the page on port 8080 of one address, and watches
/// only otherwise. `held` is told whether the name is held by an engine (this one, or a holder
/// found) each time that changes. None without DNS-SD or the page.
fn stand_for_anyway_local(
    core: &Shared,
    clock: Clock,
    dnssd: Option<&dnssd::Dnssd>,
    listening: &Listening,
    held: Box<dyn Fn(bool) + Send>,
) -> Option<claim::net::Claimer> {
    use anyway_control_discovery::net::anyway_dns::driver::{InterfaceChoice, Mdns, MdnsConfig};
    use anyway_control_discovery::net::anyway_dns::Name;
    let dnssd = dnssd?;
    let (web, _) = listening.web.as_ref()?;
    // Standing needs port 8080 of one IPv4 address; otherwise the thread only watches for a
    // holder (whose page may open this engine).
    let address = match web.ip() {
        std::net::IpAddr::V4(a) if web.port() == claim::PORT && !a.is_unspecified() => Some(a),
        _ => None,
    };
    let name_core = core.clone();
    let say_core = core.clone();
    Some(claim::net::start(claim::net::Setup {
        main: dnssd.engine.mdns().clone(),
        stand: address.is_some(),
        start_claim: Box::new(move || {
            let address = address.ok_or_else(|| std::io::Error::other("not standing"))?;
            let mut config = MdnsConfig::default();
            config.host = Some(Name::new(claim::NAME).map_err(std::io::Error::other)?);
            config.interfaces = InterfaceChoice::Addresses(vec![address]);
            Mdns::start(config)
        }),
        name: Box::new(move || lock(&name_core).patch().name.clone()),
        say: Box::new(move |line| lock(&say_core).say(clock.now().1, 0, line)),
        held,
        port: claim::PORT,
    }))
}

/// Where the engine's "notices wait" goes: the AES70 server serving now.
type NotifySlot = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

/// Binds the AES70 server and says what is said at start, to `out` and `err`: the device
/// lines, then (once the address is known) the patch file and address lines, then the history
/// made so far; a patch that could not be read goes to `err` first. When the bind fails, the
/// same is said without the address lines, and then the failure is returned: the history is
/// never lost to it. Returns the server, the last history sequence number said, and the
/// addresses bound.
///
/// A web port not asked for (`listening.web_optional`) that cannot be bound is said, and the
/// server is bound without it; `listening` is left so, for the restarts.
#[allow(clippy::too_many_arguments)]
async fn bind_and_report(
    core: &Shared,
    clock: Clock,
    listening: &mut Listening,
    path: &std::path::Path,
    mut described: Vec<String>,
    (slot, dnssd): (&NotifySlot, Option<&dnssd::Dnssd>),
    host: Option<&str>,
    (out, err): (&mut dyn std::io::Write, &mut dyn std::io::Write),
) -> Result<(Running, u64, Bound), String> {
    let mut bound = start_server(core, clock, listening, slot, dnssd).await;
    if bound.is_err() && listening.web_optional {
        if let Some((web, _)) = listening.web.clone() {
            let without = Listening {
                web: None,
                ..listening.clone()
            };
            let again = start_server(core, clock, &without, slot, dnssd).await;
            if again.is_ok() {
                // TCP alone binds: the web port was the one in the way.
                described.push(format!(
                    "web: port {} of {} is taken, so the routing page is not served (--web <port> to choose another, --no-web to say none)",
                    web.port(),
                    web.ip()
                ));
                *listening = without;
                bound = again;
            }
        }
    }
    if let Ok((_, local)) = &bound {
        described.extend(describe_lines(core, path, *local, host));
    }
    let report = start_report(core, described);
    for line in &report.stderr {
        let _ = writeln!(err, "{line}");
    }
    for line in &report.stdout {
        let _ = writeln!(out, "{line}");
    }
    match bound {
        Ok((server, local)) => Ok((server, report.seen, local)),
        Err(e) => Err(format!("cannot listen on {}: {e}", listening.shown())),
    }
}

/// Copies the patch file from `old` (where it was kept under the name Cielo) to `new` when only
/// `old` has one, and says so in a line for the start report; None when there was nothing to do.
fn bring_legacy_patch_forward(
    new: &std::path::Path,
    old: Option<&std::path::Path>,
) -> Option<String> {
    let old = old?;
    match adopt_legacy_patch(new, old) {
        Ok(true) => Some(format!(
            "patch file: copied from {} (where it was kept when this program was called Cielo); the old file is left in place",
            old.display()
        )),
        Ok(false) => None,
        Err(e) => Some(format!(
            "patch file: could not copy {} (where it was kept when this program was called Cielo): {e}; starting without it",
            old.display()
        )),
    }
}

/// The start line for `--second-interface`, or why it is refused: 0.0.0.0 and the
/// `--interface` address are refused; an address this machine does not have now is taken (the
/// second network's interface may get its address later; second paths are tried again until
/// it has), and said.
fn second_interface_line(
    second: Option<Ipv4Addr>,
    first: Ipv4Addr,
    local: &[Ipv4Addr],
) -> Result<String, String> {
    let Some(second) = second else {
        return Ok(format!("second paths: on {first} (no --second-interface)"));
    };
    if second.is_unspecified() || second.is_broadcast() || second.is_multicast() {
        return Err(format!(
            "--second-interface {second}: give the address of the second network's interface"
        ));
    }
    if second == first {
        return Err(format!(
            "--second-interface {second} is the --interface address: leave it out to receive both paths there"
        ));
    }
    if local.contains(&second) {
        Ok(format!("second paths: on {second}"))
    } else {
        Ok(format!(
            "second paths: on {second}, which is not an address of this machine now; each second path is tried again until it is"
        ))
    }
}

/// How one engine's run ended.
enum Ended {
    /// Asked to stop (Ctrl-C, SIGTERM).
    Stopped,
    /// The named interface's address changed to this: the engine is started again on it. In
    /// read-only mode, with the patch it held, which no file keeps.
    Readdressed(Ipv4Addr, Option<Patch>),
}

/// What carries from one engine's run to the next, within one program.
struct Program {
    storage: Storage,
    clock: Clock,
    stop: Arc<AtomicBool>,
    watchdog: supervise::Watchdog,
    notify: supervise::Notify,
    /// The start lines said once, for the first engine only (bringing the old file forward).
    first_lines: Vec<String>,
    /// `--interfaces-from`, for tests.
    interfaces_from: Option<PathBuf>,
}

impl Program {
    /// The machine's interfaces and their IPv4 addresses.
    fn interfaces(&self) -> Vec<(String, Ipv4Addr)> {
        interfaces_listed(self.interfaces_from.as_deref())
    }
}

/// The system's interfaces, or those listed in `from` (see `--interfaces-from`): a name and an
/// address on each line; a line that does not read is skipped.
fn interfaces_listed(from: Option<&Path>) -> Vec<(String, Ipv4Addr)> {
    let Some(file) = from else {
        return anyway_stream::net::interfaces();
    };
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (name, addr) = l.trim().split_once(' ')?;
            Some((name.to_string(), addr.trim().parse().ok()?))
        })
        .collect()
}

fn run(run: Run) -> Result<(), String> {
    let storage = run.storage(default_path);
    // Without --patch or --state-dir, a patch file kept where Cielo kept it (this program's old
    // name) is copied to the new place once, and the old file is left alone. Said in the start
    // lines. Not in a mode that writes nothing.
    let legacy_note =
        if run.patch.is_none() && run.state_dir.is_none() && storage.mode == Mode::Normal {
            bring_legacy_patch_forward(&storage.patch, legacy_default_path().as_deref())
        } else {
            None
        };
    if storage.mode == Mode::Pinned && !storage.patch.exists() {
        let mut previous = storage.patch.as_os_str().to_owned();
        previous.push(".previous");
        if !Path::new(&previous).exists() {
            return Err(format!(
                "--pinned: there is no patch file at {} to pin",
                storage.patch.display()
            ));
        }
    }
    let mut first_lines: Vec<String> = legacy_note.into_iter().collect();
    if let Some(dir) = &run.log_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            first_lines.push(format!(
                "history log: the folder {} cannot be made ({e}); no log is written",
                dir.display()
            ));
        }
    }
    match storage.mode {
        Mode::Normal => {}
        Mode::ReadOnly => first_lines.push(
            "read-only (--read-only): nothing is written beside the patch file; changes are kept in memory only".to_string(),
        ),
        Mode::Pinned => first_lines.push(
            "pinned (--pinned): the patch file decides; changes from controllers are refused, and nothing is written beside it".to_string(),
        ),
    }
    let clock = Clock::new();
    let stop = on_ctrl_c().map_err(|e| format!("cannot catch Ctrl-C: {e}"))?;
    let notify = supervise::Notify::from_env();
    let watchdog = supervise::Watchdog::start(run.watchdog_limit(), notify.clone(), clock)
        .map_err(|e| format!("cannot start the watchdog: {e}"))?;
    let mut program = Program {
        storage,
        clock,
        stop,
        watchdog,
        notify,
        first_lines,
        interfaces_from: run.interfaces_from.clone(),
    };
    let mut address = None;
    let mut carried = None;
    loop {
        let at = match address.take() {
            Some(a) => a,
            None => match wait_for_address(&run.interface, run.wait_interface, &program)? {
                Some(a) => a,
                None => return Ok(()),
            },
        };
        match session(&run, &mut program, at, carried.take())? {
            Ended::Stopped => return Ok(()),
            Ended::Readdressed(to, patch) => {
                println!(
                    "interface {}: its address changed from {at} to {to}; starting the engine again on it",
                    run.interface
                );
                program
                    .notify
                    .send(&format!("STATUS=starting again on {to}"));
                address = Some(to);
                carried = patch;
            }
        }
    }
}

/// The address to start on: the `--interface` address when the machine holds it, or the named
/// interface's address; waited for up to `wait_s` seconds, said once. None if a stop is asked
/// while waiting; an error once the wait is over.
fn wait_for_address(
    arg: &InterfaceArg,
    wait_s: u64,
    program: &Program,
) -> Result<Option<Ipv4Addr>, String> {
    let listing = || program.interfaces();
    if let Some(a) = interface::resolve(arg, &listing()) {
        return Ok(Some(a));
    }
    let what = match arg {
        InterfaceArg::Address(a) => format!("the address {a} is not on this machine"),
        InterfaceArg::Name(n) => format!("the interface {n} has no IPv4 address"),
    };
    if wait_s == 0 {
        // As before the wait: an address is tried as given (binding it then fails, and says
        // so); a name with no address has nothing to try.
        return match arg {
            InterfaceArg::Address(a) => Ok(Some(*a)),
            InterfaceArg::Name(_) => Err(format!("--interface: {what}")),
        };
    }
    println!("interface: {what} yet; waiting up to {wait_s} s for it");
    program
        .notify
        .send(&format!("STATUS=waiting for an address on {arg}"));
    let began = program.clock.now_ms();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if program.stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if let Some(a) = interface::resolve(arg, &listing()) {
            println!(
                "interface {arg}: {a} is there after {} s",
                (program.clock.now_ms() - began) / 1000
            );
            return Ok(Some(a));
        }
        if program.clock.now_ms() - began >= wait_s * 1000 {
            return Err(format!(
                "--interface: {what} after {wait_s} s of waiting (--wait-interface); ending, for a supervisor to start the program again"
            ));
        }
    }
}

/// One engine's run on `address`, until a stop is asked or the named interface's address
/// changes.
fn session(
    run: &Run,
    program: &mut Program,
    address: Ipv4Addr,
    carried: Option<Patch>,
) -> Result<Ended, String> {
    let local: Vec<Ipv4Addr> = program.interfaces().into_iter().map(|(_, a)| a).collect();
    let second_line = second_interface_line(run.second_interface, address, &local)?;
    let path = program.storage.patch.clone();
    let clock = program.clock;
    let stop = program.stop.clone();
    let legacy_note = std::mem::take(&mut program.first_lines);
    let mode = program.storage.mode;
    // The devices the patch names: the carried patch's, else the file's.
    let (stored_output, stored_input) = match &carried {
        Some(p) => (p.device.clone(), p.input_device.clone()),
        None => (stored_device(&path), stored_input_device(&path)),
    };
    let device = device_to_open(run.device.as_deref(), stored_output.as_deref());
    let (sound, device_line) = probe(device.as_deref());
    let input_device = device_to_open(run.input_device.as_deref(), stored_input.as_deref());
    let input = probe_input(input_device.as_deref());
    let mut store = Store::at(path.clone()).with_mode(mode);
    if let Some(p) = carried {
        store = store.with_patch(p);
    }
    let core = open_core(
        run,
        (device.as_deref(), input_device.as_deref()),
        (store, program.storage.log.as_deref()),
        (&sound, &input),
        clock,
    )?;
    adopt_device(&core, run.device.as_deref(), clock.now().1);
    adopt_input_device(&core, run.input_device.as_deref(), clock.now().1);
    // What is said at start waits until the AES70 address is known, so that the lines naming
    // the devices, the patch file and the address come before the history lines.
    let mut described = Vec::new();
    described.extend(legacy_note);
    described.push(second_line);
    match (&sound, &device_line) {
        (Ok(_), Some(line)) => described.push(line.clone()),
        (Err(e), _) => described.push(format!("device: not available ({e}); trying again")),
        _ => {}
    }
    match &input {
        Ok(source) => described.push(format!("input device: {}", source.description())),
        Err(e) => described.push(format!("input device: not available ({e}); trying again")),
    }
    let origin_list = OriginList::with_limit(ORIGIN_LIMIT);
    let (web, page_lines) = run.page(&origin_list)?;
    described.extend(page_lines);
    // Said in the history, so printed at start (with the history made so far) and kept.
    if web.is_some() {
        let mut c = lock(&core);
        for line in allow_page_lines(&run.allow_page) {
            c.say(clock.now().1, 0, line);
        }
    }
    // Declared before the runtime, so dropped after it, on every way out of `run`.
    let dnssd = if run.no_announce {
        described.push("DNS-SD: not announced, not browsing (--no-announce)".to_string());
        None
    } else {
        let say: dnssd::Say = {
            let core = core.clone();
            Arc::new(move |line: String| lock(&core).say(clock.now().1, 0, line))
        };
        match dnssd::Dnssd::start(say) {
            Ok(d) => Some(Arc::new(d)),
            Err(e) => {
                described.push(format!(
                    "DNS-SD: not announced, not browsing: cannot start multicast DNS: {e}"
                ));
                None
            }
        }
    };
    // The anyway.local election: stopped (its goodbye sent) after the runtime, before the
    // Dnssd, whose multicast DNS it announces its candidacy on.
    let mut claimer: Option<claim::net::Claimer> = None;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let watchdog = program.watchdog.clone();
    let sd = program.notify.clone();
    let from = program.interfaces_from.clone();
    let interfaces = move || interfaces_listed(from.as_deref());
    let ended = rt.block_on(async {
        let addr = SocketAddr::from((address, run.port));
        let mut listening = Listening {
            tcp: addr,
            web: web.map(|options| {
                let port = run.web_port().unwrap_or(DEFAULT_WEB_PORT);
                (SocketAddr::from((address, port)), options)
            }),
            web_optional: run.web_is_default(),
        };
        let slot: NotifySlot = Arc::new(Mutex::new(None));
        let host = local_name(host_name().as_deref());
        let (server, mut seen, bound) = bind_and_report(
            &core,
            clock,
            &mut listening,
            &path,
            described,
            (&slot, dnssd.as_deref()),
            host.as_deref(),
            (&mut std::io::stdout(), &mut std::io::stderr()),
        )
        .await?;
        // The pages let in: this engine's own (on the port bound), anyway.local's while it is
        // held, and the engines' as DNS-SD finds them.
        let admit = Arc::new(Mutex::new(Admit::new(
            origin_list.clone(),
            host.clone(),
            run.allow_page.clone(),
        )));
        let say_all: Arc<dyn Fn(Vec<String>) + Send + Sync> = {
            let core = core.clone();
            Arc::new(move |said: Vec<String>| {
                let mut c = lock(&core);
                for line in said {
                    c.say(clock.now().1, 0, line);
                }
            })
        };
        let said = lock_admit(&admit).set_web(bound.web);
        say_all(said);
        let metrics = match run.metrics {
            Some(port) => {
                let at = SocketAddr::from((address, port));
                let listener = metrics::bind(at)
                    .await
                    .map_err(|e| format!("cannot serve the metrics on {at}: {e}"))?;
                let at = listener.local_addr().unwrap_or(at);
                lock(&core).say(
                    clock.now().1,
                    0,
                    format!("metrics: http://{at}{} (Prometheus text format; read-only, to the local network only)", metrics::PATH),
                );
                let options = anyway_route::core::metrics::Options {
                    names: run.metrics_names,
                };
                Some(tokio::spawn(metrics::serve(listener, core.clone(), options)))
            }
            None => None,
        };
        let held = {
            let (admit, say_all) = (admit.clone(), say_all.clone());
            Box::new(move |held: bool| {
                let said = lock_admit(&admit).set_anyway_local(held);
                say_all(said);
            })
        };
        claimer = stand_for_anyway_local(&core, clock, dnssd.as_deref(), &listening, held);
        // The devices found, for the extension's Engines; the engine's pass tells controllers.
        let browsing = dnssd.as_ref().map(|d| {
            let core = core.clone();
            let (admit, say_all) = (admit.clone(), say_all.clone());
            d.browse(move |found, origins| {
                lock(&core).set_engines(found);
                let said = lock_admit(&admit).set_found(origins);
                say_all(said);
            })
        });
        let notify = {
            let slot = slot.clone();
            Box::new(move || {
                if let Some(f) = slot.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    f();
                }
            })
        };
        let serving = {
            let (core, slot) = (core.clone(), slot.clone());
            let say = {
                let core = core.clone();
                move |line: String| lock(&core).say(clock.now().1, 0, line)
            };
            let shown = listening.shown();
            let dnssd = dnssd.clone();
            tokio::spawn(keep_serving(
                server,
                move || {
                    let (core, slot, listening) = (core.clone(), slot.clone(), listening.clone());
                    let dnssd = dnssd.clone();
                    let (admit, say_all) = (admit.clone(), say_all.clone());
                    async move {
                        let (running, bound) =
                            start_server(&core, clock, &listening, &slot, dnssd.as_deref()).await?;
                        // Started again, perhaps on another port (--web 0).
                        let said = lock_admit(&admit).set_web(bound.web);
                        say_all(said);
                        Ok(running)
                    }
                },
                say,
                stop.clone(),
                shown,
                Duration::from_millis(RETRY_MS),
            ))
        };
        let first = sound.ok();
        let mut sends = SessionSends::new(address, source_opener(input.ok(), input_device));
        sends.set_domain(run.domain);
        let mut runner = Runner::new(address, opener(first, device.clone()));
        runner.set_domain(run.domain);
        runner.set_may_serve(!run.no_serve);
        runner.set_second_interface(run.second_interface);
        let engine = Engine::start(
            core.clone(),
            runner,
            Box::new(sends),
            EngineOptions {
                interface: address,
                lookup: run.lookup(),
                discovery: None,
                tick_ms: 50,
                clock,
                sends: run.send_rules(),
            },
            notify,
        )
        .map_err(|e| format!("cannot start the engine: {e}"))?;
        watchdog.arm(engine.heartbeat(), core.clone());
        sd.send(&format!("READY=1\nSTATUS=running on {address}"));
        // A named interface is followed; an address given is not.
        let mut follow = match &run.interface {
            InterfaceArg::Name(n) => Some((n.clone(), interface::Follow::new(address))),
            InterfaceArg::Address(_) => None,
        };
        let mut look_at = clock.now_ms() + interface::CHECK_MS;
        let mut moved = None;
        while !stop.load(Ordering::SeqCst) {
            seen = print_new(&core, seen);
            watchdog.beat();
            if let Some((name, f)) = follow.as_mut().filter(|_| clock.now_ms() >= look_at) {
                look_at = clock.now_ms() + interface::CHECK_MS;
                if let Some(to) = f.look(name, &interfaces()) {
                    lock(&core).say(
                        clock.now().1,
                        0,
                        format!("interface {name}: the address changed from {address} to {to}; the engine starts again on it"),
                    );
                    moved = Some(to);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        watchdog.disarm();
        if moved.is_none() {
            println!("stopping");
            sd.send("STOPPING=1");
        }
        // The engine first: it withdraws the sends and fades the sound out.
        engine.stop();
        print_new(&core, seen);
        // The announcement is withdrawn as the server's future is dropped. Both tasks are
        // awaited once aborted, so that their futures, and the clones of the multicast DNS
        // engine they hold (the Dnssd, the announcement, the browser), are dropped now.
        serving.abort();
        let _ = serving.await;
        if let Some(metrics) = metrics {
            metrics.abort();
            let _ = metrics.await;
        }
        if let Some(browsing) = browsing {
            browsing.abort();
            let _ = browsing.await;
        }
        Ok::<Option<Ipv4Addr>, String>(moved)
    })?;
    if let Some(c) = claimer.take() {
        c.stop();
    }
    // The last handle of the Dnssd: dropped, it stops multicast DNS for every handle and sends
    // the goodbyes (at most 1.5 s), here, off the runtime. On an early return (an error after
    // DNS-SD started), the same happens as `run`'s locals are dropped: the runtime, declared
    // after it, first, with every task's handle.
    drop(dnssd);
    Ok(match ended {
        None => Ended::Stopped,
        // Only a read-only engine's patch is carried: any other is in its file, or (a file
        // that could not be read) must be read again, never saved over.
        Some(to) => Ended::Readdressed(
            to,
            (mode == Mode::ReadOnly).then(|| lock(&core).patch().clone()),
        ),
    })
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Devices => devices(),
        Command::Run(r) => match run(*r) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("anyway-route: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("anyway-route").chain(args.iter().copied()))
    }

    #[test]
    fn a_patch_file_kept_under_the_old_name_is_copied_once_and_said() {
        let d = std::env::temp_dir().join(format!("anyway-route-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("old")).unwrap();
        let (new, old) = (d.join("new/patch.toml"), d.join("old/patch.toml"));
        assert_eq!(bring_legacy_patch_forward(&new, Some(&old)), None);
        std::fs::write(&old, b"version = 2\n").unwrap();
        let said = bring_legacy_patch_forward(&new, Some(&old)).expect("said");
        assert!(said.starts_with("patch file: copied from "), "{said}");
        assert_eq!(std::fs::read(&new).unwrap(), b"version = 2\n");
        assert!(old.exists(), "the old file stays");
        assert_eq!(
            bring_legacy_patch_forward(&new, Some(&old)),
            None,
            "said once"
        );
        assert_eq!(bring_legacy_patch_forward(&new, None), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn run_needs_an_interface() {
        assert!(parse(&["run"]).is_err());
        let cli = parse(&["run", "--interface", "192.0.2.10"]).unwrap();
        let Command::Run(run) = cli.command else {
            panic!("not run")
        };
        assert_eq!(
            run.interface,
            InterfaceArg::Address(Ipv4Addr::new(192, 0, 2, 10))
        );
        assert_eq!((run.wait_interface, run.watchdog), (60, 30));
        assert_eq!(run.watchdog_limit(), Some(Duration::from_secs(30)));
        assert_eq!(run.mode(), Mode::Normal);
        assert_eq!(run.second_interface, None);
        assert_eq!(run.port, 65000);
        assert_eq!(run.name, "Anyway Route engine");
        assert!(run.patch.is_none() && run.device.is_none());
        assert!(run.input_device.is_none());
        assert_eq!(run.send_rules(), SendRules::default());
        assert!(!run.no_announce, "announced unless asked not to");
        let Command::Run(quiet) = parse(&["run", "--interface", "192.0.2.10", "--no-announce"])
            .unwrap()
            .command
        else {
            panic!("not run")
        };
        assert!(quiet.no_announce);
    }

    #[test]
    fn the_interface_may_be_named() {
        let Command::Run(run) = parse(&["run", "--interface", "eth0", "--watchdog", "0"])
            .unwrap()
            .command
        else {
            panic!("not run")
        };
        assert_eq!(run.interface, InterfaceArg::Name("eth0".into()));
        assert_eq!(run.watchdog_limit(), None);
        assert!(parse(&["run", "--interface", ""]).is_err());
    }

    /// A unit's `Environment=` lines as systemd reads them (systemd.exec(5)): space-separated
    /// assignments, each quoted whole or not at all.
    fn unit_environment(unit: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for line in unit.lines() {
            let Some(rest) = line.strip_prefix("Environment=") else {
                continue;
            };
            let mut words = Vec::new();
            let mut rest = rest.trim();
            while !rest.is_empty() {
                if let Some(quoted) = rest.strip_prefix('"') {
                    let end = quoted.find('"').expect("a closing quote");
                    words.push(&quoted[..end]);
                    rest = quoted[end + 1..].trim_start();
                } else {
                    let end = rest.find(' ').unwrap_or(rest.len());
                    words.push(&rest[..end]);
                    rest = rest[end..].trim_start();
                }
            }
            // A word that is no assignment is dropped (systemd logs it as invalid).
            for w in words {
                if let Some((k, v)) = w.split_once('=') {
                    out.push((k.to_string(), v.to_string()));
                }
            }
        }
        out
    }

    /// The program's arguments a unit's `ExecStart=` gives, with its default environment (no
    /// EnvironmentFile): `$NAME` split at spaces, as systemd does.
    fn unit_argv(unit: &str) -> Vec<String> {
        let env = unit_environment(unit);
        let exec = unit
            .lines()
            .find_map(|l| l.strip_prefix("ExecStart="))
            .expect("an ExecStart line");
        let mut argv = Vec::new();
        for word in exec.split_whitespace() {
            if let Some(name) = word.strip_prefix('$') {
                let value = env
                    .iter()
                    .rev()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                argv.extend(value.split_whitespace().map(str::to_string));
            } else {
                argv.push(word.to_string());
            }
        }
        argv
    }

    #[test]
    fn each_service_unit_starts_the_program_with_the_arguments_meant() {
        for unit in [
            include_str!("../../../dist/systemd/anyway-route.service"),
            include_str!("../../../dist/systemd/user/anyway-route.service"),
        ] {
            let argv = unit_argv(unit);
            assert!(argv[0].ends_with("/anyway-route"), "{argv:?}");
            let cli = Cli::try_parse_from(argv.iter().map(String::as_str))
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let Command::Run(run) = cli.command else {
                panic!("not run: {argv:?}");
            };
            assert_eq!(run.interface, InterfaceArg::Name("eth0".into()), "{argv:?}");
        }
        // The reader is systemd's: unquoted, the value would end at the space.
        assert_eq!(
            unit_environment("Environment=A=--interface eth0\n"),
            [("A".to_string(), "--interface".to_string())]
        );
    }

    fn run_of(args: &[&str]) -> Box<Run> {
        let mut all = vec!["run", "--interface", "192.0.2.10"];
        all.extend_from_slice(args);
        match parse(&all).unwrap().command {
            Command::Run(run) => run,
            _ => panic!("not run"),
        }
    }

    #[test]
    fn the_state_and_log_folders_and_the_modes_say_where_the_files_are() {
        let default = || PathBuf::from("/default/patch.toml");
        let plain = run_of(&[]).storage(default);
        assert_eq!(plain.patch, PathBuf::from("/default/patch.toml"));
        assert_eq!(plain.log, Some(PathBuf::from("/default/patch.log")));
        assert_eq!(plain.mode, Mode::Normal);

        let state = run_of(&["--state-dir", "/state"]).storage(default);
        assert_eq!(state.patch, PathBuf::from("/state/patch.toml"));
        assert_eq!(state.log, Some(PathBuf::from("/state/patch.log")));

        let logged = run_of(&["--state-dir", "/state", "--log-dir", "/ram"]).storage(default);
        assert_eq!(logged.log, Some(PathBuf::from("/ram/patch.log")));

        // A mode that writes nothing keeps no log beside the patch file, only one asked for.
        let ro = run_of(&["--patch", "/image/patch.toml", "--read-only"]).storage(default);
        assert_eq!(
            (ro.patch.clone(), ro.log.clone(), ro.mode),
            (PathBuf::from("/image/patch.toml"), None, Mode::ReadOnly)
        );
        let pinned = run_of(&["--pinned", "--log-dir", "/ram"]).storage(default);
        assert_eq!(pinned.mode, Mode::Pinned);
        assert_eq!(pinned.log, Some(PathBuf::from("/ram/patch.log")));

        let base = ["run", "--interface", "192.0.2.10"];
        let with = |extra: &[&str]| {
            let mut all = base.to_vec();
            all.extend_from_slice(extra);
            parse(&all)
        };
        assert!(with(&["--read-only", "--pinned"]).is_err());
        assert!(with(&["--patch", "/p.toml", "--state-dir", "/s"]).is_err());
    }

    #[test]
    fn run_takes_the_three_options() {
        let cli = parse(&[
            "run",
            "--interface",
            "192.0.2.10",
            "--input-device",
            "Example Mic",
            "--send-on-wifi",
            "--send-own-clock",
        ])
        .unwrap();
        let Command::Run(run) = cli.command else {
            panic!("not run")
        };
        assert_eq!(run.input_device.as_deref(), Some("Example Mic"));
        assert_eq!(
            run.send_rules(),
            SendRules {
                allow_wifi: true,
                clock: SendClock::Own
            }
        );
        let wifi_only = parse(&["run", "--interface", "192.0.2.10", "--send-on-wifi"]).unwrap();
        let Command::Run(run) = wifi_only.command else {
            panic!("not run")
        };
        assert_eq!(
            run.send_rules(),
            SendRules {
                allow_wifi: true,
                clock: SendClock::Ptp { domain: 0 }
            }
        );
    }

    #[test]
    fn a_second_interface_is_checked_and_said() {
        let first = Ipv4Addr::new(192, 0, 2, 10);
        let second = Ipv4Addr::new(198, 51, 100, 10);
        let local = [first, second];
        assert_eq!(
            second_interface_line(None, first, &local).unwrap(),
            "second paths: on 192.0.2.10 (no --second-interface)"
        );
        assert_eq!(
            second_interface_line(Some(second), first, &local).unwrap(),
            "second paths: on 198.51.100.10"
        );
        assert!(second_interface_line(Some(second), first, &[first])
            .unwrap()
            .contains("not an address of this machine now"));
        for refused in [Ipv4Addr::UNSPECIFIED, first, Ipv4Addr::new(239, 1, 2, 3)] {
            assert!(
                second_interface_line(Some(refused), first, &local).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_second_interface_is_taken_for_second_paths() {
        let cli = parse(&[
            "run",
            "--interface",
            "192.0.2.10",
            "--second-interface",
            "198.51.100.10",
        ])
        .unwrap();
        let Command::Run(run) = cli.command else {
            panic!("not run")
        };
        assert_eq!(run.second_interface, Some(Ipv4Addr::new(198, 51, 100, 10)));
        assert!(parse(&[
            "run",
            "--interface",
            "192.0.2.10",
            "--second-interface",
            "x"
        ])
        .is_err());
    }

    #[test]
    fn the_ptp_domain_and_no_serve_are_taken_as_paradiso_takes_them() {
        let default = parse(&["run", "--interface", "192.0.2.10"]).unwrap();
        let Command::Run(run) = default.command else {
            panic!("not run")
        };
        assert_eq!((run.domain, run.no_serve), (0, false));
        for flag in ["--domain", "--ptp-domain"] {
            let cli =
                parse(&["run", "--interface", "192.0.2.10", flag, "7", "--no-serve"]).unwrap();
            let Command::Run(run) = cli.command else {
                panic!("not run")
            };
            assert_eq!((run.domain, run.no_serve), (7, true));
            assert_eq!(
                run.send_rules(),
                SendRules {
                    allow_wifi: false,
                    clock: SendClock::Ptp { domain: 7 }
                }
            );
        }
        // A domain is 0 to 255, as Paradiso's own --domain.
        assert!(parse(&["run", "--interface", "192.0.2.10", "--domain", "256"]).is_err());
        assert!(parse(&["run", "--interface", "192.0.2.10", "--domain", "255"]).is_ok());
    }

    #[test]
    fn the_send_name_is_the_computers_and_a_host_name_up_to_its_first_dot() {
        let host = NameKind::Host;
        let computer = NameKind::Computer;
        assert_eq!(
            computer_name(Some("example-host.example.com\n"), host),
            "example-host"
        );
        // A name a person gave a Mac keeps its dots.
        assert_eq!(computer_name(Some("Studio 2.0\n"), computer), "Studio 2.0");
        assert_eq!(
            computer_name(Some("Example Studio Mac\n"), computer),
            "Example Studio Mac"
        );
        assert_eq!(computer_name(Some("  \n"), computer), "Anyway Route");
        assert_eq!(computer_name(Some(".example.com"), host), "Anyway Route");
        assert_eq!(computer_name(None, host), "Anyway Route");
        assert!(!send_name().is_empty());
        assert_eq!(input_names(2), ["In 1", "In 2"]);
    }

    #[test]
    fn an_input_device_given_that_differs_from_the_patch_is_saved_with_a_line() {
        let d = dir("input-device");
        let path = d.0.join("patch.toml");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(path.clone()),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        assert_eq!(stored_input_device(&path), None);
        adopt_input_device(&core, None, 2_000);
        assert_eq!(
            stored_input_device(&path),
            None,
            "nothing given, nothing saved"
        );
        adopt_input_device(&core, Some("Example Mic"), 2_000);
        assert_eq!(stored_input_device(&path).as_deref(), Some("Example Mic"));
        let newest = lock(&core).history().newest(1);
        assert!(newest[0].line.contains("Example Mic"), "{newest:?}");
    }

    #[test]
    fn the_lines_naming_device_patch_and_address_come_before_the_history() {
        let d = dir("start-order");
        let path = d.0.join("patch.toml");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(path.clone()),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        adopt_input_device(&core, Some("Example Mic"), 2_000);
        let history_len = lock(&core).history().since(0).len();
        assert!(history_len > 0, "the test needs history made before start");
        let addr: SocketAddr = "127.0.0.1:65000".parse().unwrap();
        let mut described = vec!["device: \"Example\" at 48000 Hz".to_string()];
        described.extend(describe_lines(
            &core,
            &path,
            Bound {
                tcp: addr,
                web: None,
            },
            None,
        ));
        let report = start_report(&core, described);
        assert!(report.stderr.is_empty(), "{:?}", report.stderr);
        let at = |needle: &str| {
            report
                .stdout
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no line with {needle:?}: {:?}", report.stdout))
        };
        let (device, file, aes70) = (at("device:"), at("patch file:"), at("AES70: 127.0.0.1"));
        assert_eq!(
            report.stdout[aes70 + 1],
            format!("source (AGPL-3.0-or-later): {SOURCE}")
        );
        let first_history = at("Example Mic");
        assert!(
            device < file && file < aes70 && aes70 < first_history,
            "{:?}",
            report.stdout
        );
        assert_eq!(report.stdout.len() - first_history, history_len);
        assert_eq!(report.seen, lock(&core).history().newest(1)[0].seq);
    }

    #[test]
    fn an_unreadable_patch_is_said_on_stderr_not_among_the_start_lines() {
        let d = dir("start-unreadable");
        let path = d.0.join("patch.toml");
        std::fs::write(&path, b"not a patch \xff\xfe").unwrap();
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(path),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        let report = start_report(&core, vec!["AES70: x".to_string()]);
        assert!(
            report.stderr.iter().any(|l| l.contains(UNREADABLE)),
            "{:?}",
            report.stderr
        );
        assert!(report.stdout.iter().all(|l| !l.contains(UNREADABLE)));
        assert_eq!(report.stdout[0], "AES70: x");
    }

    #[test]
    fn a_bind_that_fails_still_says_the_unreadable_patch_and_the_history_first() {
        let d = dir("bind-fails");
        let path = d.0.join("patch.toml");
        std::fs::write(&path, b"not a patch \xff\xfe").unwrap();
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(path.clone()),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        lock(&core).say(2_000, 0, "an example history line".to_string());
        // A port that is taken, on loopback.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();
        let slot: NotifySlot = Arc::new(Mutex::new(None));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let failed = rt.block_on(async {
            bind_and_report(
                &core,
                Clock::new(),
                &mut Listening {
                    tcp: addr,
                    web: None,
                    web_optional: false,
                },
                &path,
                vec!["device: \"Example\"".to_string()],
                (&slot, None),
                None,
                (&mut out, &mut err),
            )
            .await
            .err()
        });
        let failed = failed.expect("the bind fails");
        assert!(failed.contains("cannot listen on"), "{failed}");
        let (out, err) = (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        );
        assert!(err.contains(UNREADABLE), "{err}");
        assert!(out.starts_with("device: \"Example\"\n"), "{out}");
        assert!(!out.contains("AES70:"), "no address to say: {out}");
        assert!(
            out.contains("an example history line"),
            "the history is said: {out}"
        );
    }

    /// The head of the answer to a WebSocket upgrade of `/` at `addr`, sent with `origin`.
    async fn upgrade(addr: SocketAddr, origin: &str) -> String {
        upgrade_as(addr, &addr.to_string(), origin).await
    }

    /// A WebSocket upgrade to `addr` naming `host` in its Host, from a page of `origin`: the
    /// answer's head.
    async fn upgrade_as(addr: SocketAddr, host: &str, origin: &str) -> String {
        let head = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Origin: {origin}\r\n\r\n"
        );
        request(addr, &head).await
    }

    /// Sends `head` to `addr`; the answer's head.
    async fn request(addr: SocketAddr, head: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(head.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while !answer.ends_with(b"\r\n\r\n") {
            if s.read(&mut byte).await.unwrap() == 0 {
                break;
            }
            answer.push(byte[0]);
        }
        String::from_utf8_lossy(&answer).into_owned()
    }

    #[test]
    fn the_metrics_are_served_read_only_on_their_own_port() {
        let d = dir("metrics");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(d.0.join("patch.toml")),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = metrics::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(metrics::serve(listener, core.clone(), Default::default()));
            let get = |extra: &str| format!("GET /metrics HTTP/1.1\r\nHost: {addr}\r\n{extra}\r\n");
            let answer = request_all(addr, &get("")).await;
            assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
            assert!(
                answer.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n"),
                "{answer}"
            );
            assert!(
                answer.contains("\r\n\r\n# HELP anyway_route_info "),
                "{answer}"
            );
            assert!(answer.contains("anyway_route_clock_role{role=\"none\"} 1\n"));
            let page = request_all(addr, &get("Origin: http://127.0.0.1:8080\r\n")).await;
            assert!(page.starts_with("HTTP/1.1 403 "), "{page}");
            let rebound = request_all(
                addr,
                "GET /metrics HTTP/1.1\r\nHost: metrics.example\r\n\r\n",
            )
            .await;
            assert!(rebound.starts_with("HTTP/1.1 403 "), "{rebound}");
            let other = request_all(addr, &format!("GET / HTTP/1.1\r\nHost: {addr}\r\n\r\n")).await;
            assert!(other.starts_with("HTTP/1.1 404 "), "{other}");
            let post = request_all(
                addr,
                &format!("POST /metrics HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
            )
            .await;
            assert!(post.starts_with("HTTP/1.1 405 "), "{post}");
            assert!(post.contains("Allow: GET, HEAD\r\n"), "{post}");
            let head = request_all(
                addr,
                &format!("HEAD /metrics HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
            )
            .await;
            assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
            assert!(head.ends_with("\r\n\r\n"), "no body: {head}");
            task.abort();
        });
    }

    /// Sends `head` to `addr`; the whole answer, to the close.
    async fn request_all(addr: SocketAddr, head: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(head.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        s.read_to_end(&mut answer).await.unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    }

    #[test]
    fn metrics_names_needs_metrics() {
        let base = ["run", "--interface", "127.0.0.1"];
        assert!(parse(&[&base[..], &["--metrics-names"]].concat()).is_err());
        let Command::Run(r) =
            parse(&[&base[..], &["--metrics", "9100", "--metrics-names"]].concat())
                .unwrap()
                .command
        else {
            panic!("not run");
        };
        assert_eq!((r.metrics, r.metrics_names), (Some(9100), true));
        let Command::Run(r) = parse(&base).unwrap().command else {
            panic!("not run");
        };
        assert_eq!(r.metrics, None, "off unless asked for");
    }

    #[test]
    fn the_page_is_served_and_its_websocket_opened_under_anyway_local() {
        let list = OriginList::with_limit(ORIGIN_LIMIT);
        let d = dir("anyway-local");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(d.0.join("patch.toml")),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        let loopback = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        let listening = Listening {
            tcp: loopback,
            web: Some((loopback, Run::web_options(&page::EMBEDDED, &list))),
            web_optional: false,
        };
        let slot: NotifySlot = Arc::new(Mutex::new(None));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (running, bound) = start_server(&core, Clock::new(), &listening, &slot, None)
                .await
                .expect("binds on loopback");
            let web = bound.web.expect("a web listener");
            // Held (by this engine, or a holder found): the page under the name is let in.
            set_origins(
                &list,
                &known_origins(web, None, true),
                &dnssd::Origins::default(),
            );
            let serving = tokio::spawn(running);
            let patience = Duration::from_secs(20);
            let named = format!("{}:{}", claim::NAME, claim::PORT);
            // The page itself, asked for by the name.
            let get = format!("GET / HTTP/1.1\r\nHost: {named}\r\nConnection: close\r\n\r\n");
            let head = tokio::time::timeout(patience, request(web, &get))
                .await
                .unwrap();
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
            // Its WebSocket, from the page under the name (the same host), and another engine's,
            // reached by address from that page.
            let origin = format!("http://{named}");
            for host in [named.clone(), web.to_string()] {
                let head = tokio::time::timeout(patience, upgrade_as(web, &host, &origin))
                    .await
                    .unwrap();
                assert!(head.starts_with("HTTP/1.1 101"), "{host}: {head}");
            }
            // A name off the local network is still refused.
            let get =
                "GET / HTTP/1.1\r\nHost: anyway.example.com:8080\r\nConnection: close\r\n\r\n";
            let head = tokio::time::timeout(patience, request(web, get))
                .await
                .unwrap();
            assert!(head.starts_with("HTTP/1.1 4"), "{head}");
            serving.abort();
        });
    }

    #[test]
    fn the_web_listener_lets_in_the_pages_of_engines_found_and_no_other() {
        let d = dir("origins");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(d.0.join("patch.toml")),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        let loopback = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        let list = OriginList::with_limit(ORIGIN_LIMIT);
        let listening = Listening {
            tcp: loopback,
            web: Some((loopback, Run::web_options(&page::EMBEDDED, &list))),
            web_optional: false,
        };
        let slot: NotifySlot = Arc::new(Mutex::new(None));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (running, bound) = start_server(&core, Clock::new(), &listening, &slot, None)
                .await
                .expect("binds on loopback");
            let web = bound.web.expect("a web listener");
            assert_eq!(lock(&core).web_url(), format!("http://{web}/"));
            let serving = tokio::spawn(running);
            let patience = Duration::from_secs(20);
            let answer = |origin: String| async move {
                tokio::time::timeout(patience, upgrade(web, &origin))
                    .await
                    .expect("in time")
            };
            // Another engine found by DNS-SD serves a page at 127.0.0.2:8080.
            let found = dnssd::Origins {
                list: vec!["http://127.0.0.2:8080".into()],
                ..Default::default()
            };
            let said = set_origins(&list, &known_origins(web, None, false), &found);
            assert!(said.is_empty(), "{said:?}");
            // This engine's own page, and the engine's found: let in.
            for origin in [format!("http://{web}"), "http://127.0.0.2:8080".into()] {
                let head = answer(origin.clone()).await;
                assert!(head.starts_with("HTTP/1.1 101"), "{origin}: {head}");
            }
            // A page of the local network that no engine announced (a router's), one from the
            // internet, one not over http: refused.
            for origin in [
                "http://192.168.1.1",
                "http://localhost:8080",
                "http://example.com",
                "https://localhost:8080",
                "null",
            ] {
                let head = answer(origin.into()).await;
                assert!(head.starts_with("HTTP/1.1 403"), "{origin}: {head}");
            }
            // The engine leaves: its page is refused from then on.
            set_origins(
                &list,
                &known_origins(web, None, false),
                &dnssd::Origins::default(),
            );
            let head = answer("http://127.0.0.2:8080".into()).await;
            assert!(head.starts_with("HTTP/1.1 403"), "{head}");
            serving.abort();
        });
    }

    #[test]
    fn the_known_origins_come_first_and_a_full_list_or_a_bad_entry_is_said() {
        let web: SocketAddr = "192.0.2.10:8080".parse().unwrap();
        assert_eq!(
            known_origins(web, Some("studio"), true),
            [
                "http://anyway.local:8080",
                "http://192.0.2.10:8080",
                "http://studio.local:8080"
            ]
        );
        assert_eq!(
            known_origins(web, Some("studio"), false),
            ["http://192.0.2.10:8080", "http://studio.local:8080"]
        );
        let list = OriginList::with_limit(4);
        let found = dnssd::Origins {
            list: vec![
                "http://192.0.2.20:8080".into(),
                "http://192.0.2.21:8080".into(),
                "http://bad name.local:8080".into(),
            ],
            skipped: vec!["ストゥディオ.local (of \"Wide\")".into()],
            refused: vec!["http://attacker.example:8080 (of \"Public\")".into()],
        };
        let said = set_origins(&list, &known_origins(web, Some("studio"), true), &found);
        assert!(
            list.contains("http://anyway.local:8080") && list.contains("http://192.0.2.20:8080")
        );
        assert_eq!(list.len(), 4);
        assert_eq!(
            said,
            [
                "web: the list of engine pages let in is full (4); left out: http://192.0.2.21:8080".to_string(),
                "web: not an origin of a page, left out: \"http://bad name.local:8080\"".to_string(),
                "web: a name that is not ASCII is left out (no IDNA conversion): ストゥディオ.local (of \"Wide\")".to_string(),
                "web: not on the local network, left out: http://attacker.example:8080 (of \"Public\")".to_string(),
            ]
        );
    }

    #[test]
    fn the_pages_let_in_follow_the_port_bound_and_anyway_local_only_while_it_is_held() {
        let list = OriginList::with_limit(ORIGIN_LIMIT);
        let mut admit = Admit::new(list.clone(), Some("studio".into()), Vec::new());
        // --web 0: the port the system gave, not 0.
        admit.set_web(Some("127.0.0.1:41234".parse().unwrap()));
        assert!(list.contains("http://127.0.0.1:41234"));
        assert!(list.contains("http://studio.local:41234"));
        assert!(!list.contains("http://127.0.0.1:0"));
        // Not held by this engine, no holder found: not let in.
        assert!(!list.contains("http://anyway.local:8080"));
        admit.set_anyway_local(true);
        assert!(list.contains("http://anyway.local:8080"));
        admit.set_anyway_local(false);
        assert!(!list.contains("http://anyway.local:8080"));
        // Started again on another port: the new one, not the old.
        admit.set_web(Some("127.0.0.1:41235".parse().unwrap()));
        assert!(list.contains("http://127.0.0.1:41235"));
        assert!(!list.contains("http://127.0.0.1:41234"));
    }

    #[test]
    fn a_page_found_off_the_local_network_is_said_once() {
        let list = OriginList::with_limit(ORIGIN_LIMIT);
        let mut admit = Admit::new(list.clone(), None, Vec::new());
        admit.set_web(Some("127.0.0.1:8080".parse().unwrap()));
        let public = dnssd::Origins {
            list: vec!["http://127.0.0.2:8080".into()],
            refused: vec!["http://attacker.example:8080 (of \"Public\")".into()],
            ..Default::default()
        };
        let line =
            "web: not on the local network, left out: http://attacker.example:8080 (of \"Public\")";
        assert_eq!(admit.set_found(public.clone()), [line]);
        assert!(!list.contains("http://attacker.example:8080"));
        // Found again, and other changes: not said again.
        assert!(admit.set_found(public.clone()).is_empty());
        assert!(admit.set_anyway_local(true).is_empty());
        let more = dnssd::Origins {
            list: vec!["http://127.0.0.3:8080".into()],
            ..public
        };
        assert!(admit.set_found(more).is_empty());
    }

    #[test]
    fn the_page_is_on_by_default_on_port_8080_and_web_and_no_web_change_it() {
        let base = ["run", "--interface", "192.0.2.10"];
        let with = |extra: &[&str]| parse(&[&base[..], extra].concat());
        let Command::Run(plain) = with(&[]).unwrap().command else {
            panic!("not run")
        };
        assert_eq!(plain.web_port(), Some(DEFAULT_WEB_PORT));
        assert_eq!(DEFAULT_WEB_PORT, 8080);
        assert!(plain.web_is_default());
        let (options, lines) = plain.page(&OriginList::new()).unwrap();
        let options = options.expect("a web listener");
        assert_eq!(
            options.files.len(),
            page::EMBEDDED.len(),
            "the page built in"
        );
        assert_eq!(options.origin_policy, OriginPolicy::Listed);
        assert_eq!(lines, ["page: the routing page built into this program"]);

        let Command::Run(web) = with(&["--web", "9000"]).unwrap().command else {
            panic!("not run")
        };
        assert_eq!((web.web_port(), web.web_is_default()), (Some(9000), false));

        let Command::Run(off) = with(&["--no-web"]).unwrap().command else {
            panic!("not run")
        };
        assert_eq!(off.web_port(), None);
        let (options, lines) = off.page(&OriginList::new()).unwrap();
        assert!(options.is_none(), "no web listener");
        assert_eq!(lines, ["web: off (--no-web): no routing page"]);
        assert!(with(&["--no-web", "--web", "9000"]).is_err());
        assert!(with(&["--no-web", "--page", "somewhere"]).is_err());

        let Command::Run(missing) = with(&["--page", "/no/such/page/dir"]).unwrap().command else {
            panic!("not run")
        };
        let e = missing.page(&OriginList::new()).expect_err("refused");
        assert!(e.starts_with("--page: cannot read "), "{e}");
    }

    #[test]
    fn allow_page_takes_well_formed_origins_and_may_be_repeated() {
        let base = ["run", "--interface", "127.0.0.1"];
        let with = |extra: &[&str]| parse(&[&base[..], extra].concat());
        let Command::Run(two) = with(&[
            "--allow-page",
            "http://127.0.0.1:41000",
            "--allow-page",
            "http://studio.local:8080",
        ])
        .unwrap()
        .command
        else {
            panic!("not run")
        };
        assert_eq!(
            two.allow_page,
            ["http://127.0.0.1:41000", "http://studio.local:8080"]
        );
        for bad in [
            "not an origin",
            "http://127.0.0.1:41000/page",
            "ftp://127.0.0.1",
        ] {
            assert!(with(&["--allow-page", bad]).is_err(), "{bad}");
        }
        assert!(with(&["--no-web", "--allow-page", "http://127.0.0.1:41000"]).is_err());
    }

    #[test]
    fn each_page_allowed_is_said_and_one_off_the_local_network_with_a_warning() {
        let allowed = [
            "http://127.0.0.1:41000".to_string(),
            "http://[::1]:41000".to_string(),
            "http://Studio.local:8080".to_string(),
            "http://169.254.2.20:8080".to_string(),
            "http://attacker.example:8080".to_string(),
            "http://203.0.113.9".to_string(),
        ];
        let lines = allow_page_lines(&allowed);
        assert_eq!(lines.len(), allowed.len());
        for (line, origin) in lines.iter().zip(&allowed) {
            assert!(
                line.starts_with(&format!(
                    "web: also letting in pages from {origin} (--allow-page)"
                )),
                "{line}"
            );
        }
        for line in &lines[..4] {
            assert!(!line.contains("warning"), "{line}");
        }
        for line in &lines[4..] {
            assert!(
                line.ends_with(
                    "; warning: its host is not on the local network, so a page served there \
                     (from the internet, say) can control this engine"
                ),
                "{line}"
            );
        }
    }

    #[test]
    fn the_pages_allowed_on_the_command_line_stay_listed_whatever_dns_sd_finds() {
        let list = OriginList::with_limit(ORIGIN_LIMIT);
        let allowed = vec!["http://127.0.0.1:41000".to_string()];
        let mut admit = Admit::new(list.clone(), None, allowed);
        admit.set_web(Some("127.0.0.1:41001".parse().unwrap()));
        assert!(list.contains("http://127.0.0.1:41000"));
        admit.set_found(dnssd::Origins {
            list: vec!["http://127.0.0.3:8080".into()],
            ..Default::default()
        });
        admit.set_anyway_local(true);
        admit.set_found(dnssd::Origins::default());
        admit.set_web(Some("127.0.0.1:41002".parse().unwrap()));
        assert!(list.contains("http://127.0.0.1:41000"));
        assert!(!list.contains("http://127.0.0.3:8080"));
    }

    #[test]
    fn the_web_url_is_the_page_address_as_bound() {
        assert_eq!(page_url(None), "");
        assert_eq!(
            page_url(Some("192.0.2.10:8080".parse().unwrap())),
            "http://192.0.2.10:8080/"
        );
        assert_eq!(
            page_url(Some("0.0.0.0:8080".parse().unwrap())),
            "",
            "bound to every interface: no one address to give"
        );
    }

    #[test]
    fn the_web_line_says_the_page_and_its_websocket() {
        let d = dir("web-line");
        let path = d.0.join("patch.toml");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(path.clone()),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        let bound = Bound {
            tcp: "192.0.2.10:65000".parse().unwrap(),
            web: Some("192.0.2.10:8080".parse().unwrap()),
        };
        let lines = describe_lines(&core, &path, bound, Some("studio"));
        assert_eq!(lines[1], "AES70: 192.0.2.10:65000");
        assert_eq!(
            lines[3],
            "web: http://studio.local:8080/ (the routing page, by this computer's name)"
        );
        assert_eq!(
            lines[4],
            "web: http://192.0.2.10:8080/ (the routing page by address; AES70 over WebSocket at ws://192.0.2.10:8080/)"
        );
        // No name known: the address only. Bound to every interface: the name only.
        let lines = describe_lines(&core, &path, bound, None);
        assert!(
            lines[3].starts_with("web: http://192.0.2.10:8080/ "),
            "{lines:?}"
        );
        let every = Bound {
            web: Some("0.0.0.0:8080".parse().unwrap()),
            ..bound
        };
        let lines = describe_lines(&core, &path, every, Some("studio"));
        assert_eq!(
            lines[3],
            "web: http://studio.local:8080/ (the routing page, by this computer's name)"
        );
        assert_eq!(
            lines[4],
            "web: on port 8080 of every interface (AES70 over WebSocket there too)"
        );
    }

    /// On Windows, the name is the DNS host name, as `hostname` prints it (not the NetBIOS
    /// `COMPUTERNAME`).
    #[cfg(windows)]
    #[test]
    fn the_windows_name_is_the_dns_host_name() {
        let printed = std::process::Command::new("hostname").output().unwrap();
        let printed = String::from_utf8(printed.stdout).unwrap();
        assert_eq!(host_name().as_deref(), Some(printed.trim()));
    }

    #[test]
    fn the_name_for_the_link_is_the_hosts_first_label_if_multicast_dns_can_carry_it() {
        assert_eq!(local_name(Some("studio\n")), Some("studio".into()));
        assert_eq!(
            local_name(Some("Studio-2.example.org")),
            Some("studio-2".into())
        );
        assert_eq!(local_name(Some("studio.local")), Some("studio".into()));
        for none in [
            None,
            Some(""),
            Some("  "),
            Some("my studio"),
            Some("-x"),
            Some("x_y"),
        ] {
            assert_eq!(local_name(none), None, "{none:?}");
        }
        assert_eq!(
            local_name(Some(&"a".repeat(64))),
            None,
            "longer than a label"
        );
    }

    #[test]
    fn a_taken_default_web_port_is_said_and_the_engine_goes_on_without_the_page() {
        let d = dir("web-taken");
        let path = d.0.join("patch.toml");
        let core: Shared = Arc::new(Mutex::new(Core::open(
            Store::at(path.clone()),
            None,
            "Anyway Route test",
            None,
            vec!["Out 1".into()],
            true,
            0,
            1_000,
        )));
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let web = taken.local_addr().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut listening = Listening {
                tcp: "127.0.0.1:0".parse().unwrap(),
                web: Some((web, Run::web_options(&page::EMBEDDED, &OriginList::new()))),
                web_optional: true,
            };
            let slot: NotifySlot = Arc::new(Mutex::new(None));
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let started = bind_and_report(
                &core,
                Clock::new(),
                &mut listening,
                &path,
                Vec::new(),
                (&slot, None),
                None,
                (&mut out, &mut err),
            )
            .await;
            assert!(started.is_ok(), "goes on: {:?}", started.err());
            let out = String::from_utf8(out).unwrap();
            let want = format!(
                "web: port {} of 127.0.0.1 is taken, so the routing page is not served (--web <port> to choose another, --no-web to say none)",
                web.port()
            );
            assert!(out.contains(&want), "{out}");
            assert!(!out.contains("web: http://"), "{out}");
            assert!(listening.web.is_none(), "restarts go on without it");
            assert_eq!(lock(&core).web_url(), "");
        });
    }

    #[test]
    fn dns_server_needs_a_domain() {
        let base = ["run", "--interface", "192.0.2.10"];
        let with = |extra: &[&str]| parse(&[&base[..], extra].concat());
        assert!(with(&["--dns-server", "192.0.2.1:53"]).is_err());
        assert!(with(&["--dns-domain", "example.test"]).is_err());
        let cli = with(&[
            "--dns-server",
            "192.0.2.1:53",
            "--dns-domain",
            "example.test",
        ])
        .unwrap();
        let Command::Run(run) = cli.command else {
            panic!("not run")
        };
        assert!(matches!(run.lookup(), Lookup::Dns { .. }));
    }

    #[test]
    fn a_control_character_in_a_history_line_is_not_printed() {
        let mut history = anyway_route::core::history::History::new(None);
        let e = history
            .add(0, 1, "renamed to x\n00:00:00 [engine] forged\x1b[2J")
            .unwrap()
            .clone();
        let printed = format_line(e.unix_ms, e.subscription, &e.line);
        assert!(!printed.chars().any(char::is_control), "{printed:?}");
    }

    #[test]
    fn the_device_is_the_one_given_else_the_one_the_patch_names() {
        assert_eq!(device_to_open(None, None), None);
        assert_eq!(
            device_to_open(None, Some("Stored")).as_deref(),
            Some("Stored")
        );
        assert_eq!(
            device_to_open(Some("Given"), Some("Stored")).as_deref(),
            Some("Given")
        );
        assert_eq!(
            device_to_open(Some("Given"), None).as_deref(),
            Some("Given")
        );
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn dir(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("anyway-route-cli-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    #[test]
    fn a_device_given_that_differs_from_the_patch_is_saved_with_a_line() {
        let d = dir("device");
        let path = d.0.join("patch.toml");
        let open = |device: Option<&str>| -> Shared {
            Arc::new(Mutex::new(Core::open(
                Store::at(path.clone()),
                None,
                "Anyway Route test",
                device,
                vec!["Out 1".into()],
                true,
                0,
                1_000,
            )))
        };
        let core = open(Some("Stored"));
        drop(core);
        assert_eq!(stored_device(&path).as_deref(), Some("Stored"));
        let core = open(None);
        adopt_device(&core, None, 2_000);
        assert_eq!(
            lock(&core).patch().device.as_deref(),
            Some("Stored"),
            "kept"
        );
        adopt_device(&core, Some("Given"), 2_000);
        assert_eq!(stored_device(&path).as_deref(), Some("Given"));
        let newest = lock(&core).history().newest(1);
        assert!(newest[0].line.contains("Given"), "{newest:?}");
    }

    #[test]
    fn the_log_is_beside_the_patch() {
        assert_eq!(
            log_path(std::path::Path::new("/x/studio.toml")),
            PathBuf::from("/x/studio.log")
        );
    }

    #[tokio::test]
    async fn a_server_that_stops_is_said_and_served_again_until_it_listens() {
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let failed: Running = Box::pin(async { Err(std::io::Error::other("the listener failed")) });
        let start = {
            let tries = tries.clone();
            move || {
                let n = tries.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(std::io::Error::other("address in use"))
                    } else {
                        Ok(Box::pin(std::future::pending()) as Running)
                    }
                }
            }
        };
        let say = {
            let said = said.clone();
            move |line: String| said.lock().unwrap().push(line)
        };
        let addr = SocketAddr::from(([192, 0, 2, 10], 65000)).to_string();
        let serving = tokio::spawn(keep_serving(
            failed,
            start,
            say,
            stop.clone(),
            addr.clone(),
            Duration::from_millis(10),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let lines = said.lock().unwrap().clone();
        assert_eq!(tries.load(Ordering::SeqCst), 3, "{lines:?}");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].contains("AES70 server stopped") && lines[0].contains("the listener failed")
        );
        assert!(lines[1].contains("address in use"));
        assert!(lines[2].contains("back") && lines[2].contains("192.0.2.10:65000"));
        assert!(!serving.is_finished(), "serving on");
        serving.abort();

        // Asked to stop, it ends at once and says nothing more.
        let said = Arc::new(Mutex::new(Vec::<String>::new()));
        stop.store(true, Ordering::SeqCst);
        let ended: Running = Box::pin(async { Ok(()) });
        let say = {
            let said = said.clone();
            move |line: String| said.lock().unwrap().push(line)
        };
        keep_serving(
            ended,
            || async { Ok(Box::pin(std::future::pending()) as Running) },
            say,
            stop,
            addr,
            Duration::from_millis(10),
        )
        .await;
        assert!(said.lock().unwrap().is_empty());
    }

    #[test]
    fn devices_takes_nothing() {
        assert!(matches!(
            parse(&["devices"]).unwrap().command,
            Command::Devices
        ));
    }

    #[test]
    fn a_history_line_is_time_id_and_text() {
        // 2026-12-13 05:16:03.386 UTC
        let ms = 1_797_138_963_386;
        assert_eq!(format_line(ms, 1, "receiving"), "05:16:03 [1] receiving");
        assert_eq!(format_line(ms, 0, "started"), "05:16:03 [engine] started");
        assert_eq!(format_line(0, 12, "x"), "00:00:00 [12] x");
    }
}
