//! DGXP v1 stores rectangle endpoints and a fixed-size guide per member.
//! DGXT ranked stores a bitmap. DGXT rectangles stores endpoints and a raw
//! or compressed bitmap. Count and length streams either follow all region
//! bodies or immediately precede their own run of bundles.
//! A row covers 512 regions in DGXP v1 or 256 in these DGXT layouts.
//! A CRC covers the fixed table and the bitmap or encoded guide. The group
//! index stores one absolute end per member after the memo or at EOF.
//! In six-byte rows the high stream-length bit signals coding the terminal
//! byte and body length. All rows in a member agree. DGXP v1 requires this
//! mode, DGXT rectangles allows it, and DGXT ranked keeps byte alignment.
//! Bit 14 of that length selects 64 bundles of eight regions in a v1 row.
//! Bit 13 places each bundled directory stream immediately before its
//! payload. Earlier readers reject these flags as oversized streams.
//! A set high bit in the first word of a DGXP member puts the fixed table
//! and CRC before the endpoints. Bit 30 on that word additionally selects
//! four-byte rows, each holding 20 payload-length and 10 stream-length
//! bits. These rows always use inline bundles and joint terminal coding.
use super::codec::{self, Alphabet, MAX_COUNT};
use super::{layered, rectangles};
use crate::packed::{
    RANKED_BITS,
    indexed::{
        model::{MAX, MODEL, Row},
        range::{Decoder, Encoder},
    },
};
use crate::{PlotInfo, group::HEADER_BYTES, invalid, read_u64};
use dg_xch_pos2::{
    ProofParams,
    compute::{allocate, check_cancelled},
    constants::NUM_CHALLENGE_SETS,
};
use rayon::prelude::*;
use std::io::{Read, Result, Seek, SeekFrom, Write};
use std::sync::{LazyLock, atomic::AtomicBool};

pub(super) const RUN: usize = 256;
const ROW: usize = 6;
const CHECKSUM: u64 = 4;
// The original member starts with an endpoint length of at most 64 MiB.
const FRONT: u32 = 1 << 31;
// Bit 30 of the first front row selects four-byte rows with a strength-
// specific length and count model. Older rows use six bytes.
const FITTED: u32 = 1 << 30;
const SHORT_ROW: usize = 4;
const SIZE_BITS: u32 = 20;
const MAX_BODY: usize = 8 * MAX_COUNT;
pub(super) const MAX_RUN: usize = 512;
const MAX_STREAM: usize = 4 + MAX_RUN * 8;
const JOINT: u16 = 1 << 15;
const BUNDLED: u16 = 1 << 14;
const INLINE: u16 = 1 << 13;
const FLAGS: u16 = JOINT | BUNDLED | INLINE;
const BUNDLE_RUN: usize = MAX_RUN / codec::BUNDLE;
// Each bundle contributes at most 8*MAX bytes minus one terminal.
// The stream needs ten bits and both high bits are reserved for flags.
const _: () = assert!(BUNDLE_RUN * (8 * MAX - 1) < 1 << SIZE_BITS);
const _: () = assert!(4 + 8 * BUNDLE_RUN < 1 << (30 - SIZE_BITS));
const _: () = assert!(MAX_STREAM < INLINE as usize);
const WORK: u64 = 1 << 19;
// A normal k28 run occupies about 212 KiB. Keep the window and all four
// selected bodies within WORK, even when the table is malformed.
const WINDOW: usize = 256 << 10;
const _: () = assert!(WINDOW + NUM_CHALLENGE_SETS * MAX_BODY <= WORK as usize);
static COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(128));
static RESIDUAL_COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(122));
static BUNDLE_COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(970));
static S3_COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(1010));
static S4_COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(1020));
static LENGTHS: LazyLock<Row> = LazyLock::new(|| Row::new(&[1, 5, 80, 165, 36, 2, 1]));

// An aligned terminal byte has s trailing zero bits. Its other bits apart
// from the first one are nearly uniform. Model the byte length relative to
// the prediction in half-bit units, conditioned on s. These fixed masses
// and centers were fitted to k28 strength-2 residuals. They cost no bytes
// per member. The integer curve is round(100000 * exp(-i² / 72)), so the
// wire format never depends on floating point or a runtime training file.
static TERMINALS: LazyLock<[Row; 8]> = LazyLock::new(|| {
    const CURVE: [u64; 30] = [
        100000, 98621, 94596, 88250, 80074, 70665, 60653, 50634, 41111, 32465, 24935, 18627, 13534,
        9563, 6573, 4394, 2857, 1806, 1111, 665, 387, 219, 120, 64, 34, 17, 8, 4, 2, 1,
    ];
    terminal_rows(3, 2, [-18, -17, -16, -14, -12, -11, -9, -7, -6], &CURVE)
});
// Weighted suffixes have longer tails. Model the distance in bits with
// round(100000 * exp(-i² / (2 * 11.5²))) and a literal escape at +/-10.
const WEIGHTED_CURVE: [u64; 57] = [
    100000, 99623, 98499, 96655, 94130, 90981, 87275, 83089, 78508, 73621, 68518, 63288, 58018,
    52785, 47663, 42713, 37989, 33533, 29377, 25542, 22041, 18876, 16043, 13534, 11330, 9414, 7763,
    6354, 5161, 4160, 3329, 2643, 2083, 1629, 1264, 974, 745, 565, 426, 318, 236, 174, 127, 92, 66,
    47, 34, 24, 16, 11, 8, 5, 4, 2, 2, 1, 1,
];
static WEIGHTED: LazyLock<[Row; 8]> =
    LazyLock::new(|| terminal_rows(10, 1, [-8, -7, -6, -5, -5, -4, -3, -2, -1], &WEIGHTED_CURVE));
// The length error for eight regions is about sqrt(8) times wider.
const BUNDLE_RADIUS: usize = 22;
static BUNDLE_TERMINALS: LazyLock<[Row; 8]> = LazyLock::new(|| {
    let curve: [u64; 169] = std::array::from_fn(|i| WEIGHTED_CURVE[(i + 1) / 3]);
    terminal_rows(
        BUNDLE_RADIUS,
        1,
        [-8, -7, -6, -5, -5, -4, -3, -2, -1],
        &curve,
    )
});

fn terminal_rows(radius: usize, scale: i32, centers: [i32; 9], curve: &[u64]) -> [Row; 8] {
    const MASS: [u64; 9] = [35, 80, 103, 114, 119, 122, 123, 124, 180];
    std::array::from_fn(|phase| {
        let mut weights = vec![0; (2 * radius + 1) * 256];
        for (symbol, w) in weights.iter_mut().enumerate() {
            let s = (symbol as u8).trailing_zeros() as usize;
            let delta = (symbol >> 8) as i32 - radius as i32;
            let distance = (scale * (8 * delta - phase as i32)).abs_diff(centers[s]);
            let density = curve.get(distance as usize).copied().unwrap_or(0);
            *w = (MASS[s] * density) << s.min(7);
        }
        Row::new(&weights)
    })
}

// Keep marker validation, list sizes and probability tables in one place
// for both directions. A row always spans the same logical regions.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum Coding {
    #[default]
    Aligned,
    Joint,
    Layered,
    Bundled(Option<u8>),
}

impl Coding {
    fn from_flags(flags: u16, rectangular: bool, layered: bool) -> Result<Self> {
        match flags {
            0 if !layered => Ok(Self::Aligned),
            JOINT if layered => Ok(Self::Layered),
            JOINT if rectangular => Ok(Self::Joint),
            f if f & !INLINE == JOINT | BUNDLED && layered => Ok(Self::Bundled(None)),
            _ => Err(invalid("unexpected ranked terminal coding")),
        }
    }
    fn flags(self) -> u16 {
        match self {
            Self::Aligned => 0,
            Self::Joint | Self::Layered => JOINT,
            Self::Bundled(_) => FLAGS,
        }
    }
    pub(super) fn joint(self) -> bool {
        self != Self::Aligned
    }
    fn layered(self) -> bool {
        matches!(self, Self::Layered | Self::Bundled(_))
    }
    pub(super) fn bundled(self) -> bool {
        matches!(self, Self::Bundled(_))
    }
    fn row_bytes(self) -> usize {
        if matches!(self, Self::Bundled(Some(_))) {
            SHORT_ROW
        } else {
            ROW
        }
    }
    fn width(self) -> usize {
        if self.bundled() { codec::BUNDLE } else { 1 }
    }
    fn run(self) -> usize {
        run_size(self.layered()) / self.width()
    }
    fn counts(self) -> &'static Row {
        match self {
            Self::Aligned => &COUNTS,
            Self::Joint | Self::Layered => &RESIDUAL_COUNTS,
            Self::Bundled(Some(3)) => &S3_COUNTS,
            Self::Bundled(Some(4)) => &S4_COUNTS,
            Self::Bundled(_) => &BUNDLE_COUNTS,
        }
    }
    fn radius(self) -> i32 {
        match self {
            Self::Bundled(_) => BUNDLE_RADIUS as i32,
            Self::Layered => 10,
            _ => 3,
        }
    }
    fn terminals(self, phase: usize) -> &'static Row {
        match self {
            Self::Bundled(_) => &BUNDLE_TERMINALS[phase],
            Self::Layered => &WEIGHTED[phase],
            _ => &TERMINALS[phase],
        }
    }
}

pub(super) fn run_size(layered: bool) -> usize {
    if layered { MAX_RUN } else { RUN }
}
fn runs(k: u8, layered: bool) -> usize {
    (1usize << (k - RANKED_BITS)) / run_size(layered)
}
fn size_range(k: u8, rectangular: bool, layered: bool) -> (u64, u64) {
    let map = codec::bitmap_len(k) as u64;
    let (least, most) = if layered {
        let wire = layered::wire_bytes(k) as u64;
        (wire, wire)
    } else if rectangular {
        (map / 2, map)
    } else {
        (map, map)
    };
    let run = run_size(layered);
    let n = runs(k, layered) as u64;
    let min_row = if layered && k == 28 { SHORT_ROW } else { ROW };
    (
        least
            + CHECKSUM
            + n * (min_row + 4 + if layered { BUNDLE_RUN } else { run }) as u64
            + if rectangular { 36 } else { 0 },
        most + CHECKSUM
            + n * (ROW + 4 + run * 8 + run * MAX_BODY) as u64
            + if rectangular {
                8 + (1u64 << (k - 2))
            } else {
                0
            },
    )
}

pub(crate) fn valid_index(
    k: u8,
    group_size: u16,
    payload: u64,
    index_bytes: u64,
    rectangular: bool,
    layered: bool,
) -> bool {
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) || group_size == 0 || layered && !rectangular
    {
        return false;
    }
    let (lo, hi) = size_range(k, rectangular, layered);
    let count = u64::from(group_size);
    index_bytes == count * 8 && (count * lo..=count * hi).contains(&payload)
}

// A list spans twice as many addresses as a DGXT indexed list. At typical occupancy
// the rank saves about 1.55 bits per value. A wrong estimate only changes
// the length code. Both tails have a literal escape.
fn estimate_bits(k: u8, n: usize, coding: Coding) -> usize {
    let shape = MODEL.list(k, n);
    // Residual counts and mean encoded lengths change with the number of
    // rectangles removed. Use integer fits to complete k28 bundle streams.
    let factor = match coding {
        Coding::Bundled(Some(2)) => 283,
        Coding::Bundled(Some(3)) => 269,
        Coding::Bundled(Some(4)) => 265,
        Coding::Layered | Coding::Bundled(_) => 256,
        _ => 284,
    };
    let delta = (factor * n + 256) / 512;
    8 * shape.bytes + shape.radix.ilog2() as usize + 8 - delta
        + if coding.bundled() {
            n * usize::from(codec::BUNDLE_BITS)
        } else {
            0
        }
}

#[derive(Default)]
pub(super) struct Writer {
    pub(super) coding: Coding,
    code: Encoder,
    streams: Vec<u8>,
    table: Vec<u8>,
    bytes: u32,
    count: usize,
    front: Option<u64>,
}
impl Writer {
    pub fn new(joint: bool) -> Self {
        Self {
            coding: if joint {
                Coding::Joint
            } else {
                Coding::Aligned
            },
            ..Self::default()
        }
    }

    pub(super) fn start_bundled(
        &mut self,
        output: &mut (impl Write + Seek),
        k: u8,
        strength: u8,
    ) -> Result<()> {
        let fitted = k == 28 && (2..=4).contains(&strength);
        self.coding = Coding::Bundled(fitted.then_some(strength));
        if k == 28 {
            // Reserve the fixed table in the existing encoder allocation.
            // Only this small block needs a backpatch after all runs finish.
            self.front = Some(output.stream_position()?);
            self.table.resize(
                self.coding.row_bytes() * runs(k, true) + CHECKSUM as usize,
                0,
            );
            output.write_all(&self.table)?;
            self.table.clear();
        }
        Ok(())
    }

    pub fn push(&mut self, k: u8, n: usize, stored: usize, terminal: Option<u8>) -> Result<()> {
        let len = stored + usize::from(terminal.is_some());
        if stored == 0
            || (self.coding.bundled() && !(2 * codec::BUNDLE..=MAX).contains(&n))
            || (self.coding.joint() && n <= MAX) != terminal.is_some()
            || !codec::valid_region(n, len)
        {
            return Err(invalid("invalid ranked descriptor"));
        }
        let run = self.coding.run();
        if self.count.is_multiple_of(run) {
            self.code.start_directory();
        }
        self.code.put(self.coding.counts(), n.min(MAX + 1));
        if n > MAX {
            self.code.uniform((n - 1) as u16, MAX_COUNT as u32);
        } else {
            let bits = estimate_bits(k, n, self.coding);
            let radius = self.coding.radius();
            let symbol = (len as i32 - (bits / 8) as i32 + radius).clamp(0, 2 * radius) as usize;
            if let Some(byte) = terminal {
                self.code.put(
                    self.coding.terminals(bits & 7),
                    (symbol << 8) | byte as usize,
                );
            } else {
                self.code.put(&LENGTHS, symbol);
            }
            if symbol == 0 || symbol == 2 * radius as usize {
                self.code.uniform((len - 1) as u16, (MAX * 8) as u32);
            }
        }
        self.bytes += stored as u32;
        self.count += 1;
        if self.count.is_multiple_of(run) {
            let bytes = if self.coding.joint() {
                self.code.finish_short()
            } else {
                self.code.finish_directory()
            };
            if bytes.len() > 4 + 8 * run {
                return Err(invalid("oversized ranked index stream"));
            }
            self.streams.extend_from_slice(bytes);
            if self.coding.row_bytes() == SHORT_ROW {
                let word = self.bytes | ((bytes.len() as u32) << SIZE_BITS);
                self.table.extend_from_slice(&word.to_le_bytes());
            } else {
                self.table.extend_from_slice(&self.bytes.to_le_bytes());
                let size = bytes.len() as u16 | self.coding.flags();
                self.table.extend_from_slice(&size.to_le_bytes());
            }
            self.bytes = 0;
        }
        Ok(())
    }

    pub(super) fn write_batch(
        &mut self,
        output: &mut impl Write,
        k: u8,
        regions: &mut [codec::Region],
    ) -> Result<()> {
        let inline = self.coding.bundled();
        let run = self.coding.run();
        if inline && !regions.len().is_multiple_of(run) {
            return Err(invalid("partial bundled directory run"));
        }
        for group in regions.chunks_mut(run) {
            for region in &mut *group {
                let terminal = if self.coding.joint() && region.count <= MAX {
                    Some(
                        region
                            .bytes
                            .pop()
                            .ok_or_else(|| invalid("missing ranked terminal"))?,
                    )
                } else {
                    None
                };
                self.push(k, region.count, region.bytes.len(), terminal)?;
            }
            // All bodies are already in the encoder batch. Flush one short
            // stream ahead of them without copying or staging the payload.
            if inline {
                output.write_all(&self.streams)?;
                self.streams.clear();
            }
            for region in group {
                output.write_all(&region.bytes)?;
                if region.count > 512 && !inline {
                    *region = codec::Region::default();
                }
            }
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        output: &mut (impl Write + Seek),
        k: u8,
        bitmap: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let size = if self.coding.layered() {
            layered::wire_bytes(k)
        } else {
            codec::bitmap_len(k)
        };
        let regions = self.count * self.coding.width();
        if regions != 1usize << (k - RANKED_BITS)
            || bitmap.len() != size
            || self.table.len() != self.coding.row_bytes() * runs(k, self.coding.layered())
            || self.coding.bundled() && !self.streams.is_empty()
        {
            return Err(invalid("incomplete ranked member"));
        }
        let end = if let Some(start) = self.front {
            self.table[3] |= (FRONT >> 24) as u8;
            if matches!(self.coding, Coding::Bundled(Some(_))) {
                self.table[3] |= (FITTED >> 24) as u8;
            }
            let end = output.stream_position()?;
            output.seek(SeekFrom::Start(start))?;
            Some(end)
        } else {
            output.write_all(&self.streams)?;
            None
        };
        output.write_all(&self.table)?;
        output.write_all(&checksum(bitmap, &self.table).to_le_bytes())?;
        if let Some(end) = end {
            output.seek(SeekFrom::Start(end))?;
        }
        Ok(())
    }
}

fn checksum(bitmap: &[u8], table: &[u8]) -> u32 {
    let mut crc = crc32fast::Hasher::new();
    if bitmap.len() >= 4 << 20 {
        let pieces: Vec<_> = bitmap
            .par_chunks(2 << 20)
            .map(|part| {
                let mut chunk = crc32fast::Hasher::new();
                chunk.update(part);
                chunk
            })
            .collect();
        for part in pieces {
            crc.combine(&part);
        }
    } else {
        crc.update(bitmap);
    }
    crc.update(table);
    crc.finalize()
}

#[derive(Default, Clone, Copy)]
struct Region {
    offset: u32,
    bytes: u32,
    count: usize,
    terminal: Option<u8>,
}

fn decode_stream(
    k: u8,
    stream: &[u8],
    payload: u64,
    regions: &mut [Region],
    coding: Coding,
) -> Result<()> {
    let joint = coding.joint();
    let radius = coding.radius();
    let mut code = if joint {
        Decoder::short(stream)?
    } else {
        Decoder::directory(stream)?
    };
    let counts = coding.counts();
    let mut offset = 0;
    for region in regions {
        let n = code.get(counts);
        if coding.bundled() && !(2 * codec::BUNDLE..=MAX).contains(&n) {
            return Err(invalid("invalid bundled count"));
        }
        let mut terminal = None;
        let (count, len) = if n > MAX {
            let count = usize::from(code.uniform(MAX_COUNT as u32)) + 1;
            if count <= MAX {
                return Err(invalid("invalid ranked count escape"));
            }
            (count, count * 8)
        } else {
            if n == 0 {
                return Err(invalid("empty ranked region"));
            }
            let bits = estimate_bits(k, n, coding);
            let symbol = if joint {
                let both = code.get(coding.terminals(bits & 7));
                terminal = Some(both as u8);
                both >> 8
            } else {
                code.get(&LENGTHS)
            };
            let pred = (bits / 8) as i32;
            let len = if symbol == 0 || symbol == 2 * radius as usize {
                let len = usize::from(code.uniform((MAX * 8) as u32)) + 1;
                if (len as i32 - pred + radius).clamp(0, 2 * radius) as usize != symbol {
                    return Err(invalid("invalid ranked length escape"));
                }
                len
            } else {
                (pred + symbol as i32 - radius) as usize
            };
            (n, len)
        };
        if !codec::valid_region(count, len) || (terminal.is_some() && len < 2) {
            return Err(invalid("ranked region length out of bounds"));
        }
        let stored = len as u32 - u32::from(terminal.is_some());
        *region = Region {
            offset,
            bytes: stored,
            count,
            terminal,
        };
        offset += stored;
    }
    if u64::from(offset) != payload {
        return Err(invalid("ranked region sizes do not cover run"));
    }
    if joint {
        code.finish_short()
    } else {
        code.finish_directory()
    }
}

#[derive(Clone, Copy)]
struct Position {
    payload: u64,
    stream: u64,
}

// Local to one lookup on a single member. A second request in the same
// run can use the same read. Never retain the bytes in the member cache.
#[derive(Default)]
struct RunWindow {
    start: u64,
    bytes: Vec<u8>,
}

impl RunWindow {
    fn body(&self, offset: u64, region: Region) -> Option<&[u8]> {
        let begin = usize::try_from(offset.checked_sub(self.start)?).ok()?;
        self.bytes.get(begin..)?.get(..region.bytes as usize)
    }
}

#[derive(Default)]
struct MapSource {
    #[cfg(unix)]
    file: Option<std::fs::File>,
}

impl MapSource {
    // The rectangle and raw bitmap streams carry checksums over the exact
    // bytes we read. A coded bitmap is checked only after expansion. In that
    // case skip hashing the compressed bytes and return the empty CRC.
    fn read(
        &self,
        input: &mut (impl Read + Seek),
        start: u64,
        map: &mut [u8],
        table: Option<&[u8]>,
        cancelled: &AtomicBool,
    ) -> Result<u32> {
        const BLOCK: usize = 2 << 20;
        // Pread leaves the normal file cursor alone. Check each block on
        // its reading thread, then combine the CRCs in physical byte order.
        #[cfg(unix)]
        if let Some(file) = &self.file
            && map.len() > BLOCK
        {
            use std::os::unix::fs::FileExt;
            let read_block = |(i, block): (usize, &mut [u8])| -> Result<()> {
                check_cancelled(cancelled)?;
                file.read_exact_at(block, start + (i * BLOCK) as u64)
            };
            let blocks = map.par_chunks_mut(BLOCK).enumerate();
            let Some(table) = table else {
                blocks.try_for_each(read_block)?;
                return Ok(0);
            };
            let parts: Vec<Result<crc32fast::Hasher>> = blocks
                .map(|(i, block)| {
                    read_block((i, block))?;
                    let mut crc = crc32fast::Hasher::new();
                    crc.update(block);
                    Ok(crc)
                })
                .collect();
            let mut crc = crc32fast::Hasher::new();
            for part in parts {
                crc.combine(&part?);
            }
            crc.update(table);
            return Ok(crc.finalize());
        }
        input.seek(SeekFrom::Start(start))?;
        for block in map.chunks_mut(BLOCK) {
            check_cancelled(cancelled)?;
            input.read_exact(block)?;
        }
        Ok(table.map_or(0, |rows| checksum(map, rows)))
    }
}

struct Request {
    index: u16,
    span: std::ops::Range<u64>,
    focus: Option<rectangles::Regions>,
    single_challenge: bool,
}

#[derive(Default)]
struct Buffers {
    map: Vec<u8>,
    scratch: rectangles::Scratch,
}

/// Reusable allocation for sequential DGXP challenge scans. A reader
/// always reloads and validates its own data before consulting the map.
#[derive(Default)]
pub struct ChallengeBuffers {
    k: u8,
    buffers: Buffers,
}

struct Member {
    index: u16,
    coding: Coding,
    inline: bool,
    focus: Option<rectangles::Regions>,
    codec: codec::Fields,
    buffers: Buffers,
    extra: Vec<u64>,
    positions: Vec<Position>,
    regions: Vec<Region>,
    cached: Option<usize>,
}

impl Member {
    fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        request: Request,
        source: &MapSource,
        buffers: Buffers,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let Request {
            index,
            mut span,
            focus,
            single_challenge,
        } = request;
        let Buffers {
            mut map,
            mut scratch,
        } = buffers;
        let id = info
            .group_id
            .ok_or_else(|| invalid("missing ranked group ID"))?;
        let params =
            ProofParams::for_group(id.into(), index, info.meta_group, info.k, info.strength)?;
        let codec = codec::Fields::new(params)?;
        let layered = info.is_layered();
        let n = runs(info.k, layered);
        let mut table = allocate(ROW * n)?;
        table.resize(ROW * n, 0);
        let front = if layered {
            input.seek(SeekFrom::Start(span.start))?;
            input.read_exact(&mut table[..4])?;
            table[3] & (FRONT >> 24) as u8 != 0
        } else {
            false
        };
        let short = front && table[3] & (FITTED >> 24) as u8 != 0;
        if short {
            if info.k != 28 || !(2..=4).contains(&info.strength) {
                return Err(invalid("invalid k28 bundle predictor"));
            }
            table.truncate(SHORT_ROW * n);
        }
        let table_bytes = table.len() as u64 + CHECKSUM;
        // Exclude the fixed table from the span. For front tables the next
        // read after the CRC is the adjacent rectangle header.
        if front {
            span.start += table_bytes;
            input.read_exact(&mut table[4..])?;
        } else {
            span.end -= table_bytes;
            input.seek(SeekFrom::Start(span.end))?;
            input.read_exact(&mut table)?;
        }
        let mut check = [0; 4];
        input.read_exact(&mut check)?;
        let mut positions = allocate(n + 1)?;
        let mut payload = 0u64;
        let mut stream = 0;
        let flags = if short {
            FLAGS
        } else {
            u16::from(table[5]) << 8 & FLAGS
        };
        let coding = if short {
            Coding::Bundled(Some(info.strength))
        } else {
            Coding::from_flags(flags, info.is_rectangular(), layered)?
        };
        let inline = flags & INLINE != 0;
        if front && !inline {
            return Err(invalid("front table requires inline bundled runs"));
        }
        let run = coding.run();
        for (i, row) in table.chunks_exact(coding.row_bytes()).enumerate() {
            positions.push(Position { payload, stream });
            let raw_size = u32::from_le_bytes([row[0], row[1], row[2], row[3]]);
            let size = if front && i == 0 {
                raw_size & !(FRONT | FITTED)
            } else {
                raw_size
            } as usize;
            let (size, len) = if short {
                (size & ((1 << SIZE_BITS) - 1), size >> SIZE_BITS)
            } else {
                let raw = u16::from_le_bytes([row[4], row[5]]);
                if raw & FLAGS != flags {
                    return Err(invalid("inconsistent ranked terminal coding"));
                }
                (size, (raw & !FLAGS) as usize)
            };
            if !(run..=run * MAX_BODY).contains(&size) || !(4..=4 + run * 8).contains(&len) {
                return Err(invalid("invalid ranked run length"));
            }
            payload += size as u64;
            stream += len as u64;
        }
        positions.push(Position { payload, stream });
        // Counts and byte lengths determine where the first region starts.
        // Subtracting the endpoint section then gives the exact bitmap size.
        let start = span
            .end
            .checked_sub(payload + stream)
            .filter(|pos| *pos >= span.start)
            .ok_or_else(|| invalid("ranked runs exceed member length"))?;
        // For inline rows keep stream offsets relative. Adding them to the
        // cumulative payload position accounts for every preceding stream.
        for pos in &mut positions {
            pos.payload += start;
            if !inline {
                pos.stream += start + payload;
            }
        }
        let size = codec::bitmap_len(info.k) * if layered { 2 } else { 1 };
        let overlap = single_challenge && layered && info.k == 28 && focus.is_some();
        let prefix = if info.is_rectangular() {
            // A full expansion may use the entire scratch allowance. The
            // smaller streamed scan leaves space to recycle these buffers.
            if focus.is_none() || info.k < 26 {
                map = Vec::new();
                scratch = rectangles::Scratch::default();
            }
            if !front {
                input.seek(SeekFrom::Start(span.start))?;
            }
            rectangles::read(
                input,
                &codec,
                start - span.start,
                &mut scratch,
                focus,
                overlap,
                |input, bytes| {
                    let crc = source.read(input, span.start + 8, bytes, Some(&[]), cancelled)?;
                    if !layered && rectangles::requires_layered(bytes) {
                        return Err(invalid("compressed rectangle sections require DGXP v1"));
                    }
                    Ok(crc)
                },
            )?
        } else {
            if start - span.start != size as u64 {
                return Err(invalid("ranked runs do not cover member"));
            }
            rectangles::Prefix::plain(info.k)
        };
        if layered && prefix.stored != layered::wire_bytes(info.k) {
            return Err(invalid("wrong layered guide length"));
        }
        let map_start = start - prefix.stored as u64;
        // A full scan must release its endpoint bytes before allocating
        // the map. A focused k28 scan can retain both 64 MiB buffers,
        // 32 MiB of marks and at most 16 MiB of scan scratch words.
        check_cancelled(cancelled)?;
        let mut extra = if overlap {
            Vec::new()
        } else {
            scratch.scan(&codec, &prefix, focus, cancelled)?
        };
        if map.len() != size {
            map.clear();
            map.try_reserve_exact(size).map_err(std::io::Error::other)?;
            if size >= 4 << 20 {
                rayon::iter::repeat_n(0u8, size)
                    .with_min_len(1 << 20)
                    .collect_into_vec(&mut map);
            } else {
                map.resize(size, 0);
            }
        }
        let actual = if layered {
            let crc = if overlap {
                // Only the verified endpoint bytes go to Rayon. Keep the
                // possibly non-Send reader on this thread. The map holds
                // the encoded guide until the scan frees its output space.
                let mut scanned = Ok(Vec::new());
                let guide = rayon::in_place_scope(|scope| {
                    scope.spawn(|_| {
                        scanned = scratch.scan(&codec, &prefix, focus, cancelled);
                    });
                    source.read(
                        input,
                        map_start,
                        &mut map[..prefix.stored],
                        Some(&table),
                        cancelled,
                    )
                });
                extra = scanned?;
                let crc = guide?;
                scratch.swap_guide(&mut map);
                crc
            } else {
                let bytes = scratch.coded(prefix.stored)?;
                source.read(input, map_start, bytes, Some(&table), cancelled)?
            };
            if crc != u32::from_le_bytes(check) {
                return Err(invalid("layered guide or run table checksum mismatch"));
            }
            scratch.decode_layered(info.k, &mut map, cancelled)?;
            crc
        } else if prefix.stored == size {
            source.read(input, map_start, &mut map, Some(&table), cancelled)?
        } else {
            let bytes = scratch.coded(prefix.stored)?;
            source.read(input, map_start, bytes, None, cancelled)?;
            scratch.decode_map(&mut map, cancelled)?;
            checksum(&map, &table)
        };
        if actual != u32::from_le_bytes(check) {
            return Err(invalid("ranked bitmap or run table checksum mismatch"));
        }
        if focus.is_none() || info.k < 26 {
            scratch = rectangles::Scratch::default();
        }
        let mut regions = allocate(run)?;
        regions.resize(run, Region::default());
        Ok(Self {
            index,
            coding,
            inline,
            focus,
            codec,
            buffers: Buffers { map, scratch },
            extra,
            positions,
            regions,
            cached: None,
        })
    }

    fn run(
        &mut self,
        input: &mut (impl Read + Seek),
        run: usize,
        window: Option<&mut RunWindow>,
    ) -> Result<u64> {
        let pair = self
            .positions
            .get(run..)
            .and_then(|p| p.first_chunk::<2>())
            .ok_or_else(|| invalid("ranked run outside member"))?;
        let [a, b] = *pair;
        let (stream, payload) = if self.inline {
            (a.payload + a.stream, a.payload + b.stream)
        } else {
            (a.stream, a.payload)
        };
        if self.cached != Some(run) {
            let stream_len = (b.stream - a.stream) as usize;
            let size = b.payload - a.payload;
            let total = stream_len + size as usize;
            let mut buf = [0; MAX_STREAM];
            let bytes = if let Some(w) = window.filter(|_| self.inline && total <= WINDOW) {
                if w.bytes.is_empty() {
                    w.bytes = allocate(WINDOW)?;
                }
                w.start = stream;
                w.bytes.resize(total, 0);
                &mut w.bytes[..]
            } else {
                &mut buf[..stream_len]
            };
            input.seek(SeekFrom::Start(stream))?;
            input.read_exact(bytes)?;
            self.cached = None;
            decode_stream(
                self.codec.k() as u8,
                &bytes[..stream_len],
                size,
                &mut self.regions,
                self.coding,
            )?;
            self.cached = Some(run);
        }
        Ok(payload)
    }
    fn dict(&self) -> Alphabet<'_> {
        Alphabet {
            bundled: self.coding.bundled(),
            codec: &self.codec,
            map: &self.buffers.map,
        }
    }

    fn width(&self) -> usize {
        self.coding.width()
    }

    fn descriptor(
        &mut self,
        input: &mut (impl Read + Seek),
        index: usize,
        window: &mut RunWindow,
    ) -> Result<(u64, Region)> {
        let block = index / self.width();
        let run = self.regions.len();
        let start = self.run(input, block / run, Some(window))?;
        let desc = self.regions[block % run];
        Ok((start + u64::from(desc.offset), desc))
    }

    // Split a decoded bundle before adding rectangle edges. A focused
    // reader only materializes rectangle edges for the requested regions.
    fn decode(
        &self,
        index: usize,
        region: Region,
        data: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>> {
        let mut base = codec::decode(
            self.dict(),
            (index / self.width()) as u64,
            region.count,
            data,
            region.terminal,
            cancelled,
        )?;
        if self.dict().bundled {
            base.retain(|&v| v >> (self.codec.k() + 7) == index as u64);
        }
        rectangles::merge(base, &self.extra, index as u64, self.codec.k() as u8)
    }
}

pub(crate) struct Directory {
    ends: Vec<u64>,
    capacity: usize,
    single_challenge: bool,
    loaded: Vec<Member>,
    spare: Buffers,
    source: MapSource,
    k: u8,
    rectangular: bool,
    layered: bool,
}

fn member_bytes(k: u8, layered: bool) -> u64 {
    (codec::bitmap_len(k) * if layered { 2 } else { 1 }
        + (runs(k, layered) + 1) * size_of::<Position>()
        + run_size(layered) * size_of::<Region>()
        + size_of::<Member>()) as u64
}

fn fixed_bytes(group_size: u16) -> u64 {
    WORK + (u64::from(group_size) + 1) * 8
}

/// Minimum reader budget for one active member and a ranked group directory.
/// Returns `u64::MAX` for an unsupported k or an empty group.
pub fn ranked_reader_bytes(k: u8, group_size: u16) -> u64 {
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) || group_size == 0 {
        return u64::MAX;
    }
    (fixed_bytes(group_size) + member_bytes(k, false)).max(1 << 20)
}

/// DGXT rectangles reserves an expanded edge array per resident member and one
/// temporary compressed endpoint stream while loading a new member.
pub fn rectangle_reader_bytes(k: u8, group_size: u16) -> u64 {
    if ranked_reader_bytes(k, group_size) == u64::MAX {
        return u64::MAX;
    }
    (fixed_bytes(group_size) + member_bytes(k, false) + (1u64 << (k - 1)) + (1u64 << (k - 2)))
        .max(1 << 20)
}

// During expansion the map is released to leave room for the compressed
// endpoints. When they have been expanded, the fixed scratch consists of
// the one-bit rectangle marks and the encoded guide. In a focused read the
// smaller edge buffer also leaves room to reuse a full-size input buffer.
fn guide_scratch(k: u8) -> u64 {
    (codec::bitmap_len(k) + layered::wire_bytes(k)) as u64
}

/// Minimum DGXP v1 reader budget for one active member and its group directory.
pub fn layered_reader_bytes(k: u8, group_size: u16) -> u64 {
    if ranked_reader_bytes(k, group_size) == u64::MAX {
        return u64::MAX;
    }
    (fixed_bytes(group_size) + member_bytes(k, true) + (1u64 << (k - 1)) + guide_scratch(k))
        .max(1 << 20)
}

impl Directory {
    pub(crate) fn into_challenge_buffers(mut self) -> ChallengeBuffers {
        if self.single_challenge && self.layered && self.k >= 26 {
            ChallengeBuffers {
                k: self.k,
                buffers: self.loaded.pop().map_or(self.spare, |m| m.buffers),
            }
        } else {
            ChallengeBuffers::default()
        }
    }

    pub(crate) fn reuse(&mut self, spare: ChallengeBuffers) {
        if self.single_challenge && self.layered && self.k == spare.k {
            self.spare = spare.buffers;
        }
    }

    pub(crate) fn release_challenge_buffers(&mut self) {
        if self.single_challenge {
            self.loaded.clear();
            self.spare = Buffers::default();
        }
    }

    #[cfg(unix)]
    pub(crate) fn use_file(&mut self, file: &std::fs::File) {
        // A one-shot DGXP scan reads adjacent endpoints and guide data.
        // Keep these requests in disk order. Parallel preads across 2 MiB
        // blocks can force the head to shuttle across the entire prefix.
        if self.k >= 26 && !(self.single_challenge && self.layered) {
            // Running out of descriptors only disables parallel bitmap reads.
            self.source.file = file.try_clone().ok();
        }
    }
    pub(crate) fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        budget: u64,
        single_challenge: bool,
    ) -> Result<Self> {
        if !info.is_ranked() {
            return Err(invalid("expected a ranked group"));
        }
        let memo_end = HEADER_BYTES + if info.portable { 112 } else { 128 };
        let count = usize::from(info.group_size);
        let index_bytes = count as u64 * 8;
        let tail = info
            .file_bytes
            .checked_sub(index_bytes)
            .filter(|&offset| offset > memo_end)
            .ok_or_else(|| invalid("invalid ranked file size"))?;
        input.seek(SeekFrom::Start(42))?;
        let table = read_u64(input)?;
        let rectangular = info.is_rectangular();
        let layered = info.is_layered();
        let (first, end) = if layered && info.k == 28 && table == memo_end {
            (memo_end + index_bytes, info.file_bytes)
        } else if table == tail {
            (memo_end, tail)
        } else {
            return Err(invalid("invalid ranked table start"));
        };
        let bytes =
            member_bytes(info.k, layered) + if rectangular { 1u64 << (info.k - 1) } else { 0 };
        let fixed = fixed_bytes(info.group_size)
            + if layered {
                guide_scratch(info.k)
            } else if rectangular {
                1u64 << (info.k - 2)
            } else {
                0
            };
        let max = if single_challenge { 1 } else { count };
        let capacity = (budget.saturating_sub(fixed) / bytes).min(max as u64) as usize;
        if capacity == 0 || budget < 1 << 20 {
            return Err(invalid(
                "ranked reader needs enough memory for one member bitmap and directory",
            ));
        }
        let mut ends = allocate(count + 1)?;
        input.seek(SeekFrom::Start(table))?;
        let (lo, hi) = size_range(info.k, rectangular, layered);
        let mut prev = first;
        ends.push(prev);
        for _ in 0..count {
            let next = read_u64(input)?;
            if next > end || !(lo..=hi).contains(&next.saturating_sub(prev)) {
                return Err(invalid("invalid ranked member length"));
            }
            ends.push(next);
            prev = next;
        }
        if prev != end {
            return Err(invalid("ranked members do not cover plot"));
        }
        Ok(Self {
            ends,
            capacity,
            single_challenge,
            loaded: allocate(capacity)?,
            spare: Buffers::default(),
            source: MapSource::default(),
            k: info.k,
            rectangular,
            layered,
        })
    }

    fn member(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        index: u16,
        requested: Option<rectangles::Regions>,
        cancelled: &AtomicBool,
    ) -> Result<&mut Member> {
        check_cancelled(cancelled)?;
        let i = usize::from(index);
        if i + 1 >= self.ends.len()
            || self.k != info.k
            || self.rectangular != info.is_rectangular()
            || self.layered != info.is_layered()
        {
            return Err(invalid("ranked member out of range"));
        }
        // A one-shot scan only needs the four regions of this challenge.
        // Reuse those same regions to check the chain before solving. On a
        // different request for the same member upgrade to a full table.
        let stream_slot =
            self.capacity < usize::from(info.group_size) && self.loaded.len() + 1 >= self.capacity;
        let mut focus = if self.rectangular && (self.single_challenge || stream_slot) {
            requested
        } else {
            None
        };
        let reuse = if let Some(slot) = self.loaded.iter().position(|m| m.index == index) {
            let hit = self.loaded[slot].focus.is_none_or(|stored| {
                requested.is_some_and(|want| want.iter().all(|i| stored.contains(i)))
            });
            if hit {
                return Ok(&mut self.loaded[slot]);
            }
            focus = None;
            self.loaded.swap_remove(slot).buffers
        } else if self.loaded.len() == self.capacity {
            // Keep the first cached members across repeated linear scans.
            // The final slot streams the remainder within the budget.
            self.loaded.pop().map(|m| m.buffers).unwrap_or_default()
        } else {
            std::mem::take(&mut self.spare)
        };
        let request = Request {
            index,
            span: self.ends[i]..self.ends[i + 1],
            focus,
            single_challenge: self.single_challenge,
        };
        let member = Member::load(input, info, request, &self.source, reuse, cancelled)?;
        let slot = self.loaded.len();
        self.loaded.push(member);
        Ok(&mut self.loaded[slot])
    }

    pub(crate) fn read(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        region: usize,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>> {
        let m = self.member(
            input,
            info,
            info.index,
            Some([region as u32; NUM_CHALLENGE_SETS]),
            cancelled,
        )?;
        let mut window = RunWindow::default();
        let (offset, desc) = m.descriptor(input, region, &mut window)?;
        if let Some(body) = window.body(offset, desc) {
            return m.decode(region, desc, body, cancelled);
        }
        input.seek(SeekFrom::Start(offset))?;
        let mut data = allocate(desc.bytes as usize)?;
        data.resize(desc.bytes as usize, 0);
        input.read_exact(&mut data)?;
        m.decode(region, desc, &data, cancelled)
    }

    /// Read the four lists in order. Inline rows normally need one read
    /// per run. Older layouts and oversized rows read bodies separately.
    pub(crate) fn challenge_sets(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        indexes: [u32; NUM_CHALLENGE_SETS],
        cancelled: &AtomicBool,
    ) -> Result<[Vec<u64>; NUM_CHALLENGE_SETS]> {
        let member = self.member(
            input,
            info,
            info.index,
            Some(indexes.map(|i| i / 2)),
            cancelled,
        )?;
        let mut order = std::array::from_fn::<_, NUM_CHALLENGE_SETS, _>(|i| i);
        order.sort_unstable_by_key(|&i| indexes[i]);
        let mut descriptors = [(0u64, Region::default()); NUM_CHALLENGE_SETS];
        let mut bodies = std::array::from_fn::<_, NUM_CHALLENGE_SETS, _>(|_| Vec::new());
        let mut window = RunWindow::default();
        for i in order {
            check_cancelled(cancelled)?;
            let index = indexes[i] as usize / 2;
            let (offset, region) = member.descriptor(input, index, &mut window)?;
            descriptors[i] = (offset, region);
            if let Some(body) = window.body(offset, region) {
                bodies[i] = body.to_vec();
            }
        }
        drop(window);
        for i in order {
            if !bodies[i].is_empty() {
                continue;
            }
            let (offset, region) = descriptors[i];
            let len = region.bytes as usize;
            let mut body = allocate(len)?;
            body.resize(len, 0);
            input.seek(SeekFrom::Start(offset))?;
            input.read_exact(&mut body)?;
            bodies[i] = body;
        }
        let mut sets = std::array::from_fn(|_| Vec::new());
        sets.par_iter_mut()
            .enumerate()
            .try_for_each(|(i, list)| -> Result<()> {
                let index = indexes[i];
                let mut values =
                    member.decode(index as usize / 2, descriptors[i].1, &bodies[i], cancelled)?;
                values.retain(|&v| v >> (info.k + 6) == u64::from(index));
                *list = values;
                Ok(())
            })?;
        Ok(sets)
    }

    // Restore a bounded slice of a run. The caller controls the maximum
    // decoded size across members, even for adversarial, dense regions.
    pub(super) fn batch(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        index: u16,
        first: usize,
        amount: usize,
        cancelled: &AtomicBool,
    ) -> Result<Vec<Vec<u64>>> {
        let m = self.member(input, info, index, None, cancelled)?;
        let run = m.regions.len();
        let width = m.width();
        let block = first / width;
        let end = first + amount;
        let start = m.run(input, block / run, None)?;
        let slot = block % run;
        let list = &m.regions[slot..slot + end.div_ceil(width) - block];
        let origin = list[0].offset;
        let size = list.iter().map(|v| v.bytes as usize).sum();
        let mut buf = allocate(size)?;
        buf.resize(size, 0);
        input.seek(SeekFrom::Start(start + u64::from(origin)))?;
        input.read_exact(&mut buf)?;
        let data = |desc: &Region| {
            let begin = (desc.offset - origin) as usize;
            &buf[begin..begin + desc.bytes as usize]
        };
        if width == 1 {
            return list
                .par_iter()
                .enumerate()
                .map(|(i, desc)| m.decode(first + i, *desc, data(desc), cancelled))
                .collect();
        }
        // A caller can start or finish part way through a bundle. Decode
        // each intersecting bundle once and keep only the requested regions.
        let blocks = list
            .par_iter()
            .enumerate()
            .map(|(i, desc)| -> Result<Vec<Vec<u64>>> {
                let base = codec::decode(
                    m.dict(),
                    (block + i) as u64,
                    desc.count,
                    data(desc),
                    desc.terminal,
                    cancelled,
                )?;
                let mut result = allocate(width)?;
                for values in base.chunk_by(|a, b| a >> (info.k + 7) == b >> (info.k + 7)) {
                    let region = values[0] >> (info.k + 7);
                    if (first..end).contains(&(region as usize)) {
                        result.push(rectangles::merge(
                            values.to_vec(),
                            &m.extra,
                            region,
                            info.k,
                        )?);
                    }
                }
                Ok(result)
            })
            .collect::<Result<Vec<_>>>()?;
        let out: Vec<_> = blocks.into_iter().flatten().collect();
        if out.len() != amount {
            return Err(invalid("incomplete ranked batch"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{group, packed};

    // Exercise the actual header, reservation and backpatch without
    // encoding hundreds of MiB. Only the group index is read here.
    fn sparse_group(
        magic: &[u8; 5],
        k: u8,
        count: u16,
        memo_bytes: usize,
    ) -> Result<(std::fs::File, PlotInfo)> {
        use super::super::{Header, write_group};
        let mut memo = vec![0; memo_bytes];
        memo[..8].copy_from_slice(b"DGXFAL02");
        let id = crate::falcon_group_id(&memo, 2)?;
        let first = ProofParams::for_group(id, 0, 3, k, 2)?;
        let mut file = tempfile::tempfile()?;
        write_group(
            &mut file,
            magic,
            Header {
                first: &first,
                meta_group: 3,
                group_size: count,
                memo: &memo,
            },
            &AtomicBool::new(false),
            |out, i, _| {
                out.seek(SeekFrom::Current((1 << 26) + i64::from(i)))?;
                out.write_all(&[0])
            },
        )?;
        let bytes = file.metadata()?.len();
        assert_eq!(file.stream_position()?, bytes);
        let info = group::inspect(&mut file, bytes)?;
        Ok((file, info))
    }

    #[test]
    fn k28_group_index_is_local_and_has_the_same_size_as_the_trailer() -> Result<()> {
        for (count, memo) in [(1, 112), (3, 128)] {
            let (mut file, info) = sparse_group(packed::MAGIC, 28, count, memo)?;
            let head = HEADER_BYTES + memo as u64;
            let width = 8 * u64::from(count);
            let mut ends = vec![head + width];
            for i in 0..count {
                ends.push(ends[i as usize] + (1 << 26) + u64::from(i) + 1);
            }
            assert_eq!(*ends.last().unwrap(), info.file_bytes);
            let budget = layered_reader_bytes(28, count);
            // Only the header and index must be accessible, even for a
            // group with several members. No tail seek is needed.
            file.rewind()?;
            let mut prefix = vec![0; (head + width) as usize];
            file.read_exact(&mut prefix)?;
            let mut input = std::io::Cursor::new(&prefix);
            let dir = Directory::load(&mut input, &info, budget, true)?;
            assert_eq!(dir.ends, ends);
            assert_eq!(input.position(), ends[0]);

            // Recreate the legacy order with unchanged zero-filled
            // payloads. Every absolute end shifts by exactly the index size.
            let tail = info.file_bytes - width;
            file.seek(SeekFrom::Start(42))?;
            file.write_all(&tail.to_le_bytes())?;
            file.seek(SeekFrom::Start(head))?;
            file.write_all(&vec![0; width as usize])?;
            file.seek(SeekFrom::Start(tail))?;
            for end in &mut ends {
                *end -= width;
            }
            for end in &ends[1..] {
                file.write_all(&end.to_le_bytes())?;
            }
            assert_eq!(file.metadata()?.len(), info.file_bytes);
            let legacy = group::inspect(&mut file, info.file_bytes)?;
            assert_eq!(
                Directory::load(&mut file, &legacy, budget, false)?.ends,
                ends
            );
        }
        Ok(())
    }

    #[test]
    fn k28_front_index_requires_exact_offset_bounds_and_coverage() -> Result<()> {
        let (mut file, info) = sparse_group(packed::MAGIC, 28, 2, 112)?;
        let head = (HEADER_BYTES + 112) as usize;
        file.rewind()?;
        let mut prefix = vec![0; head + 16];
        file.read_exact(&mut prefix)?;
        let budget = layered_reader_bytes(28, 2);
        let load =
            |bytes: &[u8]| Directory::load(&mut std::io::Cursor::new(bytes), &info, budget, true);
        for cut in [head, head + 7, head + 15] {
            assert!(load(&prefix[..cut]).is_err());
            assert!(group::inspect(&mut file, cut as u64).is_err());
        }
        for (offset, value) in [
            (42, head as u64 - 1),
            (42, head as u64 + 1),
            (head, 0),
            (head, head as u64 + 16),
            (head, info.file_bytes),
            (head + 8, info.file_bytes - 1),
            (head + 8, info.file_bytes + 1),
            (head + 8, u64::MAX),
        ] {
            let mut bad = prefix.clone();
            bad[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
            assert!(load(&bad).is_err());
            if offset == 42 {
                assert!(group::inspect(&mut std::io::Cursor::new(bad), info.file_bytes).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn smaller_dgxp_and_dgxt_groups_still_require_trailing_indexes() -> Result<()> {
        for (magic, k) in [
            (packed::MAGIC, 26),
            (packed::RANKED_MAGIC, 28),
            (packed::RECTANGLE_MAGIC, 28),
        ] {
            let (mut file, info) = sparse_group(magic, k, 1, 112)?;
            let head = HEADER_BYTES + 112;
            let dir = Directory::load(&mut file, &info, u64::MAX, true)?;
            assert_eq!(dir.ends, [head, info.file_bytes - 8]);
            file.seek(SeekFrom::Start(42))?;
            file.write_all(&head.to_le_bytes())?;
            file.seek(SeekFrom::Start(head))?;
            file.write_all(&info.file_bytes.to_le_bytes())?;
            assert!(group::inspect(&mut file, info.file_bytes).is_err());
            assert!(Directory::load(&mut file, &info, u64::MAX, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn focused_k28_guide_read_reuses_buffers_and_checks_both_inputs() {
        use super::super::RectangleTable;
        use std::{cell::Cell, io::Cursor, sync::atomic::Ordering};

        // Deliberately non-Send. Count actual transfers and optionally
        // cancel inside the first block of the guide.
        struct Probe<'a> {
            input: Cursor<&'a [u8]>,
            transferred: &'a Cell<usize>,
            stop_at: Option<u64>,
            stop: &'a AtomicBool,
        }
        impl Read for Probe<'_> {
            fn read(&mut self, dst: &mut [u8]) -> Result<usize> {
                if self.stop_at == Some(self.input.position()) {
                    self.stop.store(true, Ordering::Relaxed);
                }
                let n = self.input.read(dst)?;
                self.transferred.set(self.transferred.get() + n);
                Ok(n)
            }
        }
        impl Seek for Probe<'_> {
            fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
                self.input.seek(pos)
            }
        }

        // Only the prefix and row table are consulted by Member::load.
        let k = 28;
        let params = ProofParams::for_group([9; 32].into(), 0, 0, k, 2).unwrap();
        let table = RectangleTable::from_layered_candidates(
            &params,
            vec![[1, 2, 3, 4]],
            &AtomicBool::new(false),
        )
        .unwrap();
        let edges: [u64; 4] = table.fragments().try_into().unwrap();
        let mut file = Vec::new();
        let wire = vec![0xa5; layered::wire_bytes(k)];
        table.write_layered(&mut file, &params, &wire).unwrap();
        let guide = file.len() - wire.len();
        let rows = runs(k, true);
        let mut index = Vec::new();
        for _ in 0..rows {
            index.extend_from_slice(&(MAX_RUN as u32).to_le_bytes());
            index.extend_from_slice(&(JOINT | 4).to_le_bytes());
        }
        let crc = checksum(&wire, &index);
        drop(wire);
        let expected_bytes = 4 + file.len() + index.len() + 4;
        file.resize(file.len() + rows * (MAX_RUN + 4), 0);
        file.extend_from_slice(&index);
        file.extend_from_slice(&crc.to_le_bytes());
        let info = PlotInfo {
            signature_profile: crate::SignatureProfile::Bls12381Aug,
            group_id: Some([9; 32]),
            group_size: 1,
            plot_id: params.plot_id().const_bytes(),
            k,
            strength: 2,
            index: 0,
            meta_group: 0,
            portable: true,
            chunks: rows as u64,
            file_bytes: file.len() as u64,
        };
        let transferred = Cell::new(0);
        let load = |data: &[u8], single_challenge, buffers, stop_at| {
            let stop = AtomicBool::new(false);
            transferred.set(0);
            let mut input = Probe {
                input: Cursor::new(data),
                transferred: &transferred,
                stop_at,
                stop: &stop,
            };
            let request = Request {
                index: 0,
                span: 0..info.file_bytes,
                focus: Some(edges.map(|edge| (edge >> (k + 7)) as u32)),
                single_challenge,
            };
            Member::load(
                &mut input,
                &info,
                request,
                &MapSource::default(),
                buffers,
                &stop,
            )
        };
        let reference = load(&file, false, Buffers::default(), None).unwrap();
        assert_eq!(transferred.get(), expected_bytes);
        assert_eq!(reference.extra, edges);
        let hash = crc32fast::hash(&reference.buffers.map);
        let first = reference.buffers.map.as_ptr();
        let mut buffers = reference.buffers;
        for i in 0..2 {
            let member = load(&file, true, buffers, None).unwrap();
            assert_eq!(transferred.get(), expected_bytes);
            assert_eq!(member.extra, edges);
            assert_eq!(crc32fast::hash(&member.buffers.map), hash);
            buffers = member.buffers;
            assert_eq!(buffers.map.as_ptr() == first, i == 1);
        }
        let error = load(&file, true, buffers, Some(guide as u64))
            .err()
            .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert!(transferred.get() < expected_bytes);
        file[guide] ^= 1;
        assert!(load(&file, true, Buffers::default(), None).is_err());
        assert_eq!(transferred.get(), expected_bytes);
        file[guide] ^= 1;
        file[8] ^= 1;
        assert!(load(&file, true, Buffers::default(), None).is_err());
        assert_eq!(transferred.get(), expected_bytes - layered::wire_bytes(k));
        file[8] ^= 1;

        // Move the directory to the front. Assign the two saved bytes
        // per row to the payload so the same member span stays valid.
        let prefix = guide + layered::wire_bytes(k);
        let header = rows * SHORT_ROW + CHECKSUM as usize;
        file.copy_within(..prefix, header);
        let size = MAX_RUN as u32 + 2;
        let word = size | (4 << SIZE_BITS);
        for row in file[..header - 4].as_chunks_mut::<SHORT_ROW>().0 {
            *row = word.to_le_bytes();
        }
        file[..4].copy_from_slice(&(word | FRONT | FITTED).to_le_bytes());
        let crc = checksum(&file[header + guide..header + prefix], &file[..header - 4]);
        file[header - 4..header].copy_from_slice(&crc.to_le_bytes());
        let compact = load(&file, true, Buffers::default(), None).unwrap();
        assert_eq!(transferred.get(), header + prefix);
        assert!(compact.coding == Coding::Bundled(Some(2)));
        assert_eq!(compact.extra, edges);
        assert_eq!(crc32fast::hash(&compact.buffers.map), hash);
        assert_eq!(compact.positions[0].payload, (header + prefix) as u64);
        assert_eq!(compact.positions[rows].stream, 4 * rows as u64);
        let buffers = compact.buffers;
        // Markers are forbidden in later rows, even if the CRC is repaired.
        file[7] |= (FITTED >> 24) as u8;
        let crc = checksum(&file[header + guide..header + prefix], &file[..header - 4]);
        file[header - 4..header].copy_from_slice(&crc.to_le_bytes());
        assert!(load(&file, true, buffers, None).is_err());
        assert_eq!(transferred.get(), header);
    }

    #[test]
    fn inline_bundles_need_one_seek_per_distinct_run_and_match_legacy_reads() {
        use super::super::{LayeredMember, RectangleTable, write_layered_group};
        use dg_xch_pos2::compact::CompactPlot;
        use std::io::Cursor;

        struct Trace<'a> {
            file: Cursor<&'a [u8]>,
            seeks: Vec<usize>,
        }
        impl Read for Trace<'_> {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                self.file.read(buf)
            }
        }
        impl Seek for Trace<'_> {
            fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
                let offset = self.file.seek(pos)?;
                self.seeks.push(offset as usize);
                Ok(offset)
            }
        }

        // Exactly four runs, with a distinct fragment in each challenge set.
        let k = 18;
        let cancelled = AtomicBool::new(false);
        let p = ProofParams::for_group([17; 32].into(), 0, 2, k, 2).unwrap();
        let fragment = |i: u32| (u64::from(i) << (k + 6)) + u64::from(i);
        let mut file = Cursor::new(Vec::new());
        write_layered_group(&mut file, &p, 2, 1, &[0; 112], &cancelled, |params| {
            let table = RectangleTable::from_layered_candidates(&params, vec![], &cancelled)?;
            let plot = CompactPlot::from_sorted_fragments(
                params,
                (0..4096).map(fragment).collect(),
                [1 << k, 0, 0, 4096],
                &cancelled,
            )?;
            Ok(LayeredMember::Compact { table, plot })
        })
        .unwrap();
        let bytes = file.into_inner();
        let info = PlotInfo {
            signature_profile: crate::SignatureProfile::Bls12381Aug,
            group_id: Some([17; 32]),
            group_size: 1,
            plot_id: p.plot_id().const_bytes(),
            k,
            strength: 2,
            index: 0,
            meta_group: 2,
            portable: true,
            chunks: 4,
            file_bytes: bytes.len() as u64,
        };
        let member = HEADER_BYTES as usize + 112;
        let guide =
            member + 8 + u32::from_le_bytes(bytes[member..member + 4].try_into().unwrap()) as usize;
        let start = guide + layered::wire_bytes(k);
        let crc = bytes.len() - 8 - CHECKSUM as usize;
        let table = crc - 4 * ROW;
        let scan = |data: &[u8], indexes: [u32; 4]| -> Result<usize> {
            let mut input = Trace {
                file: Cursor::new(data),
                seeks: vec![],
            };
            let mut dir = Directory::load(&mut input, &info, layered_reader_bytes(k, 1), true)?;
            input.seeks.clear();
            let sets = dir.challenge_sets(&mut input, &info, indexes, &cancelled)?;
            assert_eq!(sets, indexes.map(|i| vec![fragment(i)]));
            let shift = if data[member + 3] & (FRONT >> 24) as u8 != 0 {
                assert!(input.seeks.is_sorted(), "unexpected backwards seek");
                crc + 4 - table
            } else {
                0
            };
            let seeks = input
                .seeks
                .iter()
                .filter(|p| (start + shift..table + shift).contains(p))
                .count();
            // Restoring a partial run can cross bundle boundaries.
            let last = dir.batch(&mut input, &info, 0, 2039, 9, &cancelled)?;
            assert_eq!(
                last.concat(),
                (4078..4096).map(fragment).collect::<Vec<_>>()
            );
            Ok(seeks)
        };
        let indexes = [4095, 0, 1031, 2048];
        assert_eq!(scan(&bytes, indexes).unwrap(), 4);
        assert_eq!(scan(&bytes, [1023, 0, 15, 16]).unwrap(), 1);

        // Apply the k28 backpatch to a small fixture. The first word is
        // covered by the CRC and every member read now goes forward.
        let mut front = Cursor::new(bytes[..member].to_vec());
        front.set_position(member as u64);
        front.write_all(&bytes[table..crc + 4]).unwrap();
        front.write_all(&bytes[member..table]).unwrap();
        let mut writer = Writer::new(true);
        writer.coding = Coding::Bundled(None);
        writer.count = 4 * BUNDLE_RUN;
        writer.front = Some(member as u64);
        writer.table = bytes[table..crc].to_vec();
        writer
            .finish(&mut front, k, &bytes[guide..start], &cancelled)
            .unwrap();
        assert_eq!(front.position() as usize, crc + 4);
        front.write_all(&bytes[crc + 4..]).unwrap();
        let mut front = front.into_inner();
        assert_eq!(front.len(), bytes.len());
        assert_ne!(front[member + 3] & (FRONT >> 24) as u8, 0);
        assert_eq!(scan(&front, indexes).unwrap(), 4);
        for offset in [
            member + 3,
            member + 5,
            member + 4 * ROW,
            member + 4 * ROW + 4,
        ] {
            front[offset] ^= 128;
            assert!(scan(&front, indexes).is_err());
            front[offset] ^= 128;
        }

        // Reconstruct the original DGXP bundled wire order, fixing the
        // checksum after the only change to the directory, its layout bit.
        let mut old = bytes.clone();
        let mut cursor = start;
        let mut dest = start;
        let mut streams = Vec::new();
        let (payload, rows) = old[..crc].split_at_mut(table);
        for row in rows.as_chunks_mut::<ROW>().0 {
            let len = u16::from_le_bytes([row[4], row[5]]);
            assert_eq!(len & FLAGS, FLAGS);
            row[4..].copy_from_slice(&(len & !INLINE).to_le_bytes());
            let data = cursor + usize::from(len & !FLAGS);
            streams.extend_from_slice(&bytes[cursor..data]);
            let n = u32::from_le_bytes(row[..4].try_into().unwrap()) as usize;
            cursor = data + n;
            payload[dest..dest + n].copy_from_slice(&bytes[data..cursor]);
            dest += n;
        }
        assert_eq!(cursor, table);
        old[dest..table].copy_from_slice(&streams);
        let hash = checksum(&old[guide..start], &old[table..crc]);
        old[crc..crc + 4].copy_from_slice(&hash.to_le_bytes());
        assert_eq!(scan(&old, indexes).unwrap(), 8);

        old[table + 5] |= (INLINE >> 8) as u8;
        let hash = checksum(&old[guide..start], &old[table..crc]);
        old[crc..crc + 4].copy_from_slice(&hash.to_le_bytes());
        assert!(scan(&old, indexes).is_err());
    }

    #[test]
    fn k28_reserves_exactly_one_front_table_and_bounds_large_run_reads() {
        let mut file = std::io::Cursor::new(Vec::new());
        let mut writer = Writer::new(true);
        writer.start_bundled(&mut file, 28, 2).unwrap();
        let start = file.position();
        assert_eq!(start, (4096 * SHORT_ROW) as u64 + CHECKSUM);
        assert_eq!(writer.front, Some(0));
        for _ in 0..BUNDLE_RUN {
            writer.push(28, 1024, WINDOW / BUNDLE_RUN, Some(0)).unwrap();
        }
        // The stream plus its payload exceed the window. Only provide the
        // stream to ensure no read into the oversized body was attempted.
        file.write_all(&writer.streams).unwrap();
        let params = ProofParams::for_group([19; 32].into(), 0, 0, 28, 2).unwrap();
        let mut member = Member {
            index: 0,
            coding: writer.coding,
            inline: true,
            focus: None,
            codec: codec::Fields::new(params).unwrap(),
            buffers: Buffers::default(),
            extra: vec![],
            positions: vec![
                Position {
                    payload: start,
                    stream: 0,
                },
                Position {
                    payload: start + WINDOW as u64,
                    stream: writer.streams.len() as u64,
                },
            ],
            regions: vec![Region::default(); BUNDLE_RUN],
            cached: None,
        };
        let mut window = RunWindow::default();
        let (offset, region) = member
            .descriptor(&mut file, MAX_RUN - 1, &mut window)
            .unwrap();
        assert_eq!(region.bytes as usize, WINDOW / BUNDLE_RUN);
        assert_eq!(
            offset + u64::from(region.bytes),
            file.position() + WINDOW as u64
        );
        assert!(window.bytes.is_empty());
    }

    #[test]
    fn bundled_marker_is_only_valid_for_joint_layered_rows() {
        for (rectangles, layered) in [(false, false), (true, false), (true, true)] {
            let mode = |bits| Coding::from_flags(bits, rectangles, layered);
            assert!(mode(BUNDLED).is_err());
            assert!(mode(INLINE).is_err());
            assert!(mode(JOINT | INLINE).is_err());
            assert!(mode(BUNDLED | INLINE).is_err());
            assert_eq!(mode(FLAGS).ok(), layered.then_some(Coding::Bundled(None)));
            assert_eq!(
                mode(JOINT | BUNDLED).ok(),
                layered.then_some(Coding::Bundled(None))
            );
            assert_eq!(mode(0).ok(), (!layered).then_some(Coding::Aligned));
            let joint = if layered {
                Coding::Layered
            } else {
                Coding::Joint
            };
            assert_eq!(mode(JOINT).ok(), rectangles.then_some(joint));
        }
        let mut writer = Writer::new(true);
        writer.coding = Coding::Bundled(None);
        assert!(writer.push(28, 2 * codec::BUNDLE - 1, 10, Some(0)).is_err());
        assert!(writer.push(28, MAX + 1, (MAX + 1) * 8, None).is_err());
    }

    #[test]
    fn run_streams_cover_terminals_length_tails_and_literal_counts() {
        let tails = [
            (1, 2),
            (MAX, 2),
            (MAX, MAX * 8),
            (MAX + 1, (MAX + 1) * 8),
            (MAX_COUNT, MAX_COUNT * 8),
        ];
        for k in (18..=28).step_by(2) {
            for coding in [
                Coding::Aligned,
                Coding::Joint,
                Coding::Layered,
                Coding::Bundled(None),
                Coding::Bundled(Some(2)),
                Coding::Bundled(Some(3)),
                Coding::Bundled(Some(4)),
            ] {
                let joint = coding.joint();
                let mut writer = Writer::new(joint);
                writer.coding = coding;
                let run = coding.run();
                let radius = coding.radius() as usize;
                let deltas = 2 * radius + 1;
                let mut cursor = 0;
                for case in 0..deltas + tails.len() {
                    let mut payload = 0;
                    let mut expected = Vec::new();
                    for i in 0..run {
                        let (n, len) = if case < deltas {
                            let n = 80 + i;
                            (n, estimate_bits(k, n, coding) / 8 + case - radius)
                        } else {
                            if coding.bundled() {
                                [(16, 2), (MAX, 2), (MAX, MAX * 8), (970, 3000), (970, 3950)]
                                    [case - deltas]
                            } else {
                                tails[case - deltas]
                            }
                        };
                        let terminal = (joint && n <= MAX).then_some(i as u8);
                        let stored = len - usize::from(terminal.is_some());
                        writer.push(k, n, stored, terminal).unwrap();
                        expected.push((payload, stored, n, terminal));
                        payload += stored;
                    }
                    let row = &writer.table[case * coding.row_bytes()..];
                    let stream = &writer.streams[cursor..];
                    if coding.row_bytes() == SHORT_ROW {
                        let word = u32::from_le_bytes(row.try_into().unwrap()) as usize;
                        assert_eq!(word, payload | stream.len() << SIZE_BITS);
                    } else {
                        let size = u16::from_le_bytes([row[4], row[5]]);
                        assert_eq!(size & FLAGS, coding.flags());
                        assert_eq!(usize::from(size & !FLAGS), stream.len());
                    }
                    let mut regions = vec![Region::default(); run];
                    decode_stream(k, stream, payload as u64, &mut regions, coding).unwrap();
                    for (r, e) in regions.iter().zip(expected) {
                        assert_eq!(
                            (r.offset as usize, r.bytes as usize, r.count, r.terminal),
                            e
                        );
                    }
                    assert!(
                        decode_stream(k, stream, 1 + payload as u64, &mut regions, coding).is_err()
                    );
                    // The CRC-protected row fixes the precise length. A
                    // shorter stream can itself be a different valid code.
                    let shorter = &stream[..stream.len() - 1];
                    if decode_stream(k, shorter, payload as u64, &mut regions, coding).is_ok() {
                        let mut check = Writer::new(joint);
                        check.coding = coding;
                        for r in &regions {
                            check
                                .push(k, r.count, r.bytes as usize, r.terminal)
                                .unwrap();
                        }
                        assert_eq!(check.streams, shorter, "k={k} joint={joint} case={case}");
                    }
                    let mut longer = stream.to_vec();
                    longer.push(0);
                    assert!(
                        decode_stream(k, &longer, payload as u64, &mut regions, coding).is_err()
                    );
                    cursor += stream.len();
                }
            }
        }
    }

    #[test]
    fn terminal_mode_is_mandatory_only_for_coded_joint_regions() {
        let mut joint = Writer::new(true);
        assert!(joint.push(28, 1, 0, Some(0)).is_err());
        assert!(joint.push(28, 1, 8, Some(0)).is_err());
        assert!(joint.push(28, MAX, 255, None).is_err());
        assert!(joint.push(28, MAX + 1, (MAX + 1) * 8 - 1, Some(0)).is_err());
        assert!(Writer::new(false).push(28, 1, 2, Some(0)).is_err());
    }

    #[test]
    fn challenge_handoff_reuses_storage_without_copying_member_state() {
        let directory = |k, single_challenge, layered| Directory {
            ends: vec![],
            capacity: 1,
            single_challenge,
            loaded: vec![],
            spare: Buffers::default(),
            source: MapSource::default(),
            k,
            rectangular: true,
            layered,
        };
        let previous = || {
            let mut dir = directory(28, true, true);
            let params = ProofParams::for_group([22; 32].into(), 0, 0, 28, 2).unwrap();
            dir.loaded.push(Member {
                index: 0,
                coding: Coding::Bundled(None),
                inline: true,
                focus: Some([0; NUM_CHALLENGE_SETS]),
                codec: codec::Fields::new(params).unwrap(),
                buffers: Buffers {
                    map: vec![7; 16],
                    ..Default::default()
                },
                extra: vec![17],
                positions: vec![],
                regions: vec![],
                cached: Some(0),
            });
            dir
        };
        let old = previous();
        let address = old.loaded[0].buffers.map.as_ptr();
        let mut next = directory(28, true, true);
        next.reuse(old.into_challenge_buffers());
        assert!(next.loaded.is_empty());
        assert_eq!(next.spare.map.as_ptr(), address);
        next.release_challenge_buffers();
        assert_eq!(next.spare.map.capacity(), 0);
        for mut other in [
            directory(26, true, true),
            directory(28, false, true),
            directory(28, true, false),
        ] {
            other.reuse(previous().into_challenge_buffers());
            assert_eq!(other.spare.map.capacity(), 0);
        }
    }
}
