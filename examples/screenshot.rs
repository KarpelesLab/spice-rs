//! Connects to a SPICE server, waits for the primary surface to be drawn and
//! writes it as a binary PPM (P6) image.
//!
//! ```text
//! cargo run --example screenshot -- HOST:PORT [--password PW] [--out shot.ppm]
//!     [--timeout SECS] [--wait-nonblack] [--settle MS]
//! ```
//!
//! By default the shot is taken once the server has sent `MARK` (initial
//! content drawn) and at least one update after it. `--wait-nonblack` keeps
//! waiting until any non-black pixel appears (e.g. a BIOS text screen), which
//! is what the interop CI uses. After the condition is met the example waits
//! `--settle` milliseconds (default 500) so the rest of the frame arrives.
//!
//! Events go to stderr. Exit status: 0 on success, 1 on failure (timeout,
//! session closed, I/O error), 2 on bad usage, 3 if the server rejected the
//! password.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use spice::Pixmap;
use spice::client::{Client, TcpConnector};
use spice::handler::{DisplayHandler, Event, EventHandler, Handlers};
use spice::wire::consts::SurfaceFmt;
use spice::wire::types::Rect;
use spice::{Error, LinkError};

const USAGE: &str = "usage: screenshot HOST:PORT [--password PW] [--out FILE.ppm] \
                     [--timeout SECS] [--wait-nonblack] [--settle MS]";

struct Args {
    addr: String,
    password: String,
    out: String,
    timeout: Duration,
    wait_nonblack: bool,
    settle: Duration,
}

fn parse_args() -> Result<Args, String> {
    let mut addr = None;
    let mut password = String::new();
    let mut out = "shot.ppm".to_owned();
    let mut timeout = Duration::from_secs(30);
    let mut wait_nonblack = false;
    let mut settle = Duration::from_millis(500);
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--password" => password = value("--password")?,
            "--out" => out = value("--out")?,
            "--timeout" => {
                let v = value("--timeout")?;
                let s: u64 = v.parse().map_err(|_| format!("bad --timeout {v:?}"))?;
                timeout = Duration::from_secs(s);
            }
            "--settle" => {
                let v = value("--settle")?;
                let ms: u64 = v.parse().map_err(|_| format!("bad --settle {v:?}"))?;
                settle = Duration::from_millis(ms);
            }
            "--wait-nonblack" => wait_nonblack = true,
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if addr.is_none() => addr = Some(s.to_owned()),
            s => return Err(format!("unexpected argument {s}")),
        }
    }
    Ok(Args {
        addr: addr.ok_or("missing HOST:PORT")?,
        password,
        out,
        timeout,
        wait_nonblack,
        settle,
    })
}

/// What the display handler has seen so far.
#[derive(Default)]
struct State {
    /// `(display, surface_id)` of the primary surface.
    primary: Option<(u8, u32)>,
    /// Our copy of the primary surface (BGRA).
    pixels: Option<Pixmap>,
    marked: bool,
    updated_after_mark: bool,
    nonblack: bool,
    closed: bool,
}

#[derive(Default)]
struct Shooter {
    state: Mutex<State>,
    cond: Condvar,
}

impl Shooter {
    fn update(&self, f: impl FnOnce(&mut State)) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut st);
        self.cond.notify_all();
    }
}

impl DisplayHandler for Shooter {
    fn surface_created(
        &self,
        display: u8,
        surface_id: u32,
        width: u32,
        height: u32,
        format: SurfaceFmt,
        primary: bool,
    ) {
        eprintln!(
            "display {display}: surface {surface_id} created {width}x{height} {format:?}{}",
            if primary { " (primary)" } else { "" }
        );
        if !primary {
            return;
        }
        self.update(|st| {
            if st
                .primary
                .is_none_or(|(d, s)| (d, s) == (display, surface_id))
            {
                st.primary = Some((display, surface_id));
                st.pixels = Pixmap::new_opaque(width, height);
            }
        });
    }

    fn surface_destroyed(&self, display: u8, surface_id: u32) {
        eprintln!("display {display}: surface {surface_id} destroyed");
        // Keep the last pixels: a resize destroys and recreates the primary.
    }

    fn invalidate(&self, display: u8, surface_id: u32, pixels: &Pixmap, area: Rect) {
        self.update(|st| {
            if st.primary != Some((display, surface_id)) {
                return;
            }
            let copy = match &mut st.pixels {
                Some(p) if p.width == pixels.width && p.height == pixels.height => p,
                slot => {
                    *slot = Some(pixels.clone());
                    slot.as_mut().expect("just set")
                }
            };
            let nonblack = copy_area(copy, pixels, area);
            st.nonblack |= nonblack;
            if st.marked {
                st.updated_after_mark = true;
            }
        });
    }

    fn mark(&self, display: u8) {
        eprintln!("display {display}: mark");
        self.update(|st| {
            if st.primary.is_some_and(|(d, _)| d == display) {
                st.marked = true;
            }
        });
    }

    fn reset(&self, display: u8) {
        eprintln!("display {display}: reset");
        self.update(|st| {
            if st.primary.is_some_and(|(d, _)| d == display) {
                st.primary = None;
            }
        });
    }
}

impl EventHandler for Shooter {
    fn on_event(&self, event: Event) {
        eprintln!("event: {event:?}");
        if event == Event::SessionClosed {
            self.update(|st| st.closed = true);
        }
    }
}

/// Copies `area` of `src` into `dst` (same size) and reports whether the
/// copied area contains a non-black pixel.
fn copy_area(dst: &mut Pixmap, src: &Pixmap, area: Rect) -> bool {
    let clamp = |v: i32, max: u32| v.clamp(0, max as i32) as u32;
    let (left, right) = (clamp(area.left, src.width), clamp(area.right, src.width));
    let (top, bottom) = (clamp(area.top, src.height), clamp(area.bottom, src.height));
    if left >= right {
        return false;
    }
    let (x0, x1) = (left as usize * 4, right as usize * 4);
    let mut nonblack = false;
    for y in top..bottom {
        let s = &src.row(y)[x0..x1];
        dst.row_mut(y)[x0..x1].copy_from_slice(s);
        nonblack |= s.as_chunks::<4>().0.iter().any(|p| p[..3] != [0, 0, 0]);
    }
    nonblack
}

fn write_ppm(path: &str, p: &Pixmap) -> std::io::Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    write!(w, "P6\n{} {}\n255\n", p.width, p.height)?;
    let mut row = Vec::with_capacity(p.width as usize * 3);
    for y in 0..p.height {
        row.clear();
        for px in p.row(y).as_chunks::<4>().0 {
            row.extend_from_slice(&[px[2], px[1], px[0]]);
        }
        w.write_all(&row)?;
    }
    w.flush()
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("screenshot: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let shooter = Arc::new(Shooter::default());
    let handlers = Handlers::new()
        .with_display(shooter.clone())
        .with_events(shooter.clone());
    let connector = TcpConnector::new(args.addr.clone()).with_timeout(Duration::from_secs(10));
    let client = match Client::connect(connector, &args.password, handlers) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("screenshot: connect to {}: {e}", args.addr);
            return match e {
                Error::Link(LinkError::PERMISSION_DENIED) => ExitCode::from(3),
                _ => ExitCode::FAILURE,
            };
        }
    };
    eprintln!(
        "connected: session {:#x}, channels {:?}",
        client.session_id(),
        client.channels()
    );

    let deadline = Instant::now() + args.timeout;
    let done = |st: &State| {
        if args.wait_nonblack {
            st.nonblack
        } else {
            st.marked && st.updated_after_mark
        }
    };
    let mut ok = false;
    {
        let mut st = shooter.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if done(&st) {
                ok = true;
                break;
            }
            if st.closed {
                eprintln!(
                    "screenshot: session closed: {}",
                    client.close_reason().as_deref().unwrap_or("locally")
                );
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                eprintln!(
                    "screenshot: timed out after {:?} (primary surface: {}, mark: {}, \
                     updated after mark: {}, non-black: {})",
                    args.timeout,
                    st.primary.is_some(),
                    st.marked,
                    st.updated_after_mark,
                    st.nonblack
                );
                break;
            }
            st = shooter
                .cond
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    if ok && !args.settle.is_zero() {
        std::thread::sleep(args.settle);
    }

    // Write whatever we have, even on failure: it helps debugging.
    let pixels = shooter
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pixels
        .clone();
    client.close();
    match pixels {
        Some(p) => match write_ppm(&args.out, &p) {
            Ok(()) => eprintln!("wrote {} ({}x{})", args.out, p.width, p.height),
            Err(e) => {
                eprintln!("screenshot: write {}: {e}", args.out);
                return ExitCode::FAILURE;
            }
        },
        None => {
            eprintln!("screenshot: no primary surface received");
            return ExitCode::FAILURE;
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
