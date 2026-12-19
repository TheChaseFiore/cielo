// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Being supervised: the watchdog, and systemd's notify protocol.
//!
//! **The watchdog** is a thread of its own. While the engine runs it looks once a second at two
//! heartbeats: the engine pass's (written by the engine thread each round, see
//! `anyway_route::engine::Heartbeat`) and the main loop's (the thread that also runs the AES70
//! server and the page). When either has not gone round for the limit (`--watchdog`, 30 s by
//! default), or the engine thread has ended, it says why on stderr and in the history (when the
//! core can be had without waiting) and ends the program with [`EXIT_HUNG`], so that a supervisor
//! starts it again with the patch restored. It is armed while an engine runs. Between two
//! engines (an address changed: the old one stopped, the new one started) the time without one
//! counts against the same limit, so a stop or a start that hangs is a hang too. Before the first
//! engine (the program starting, or waiting for its address) nothing is judged: that wait has
//! its own bound (`--wait-interface`), and systemd's `TimeoutStartSec=`.
//!
//! **systemd's notify protocol** (`sd_notify`): one datagram of `KEY=value` lines to the Unix
//! socket `$NOTIFY_SOCKET` names (a path, or with a leading `@` a Linux abstract name), written
//! here with the standard library rather than a library. `READY=1` once the engine first runs,
//! `STATUS=...` for `systemctl status`, `STOPPING=1`, and with `WatchdogSec=` in the unit
//! (`$WATCHDOG_USEC`) `WATCHDOG=1` at half that period, sent only while the watchdog finds the
//! program healthy by half that period: an engine running and both heartbeats within it, or
//! between engines for less than it. None before the first engine, none when it is hung, and
//! none once the watchdog thread itself has stopped: systemd then ends the program, within one
//! `WatchdogSec` of its being hung by half of it. With `--watchdog 0` the program never ends
//! itself, but the keep-alives keep the same rule, so systemd's watchdog still holds. With no `$NOTIFY_SOCKET` (not under systemd, or not on
//! Linux) nothing is sent.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyway_route::core::core::Shared;
use anyway_route::engine::{Clock, Heartbeat};

/// The status the program ends with when the watchdog finds it hung (EX_SOFTWARE).
pub const EXIT_HUNG: i32 = 70;

/// How often the watchdog looks.
const LOOK: Duration = Duration::from_secs(1);

/// What the watchdog sees at one look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seen {
    /// No engine has run yet.
    Starting,
    /// An engine runs: whether its thread is alive, and its heartbeat's age.
    Running { alive: bool, engine_age_ms: u64 },
    /// Between engines, for this long.
    Between { for_ms: u64 },
}

/// One look's verdict: why the program is hung by `limit_ms` (None: not, or no limit), and
/// whether systemd's keep-alive may be sent (healthy by `keep_alive_limit_ms`, half systemd's
/// period).
pub fn verdict(
    seen: Seen,
    main_age_ms: u64,
    limit_ms: Option<u64>,
    keep_alive_limit_ms: u64,
) -> (Option<String>, bool) {
    let by = |limit: u64| {
        match seen {
        Seen::Starting => Some("starting".to_string()),
        Seen::Running {
            alive,
            engine_age_ms,
        } => judge(alive, engine_age_ms, main_age_ms, limit),
        Seen::Between { for_ms } => (for_ms > limit).then(|| {
            format!(
                "no engine has run for {} s since the last one stopped (stopping it, or starting the next, hangs)",
                for_ms / 1000
            )
        }),
    }
    };
    let hung = match seen {
        Seen::Starting => None,
        _ => limit_ms.and_then(by),
    };
    (hung, by(keep_alive_limit_ms).is_none())
}

/// Why the program is hung, or None. Ages in milliseconds.
pub fn judge(
    engine_alive: bool,
    engine_age_ms: u64,
    main_age_ms: u64,
    limit_ms: u64,
) -> Option<String> {
    if !engine_alive {
        return Some("the engine thread has ended".to_string());
    }
    if engine_age_ms > limit_ms {
        return Some(format!(
            "the engine's pass has not gone round for {} s",
            engine_age_ms / 1000
        ));
    }
    if main_age_ms > limit_ms {
        return Some(format!(
            "the main loop (which also serves AES70 and the page) has not gone round for {} s",
            main_age_ms / 1000
        ));
    }
    None
}

/// Where systemd's notifications go; nothing when not under systemd.
#[derive(Clone, Default)]
pub struct Notify {
    #[cfg(unix)]
    to: Option<
        Arc<(
            std::os::unix::net::UnixDatagram,
            std::os::unix::net::SocketAddr,
        )>,
    >,
    /// Half of `$WATCHDOG_USEC`, when systemd asks for keep-alives from this process.
    keep_alive: Option<Duration>,
}

impl Notify {
    /// From `$NOTIFY_SOCKET`, `$WATCHDOG_USEC` and `$WATCHDOG_PID`.
    pub fn from_env() -> Notify {
        let var = |k: &str| std::env::var_os(k);
        let usec = var("WATCHDOG_USEC").and_then(|v| v.to_str()?.parse::<u64>().ok());
        let for_us = var("WATCHDOG_PID")
            .and_then(|v| v.to_str()?.parse::<u32>().ok())
            .is_none_or(|pid| pid == std::process::id());
        Notify::from_values(var("NOTIFY_SOCKET"), usec.filter(|_| for_us))
    }

    fn from_values(socket: Option<std::ffi::OsString>, watchdog_usec: Option<u64>) -> Notify {
        #[cfg(unix)]
        {
            let to = socket.and_then(|path| {
                let addr = socket_addr(&path)?;
                let sock = std::os::unix::net::UnixDatagram::unbound().ok()?;
                Some(Arc::new((sock, addr)))
            });
            let keep_alive = watchdog_usec
                .filter(|u| *u > 0 && to.is_some())
                .map(|u| Duration::from_micros(u / 2));
            Notify { to, keep_alive }
        }
        #[cfg(not(unix))]
        {
            let _ = (socket, watchdog_usec);
            Notify::default()
        }
    }

    /// Sends one notification (`READY=1`, `STATUS=...`); nothing when not under systemd. A send
    /// that fails is not said: the supervisor is the one to notice.
    pub fn send(&self, state: &str) {
        #[cfg(unix)]
        {
            if let Some(to) = &self.to {
                let _ = to.0.send_to_addr(state.as_bytes(), &to.1);
            }
        }
        #[cfg(not(unix))]
        let _ = state;
    }

    /// The keep-alive period systemd asks for (half its `WatchdogSec=`).
    pub fn keep_alive(&self) -> Option<Duration> {
        self.keep_alive
    }
}

/// `$NOTIFY_SOCKET`'s address: a path, or `@name` for a Linux abstract socket.
#[cfg(unix)]
fn socket_addr(path: &std::ffi::OsStr) -> Option<std::os::unix::net::SocketAddr> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_bytes();
    if let Some(name) = bytes.strip_prefix(b"@") {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            return std::os::unix::net::SocketAddr::from_abstract_name(name).ok();
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return None;
        }
    }
    std::os::unix::net::SocketAddr::from_pathname(std::path::Path::new(path)).ok()
}

/// The engine the watchdog looks at.
struct Armed {
    heartbeat: Heartbeat,
    core: Shared,
}

/// Where the program is, for the watchdog.
enum State {
    Starting,
    Armed(Armed),
    /// Since this time on the clock; with the last engine's core, where a hang is said.
    Between(u64, Shared),
}

struct Watched {
    state: Mutex<State>,
    /// The main loop's last round, on `clock`.
    main_beat: AtomicU64,
    clock: Clock,
}

/// The watchdog (see the module): armed while an engine runs.
#[derive(Clone)]
pub struct Watchdog {
    watched: Arc<Watched>,
}

impl Watchdog {
    /// Starts the thread, when there is something to do: a limit to hold (`limit`, None for
    /// `--watchdog 0`), or systemd's keep-alives to send.
    pub fn start(
        limit: Option<Duration>,
        notify: Notify,
        clock: Clock,
    ) -> std::io::Result<Watchdog> {
        let watched = Arc::new(Watched {
            state: Mutex::new(State::Starting),
            main_beat: AtomicU64::new(clock.now_ms()),
            clock,
        });
        if limit.is_some() || notify.keep_alive().is_some() {
            let w = watched.clone();
            std::thread::Builder::new()
                .name("route-watchdog".into())
                .spawn(move || watch(&w, limit, &notify))?;
        }
        Ok(Watchdog { watched })
    }

    /// Looks at `heartbeat` from now on; `core` is where a hang is said.
    pub fn arm(&self, heartbeat: Heartbeat, core: Shared) {
        self.beat();
        *self.lock() = State::Armed(Armed { heartbeat, core });
    }

    /// Stops looking at the engine (before it is stopped): from now the time until the next
    /// engine is armed counts against the limit.
    pub fn disarm(&self) {
        let now = self.watched.clock.now_ms();
        let mut state = self.lock();
        if let State::Armed(a) = &*state {
            let core = a.core.clone();
            *state = State::Between(now, core);
        }
    }

    /// The main loop went round.
    pub fn beat(&self) {
        let now = self.watched.clock.now_ms();
        self.watched.main_beat.store(now, Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.watched.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// How old a heartbeat may be for a keep-alive to be sent: half of systemd's period (the
/// keep-alive's own), so that a program hung by it is ended by systemd within one period (the
/// last keep-alive came at most half a period after the last heartbeat, and systemd waits one
/// period after it); the limit, when there is no keep-alive.
fn keep_alive_limit(keep_alive: Option<Duration>, limit_ms: Option<u64>) -> u64 {
    keep_alive.map_or(limit_ms.unwrap_or(u64::MAX), |k| k.as_millis() as u64)
}

fn watch(w: &Watched, limit: Option<Duration>, notify: &Notify) {
    let look = notify.keep_alive().map_or(LOOK, |k| k.min(LOOK));
    let limit_ms = limit.map(|l| l.as_millis() as u64);
    let keep_alive_limit_ms = keep_alive_limit(notify.keep_alive(), limit_ms);
    let mut kept_alive_ms = 0u64;
    loop {
        std::thread::sleep(look);
        let now = w.clock.now_ms();
        let main_age = now.saturating_sub(w.main_beat.load(Ordering::Relaxed));
        let (hung, healthy) = {
            let state = w.state.lock().unwrap_or_else(|p| p.into_inner());
            let (seen, core) = match &*state {
                State::Starting => (Seen::Starting, None),
                State::Armed(a) => (
                    Seen::Running {
                        alive: a.heartbeat.alive(),
                        engine_age_ms: a.heartbeat.age_ms(),
                    },
                    Some(a.core.clone()),
                ),
                State::Between(since, core) => (
                    Seen::Between {
                        for_ms: now.saturating_sub(*since),
                    },
                    Some(core.clone()),
                ),
            };
            let (hung, healthy) = verdict(seen, main_age, limit_ms, keep_alive_limit_ms);
            (hung.zip(core), healthy)
        };
        if let Some((why, core)) = hung {
            let line = format!(
                "watchdog: {why}; ending the program (status {EXIT_HUNG}) so that its supervisor starts it again"
            );
            eprintln!("anyway-route: {line}");
            // Said in the history (and its log) only if the core is free: a hang may hold it.
            if let Ok(mut c) = core.try_lock() {
                let unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                c.say(unix_ms, 0, line);
            }
            notify.send(&format!("STATUS=watchdog: {why}"));
            std::process::exit(EXIT_HUNG);
        }
        if let Some(k) = notify.keep_alive() {
            if healthy && now.saturating_sub(kept_alive_ms) >= k.as_millis() as u64 {
                kept_alive_ms = now;
                notify.send("WATCHDOG=1");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_heartbeat_or_an_ended_thread_is_a_hang() {
        assert_eq!(judge(true, 100, 100, 30_000), None);
        assert_eq!(
            judge(true, 30_000, 30_000, 30_000),
            None,
            "at the limit is not past it"
        );
        let why = judge(true, 31_000, 0, 30_000).unwrap();
        assert!(
            why.contains("engine's pass") && why.contains("31 s"),
            "{why}"
        );
        let why = judge(true, 0, 45_000, 30_000).unwrap();
        assert!(why.contains("main loop"), "{why}");
        let why = judge(false, 0, 0, 30_000).unwrap();
        assert!(why.contains("ended"), "{why}");
    }

    #[test]
    fn keep_alives_only_while_an_engine_runs_or_briefly_between_two() {
        let run = |age| Seen::Running {
            alive: true,
            engine_age_ms: age,
        };
        // Before the first engine: never hung, no keep-alive.
        assert_eq!(
            verdict(Seen::Starting, 0, Some(30_000), 60_000),
            (None, false)
        );
        // Running and healthy.
        assert_eq!(verdict(run(100), 100, Some(30_000), 60_000), (None, true));
        // Hung by the limit: ended; and no keep-alive.
        let (hung, ka) = verdict(run(31_000), 0, Some(30_000), 60_000);
        assert!(hung.is_some() && ka);
        let (hung, ka) = verdict(run(61_000), 0, Some(30_000), 60_000);
        assert!(hung.is_some() && !ka);
        // Between engines: fine for a while, then a hang.
        let between = |ms| Seen::Between { for_ms: ms };
        assert_eq!(
            verdict(between(5_000), 0, Some(30_000), 60_000),
            (None, true)
        );
        let (hung, _) = verdict(between(31_000), 0, Some(30_000), 60_000);
        assert!(hung.unwrap().contains("no engine has run"));
    }

    #[test]
    fn under_watchdog_sec_60_a_hang_stops_the_keep_alives_at_30_s() {
        // WatchdogSec=60: keep-alives every 30 s, and none once a heartbeat is 30 s old, with
        // --watchdog 0 too; systemd then ends the program by 60 s after the last one.
        let limit = keep_alive_limit(Some(Duration::from_secs(30)), None);
        assert_eq!(limit, 30_000);
        let seen = |age| Seen::Running {
            alive: true,
            engine_age_ms: age,
        };
        assert_eq!(verdict(seen(29_000), 0, None, limit), (None, true));
        assert_eq!(verdict(seen(31_000), 0, None, limit), (None, false));
        assert_eq!(keep_alive_limit(None, Some(30_000)), 30_000);
    }

    #[test]
    fn with_no_limit_the_keep_alives_still_stop_on_a_hang() {
        let (hung, ka) = verdict(
            Seen::Running {
                alive: true,
                engine_age_ms: 70_000,
            },
            0,
            None,
            60_000,
        );
        assert_eq!(
            (hung, ka),
            (None, false),
            "never ended by itself; systemd ends it"
        );
        let (hung, ka) = verdict(Seen::Between { for_ms: 70_000 }, 0, None, 60_000);
        assert_eq!((hung, ka), (None, false), "a readdress that hangs too");
        let (_, ka) = verdict(
            Seen::Running {
                alive: false,
                engine_age_ms: 0,
            },
            0,
            None,
            60_000,
        );
        assert!(!ka, "an ended engine thread");
    }

    #[test]
    fn no_notify_socket_sends_nothing_and_asks_no_keep_alive() {
        let n = Notify::from_values(None, Some(10_000_000));
        assert_eq!(n.keep_alive(), None);
        n.send("READY=1");
    }

    #[cfg(unix)]
    #[test]
    fn a_notification_is_one_datagram_to_the_socket_named() {
        use std::os::unix::net::UnixDatagram;
        let dir = std::env::temp_dir().join(format!("anyway-route-notify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify");
        let listener = UnixDatagram::bind(&path).unwrap();
        listener
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let n = Notify::from_values(Some(path.clone().into_os_string()), Some(20_000_000));
        assert_eq!(n.keep_alive(), Some(Duration::from_secs(10)));
        n.send("READY=1\nSTATUS=running");
        let mut buf = [0u8; 64];
        let got = listener.recv(&mut buf).unwrap();
        assert_eq!(&buf[..got], b"READY=1\nSTATUS=running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_socket_is_named_with_an_at_sign() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let name = format!("anyway-route-notify-test-{}", std::process::id());
        let listener =
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap())
                .unwrap();
        listener
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let n = Notify::from_values(Some(format!("@{name}").into()), None);
        n.send("STOPPING=1");
        let mut buf = [0u8; 32];
        let got = listener.recv(&mut buf).unwrap();
        assert_eq!(&buf[..got], b"STOPPING=1");
    }
}
