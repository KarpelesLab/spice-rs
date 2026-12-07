//! A pure-Rust, GUI-less client library for the SPICE remote display protocol.
//!
//! This crate is a port of the Go library
//! [`github.com/Shells-com/spice`](https://github.com/Shells-com/spice). It
//! speaks the protocol and decodes what the server sends — surfaces, cursors,
//! audio frames, clipboard and agent traffic — and hands the results to
//! caller-supplied handlers. It never opens a window, a sound device or an
//! input device: rendering and I/O belong to the embedding application.
//!
//! Status: `0.0.0` scaffold. See `PLAN.md` in the repository for the roadmap.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod agent;
pub mod canvas;
pub mod client;
pub mod codec;
pub mod cursor;
pub mod error;
pub mod handler;
pub mod image;
pub mod pixmap;
pub mod wire;

pub use error::{Error, LinkError, Result};
pub use pixmap::Pixmap;
