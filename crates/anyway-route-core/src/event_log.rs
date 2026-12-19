// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The event log: a bounded ring of typed, timestamped events (route changes and who made
//! them, changes of the PTP leader, alerts raised and cleared, the engine's start and stop),
//! newest kept. Unlike the history (words for people, one line each), each event has a kind a
//! program can act on, so that later work (scenes, secure control, support reports) builds on
//! it rather than on parsing lines.
//!
//! **Versioned.** The kinds are numbered on the wire (the extension's GetEvents); the set of
//! numbers is [`EVENT_LOG_VERSION`]. A later version only adds kinds (and new `Route` changes),
//! never renumbers or reuses one, so a reader that meets a number it does not know shows the
//! event's text and goes on. Version 1:
//!
//! | Kind | Number | Endpoint | Source | Text (for people) |
//! |---|---|---|---|---|
//! | engine started | 1 | 0 | `engine` | `engine started, version ...` |
//! | engine stopping | 2 | 0 | `engine` | `engine stopping` |
//! | route changed | 3 | the subscription or send | who made it (below) | `subscription "Desk": added`, and so on ([`RouteChange`]) |
//! | leader changed | 4 | 0 | `engine` | `PTP leader changed from <identity> to <identity>` |
//! | alert raised | 5 | the alert's | `engine` | `alert: <the alert's text>` |
//! | alert cleared | 6 | the alert's | `engine` | `alert cleared: <the alert's text>` |
//!
//! **Sources** ([`Source`]) are opaque strings to a reader: `aes70` (a controller over AES70,
//! the routing page among them: the engine does not yet tell a page's session from another
//! controller's), `patch-file` (read from the patch file at start), `engine` (the engine's
//! own doing). No user identity is kept; when control is authenticated, a source may name who.

use std::collections::VecDeque;

/// The version of the kinds' numbering.
pub const EVENT_LOG_VERSION: u8 = 1;
/// Events kept, newest first.
pub const EVENT_LOG_LEN: usize = 256;

/// Who made a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    Aes70,
    PatchFile,
    Engine,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Aes70 => "aes70",
            Source::PatchFile => "patch-file",
            Source::Engine => "engine",
        }
    }
}

/// What a route change was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteChange {
    Added,
    Removed,
    SourceSet,
    MapSet,
    Enabled,
    Disabled,
    Renamed,
    SecondPathAdded,
    SecondPathRemoved,
    /// At start: in the patch file.
    Loaded,
}

impl RouteChange {
    fn words(self) -> &'static str {
        match self {
            RouteChange::Added => "added",
            RouteChange::Removed => "removed",
            RouteChange::SourceSet => "source set",
            RouteChange::MapSet => "channels mapped",
            RouteChange::Enabled => "enabled",
            RouteChange::Disabled => "disabled",
            RouteChange::Renamed => "renamed",
            RouteChange::SecondPathAdded => "second path added",
            RouteChange::SecondPathRemoved => "second path removed",
            RouteChange::Loaded => "in the patch file",
        }
    }
}

/// What happened. Version 1 of the kinds (see the module).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Kind {
    EngineStarted,
    EngineStopping,
    RouteChanged {
        change: RouteChange,
        /// "subscription" or "send", and its name.
        what: String,
    },
    LeaderChanged {
        from: Option<String>,
        to: String,
    },
    AlertRaised {
        text: String,
    },
    AlertCleared {
        text: String,
    },
}

impl Kind {
    /// Its number on the wire.
    pub fn number(&self) -> u16 {
        match self {
            Kind::EngineStarted => 1,
            Kind::EngineStopping => 2,
            Kind::RouteChanged { .. } => 3,
            Kind::LeaderChanged { .. } => 4,
            Kind::AlertRaised { .. } => 5,
            Kind::AlertCleared { .. } => 6,
        }
    }

    /// Its text, for people.
    pub fn text(&self) -> String {
        match self {
            Kind::EngineStarted => format!("engine started, version {}", env!("CARGO_PKG_VERSION")),
            Kind::EngineStopping => "engine stopping".to_string(),
            Kind::RouteChanged { change, what } => format!("{what}: {}", change.words()),
            Kind::LeaderChanged { from, to } => format!(
                "PTP leader changed from {} to {to}",
                from.as_deref().unwrap_or("none")
            ),
            Kind::AlertRaised { text } => format!("alert: {text}"),
            Kind::AlertCleared { text } => format!("alert cleared: {text}"),
        }
    }
}

/// One event.
#[derive(Clone, Debug, PartialEq)]
pub struct LogEvent {
    /// Rises by one for each event.
    pub seq: u64,
    pub unix_ms: u64,
    /// The subscription or send it is about; 0 = the engine.
    pub endpoint: u32,
    pub source: Source,
    pub kind: Kind,
}

/// The ring.
pub struct EventLog {
    events: VecDeque<LogEvent>,
    next_seq: u64,
}

impl Default for EventLog {
    fn default() -> EventLog {
        EventLog::new()
    }
}

impl EventLog {
    pub fn new() -> EventLog {
        EventLog {
            events: VecDeque::with_capacity(EVENT_LOG_LEN),
            next_seq: 1,
        }
    }

    /// Adds an event; the oldest goes once EVENT_LOG_LEN are kept. Returns its sequence number.
    pub fn add(&mut self, unix_ms: u64, endpoint: u32, source: Source, kind: Kind) -> u64 {
        if self.events.len() == EVENT_LOG_LEN {
            self.events.pop_front();
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.push_back(LogEvent {
            seq,
            unix_ms,
            endpoint,
            source,
            kind,
        });
        seq
    }

    /// Up to `count` events, newest first.
    pub fn newest(&self, count: usize) -> impl Iterator<Item = &LogEvent> + '_ {
        self.events.iter().rev().take(count)
    }

    /// The events after sequence number `seq`, oldest first.
    pub fn since(&self, seq: u64) -> impl Iterator<Item = &LogEvent> + '_ {
        self.events.iter().filter(move |e| e.seq > seq)
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_keeps_the_newest_events_numbered_in_order() {
        let mut log = EventLog::new();
        for i in 0..(EVENT_LOG_LEN as u64 + 10) {
            log.add(i, 0, Source::Engine, Kind::EngineStarted);
        }
        assert_eq!(log.len(), EVENT_LOG_LEN);
        let newest: Vec<u64> = log.newest(3).map(|e| e.seq).collect();
        let top = EVENT_LOG_LEN as u64 + 10;
        assert_eq!(newest, [top, top - 1, top - 2]);
        assert_eq!(log.since(top - 2).count(), 2);
    }

    #[test]
    fn kinds_keep_their_numbers_and_say_themselves() {
        let route = Kind::RouteChanged {
            change: RouteChange::Added,
            what: "subscription \"Desk\"".into(),
        };
        assert_eq!(route.number(), 3);
        assert_eq!(route.text(), "subscription \"Desk\": added");
        let leader = Kind::LeaderChanged {
            from: None,
            to: "00-1D-C1-FF-FE-12-34-56".into(),
        };
        assert_eq!(leader.number(), 4);
        assert!(leader.text().contains("from none to 00-1D"));
        assert_eq!(Kind::EngineStarted.number(), 1);
        assert_eq!(Kind::EngineStopping.number(), 2);
        assert_eq!(
            Kind::AlertRaised {
                text: String::new()
            }
            .number(),
            5
        );
        assert_eq!(
            Kind::AlertCleared {
                text: String::new()
            }
            .number(),
            6
        );
        assert_eq!(Source::PatchFile.as_str(), "patch-file");
        assert_eq!(Source::Aes70.as_str(), "aes70");
    }
}
