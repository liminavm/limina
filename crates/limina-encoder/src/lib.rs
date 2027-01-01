// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! The host's video encoder for limina's guests, in a process of its own.
//!
//! **Why a process.** A hung hardware encoder session is dangerous to close: one that VideoToolbox
//! hung was followed by a panic of the whole Mac. In the VM worker, stopping the VM would close it.
//! So the encoder lives in [`server`], the `limina-encoder` binary, which launchd starts as a job of
//! its own that no VM's end takes away. When a frame is overdue it *parks*: it stops using the
//! encoder, closes nothing, and stays with its lock until the Mac restarts.
//!
//! **What a guest can reach.** A guest asks for a result -- a size, a bitrate, a frame rate, a key
//! frame. The settings that produce it are [`policy::Setting`], a closed list only [`policy`] picks
//! from, and [`proto`] has no field that could carry any other.
//!
//! - [`policy`]: the settings, and the limits every request is held to.
//! - [`backend`]: what encodes: the Mac's encoder (`videotoolbox`), or a fake for the tests.
//! - [`lock`]: one session for the whole Mac.
//! - [`client`]: the worker's side, which starts the process and decides when to give up on it.

pub mod backend;
pub mod client;
pub mod lock;
pub mod policy;
pub mod proto;
pub mod server;
mod sps;
mod videotoolbox;
