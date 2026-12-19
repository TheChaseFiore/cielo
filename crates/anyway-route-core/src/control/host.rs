// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The host of the AES70 face: what the face reads and the edits it asks for. Anyway Route's engine
//! is one host (its `Core`); the sound card's service is to be another, so that one controller
//! patches both the same way (the card design's stage C1, owner rulings D4 and D12).
//!
//! The face holds its host behind a lock and never calls the device while holding it. A host
//! saves every edit before it returns Ok, so a controller is answered only once the edit is
//! kept; an edit it refuses changes nothing.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::adaptation::SendAt;
use crate::core::{Core, NewSend, Notice, Refused};
use crate::dropouts::Counters;
use crate::event_log::EventLog;
use crate::health::Health;
use crate::history::History;
use crate::network::{ClockState, FoundEngine, SeenStream};
use crate::patch::{MapEntry, Patch, Subscription};
use crate::resolve::State;
use crate::send_state::{DeviceState, SendState};

/// What the face needs of whoever runs the streams.
///
/// The model is Anyway Route's patch: subscriptions (input endpoints), sends (output endpoints), the
/// outputs (output ports) and the inputs (input ports), and the device's name. A host that
/// keeps its settings in another form shows them as a patch; the rules a controller sees are
/// the face's, the same for every host.
///
/// A host needs only `anyway-route-core`, not Anyway Route's engine. In practice it embeds a `Core` (as the
/// tests' `Taking` does) or keeps its own `History` and notice list: the trait hands out the
/// concrete `History` and `Notice`s the announcer reads, and implementing those apart from a
/// `Core` means keeping their rules (sequence numbers, which change raises what) by hand.
pub trait Host: Send {
    fn patch(&self) -> &Patch;
    /// A subscription's state; None before it has one.
    fn state(&self, id: u32) -> Option<&State>;
    /// A send's state; None before it has one.
    fn send_state(&self, id: u32) -> Option<&SendState>;
    /// The device states, in code order.
    fn device_states(&self) -> &[DeviceState];
    fn history(&self) -> &History;
    /// A subscription's receive counts; None if it has none.
    fn counters(&self, id: u32) -> Option<Counters>;
    /// What changed since last taken, for the announcer.
    fn take_notices(&mut self) -> Vec<Notice>;
    /// Every stream seen announced on the network, in the order the extension lists them,
    /// each with whether it is one of this host's sends; none for a host that does not say.
    fn streams_seen(&self) -> Vec<(SeenStream, bool)> {
        Vec::new()
    }
    /// The other AES70 devices found by DNS-SD; none for a host that does not browse.
    fn engines(&self) -> &[FoundEngine] {
        &[]
    }
    /// The host's own page, `http://a.b.c.d:port/`; empty when it serves none.
    fn web_url(&self) -> &str {
        ""
    }
    /// The host's PTP clock; None for a host that does not say (read as no clock, domain 0).
    fn clock(&self) -> Option<&ClockState> {
        None
    }
    /// The host's health history and alerts; None for a host that keeps none (read as no
    /// alerts and nothing known).
    fn health(&self) -> Option<&Health> {
        None
    }
    /// The host's event log; None for a host that keeps none (read as empty).
    fn events(&self) -> Option<&EventLog> {
        None
    }

    /// Renames the device.
    fn set_name(&mut self, unix_ms: u64, name: String) -> Result<(), Refused>;

    /// Adds a subscription; its id is `patch().next_id()`. Returns the id.
    fn add(&mut self, now_ms: u64, unix_ms: u64, sub: Subscription) -> Result<u32, Refused>;
    /// Gives a subscription its second path. Returns the new endpoint.
    fn add_path(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        sdp: Option<String>,
    ) -> Result<u32, Refused>;
    fn remove(&mut self, now_ms: u64, unix_ms: u64, id: u32) -> Result<(), Refused>;
    /// Removes a second path, by its endpoint.
    fn remove_path(&mut self, now_ms: u64, unix_ms: u64, endpoint: u32) -> Result<(), Refused>;
    fn set_map(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        map: Vec<MapEntry>,
    ) -> Result<(), Refused>;
    fn set_enabled(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        enabled: bool,
    ) -> Result<(), Refused>;
    fn set_label(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        label: String,
    ) -> Result<(), Refused>;
    /// Points a subscription at a stream name, with its description if known.
    fn set_source(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        name: String,
        sdp: Option<String>,
    ) -> Result<(), Refused>;

    /// Whether the host reads what a controller asks of a send's address in its adaptation
    /// data (`anyway-route-send 1`: group, port, session). False: the face does not read the
    /// adaptation data given with a new output endpoint, and `at` is always empty.
    fn takes_send_address(&self) -> bool {
        false
    }
    /// Adds a send, at what `at` asks (each part left out is the host's to pick). Returns its
    /// id, from `patch().next_id()`.
    fn add_send_at(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        s: NewSend,
        at: &SendAt,
    ) -> Result<u32, Refused>;
    fn remove_send(&mut self, now_ms: u64, unix_ms: u64, id: u32) -> Result<(), Refused>;
    fn set_send_enabled(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        on: bool,
    ) -> Result<(), Refused>;
    fn rename_send(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        name: String,
    ) -> Result<(), Refused>;
    fn set_send_sources(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        sources: Vec<u16>,
    ) -> Result<(), Refused>;
    /// Gives a send a new group the host picks. Returns it.
    fn repick_send_group(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
    ) -> Result<Ipv4Addr, Refused>;
}

/// A host as the face holds it.
pub type SharedHost = Arc<Mutex<dyn Host>>;

/// Locks a host; a thread that panicked while holding it does not stop the others.
pub fn lock<H: ?Sized>(host: &Mutex<H>) -> MutexGuard<'_, H> {
    host.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Anyway Route's engine: the core picks every send's address itself.
impl Host for Core {
    fn patch(&self) -> &Patch {
        Core::patch(self)
    }
    fn state(&self, id: u32) -> Option<&State> {
        Core::state(self, id)
    }
    fn send_state(&self, id: u32) -> Option<&SendState> {
        Core::send_state(self, id)
    }
    fn device_states(&self) -> &[DeviceState] {
        Core::device_states(self)
    }
    fn history(&self) -> &History {
        Core::history(self)
    }
    fn counters(&self, id: u32) -> Option<Counters> {
        Core::counters(self, id)
    }
    fn take_notices(&mut self) -> Vec<Notice> {
        Core::take_notices(self)
    }
    fn streams_seen(&self) -> Vec<(SeenStream, bool)> {
        Core::streams_seen(self)
    }
    fn engines(&self) -> &[FoundEngine] {
        Core::engines(self)
    }
    fn web_url(&self) -> &str {
        Core::web_url(self)
    }
    fn clock(&self) -> Option<&ClockState> {
        Some(Core::clock(self))
    }
    fn health(&self) -> Option<&Health> {
        Some(Core::health(self))
    }
    fn events(&self) -> Option<&EventLog> {
        Some(Core::events(self))
    }
    fn set_name(&mut self, unix_ms: u64, name: String) -> Result<(), Refused> {
        Core::set_name(self, unix_ms, name)
    }
    fn add(&mut self, now_ms: u64, unix_ms: u64, sub: Subscription) -> Result<u32, Refused> {
        Core::add(self, now_ms, unix_ms, sub)
    }
    fn add_path(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        sdp: Option<String>,
    ) -> Result<u32, Refused> {
        Core::add_path(self, now_ms, unix_ms, id, sdp)
    }
    fn remove(&mut self, now_ms: u64, unix_ms: u64, id: u32) -> Result<(), Refused> {
        Core::remove(self, now_ms, unix_ms, id)
    }
    fn remove_path(&mut self, now_ms: u64, unix_ms: u64, endpoint: u32) -> Result<(), Refused> {
        Core::remove_path(self, now_ms, unix_ms, endpoint)
    }
    fn set_map(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        map: Vec<MapEntry>,
    ) -> Result<(), Refused> {
        Core::set_map(self, now_ms, unix_ms, id, map)
    }
    fn set_enabled(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        enabled: bool,
    ) -> Result<(), Refused> {
        Core::set_enabled(self, now_ms, unix_ms, id, enabled)
    }
    fn set_label(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        label: String,
    ) -> Result<(), Refused> {
        Core::set_label(self, now_ms, unix_ms, id, label)
    }
    fn set_source(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        name: String,
        sdp: Option<String>,
    ) -> Result<(), Refused> {
        Core::set_source(self, now_ms, unix_ms, id, name, sdp)
    }
    /// The face never reads a send's address for the engine, so `at` is empty.
    fn add_send_at(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        s: NewSend,
        _at: &SendAt,
    ) -> Result<u32, Refused> {
        Core::add_send(self, now_ms, unix_ms, s)
    }
    fn remove_send(&mut self, now_ms: u64, unix_ms: u64, id: u32) -> Result<(), Refused> {
        Core::remove_send(self, now_ms, unix_ms, id)
    }
    fn set_send_enabled(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        on: bool,
    ) -> Result<(), Refused> {
        Core::set_send_enabled(self, now_ms, unix_ms, id, on)
    }
    fn rename_send(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        name: String,
    ) -> Result<(), Refused> {
        Core::rename_send(self, now_ms, unix_ms, id, name)
    }
    fn set_send_sources(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
        sources: Vec<u16>,
    ) -> Result<(), Refused> {
        Core::set_send_sources(self, now_ms, unix_ms, id, sources)
    }
    fn repick_send_group(
        &mut self,
        now_ms: u64,
        unix_ms: u64,
        id: u32,
    ) -> Result<Ipv4Addr, Refused> {
        Core::repick_send_group(self, now_ms, unix_ms, id)
    }
}
