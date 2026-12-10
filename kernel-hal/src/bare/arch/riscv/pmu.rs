//! No cache counters on riscv64 yet: they need the SBI PMU extension's
//! generic cache events, which nothing here wires. [`crate::cache_stat`]
//! reports "unavailable" for these CPUs.

use crate::cache_stat::EV;

pub fn init_cpu(_cpu: usize) {}

pub fn read(_out: &mut [u64; EV]) {}
