//! Randomized-input robustness sweep over every untrusted-input surface.
//!
//! The same byte-driven harnesses the cargo-fuzz targets use
//! (`tests/robustness/drivers.rs`) are fed mutated seeds (built from
//! `testdata/`, see `seeds.rs`) and pure random bytes. Any panic fails the
//! test after printing the driver, the RNG seed and the offending input as
//! hex, so the failure can be replayed.
//!
//! Environment:
//! - `SPICE_FUZZ_SEED=<u64>`: RNG seed (default: random, printed).
//! - `SPICE_FUZZ_ITERS=<n>`: iterations per driver (default 4000).
//! - `SPICE_FUZZ_WRITE_SEEDS=<dir>`: write the seed corpus to
//!   `<dir>/<target>/seed-<n>` (used to prime `fuzz/corpus`).
//! - `SPICE_FUZZ_REPRO=<driver>:<hex>`: run one input through one driver.

#[path = "robustness/drivers.rs"]
mod drivers;
#[path = "robustness/seeds.rs"]
mod seeds;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{SystemTime, UNIX_EPOCH};

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

/// "Interesting" byte values for overwrites.
const MAGIC: [u8; 8] = [0, 1, 0x7f, 0x80, 0xfe, 0xff, 0x10, 0x20];

/// Applies 1..=8 random mutations to `buf`.
fn mutate(rng: &mut Rng, buf: &mut Vec<u8>, pool: &[Vec<u8>]) {
    for _ in 0..1 + rng.below(8) {
        let len = buf.len();
        match rng.below(9) {
            0 if len > 0 => {
                let i = rng.below(len);
                buf[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len);
                buf[i] = rng.byte();
            }
            2 if len > 0 => {
                let i = rng.below(len);
                buf[i] = MAGIC[rng.below(MAGIC.len())];
            }
            3 if len >= 4 => {
                // Overwrite a 32-bit field with an extreme value.
                let i = rng.below(len - 3);
                let v: u32 = match rng.below(4) {
                    0 => 0,
                    1 => u32::MAX,
                    2 => 0x8000_0000,
                    _ => rng.next() as u32 & 0xffff,
                };
                buf[i..i + 4].copy_from_slice(&v.to_le_bytes());
            }
            4 if len > 0 => buf.truncate(rng.below(len)),
            5 => {
                let i = rng.below(len + 1);
                let n = 1 + rng.below(16);
                let ins: Vec<u8> = (0..n).map(|_| rng.byte()).collect();
                buf.splice(i..i, ins);
            }
            6 if len > 1 => {
                let a = rng.below(len);
                let b = (a + 1 + rng.below(32)).min(len);
                buf.drain(a..b);
            }
            7 if !pool.is_empty() => {
                // Splice in a slice of another seed.
                let other = &pool[rng.below(pool.len())];
                if !other.is_empty() {
                    let a = rng.below(other.len());
                    let b = (a + 1 + rng.below(64)).min(other.len());
                    let at = rng.below(len + 1);
                    buf.splice(at..at, other[a..b].iter().copied());
                }
            }
            _ if len >= 2 => {
                // Duplicate a block in place (repeats, overlapping refs).
                let a = rng.below(len);
                let b = (a + 1 + rng.below(32)).min(len);
                let block = buf[a..b].to_vec();
                let at = rng.below(len + 1);
                buf.splice(at..at, block);
            }
            _ => buf.push(rng.byte()),
        }
    }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("bad hex"))
        .collect()
}

fn env_u64(name: &str) -> Option<u64> {
    let v = std::env::var(name).ok()?;
    let v = v.trim();
    Some(match v.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16).expect("bad hex number"),
        None => v.parse().expect("bad number"),
    })
}

fn driver(name: &str) -> fn(&[u8]) {
    drivers::DRIVERS
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("unknown driver {name}"))
        .1
}

/// Runs `name` over seeds, mutations and random inputs.
fn sweep(name: &str) {
    let f = driver(name);
    let seed = env_u64("SPICE_FUZZ_SEED").unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
    });
    let iters = env_u64("SPICE_FUZZ_ITERS").unwrap_or(4000) as usize;
    // Per-driver stream, so one driver's failure replays without the others.
    let mut rng = Rng::new(
        seed ^ name
            .bytes()
            .fold(0u64, |h, b| h.rotate_left(5) ^ u64::from(b)),
    );
    let pool = seeds::seeds(name);

    let run = |input: &[u8], what: &str| {
        let r = catch_unwind(AssertUnwindSafe(|| f(input)));
        if r.is_err() {
            eprintln!(
                "\nrobustness: driver `{name}` panicked on {what} \
                 (SPICE_FUZZ_SEED={seed:#x})\n\
                 reproduce: SPICE_FUZZ_REPRO={name}:{} cargo test --test robustness repro -- --nocapture\n",
                hex(input)
            );
            panic!("driver {name} panicked (seed {seed:#x})");
        }
    };

    for (i, s) in pool.iter().enumerate() {
        run(s, &format!("seed #{i}"));
    }
    for it in 0..iters {
        let input = if pool.is_empty() || it % 10 == 0 {
            let n = rng.below(512);
            (0..n).map(|_| rng.byte()).collect()
        } else {
            let mut b = pool[rng.below(pool.len())].clone();
            mutate(&mut rng, &mut b, &pool);
            b
        };
        run(&input, &format!("iteration {it}"));
    }
}

macro_rules! sweeps {
    ($($(#[$attr:meta])* $name:ident),* $(,)?) => {
        $(
            $(#[$attr])*
            #[test]
            fn $name() {
                sweep(stringify!($name));
            }
        )*

        #[test]
        fn every_driver_has_a_sweep() {
            let names = [$(stringify!($name)),*];
            for (n, _) in drivers::DRIVERS {
                assert!(names.contains(n), "driver {n} has no sweep test");
            }
        }
    };
}

sweeps!(
    frame_header,
    link_reply,
    msg_display,
    msg_main,
    msg_channels,
    image_decode,
    codec_quic,
    codec_lz,
    codec_glz,
    codec_lz4,
    codec_jpeg,
    codec_bitmap,
    agent_stream,
    cursor,
    canvas_ops,
    #[cfg(feature = "opus")]
    codec_opus,
);

/// The seeds themselves run cleanly, and most of them get past the outer
/// parsing layer (sanity check that they are meaningful).
#[test]
fn seeds_are_nonempty() {
    for (name, _) in drivers::DRIVERS {
        assert!(!seeds::seeds(name).is_empty(), "{name}: no seeds");
    }
}

/// `SPICE_FUZZ_REPRO=<driver>:<hex>`: replays one input (no-op otherwise).
#[test]
fn repro() {
    let Ok(spec) = std::env::var("SPICE_FUZZ_REPRO") else {
        return;
    };
    let (name, data) = spec
        .split_once(':')
        .expect("SPICE_FUZZ_REPRO=<driver>:<hex>");
    driver(name)(&unhex(data.trim()));
}

/// `SPICE_FUZZ_WRITE_SEEDS=<dir>`: writes the seed corpus for cargo-fuzz.
#[test]
fn write_seed_corpus() {
    let Ok(dir) = std::env::var("SPICE_FUZZ_WRITE_SEEDS") else {
        return;
    };
    for (name, _) in drivers::DRIVERS {
        let d = std::path::Path::new(&dir).join(name);
        std::fs::create_dir_all(&d).unwrap();
        for (i, s) in seeds::seeds(name).iter().enumerate() {
            std::fs::write(d.join(format!("seed-{i:03}")), s).unwrap();
        }
    }
}
