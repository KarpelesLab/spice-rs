//! Connects to a SPICE server and prints the guest clipboard text every time
//! the guest grabs the clipboard (requires a guest agent, e.g.
//! `spice-vdagent`).
//!
//! ```text
//! cargo run --example clipboard -- HOST:PORT [--password PW] [--timeout SECS]
//! ```
//!
//! Runs until the session closes or `--timeout` seconds pass (default: no
//! limit). Clipboard text goes to stdout, events to stderr.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use spice::agent::{ClipboardFormat, ClipboardSelection};
use spice::client::{Client, TcpConnector};
use spice::handler::{ClipboardHandler, Event, EventHandler, Handlers};

const USAGE: &str = "usage: clipboard HOST:PORT [--password PW] [--timeout SECS]";

struct Args {
    addr: String,
    password: String,
    timeout: Option<Duration>,
}

fn parse_args() -> Result<Args, String> {
    let mut addr = None;
    let mut password = String::new();
    let mut timeout = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--password" => password = value("--password")?,
            "--timeout" => {
                let v = value("--timeout")?;
                let s: u64 = v.parse().map_err(|_| format!("bad --timeout {v:?}"))?;
                timeout = Some(Duration::from_secs(s));
            }
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if addr.is_none() => addr = Some(s.to_owned()),
            s => return Err(format!("unexpected argument {s}")),
        }
    }
    Ok(Args {
        addr: addr.ok_or("missing HOST:PORT")?,
        password,
        timeout,
    })
}

enum Msg {
    /// The guest grabbed `selection` and offers UTF-8 text.
    Grab(ClipboardSelection),
    Closed,
}

/// Forwards notifications to the main thread: `request_clipboard` blocks
/// until the guest answers, so it must not run on the channel thread.
struct Watch(Mutex<Sender<Msg>>);

impl Watch {
    fn send(&self, m: Msg) {
        let _ = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(m);
    }
}

impl ClipboardHandler for Watch {
    fn grabbed(&self, selection: ClipboardSelection, formats: &[ClipboardFormat]) {
        eprintln!("clipboard: guest grabbed {selection:?} offering {formats:?}");
        if formats.contains(&ClipboardFormat::UTF8_TEXT) {
            self.send(Msg::Grab(selection));
        }
    }

    fn released(&self, selection: ClipboardSelection) {
        eprintln!("clipboard: guest released {selection:?}");
    }
}

impl EventHandler for Watch {
    fn on_event(&self, event: Event) {
        eprintln!("event: {event:?}");
        if event == Event::SessionClosed {
            self.send(Msg::Closed);
        }
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("clipboard: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let (tx, rx) = mpsc::channel();
    let watch = Arc::new(Watch(Mutex::new(tx)));
    let handlers = Handlers::new()
        .with_clipboard(watch.clone())
        .with_events(watch);
    let connector = TcpConnector::new(args.addr.clone()).with_timeout(Duration::from_secs(10));
    let client = match Client::connect(connector, &args.password, handlers) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("clipboard: connect to {}: {e}", args.addr);
            return ExitCode::FAILURE;
        }
    };
    eprintln!("connected; waiting for the guest to copy something");

    let deadline = args.timeout.map(|t| Instant::now() + t);
    loop {
        let msg = match deadline {
            Some(d) => rx.recv_timeout(d.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match msg {
            Ok(Msg::Grab(sel)) => {
                match client.request_clipboard(
                    sel,
                    ClipboardFormat::UTF8_TEXT,
                    Duration::from_secs(5),
                ) {
                    Ok(data) => println!("[{sel:?}] {}", String::from_utf8_lossy(&data)),
                    Err(e) => eprintln!("clipboard: request {sel:?}: {e}"),
                }
            }
            Ok(Msg::Closed) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(r) = client.close_reason() {
                    eprintln!("clipboard: session closed: {r}");
                    return ExitCode::FAILURE;
                }
                break;
            }
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    client.close();
    ExitCode::SUCCESS
}
