//! A rectangle stores every edge in A × B once using just its endpoints.
//! Intersecting rectangles can share both endpoints and edges. Small unions
//! keep their exact incidence mask, so missing cells remain absent.
//! Rectangles attach to a member, so a reader never depends on another
//! group's plot files. The remaining fragments use the ranked region codec.
//! For the graph compression precedent see Hernández and Navarro,
//! "Compression of Web and Social Graphs" (2011), on biclique extraction.
//! Here the two sides come from the public fragment codec. The same endpoints
//! also predict which labels occur in the residual bitmap.
mod components;
mod cycles;
mod detect;
mod predict;
mod select;
mod wire;
pub(super) use wire::requires_layered;

use super::{codec, invalid};
use dg_xch_pos2::{
    ProofCore, ProofFragmentCodec, ProofParams,
    compute::{allocate, check_cancelled},
};
use rayon::prelude::*;
use std::{
    io::{Error, Read, Result, Write},
    sync::atomic::{AtomicBool, AtomicU8},
};

pub(super) type Regions = [u32; dg_xch_pos2::constants::NUM_CHALLENGE_SETS];

type Rows = [Vec<[u32; 10]>; 7];

// As with a complete row, right labels precede left labels. The bit for
// (left i, right j) is i * right + j. The two sorted sides can share labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pattern {
    left: u8,
    right: u8,
    labels: [u32; 10],
    mask: u32,
}

/// One member's bitstream and the exact sorted values encoded in it. Use
/// `fragments` to exclude these from the member's ordinary ranked regions.
pub struct RectangleTable {
    params: ProofParams,
    bytes: Vec<u8>,
    fragments: Vec<u64>,
    marks: Vec<AtomicU8>,
}

fn checked_k(codec: &ProofFragmentCodec) -> Result<u8> {
    let k = codec.k() as u8;
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) {
        return Err(invalid("invalid rectangle field width"));
    }
    Ok(k)
}

impl RectangleTable {
    /// Each candidate is [a1, a2, b1, b2], with strict order inside each pair.
    /// Input order is immaterial. The producer must have checked all four
    /// edges against its source. Overlapping candidates are expected.
    pub fn from_candidates(
        params: &ProofParams,
        candidates: Vec<[u32; 4]>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        Self::build(params, candidates, Vec::new(), false, cancelled)
    }

    /// As [Self::from_candidates], enabling DGXP v1 Rice sections.
    /// Feed this table to [Self::into_layered_guide].
    pub fn from_layered_candidates(
        params: &ProofParams,
        candidates: Vec<[u32; 4]>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        Self::build(params, candidates, Vec::new(), true, cancelled)
    }

    /// Supplement a k28 strength-2 member's rectangle candidates with
    /// [a, c, e, b, d, f] cycles. The producer checks that the rows a,c,e
    /// contain the pairs (b,d), (b,f), (d,f) respectively, with b < d < f.
    pub fn from_layered_cycles(
        params: &ProofParams,
        candidates: Vec<[u32; 4]>,
        cycles: Vec<[u32; 6]>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        Self::build(params, candidates, cycles, true, cancelled)
    }

    fn build(
        params: &ProofParams,
        candidates: Vec<[u32; 4]>,
        cycles: Vec<[u32; 6]>,
        layered: bool,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let codec = codec::Fields::new(params.clone())?;
        let k = checked_k(&codec.reference)?;
        let cardinality = 1u32 << k;
        if params.group_id().is_none()
            || (!cycles.is_empty() && (!layered || k != 28 || params.strength() != 2))
            || cycles.len() > 1 << 20
            || candidates.len() > 1usize << (k - 5)
            || candidates
                .par_iter()
                .any(|&[a, c, b, d]| a >= c || c >= cardinality || b >= d || d >= cardinality)
        {
            return Err(invalid("invalid rectangle candidates"));
        }
        let (bytes, count) = Self::pack(k, candidates, cycles, layered, cancelled)?;
        // Use the public decoder even for a freshly created table. The exact
        // set removed from the input must be the one readers will recover.
        // DGXT bitmap prediction and the DGXP v1 guide use the decoded endpoints.
        let size = codec::bitmap_len(k);
        let marks = if count != 0 { hints(size)? } else { Vec::new() };
        let fragments = wire::scan(&codec, &bytes, None, &marks, cancelled)?;
        if fragments.len() != count {
            return Err(invalid("incorrect rectangle edge count"));
        }
        Ok(Self {
            params: params.clone(),
            bytes,
            marks,
            fragments,
        })
    }

    fn pack(
        k: u8,
        candidates: Vec<[u32; 4]>,
        cycles: Vec<[u32; 6]>,
        layered: bool,
        cancelled: &AtomicBool,
    ) -> Result<(Vec<u8>, usize)> {
        // The hard cap is common to both layouts. If a dense set exceeds
        // it, replay the original, capped greedy selection.
        if (!candidates.is_empty() || !cycles.is_empty())
            && let Some((mut rows, mut other, mut count)) =
                components::collect(k, &candidates, cancelled)?
        {
            if !cycles.is_empty() {
                cycles::append(k, &candidates, cycles, &mut other, &mut count, cancelled)?;
            }
            if !other.is_empty()
                && let Some(bytes) = wire::union(k, &mut rows, &mut other, layered, cancelled)?
            {
                return Ok((bytes, count));
            }
        }
        let (mut rows, count) = select::rows(k, candidates, cancelled)?;
        Ok((wire::encode(k, &mut rows, layered, cancelled)?, count))
    }

    /// Complete sorted fragments covered by the endpoint table.
    pub fn fragments(&self) -> &[u64] {
        &self.fragments
    }

    pub fn memory_bytes(&self) -> u64 {
        self.bytes.capacity() as u64
            + self.fragments.capacity() as u64 * 8
            + self.marks.capacity() as u64
    }

    /// Split one compact member into endpoint records and an exact residual.
    pub fn separate(
        plot: dg_xch_pos2::compact::CompactPlot,
        memory: u64,
        cancelled: &AtomicBool,
    ) -> Result<(Self, super::RankedMember)> {
        let (table, compact) = Self::split(plot, memory, false, cancelled)?;
        Ok((table, super::RankedMember::Compact(compact)))
    }

    pub(super) fn split(
        plot: dg_xch_pos2::compact::CompactPlot,
        memory: u64,
        layered: bool,
        cancelled: &AtomicBool,
    ) -> Result<(Self, dg_xch_pos2::compact::CompactPlot)> {
        let params = plot.params();
        let k = params.k();
        let values = plot.fragments();
        let input_bytes = size_of_val(values) as u64;
        // The detector has its own workspace check. Bound the phases that
        // follow it separately (edge membership, rows and residual copy).
        let working = (4u64 << k) + (16 << 20);
        if !(18..=28).contains(&k)
            || input_bytes
                .saturating_add(input_bytes.max(working))
                .saturating_add(1u64 << k)
                > memory
        {
            return Err(invalid("insufficient memory for rectangle selection"));
        }
        let codec = ProofCore::new(params.clone())?.fragment_codec;
        let (candidates, cycles) = if layered && k == 28 && params.strength() == 2 {
            detect::detect_layered(&codec, values, memory, cancelled)?
        } else {
            (
                detect::detect(&codec, values, memory, cancelled)?,
                Vec::new(),
            )
        };
        let table = Self::build(params, candidates, cycles, layered, cancelled)?;
        if table.fragments.is_empty() {
            return Ok((table, plot));
        }
        let mut residual = allocate(values.len().saturating_sub(table.fragments.len()))?;
        let mut next = 0;
        let mut last = None;
        let mut region = 0;
        let mut distinct = 0;
        for part in values.chunks(16384) {
            check_cancelled(cancelled)?;
            for &v in part {
                if last == Some(v) {
                    continue;
                }
                last = Some(v);
                // The reader applies the challenge-set bound after merging.
                // Count original distinct values before removing any edges.
                let index = v >> (k + 6);
                if index != region {
                    region = index;
                    distinct = 0;
                }
                distinct += 1;
                if distinct > codec::MAX_COUNT / 2 {
                    return Err(invalid("oversized rectangle challenge set"));
                }
                if let Some(&x) = table.fragments.get(next) {
                    if v > x {
                        return Err(invalid("rectangle edge missing from original"));
                    }
                    if v == x {
                        next += 1;
                        continue;
                    }
                }
                residual.push(v);
            }
        }
        if next != table.fragments.len() {
            return Err(invalid("incomplete rectangle selection"));
        }
        // Never empty a standard half-region. Sparse input may place every
        // fragment of a challenge set inside the same rectangle.
        let nonempty = residual
            .chunk_by(|a, b| a >> (k + 6) == b >> (k + 6))
            .count();
        if nonempty != 1usize << (k - 6) {
            let empty = Self::from_candidates(params, Vec::new(), cancelled)?;
            return Ok((empty, plot));
        }
        let mut counts = plot.table_counts;
        counts[3] = residual.len();
        let rest = dg_xch_pos2::compact::CompactPlot::from_sorted_fragments(
            params.clone(),
            residual,
            counts,
            cancelled,
        )?;
        Ok((table, rest))
    }

    /// Build the DGXP v1 class guide from one residual count per label. Count
    /// both roles, saturating at any value >= 27. The guide owns the table
    /// whose endpoints condition the classes, so they cannot be mixed.
    pub fn into_layered_guide(
        mut self,
        counts: Vec<u8>,
        cancelled: &AtomicBool,
    ) -> Result<super::LayeredGuide> {
        check_cancelled(cancelled)?;
        self.fragments = Vec::new();
        let k = self.params.k();
        if self.marks.is_empty() {
            self.marks = hints(codec::bitmap_len(k))?;
        }
        let (wire, map) =
            super::layered::shape(k, self.params.strength(), counts, &self.marks, cancelled)?;
        self.marks = Vec::new();
        Ok(super::LayeredGuide {
            table: self,
            wire,
            map,
        })
    }

    fn write_table(&self, out: &mut impl Write) -> Result<()> {
        let len = u32::try_from(self.bytes.len()).map_err(Error::other)?;
        out.write_all(&len.to_le_bytes())?;
        out.write_all(&crc32fast::hash(&self.bytes).to_le_bytes())?;
        out.write_all(&self.bytes)
    }

    pub(super) fn write_layered(
        self,
        out: &mut impl Write,
        params: &ProofParams,
        wire: &[u8],
    ) -> Result<()> {
        if &self.params != params {
            return Err(invalid("incorrect layered member identity"));
        }
        self.write_table(out)?;
        out.write_all(wire)
    }

    pub(super) fn write(
        self,
        out: &mut impl Write,
        params: &ProofParams,
        bitmap: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if &self.params != params
            || bitmap.len() != codec::bitmap_len(params.k())
            || wire::requires_layered(&self.bytes)
        {
            return Err(invalid("incorrect rectangle member identity or bitmap"));
        }
        self.write_table(out)?;
        drop(self.fragments);
        drop(self.bytes);
        if bitmap.len() >= 1 << 16
            && !self.marks.is_empty()
            && let Some(coded) = predict::encode(bitmap, &self.marks, cancelled)?
        {
            return out.write_all(&coded);
        }
        out.write_all(bitmap)
    }
}

// The directory gives the exact size of each member prefix. Subtracting
// the endpoint table leaves the bitmap length. A full-sized bitmap is raw.
// This also handles DGXT rectangles files with uncompressed bitmaps.
// Reuse these allocations only in the streamed member slot. The bytes hold
// the endpoint table, then the encoded bitmap or guide. A pipelined reader
// swaps in the guide buffer once the scan completes. Marks are rebuilt for
// each member, even on a same-size cache replacement.
#[derive(Default)]
pub(super) struct Scratch {
    bytes: Vec<u8>,
    marks: Vec<AtomicU8>,
}

impl Scratch {
    fn storage(&mut self, len: usize, reserve: usize) -> Result<&mut [u8]> {
        if self.bytes.capacity() < len {
            self.bytes = allocate(reserve.max(len))?;
            rayon::iter::repeat_n(0u8, len)
                .with_min_len(1 << 20)
                .collect_into_vec(&mut self.bytes);
        } else {
            self.bytes.resize(len, 0);
        }
        Ok(&mut self.bytes)
    }

    pub fn coded(&mut self, len: usize) -> Result<&mut [u8]> {
        self.storage(len, len)
    }

    pub fn scan(
        &mut self,
        codec: &codec::Fields,
        prefix: &Prefix,
        focus: Option<Regions>,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>> {
        if prefix.endpoints == 0 {
            return Ok(Vec::new());
        }
        let extra = wire::scan(
            codec,
            &self.bytes[..prefix.endpoints],
            focus,
            &self.marks,
            cancelled,
        )?;
        if focus.is_none() || codec.k() < 26 {
            self.bytes = Vec::new();
        }
        Ok(extra)
    }

    pub fn swap_guide(&mut self, map: &mut Vec<u8>) {
        debug_assert_eq!(self.bytes.len(), map.len());
        std::mem::swap(&mut self.bytes, map);
    }

    pub fn decode_map(&self, map: &mut [u8], cancelled: &AtomicBool) -> Result<()> {
        predict::decode(&self.bytes, &self.marks, map, cancelled)
    }

    pub fn decode_layered(&self, k: u8, map: &mut [u8], cancelled: &AtomicBool) -> Result<()> {
        let guide = &self.bytes[..super::layered::wire_bytes(k)];
        super::layered::decode(k, guide, &self.marks, map, cancelled)
    }
}

pub(super) struct Prefix {
    endpoints: usize,
    pub stored: usize,
}

impl Prefix {
    pub fn plain(k: u8) -> Self {
        Self {
            endpoints: 0,
            stored: codec::bitmap_len(k),
        }
    }
}

fn hints(len: usize) -> Result<Vec<AtomicU8>> {
    let mut marks = allocate(len)?;
    (0..len)
        .into_par_iter()
        .with_min_len(1 << 20)
        .map(|_| AtomicU8::new(0))
        .collect_into_vec(&mut marks);
    Ok(marks)
}

pub(super) fn read<R: Read>(
    input: &mut R,
    codec: &codec::Fields,
    available: u64,
    scratch: &mut Scratch,
    focus: Option<Regions>,
    overlap: bool,
    fetch: impl FnOnce(&mut R, &mut [u8]) -> Result<u32>,
) -> Result<Prefix> {
    let k = checked_k(&codec.reference)?;
    let mut raw = [0; 4];
    input.read_exact(&mut raw)?;
    let len = u32::from_le_bytes(raw) as usize;
    let total = len as u64 + 8;
    let size = codec::bitmap_len(k);
    let stored = available.saturating_sub(total);
    if !(28..=1usize << (k - 2)).contains(&len)
        || !(size as u64 / 2..=size as u64).contains(&stored)
    {
        return Err(invalid("invalid rectangle table or bitmap length"));
    }
    input.read_exact(&mut raw)?;
    let crc = u32::from_le_bytes(raw);
    let stream = focus.is_some() && k >= 26;
    let reserve = if stream { size * 2 } else { len };
    let bytes = scratch.storage(if overlap { reserve } else { len }, reserve)?;
    if fetch(input, &mut bytes[..len])? != crc {
        return Err(invalid("rectangle checksum mismatch"));
    }
    if stored < size as u64 {
        if scratch.marks.len() == size {
            scratch
                .marks
                .par_iter_mut()
                .with_min_len(1 << 18)
                .for_each(|v| *v.get_mut() = 0);
        } else {
            scratch.marks = hints(size)?;
        }
    } else {
        scratch.marks = Vec::new();
    }
    Ok(Prefix {
        endpoints: len,
        stored: stored as usize,
    })
}

pub(super) fn merge(mut base: Vec<u64>, extra: &[u64], index: u64, k: u8) -> Result<Vec<u64>> {
    let start = extra.partition_point(|v| *v >> (k + 7) < index);
    let count = extra[start..].partition_point(|v| *v >> (k + 7) == index);
    if count > 0 {
        if base.len() + count > codec::MAX_COUNT {
            return Err(invalid("oversized rectangle region"));
        }
        base.try_reserve_exact(count).map_err(Error::other)?;
        base.extend_from_slice(&extra[start..start + count]);
        base.sort_unstable();
        if base.windows(2).any(|w| w[0] == w[1]) {
            return Err(invalid("duplicated rectangle fragment"));
        }
    }
    codec::validate_halves(&base, k + 6)?;
    Ok(base)
}
