#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::{
    AnyPolicy, DoggyDnsConfig, PluginConfig, PluginKind, XdpAttachMode, XdpHookMode,
    XdpRefreshMode, load_config, validate_config,
};

mod common;
use common::*;

mod control;
mod examples;
mod nacos;
mod observability;
mod plugins;
mod rrl;
mod server;
mod sql;
mod views;
mod xdp;
