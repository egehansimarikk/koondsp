// SPDX-License-Identifier: GPL-3.0-or-later
//! The part of the background service that does not depend on the system: what is stored
//! ([`store`]) and which sound applies ([`session`]). Where there is no service, as on Windows,
//! the interface uses it directly.

pub mod health;
pub mod session;
pub mod store;
