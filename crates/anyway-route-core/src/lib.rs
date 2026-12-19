// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Anyway Route's core: the patch, the patch file, the event history, the resolver and the AES70 face.
//! Nothing here depends on a particular operating system: the face serves over TCP with anyway-control-net (on tokio),
//! which builds for the desktop and mobile systems alike.

pub mod control;
pub mod core;
pub mod dropouts;
pub mod event_log;
pub mod health;
pub mod history;
pub mod ident;
pub mod metrics;
pub mod network;
pub mod patch;
pub mod resolve;
pub mod send_state;
pub mod store;
