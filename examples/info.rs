//! Connects to a SPICE server, prints what it learns about the session and
//! exits.
//!
//! ```text
//! cargo run --example info -- HOST:PORT [--password PW] [--wait SECS]
//! ```
//!
//! The VM name, UUID and agent state arrive shortly after the connection;
//! the example waits `--wait` seconds (default 2) for them before printing.
//! Events go to stderr, the summary to stdout. Exit status: 0 on success, 1
//! on failure, 2 on bad usage, 3 if the server rejected the password.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use spice::client::{Client, TcpConnector};
use spice::handler::{Event, EventHandler, Handlers};
use spice::wire::consts::MouseMode;
use spice::{Error, LinkError};

const USAGE: &str = "usage: info HOST:PORT [--password PW] [--wait SECS]";

struct Args {
    addr: String,
    password: String,
    wait: Duration,
}

fn parse_args() -> Result<Args, String> {
    let mut addr = None;
    let mut password = String::new();
    let mut wait = Duration::from_secs(2);
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--password" => password = value("--password")?,
            "--wait" => {
                let v = value("--wait")?;
                let s: f64 = v.parse().map_err(|_| format!("bad --wait {v:?}"))?;
                wait = Duration::try_from_secs_f64(s).map_err(|_| format!("bad --wait {v:?}"))?;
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
        wait,
    })
}

struct Log;

impl EventHandler for Log {
    fn on_event(&self, event: Event) {
        eprintln!("event: {event:?}");
    }
}

fn mouse_modes(m: MouseMode) -> String {
    let mut v = Vec::new();
    if m.contains(MouseMode::SERVER) {
        v.push("server");
    }
    if m.contains(MouseMode::CLIENT) {
        v.push("client");
    }
    if v.is_empty() {
        format!("none ({:#x})", m.0)
    } else {
        v.join(", ")
    }
}

fn format_uuid(u: &[u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (i, b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("info: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let handlers = Handlers::new().with_events(Arc::new(Log));
    let connector = TcpConnector::new(args.addr.clone()).with_timeout(Duration::from_secs(10));
    let client = match Client::connect(connector, &args.password, handlers) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("info: connect to {}: {e}", args.addr);
            return match e {
                Error::Link(LinkError::PERMISSION_DENIED) => ExitCode::from(3),
                _ => ExitCode::FAILURE,
            };
        }
    };

    // Name, UUID and agent announcements follow MAIN_INIT asynchronously.
    // `wait_closed` doubles as an interruptible sleep: it returns early if
    // the server drops us.
    if client.wait_closed(Some(args.wait)) {
        eprintln!(
            "info: session closed: {}",
            client.close_reason().as_deref().unwrap_or("locally")
        );
        return ExitCode::FAILURE;
    }

    println!("session id:   {:#010x}", client.session_id());
    println!("channels:");
    for (ty, id) in client.channels() {
        println!("  {ty} {id}");
    }
    println!("mouse mode:   {}", mouse_modes(client.mouse_mode()));
    println!(
        "mouse modes:  {} (supported)",
        mouse_modes(client.supported_mouse_modes())
    );
    println!(
        "name:         {}",
        client.name().as_deref().unwrap_or("(not sent)")
    );
    println!(
        "uuid:         {}",
        client
            .uuid()
            .map_or_else(|| "(not sent)".to_owned(), |u| format_uuid(&u))
    );
    println!(
        "agent:        {}",
        if client.agent_connected() {
            "connected"
        } else {
            "not connected"
        }
    );
    if let Some(caps) = client.agent_caps() {
        println!("agent caps:   {caps:?}");
    }
    client.close();
    ExitCode::SUCCESS
}
