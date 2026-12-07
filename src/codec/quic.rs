//! QUIC lossless image decoder (`SPICE_IMAGE_TYPE_QUIC`).
//!
//! QUIC is SPICE's adaptive Golomb-Rice image codec (derived from SFALIC). The
//! stream is a sequence of little-endian 32-bit words consumed MSB-first; it
//! starts with a five-word header (`"QUIC"` magic, version, [`ImageType`],
//! width, height) followed by the entropy-coded rows.
//!
//! This is a port of `quic.c` / `quic_tmpl.c` / `quic_family_tmpl.c` from
//! spice-common. All image types are decoded: [`ImageType::RGB32`] and
//! [`ImageType::RGB24`] (identical streams), [`ImageType::RGB16`] (5 bits per
//! channel, expanded to 8), [`ImageType::RGBA`] (colour plus a separately
//! modelled alpha channel) and [`ImageType::GRAY`] (replicated into B, G and R).
//!
//! Decoding never panics: truncated or corrupt input yields
//! [`Error::Codec`].

use crate::{Error, Pixmap, Result};

/// ASCII `"QUIC"` read as a little-endian word.
const MAGIC: u32 = 0x4349_5551;
/// Only version 0.0 exists.
const VERSION: u32 = 0;

/// Model evolution parameter (only 1, 3 and 5 are valid; SPICE uses 3).
const DEF_EVOL: usize = 3;
/// Codeword length limit.
const DEF_MAX_CLEN: u32 = 26;
/// Target wait-mask index.
const DEF_WMI_MAX: u32 = 6;
/// Symbols to code before raising the wait-mask index.
const DEF_WMI_NEXT: u32 = 2048;
/// Number of MELCODE states used by the run-length coder.
const MELC_STATES: usize = 32;

/// `BPPMASK[i]` has the `i` least significant bits set.
const fn bppmask(i: u32) -> u32 {
    if i >= 32 { u32::MAX } else { (1u32 << i) - 1 }
}

#[rustfmt::skip]
const TABRAND_CHAOS: [u32; 256] = [
    0x02c57542, 0x35427717, 0x2f5a2153, 0x9244f155, 0x7bd26d07, 0x354c6052, 0x57329b28, 0x2993868e,
    0x6cd8808c, 0x147b46e0, 0x99db66af, 0xe32b4cac, 0x1b671264, 0x9d433486, 0x62a4c192, 0x06089a4b,
    0x9e3dce44, 0xdaabee13, 0x222425ea, 0xa46f331d, 0xcd589250, 0x8bb81d7f, 0xc8b736b9, 0x35948d33,
    0xd7ac7fd0, 0x5fbe2803, 0x2cfbc105, 0x013dbc4e, 0x7a37820f, 0x39f88e9e, 0xedd58794, 0xc5076689,
    0xfcada5a4, 0x64c2f46d, 0xb3ba3243, 0x8974b4f9, 0x5a05aebd, 0x20afcd00, 0x39e2b008, 0x88a18a45,
    0x600bde29, 0xf3971ace, 0xf37b0a6b, 0x7041495b, 0x70b707ab, 0x06beffbb, 0x4206051f, 0xe13c4ee3,
    0xc1a78327, 0x91aa067c, 0x8295f72a, 0x732917a6, 0x1d871b4d, 0x4048f136, 0xf1840e7e, 0x6a6048c1,
    0x696cb71a, 0x7ff501c3, 0x0fc6310b, 0x57e0f83d, 0x8cc26e74, 0x11a525a2, 0x946934c7, 0x7cd888f0,
    0x8f9d8604, 0x4f86e73b, 0x04520316, 0xdeeea20c, 0xf1def496, 0x67687288, 0xf540c5b2, 0x22401484,
    0x3478658a, 0xc2385746, 0x01979c2c, 0x5dad73c8, 0x0321f58b, 0xf0fedbee, 0x92826ddf, 0x284bec73,
    0x5b1a1975, 0x03df1e11, 0x20963e01, 0xa17cf12b, 0x740d776e, 0xa7a6bf3c, 0x01b5cce4, 0x1118aa76,
    0xfc6fac0a, 0xce927e9b, 0x00bf2567, 0x806f216c, 0xbca69056, 0x795bd3e9, 0xc9dc4557, 0x8929b6c2,
    0x789d52ec, 0x3f3fbf40, 0xb9197368, 0xa38c15b5, 0xc3b44fa8, 0xca8333b0, 0xb7e8d590, 0xbe807feb,
    0xbf5f8360, 0xd99e2f5c, 0x372928e1, 0x7c757c4c, 0x0db5b154, 0xc01ede02, 0x1fc86e78, 0x1f3985be,
    0xb4805c77, 0x00c880fa, 0x974c1b12, 0x35ab0214, 0xb2dc840d, 0x5b00ae37, 0xd313b026, 0xb260969d,
    0x7f4c8879, 0x1734c4d3, 0x49068631, 0xb9f6a021, 0x6b863e6f, 0xcee5debf, 0x29f8c9fb, 0x53dd6880,
    0x72b61223, 0x1f67a9fd, 0x0a0f6993, 0x13e59119, 0x11cca12e, 0xfe6b6766, 0x16b6effc, 0x97918fc4,
    0xc2b8a563, 0x94f2f741, 0x0bfa8c9a, 0xd1537ae8, 0xc1da349c, 0x873c60ca, 0x95005b85, 0x9b5c080e,
    0xbc8abbd9, 0xe1eab1d2, 0x6dac9070, 0x4ea9ebf1, 0xe0cf30d4, 0x1ef5bd7b, 0xd161043e, 0x5d2fa2e2,
    0xff5d3cae, 0x86ed9f87, 0x2aa1daa1, 0xbd731a34, 0x9e8f4b22, 0xb1c2c67a, 0xc21758c9, 0xa182215d,
    0xccb01948, 0x8d168df7, 0x04238cfe, 0x368c3dbc, 0x0aeadca5, 0xbad21c24, 0x0a71fee5, 0x9fc5d872,
    0x54c152c6, 0xfc329483, 0x6783384a, 0xeddb3e1c, 0x65f90e30, 0x884ad098, 0xce81675a, 0x4b372f7d,
    0x68bf9a39, 0x43445f1e, 0x40f8d8cb, 0x90d5acb6, 0x4cd07282, 0x349eeb06, 0x0c9d5332, 0x520b24ef,
    0x80020447, 0x67976491, 0x2f931ca3, 0xfe9b0535, 0xfcd30220, 0x61a9e6cc, 0xa487d8d7, 0x3f7c5dd1,
    0x7d0127c5, 0x48f51d15, 0x60dea871, 0xc9a91cb7, 0x58b53bb3, 0x9d5e0b2d, 0x624a78b4, 0x30dbee1b,
    0x9bdf22e7, 0x1df5c299, 0x2d5643a7, 0xf4dd35ff, 0x03ca8fd6, 0x53b47ed8, 0x6f2c19aa, 0xfeb0c1f4,
    0x49e54438, 0x2f2577e6, 0xbf876969, 0x72440ea9, 0xfa0bafb8, 0x74f5b3a0, 0x7dd357cd, 0x89ce1358,
    0x6ef2cdda, 0x1e7767f3, 0xa6be9fdb, 0x4f5f88f8, 0xba994a3a, 0x08ca6b65, 0xe0893818, 0x9e00a16a,
    0xf42bfc8f, 0x9972eedc, 0x749c8b51, 0x32c05f5e, 0xd706805f, 0x6bfbb7cf, 0xd9210a10, 0x31a1db97,
    0x923a9559, 0x37a7a1f6, 0x059f8861, 0xca493e62, 0x65157e81, 0x8f6467dd, 0xab85ff9f, 0x9331aff2,
    0x8616b9f5, 0xedbd5695, 0xee7e29b1, 0x313ac44f, 0xb903112f, 0x432ef649, 0xdc0a36c0, 0x61cf2bba,
    0x81474925, 0xa8b6c7ad, 0xee5931de, 0xb2f8158d, 0x59fb7409, 0x2e3dfaed, 0x9af25a3f, 0xe1fed4d5,
];

/// `wm_trigger` per wait-mask index, for each evolution (1, 3, 5).
const BEST_TRIG_TAB: [[u32; 11]; 3] = [
    [550, 900, 800, 700, 500, 350, 300, 200, 180, 180, 160],
    [110, 550, 900, 800, 550, 400, 350, 250, 140, 160, 140],
    [100, 120, 550, 900, 700, 500, 400, 300, 220, 250, 160],
];

/// MELCODE run-length exponents per state.
const J: [u32; MELC_STATES] = [
    0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 9, 10, 11, 12, 13,
    14, 15,
];

/// QUIC image type (the third header word).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageType(pub u32);

impl ImageType {
    /// Invalid / unset.
    pub const INVALID: ImageType = ImageType(0);
    /// 8-bit grayscale.
    pub const GRAY: ImageType = ImageType(1);
    /// 15-bit `x1r5g5b5`.
    pub const RGB16: ImageType = ImageType(2);
    /// 24-bit BGR.
    pub const RGB24: ImageType = ImageType(3);
    /// 32-bit BGRX.
    pub const RGB32: ImageType = ImageType(4);
    /// 32-bit BGRA (alpha coded as a fourth channel).
    pub const RGBA: ImageType = ImageType(5);
}

/// Parsed QUIC stream header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Image type.
    pub image_type: ImageType,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

fn err(msg: &str) -> Error {
    Error::codec(format!("quic: {msg}"))
}

fn truncated() -> Error {
    err("truncated stream")
}

// ---------------------------------------------------------------------------
// Golomb code family tables (`family_init`).

/// Per-bpc Golomb-Rice code family, computed at compile time.
struct Family {
    bpc: u32,
    n_gr_codewords: [u32; 8],
    not_gr_cwlen: [u32; 8],
    not_gr_prefixmask: [u32; 8],
    not_gr_suffixlen: [u32; 8],
    golomb_code_len: [[u32; 8]; 256],
    /// L-to-U translation; entries beyond `2^bpc - 1` stay zero, as in C.
    xlat_l2u: [u8; 256],
}

const fn ceil_log_2(val: u32) -> u32 {
    if val <= 1 {
        return 0;
    }
    let mut result = 1;
    let mut v = val - 1;
    v >>= 1;
    while v != 0 {
        result += 1;
        v >>= 1;
    }
    result
}

impl Family {
    const fn new(bpc: u32, limit: u32) -> Family {
        let mut f = Family {
            bpc,
            n_gr_codewords: [0; 8],
            not_gr_cwlen: [0; 8],
            not_gr_prefixmask: [0; 8],
            not_gr_suffixlen: [0; 8],
            golomb_code_len: [[0; 8]; 256],
            xlat_l2u: [0; 256],
        };
        let mut l = 0;
        while l < bpc as usize {
            let mut altprefixlen = limit - bpc;
            if altprefixlen > bppmask(bpc - l as u32) {
                altprefixlen = bppmask(bpc - l as u32);
            }
            let altcodewords = bppmask(bpc) + 1 - (altprefixlen << l);
            f.n_gr_codewords[l] = altprefixlen << l;
            f.not_gr_suffixlen[l] = ceil_log_2(altcodewords);
            f.not_gr_cwlen[l] = altprefixlen + f.not_gr_suffixlen[l];
            f.not_gr_prefixmask[l] = bppmask(32 - altprefixlen);
            let mut b = 0;
            while b < 256 {
                f.golomb_code_len[b][l] = if (b as u32) < f.n_gr_codewords[l] {
                    ((b as u32) >> l) + l as u32 + 1
                } else {
                    f.not_gr_cwlen[l]
                };
                b += 1;
            }
            l += 1;
        }
        let mask = bppmask(bpc);
        let mut s = 0;
        while s <= mask {
            f.xlat_l2u[s as usize] = if s & 1 != 0 {
                (mask - (s >> 1)) as u8
            } else {
                (s >> 1) as u8
            };
            s += 1;
        }
        f
    }

    /// Decodes one codeword with code `l` from the top of `bits`; returns the
    /// value (truncated to a byte, as C does) and the codeword length.
    #[inline]
    fn golomb_decode(&self, l: usize, bits: u32) -> (u8, u32) {
        if bits > self.not_gr_prefixmask[l] {
            let zeroprefix = bits.leading_zeros();
            let cwlen = zeroprefix + 1 + l as u32;
            let v = (zeroprefix << l) | ((bits >> (32 - cwlen)) & bppmask(l as u32));
            (v as u8, cwlen)
        } else {
            let cwlen = self.not_gr_cwlen[l];
            let v = self.n_gr_codewords[l]
                + ((bits >> (32 - cwlen)) & bppmask(self.not_gr_suffixlen[l]));
            (v as u8, cwlen)
        }
    }

    #[inline]
    fn mask(&self) -> u32 {
        bppmask(self.bpc)
    }
}

static FAMILY_8BPC: Family = Family::new(8, DEF_MAX_CLEN);
static FAMILY_5BPC: Family = Family::new(5, DEF_MAX_CLEN);

// ---------------------------------------------------------------------------
// Bit reader.

struct Reader<'a> {
    words: &'a [u8],
    /// Index (in words) of the next word to load.
    next: usize,
    io_word: u32,
    io_next_word: u32,
    io_available_bits: u32,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        let mut r = Reader {
            words: data,
            next: 0,
            io_word: 0,
            io_next_word: 0,
            io_available_bits: 0,
        };
        r.read_word()?;
        r.io_word = r.io_next_word;
        Ok(r)
    }

    /// Number of whole words in the input.
    fn total_words(&self) -> usize {
        self.words.len() / 4
    }

    fn read_word(&mut self) -> Result<()> {
        let start = self.next.checked_mul(4).ok_or_else(truncated)?;
        let w = self.words.get(start..start + 4).ok_or_else(truncated)?;
        self.io_next_word = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        self.next += 1;
        Ok(())
    }

    /// `decode_eatbits`: consumes `len` (1..=31) bits.
    #[inline]
    fn eat(&mut self, len: u32) -> Result<()> {
        debug_assert!(len > 0 && len < 32);
        self.io_word = self.io_word.checked_shl(len).unwrap_or(0);
        if self.io_available_bits >= len {
            self.io_available_bits -= len;
            self.io_word |= self
                .io_next_word
                .checked_shr(self.io_available_bits)
                .unwrap_or(0);
            return Ok(());
        }
        let delta = len - self.io_available_bits;
        self.io_word |= self.io_next_word.checked_shl(delta).unwrap_or(0);
        self.read_word()?;
        self.io_available_bits = 32 - delta;
        self.io_word |= self
            .io_next_word
            .checked_shr(self.io_available_bits)
            .unwrap_or(0);
        Ok(())
    }

    fn eat32(&mut self) -> Result<()> {
        self.eat(16)?;
        self.eat(16)
    }

    /// Returns the current 32-bit word and consumes it.
    fn take32(&mut self) -> Result<u32> {
        let w = self.io_word;
        self.eat32()?;
        Ok(w)
    }
}

// ---------------------------------------------------------------------------
// Adaptive model state.

#[derive(Clone)]
struct State {
    waitcnt: u32,
    tabrand_seed: u32,
    wm_trigger: u32,
    wmidx: u32,
    wmileft: u32,
    melcstate: usize,
    melclen: u32,
    melcorder: u32,
}

impl State {
    fn new() -> State {
        let mut s = State {
            waitcnt: 0,
            tabrand_seed: 0xff,
            wm_trigger: 0,
            wmidx: 0,
            wmileft: DEF_WMI_NEXT,
            melcstate: 0,
            melclen: J[0],
            melcorder: 1 << J[0],
        };
        s.set_wm_trigger();
        s
    }

    fn set_wm_trigger(&mut self) {
        let wm = self.wmidx.min(10) as usize;
        self.wm_trigger = BEST_TRIG_TAB[DEF_EVOL / 2][wm];
    }

    #[inline]
    fn tabrand(&mut self) -> u32 {
        self.tabrand_seed = self.tabrand_seed.wrapping_add(1);
        TABRAND_CHAOS[(self.tabrand_seed & 0xff) as usize]
    }

    /// `decode_state_run`: reads a run length; errors if it exceeds `max`.
    fn decode_run(&mut self, rd: &mut Reader<'_>, max: usize) -> Result<usize> {
        let mut runlen: usize = 0;
        loop {
            // Number of leading ones in the input, up to 8.
            let temp = (!(rd.io_word >> 24) as u8).leading_zeros();
            for _ in 0..temp {
                runlen = runlen.saturating_add(self.melcorder as usize);
                if self.melcstate < MELC_STATES - 1 {
                    self.melcstate += 1;
                    self.melclen = J[self.melcstate];
                    self.melcorder = 1 << self.melclen;
                }
            }
            if runlen > max {
                return Err(err("run length past end of row"));
            }
            if temp != 8 {
                rd.eat(temp + 1)?;
                break;
            }
            rd.eat(8)?;
        }
        if self.melclen != 0 {
            runlen += (rd.io_word >> (32 - self.melclen)) as usize;
            rd.eat(self.melclen)?;
        }
        if self.melcstate > 0 {
            self.melcstate -= 1;
            self.melclen = J[self.melcstate];
            self.melcorder = 1 << self.melclen;
        }
        if runlen > max {
            return Err(err("run length past end of row"));
        }
        Ok(runlen)
    }
}

#[derive(Clone, Copy)]
struct Bucket {
    bestcode: u32,
    counters: [u32; 8],
}

/// One colour channel: its bucket model and the previous/current row of
/// decorrelated values.
struct Channel {
    /// `correlate_row` with C's index `-1` stored at position 0.
    corr: Vec<u8>,
    buckets: Vec<Bucket>,
    /// Maps a context value (masked to `2^bpc`) to a bucket index.
    bucket_of: Vec<u8>,
    level_mask: usize,
}

impl Channel {
    /// `find_model_params` + `fill_model_structures` + `encoder_reset_channels`.
    fn new(width: usize, bpc: u32) -> Channel {
        let levels: u32 = 1 << bpc;
        // DEFevol == 3: buckets of 1, 2, 4, 8, ... contexts.
        let (rep_first, first_size, rep_next, mul_size) = (1u32, 1u32, 1u32, 2u32);
        let mut bucket_of = vec![0u8; levels as usize];
        let mut nbuckets = 0usize;
        let mut repcntr = rep_first + 1;
        let mut bsize = first_size;
        let mut bend = 0u32;
        loop {
            let bstart = if nbuckets > 0 { bend + 1 } else { 0 };
            repcntr -= 1;
            if repcntr == 0 {
                repcntr = rep_next;
                bsize *= mul_size;
            }
            bend = bstart + bsize - 1;
            if bend + bsize >= levels {
                bend = levels - 1;
            }
            for slot in &mut bucket_of[bstart as usize..=bend as usize] {
                *slot = nbuckets as u8;
            }
            nbuckets += 1;
            if bend >= levels - 1 {
                break;
            }
        }
        Channel {
            corr: vec![0; width + 1],
            buckets: vec![
                Bucket {
                    bestcode: bpc - 1,
                    counters: [0; 8],
                };
                nbuckets
            ],
            bucket_of,
            level_mask: levels as usize - 1,
        }
    }

    #[inline]
    fn bucket_idx(&self, val: u8) -> usize {
        self.bucket_of[val as usize & self.level_mask] as usize
    }

    /// Best code for the context at C index `i - 1` (our index `i`).
    #[inline]
    fn bestcode(&self, ctx: u8) -> usize {
        self.buckets[self.bucket_idx(ctx)].bestcode as usize
    }

    /// `update_model`: account `curval` in the bucket selected by `ctx`.
    fn update_model(&mut self, fam: &Family, wm_trigger: u32, ctx: u8, curval: u8) {
        let idx = self.bucket_idx(ctx);
        let bucket = &mut self.buckets[idx];
        let bpp = fam.bpc as usize;
        let lens = &fam.golomb_code_len[curval as usize];
        let mut bestcode = bpp - 1;
        bucket.counters[bestcode] += lens[bestcode];
        let mut bestcodelen = bucket.counters[bestcode];
        for i in (0..bpp - 1).rev() {
            bucket.counters[i] += lens[i];
            let ith = bucket.counters[i];
            if ith < bestcodelen {
                bestcode = i;
                bestcodelen = ith;
            }
        }
        bucket.bestcode = bestcode as u32;
        if bestcodelen > wm_trigger {
            for c in &mut bucket.counters[..bpp] {
                *c >>= 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Row decoding (`quic_tmpl.c`), generic over the number of interleaved
// channels `N` sharing one `State` (3 for RGB, 1 for gray/alpha).

struct RowCtx<'a, 'r> {
    rd: &'a mut Reader<'r>,
    fam: &'static Family,
    state: &'a mut State,
    chans: &'a mut [Channel],
}

impl RowCtx<'_, '_> {
    #[inline]
    fn update_model<const N: usize>(&mut self, index: usize) {
        // C: update_model(find_bucket(corr[index - 1]), corr[index]).
        let trig = self.state.wm_trigger;
        for ch in self.chans[..N].iter_mut() {
            let ctx = ch.corr[index];
            let cur = ch.corr[index + 1];
            ch.update_model(self.fam, trig, ctx, cur);
        }
    }

    /// Decodes one symbol for channel `c` at pixel `i`; stores the correlate
    /// value and returns the translated (U) value.
    #[inline]
    fn symbol(&mut self, c: usize, i: usize) -> Result<u32> {
        let ch = &mut self.chans[c];
        let l = ch.bestcode(ch.corr[i]);
        let (v, len) = self.fam.golomb_decode(l, self.rd.io_word);
        ch.corr[i + 1] = v;
        self.rd.eat(len)?;
        Ok(u32::from(self.fam.xlat_l2u[v as usize]))
    }

    /// Model bookkeeping after pixel 0 of a segment.
    fn after_first<const N: usize>(&mut self, waitmask: u32) -> u32 {
        if self.state.waitcnt > 0 {
            self.state.waitcnt -= 1;
        } else {
            self.state.waitcnt = self.state.tabrand() & waitmask;
            self.update_model::<N>(0);
        }
        self.state.waitcnt
    }

    fn row0_seg<const N: usize>(
        &mut self,
        cur: &mut [u8],
        mut i: usize,
        end: usize,
        waitmask: u32,
    ) -> Result<()> {
        let mask = self.fam.mask();
        let mut stopidx;
        if i == 0 {
            for (c, v) in cur[..N].iter_mut().enumerate() {
                *v = (self.symbol(c, 0)? & mask) as u8;
            }
            let w = self.after_first::<N>(waitmask);
            i = 1;
            stopidx = i + w as usize;
        } else {
            stopidx = i + self.state.waitcnt as usize;
        }
        while stopidx < end {
            while i <= stopidx {
                for c in 0..N {
                    let a = u32::from(cur[(i - 1) * N + c]);
                    cur[i * N + c] = ((self.symbol(c, i)? + a) & mask) as u8;
                }
                i += 1;
            }
            self.update_model::<N>(stopidx);
            stopidx = i + (self.state.tabrand() & waitmask) as usize;
        }
        while i < end {
            for c in 0..N {
                let a = u32::from(cur[(i - 1) * N + c]);
                cur[i * N + c] = ((self.symbol(c, i)? + a) & mask) as u8;
            }
            i += 1;
        }
        self.state.waitcnt = (stopidx - end) as u32;
        Ok(())
    }

    #[inline]
    fn decode_pixel<const N: usize>(
        &mut self,
        prev: &[u8],
        cur: &mut [u8],
        i: usize,
    ) -> Result<()> {
        let mask = self.fam.mask();
        for c in 0..N {
            let a = u32::from(cur[(i - 1) * N + c]);
            let b = u32::from(prev[i * N + c]);
            cur[i * N + c] = ((self.symbol(c, i)? + ((a + b) >> 1)) & mask) as u8;
        }
        Ok(())
    }

    #[inline]
    fn same<const N: usize>(row: &[u8], x: usize, y: usize) -> bool {
        row[x * N..x * N + N] == row[y * N..y * N + N]
    }

    fn row_seg<const N: usize>(
        &mut self,
        prev: &[u8],
        cur: &mut [u8],
        mut i: usize,
        end: usize,
    ) -> Result<()> {
        let mask = self.fam.mask();
        let waitmask = bppmask(self.state.wmidx);
        let mut stopidx;
        let mut run_index = 0usize;
        if i == 0 {
            for c in 0..N {
                let b = u32::from(prev[c]);
                cur[c] = ((self.symbol(c, 0)? + b) & mask) as u8;
            }
            let w = self.after_first::<N>(waitmask);
            i = 1;
            stopidx = i + w as usize;
        } else {
            stopidx = i + self.state.waitcnt as usize;
        }
        loop {
            let rle_pred = |cur: &[u8], i: usize, run_index: usize| {
                Self::same::<N>(prev, i - 1, i)
                    && run_index != i
                    && i > 2
                    && Self::same::<N>(cur, i - 1, i - 2)
            };
            let mut run = false;
            'segs: while stopidx < end {
                while i <= stopidx {
                    if rle_pred(cur, i, run_index) {
                        run = true;
                        break 'segs;
                    }
                    self.decode_pixel::<N>(prev, cur, i)?;
                    i += 1;
                }
                self.update_model::<N>(stopidx);
                stopidx = i + (self.state.tabrand() & waitmask) as usize;
            }
            if !run {
                while i < end {
                    if rle_pred(cur, i, run_index) {
                        run = true;
                        break;
                    }
                    self.decode_pixel::<N>(prev, cur, i)?;
                    i += 1;
                }
            }
            if !run {
                self.state.waitcnt = (stopidx - end) as u32;
                return Ok(());
            }
            // do_run: the correlate row is intentionally left untouched for
            // the run pixels (it keeps the previous row's values), as in C.
            self.state.waitcnt = (stopidx - i) as u32;
            run_index = i;
            let run_len = self.state.decode_run(self.rd, end - i)?;
            for _ in 0..run_len {
                cur.copy_within((i - 1) * N..i * N, i * N);
                i += 1;
            }
            if i == end {
                return Ok(());
            }
            stopidx = i + self.state.waitcnt as usize;
        }
    }

    /// `uncompress_row0` / `uncompress_row`: wait-mask segmentation.
    fn row<const N: usize>(
        &mut self,
        prev: Option<&[u8]>,
        cur: &mut [u8],
        width: usize,
    ) -> Result<()> {
        // C index -1 of the correlate row: 0 on the first row, else the
        // first value of the previous row.
        for ch in self.chans[..N].iter_mut() {
            ch.corr[0] = if prev.is_some() { ch.corr[1] } else { 0 };
        }
        let mut pos = 0usize;
        let mut width = width;
        while DEF_WMI_MAX > self.state.wmidx && self.state.wmileft as usize <= width {
            let left = self.state.wmileft as usize;
            if left > 0 {
                match prev {
                    None => self.row0_seg::<N>(cur, pos, pos + left, bppmask(self.state.wmidx))?,
                    Some(p) => self.row_seg::<N>(p, cur, pos, pos + left)?,
                }
                pos += left;
                width -= left;
            }
            self.state.wmidx += 1;
            self.state.set_wm_trigger();
            self.state.wmileft = DEF_WMI_NEXT;
        }
        if width > 0 {
            match prev {
                None => self.row0_seg::<N>(cur, pos, pos + width, bppmask(self.state.wmidx))?,
                Some(p) => self.row_seg::<N>(p, cur, pos, pos + width)?,
            }
            if DEF_WMI_MAX > self.state.wmidx {
                self.state.wmileft -= width as u32;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Public API.

fn read_header(rd: &mut Reader<'_>) -> Result<Header> {
    if rd.take32()? != MAGIC {
        return Err(err("bad magic"));
    }
    if rd.take32()? != VERSION {
        return Err(err("unsupported version"));
    }
    let image_type = ImageType(rd.take32()?);
    let width = rd.take32()?;
    let height = rd.take32()?;
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(err("invalid size"));
    }
    Ok(Header {
        image_type,
        width,
        height,
    })
}

/// Parses only the QUIC header (useful to validate dimensions against the
/// image descriptor before decoding).
pub fn header(data: &[u8]) -> Result<Header> {
    read_header(&mut Reader::new(data)?)
}

/// Decodes a QUIC stream (the bytes following SPICE's `data_size` field) into
/// a top-down BGRA [`Pixmap`].
///
/// Trailing bytes that do not form a whole 32-bit word are ignored, as in the
/// C decoder.
pub fn decode(data: &[u8]) -> Result<Pixmap> {
    decode_counted(data).map(|(p, _)| p)
}

/// Decodes and also returns the number of 32-bit words consumed.
fn decode_counted(data: &[u8]) -> Result<(Pixmap, usize)> {
    let mut rd = Reader::new(data)?;
    let hdr = read_header(&mut rd)?;
    let (channels, fam): (usize, &'static Family) = match hdr.image_type {
        ImageType::GRAY => (1, &FAMILY_8BPC),
        ImageType::RGB16 => (3, &FAMILY_5BPC),
        ImageType::RGB24 | ImageType::RGB32 => (3, &FAMILY_8BPC),
        ImageType::RGBA => (4, &FAMILY_8BPC),
        t => return Err(Error::unsupported(format!("quic: image type {}", t.0))),
    };
    // The first row is entirely Golomb codewords (at least one bit per pixel
    // and channel) and every later row starts with one per channel, so
    // `(width + height - 1) * channels` bits are needed at minimum. This
    // bounds the allocation by the input size.
    let bits = (rd.total_words() as u64) * 32;
    let min_bits = (u64::from(hdr.width) + u64::from(hdr.height) - 1) * channels as u64;
    if min_bits > bits {
        return Err(truncated());
    }
    let mut out = Pixmap::new(hdr.width, hdr.height).ok_or_else(|| err("image too large"))?;
    let width = hdr.width as usize;

    let mut rgb_state = State::new();
    let mut alpha_state = State::new();
    let mut chans: Vec<Channel> = (0..channels)
        .map(|_| Channel::new(width, fam.bpc))
        .collect();
    let color_n = if channels == 1 { 1 } else { 3 };
    let mut prev = vec![0u8; width * color_n];
    let mut cur = vec![0u8; width * color_n];
    let (mut prev_a, mut cur_a) = if channels == 4 {
        (vec![0u8; width], vec![0u8; width])
    } else {
        (Vec::new(), Vec::new())
    };

    for y in 0..hdr.height {
        let p = if y == 0 { None } else { Some(prev.as_slice()) };
        let (color, alpha) = chans.split_at_mut(color_n);
        let mut ctx = RowCtx {
            rd: &mut rd,
            fam,
            state: &mut rgb_state,
            chans: color,
        };
        if color_n == 3 {
            ctx.row::<3>(p, &mut cur, width)?;
        } else {
            ctx.row::<1>(p, &mut cur, width)?;
        }
        if channels == 4 {
            let pa = if y == 0 {
                None
            } else {
                Some(prev_a.as_slice())
            };
            let mut ctx = RowCtx {
                rd: &mut rd,
                fam,
                state: &mut alpha_state,
                chans: alpha,
            };
            ctx.row::<1>(pa, &mut cur_a, width)?;
        }

        let row = out.row_mut(y);
        match hdr.image_type {
            ImageType::GRAY => {
                for (px, &v) in row.as_chunks_mut::<4>().0.iter_mut().zip(&cur) {
                    *px = [v, v, v, 0xff];
                }
            }
            ImageType::RGB16 => {
                let x = |v: u8| (v << 3) | (v >> 2);
                for (px, s) in row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(cur.as_chunks::<3>().0)
                {
                    *px = [x(s[2]), x(s[1]), x(s[0]), 0xff];
                }
            }
            ImageType::RGBA => {
                for ((px, s), &a) in row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(cur.as_chunks::<3>().0)
                    .zip(&cur_a)
                {
                    *px = [s[2], s[1], s[0], a];
                }
            }
            _ => {
                for (px, s) in row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(cur.as_chunks::<3>().0)
                {
                    *px = [s[2], s[1], s[0], 0xff];
                }
            }
        }
        core::mem::swap(&mut prev, &mut cur);
        if channels == 4 {
            core::mem::swap(&mut prev_a, &mut cur_a);
        }
    }
    let consumed = rd.next;
    Ok((out, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/testdata/quic/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn family_tables() {
        // Spot-check against values computed by the C family_init.
        assert_eq!(FAMILY_8BPC.n_gr_codewords[0], 18);
        assert_eq!(FAMILY_8BPC.not_gr_cwlen[0], 18 + 8);
        assert_eq!(FAMILY_8BPC.n_gr_codewords[7], 128);
        assert_eq!(FAMILY_5BPC.n_gr_codewords[0], 21);
        assert_eq!(FAMILY_5BPC.not_gr_suffixlen[0], 4);
        assert_eq!(FAMILY_5BPC.xlat_l2u[1], 31);
        assert_eq!(FAMILY_5BPC.xlat_l2u[32], 0);
        assert_eq!(FAMILY_8BPC.xlat_l2u[255], 128);
    }

    #[test]
    fn bucket_layout() {
        let c = Channel::new(1, 8);
        assert_eq!(c.buckets.len(), 8);
        assert_eq!(c.bucket_of[0], 0);
        assert_eq!(c.bucket_of[2], 1);
        assert_eq!(c.bucket_of[127], 7);
        assert_eq!(c.bucket_of[255], 7);
        let c = Channel::new(1, 5);
        assert_eq!(c.buckets.len(), 5);
        assert_eq!(c.bucket_of[31], 4);
    }

    #[test]
    fn test1_rgb24_matches_reference() {
        let data = load("test1.quic");
        let h = header(&data).unwrap();
        assert_eq!(h.image_type, ImageType::RGB24);
        let (img, used) = decode_counted(&data).unwrap();
        assert_eq!((img.width, img.height), (59, 24));
        assert_eq!(used, data.len() / 4, "must consume the whole stream");
        assert_eq!(img.data, load("test1.bgra"));
    }

    /// `test{2,3,4}.bgra` were produced by spice-common's C `quic_decode`
    /// (RGB16 decoded as RGB32, gray replicated, alpha forced to 0xff for the
    /// opaque types), so these compare against the reference implementation.
    #[test]
    fn test2_to_4_match_c_reference() {
        for (name, ty, w, h) in [
            ("test2", ImageType::RGB16, 87, 17),
            ("test3", ImageType::GRAY, 87, 29),
            ("test4", ImageType::RGBA, 94, 82),
        ] {
            let data = load(&format!("{name}.quic"));
            assert_eq!(header(&data).unwrap().image_type, ty, "{name}");
            let (img, used) = decode_counted(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((img.width, img.height), (w, h), "{name}");
            assert_eq!(
                used,
                data.len() / 4,
                "{name}: must consume the whole stream"
            );
            assert!(
                img.data == load(&format!("{name}.bgra")),
                "{name}: pixels differ"
            );
        }
    }

    #[test]
    fn truncated_inputs_error() {
        for name in ["test1.quic", "test2.quic", "test3.quic", "test4.quic"] {
            let data = load(name);
            // Every proper prefix that drops at least one whole word fails.
            for len in (0..data.len() - 3).step_by(7.max(data.len() / 400)) {
                assert!(decode(&data[..len]).is_err(), "{name} len {len}");
            }
        }
    }

    #[test]
    fn bad_headers() {
        assert!(decode(&[]).is_err());
        assert!(decode(b"QUI").is_err());
        let mut d = load("test1.quic");
        d[0] ^= 1;
        assert!(decode(&d).is_err());
        let mut d = load("test1.quic");
        d[4] = 1; // version
        assert!(decode(&d).is_err());
        let mut d = load("test1.quic");
        d[8] = 9; // type
        assert!(matches!(decode(&d), Err(Error::Unsupported(_))));
        let mut d = load("test1.quic");
        d[12..16].copy_from_slice(&0u32.to_le_bytes());
        assert!(decode(&d).is_err());
        let mut d = load("test1.quic");
        d[12..16].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
        assert!(decode(&d).is_err());
    }

    #[test]
    fn fuzz_mutations_never_panic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let files: Vec<Vec<u8>> = ["test1.quic", "test2.quic", "test3.quic", "test4.quic"]
            .iter()
            .map(|n| load(n))
            .collect();
        for iter in 0..3000 {
            let mut d = files[iter % files.len()].clone();
            let flips = 1 + rnd() % 8;
            for _ in 0..flips {
                let pos = rnd() as usize % d.len();
                // Mostly mutate the body; header mutations hit early errors.
                d[pos] ^= 1 << (rnd() % 8);
            }
            if rnd() % 4 == 0 {
                let cut = rnd() as usize % d.len();
                d.truncate(cut);
            }
            let _ = decode(&d);
        }
    }

    #[test]
    fn garbage_bodies_never_panic() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for iter in 0..2000u32 {
            let ty = 1 + iter % 5;
            let w = 1 + (rnd() % 64) as u32;
            let h = 1 + (rnd() % 64) as u32;
            let mut d = Vec::new();
            for v in [MAGIC, VERSION, ty, w, h] {
                d.extend_from_slice(&v.to_le_bytes());
            }
            let n = rnd() % 2048;
            // Bias towards runs of zero/one bits, which drive the RLE path.
            let fill = rnd() % 3;
            for _ in 0..n {
                d.push(match fill {
                    0 => rnd() as u8,
                    1 => 0xff,
                    _ => (rnd() as u8) & 0x81,
                });
            }
            let _ = decode(&d);
        }
    }
}
