// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The routing page's WebAssembly module (`page/`, built by `scripts/page.sh`): anyway-control-web's
//! controller core with its JavaScript exports (the class `Engine`), nothing added. A crate of
//! its own so that the workspace's lock file fixes the version of anyway-control-web and of
//! wasm-bindgen the module is built with.

pub use anyway_control_web::*;
