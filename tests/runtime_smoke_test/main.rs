#![cfg(unix)]
#![allow(clippy::disallowed_methods)] // tests may unwrap and sleep on a child process

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{RData, Record};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

mod common;
use common::*;

mod control;
mod forward;
mod reload;
mod startup;

#[path = "../runtime/nacos_config.rs"]
mod nacos_config;
