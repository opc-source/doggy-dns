#![allow(clippy::disallowed_methods)]

#[path = "../common/mod.rs"]
mod common;

// These tests require:
// - Linux with kernel >= 5.10
// - sudo / root privileges
// - veth pair support
//
// Run with: sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored --nocapture

#[cfg(target_os = "linux")]
mod linux_tests;
