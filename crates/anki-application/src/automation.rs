//! Background cluster review. Local consistency runs independently of the provider.
mod actions;
mod background;
mod consistency;
mod context;
mod schedule;

use super::*;

pub(super) const DAY: i64 = 86_400;
const LEASE: i64 = 600;
