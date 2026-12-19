//! Shared tables and publication for the k28 DGXT indexed accelerator.
use super::{
    GroupWriter, directory,
    model::{LISTS, MAX, MODEL},
    page::{self, List, Token},
    range::Encoder,
};
use crate::{
    group, invalid,
    packed::{INDEXED_BITS, INDEXED_MAGIC},
};
use dg_xch_pos2::{
    compute::{allocate, check_cancelled},
    params::ProofParams,
};
use rayon::prelude::*;
use std::io::{Error, ErrorKind, Result, Seek, Write};
use std::sync::{LazyLock, atomic::AtomicBool};

const K: u8 = 28;
const PAGES: usize = 1 << (K - INDEXED_BITS);
/// Largest list supported by the accelerated path.
pub const INDEXED_LIST_LIMIT: usize = 128;
const _: () = assert!(INDEXED_LIST_LIMIT * LISTS == MAX);

/// Shapes are (radix << 16) | body_bytes. The list table for counts
/// 0..=128 precedes the page table for counts 0..=2048. Split probabilities
/// for n start at n*(n+3)/2 and include both endpoints. The same tables
/// serve all accelerator jobs regardless of plot identity.
pub fn indexed_encoding_tables() -> (&'static [u32], &'static [u32]) {
    static TABLES: LazyLock<(Vec<u32>, Vec<u32>)> = LazyLock::new(|| {
        let model = &*MODEL;
        let mut shapes = Vec::with_capacity(INDEXED_LIST_LIMIT + 2 + MAX);
        for n in 0..=INDEXED_LIST_LIMIT {
            let shape = model.list(K, n);
            shapes.push((shape.radix << 16) | shape.bytes as u32);
        }
        let mut cuts = Vec::with_capacity((MAX + 1) * (MAX + 4) / 2);
        for n in 0..=MAX {
            let shape = model.page(K, n);
            shapes.push((shape.radix << 16) | shape.bytes as u32);
            cuts.extend((0..=n + 1).map(|i| model.splits[n].cut(i)));
        }
        (shapes, cuts)
    });
    (&TABLES.0, &TABLES.1)
}

fn unpack(word: u32) -> Token {
    Token {
        count: (word >> 16) as usize,
        prefix: word as u16,
    }
}

fn page_bytes(k: u8, token: Token) -> Result<usize> {
    if !(LISTS..=MAX).contains(&token.count) {
        return Err(invalid("invalid accelerated indexed page count"));
    }
    let shape = MODEL.page(k, token.count);
    if u32::from(token.prefix) >= shape.radix {
        return Err(invalid("invalid accelerated indexed page prefix"));
    }
    Ok(shape.bytes)
}

/// A complete member's compressed pages in region order, without a file header
/// or directory. Each token stores the page count above its 16-bit prefix.
pub struct IndexedMember {
    params: ProofParams,
    tokens: Vec<u32>,
    offsets: Vec<u32>,
    payload: Vec<u8>,
}

impl IndexedMember {
    /// Validate page boundaries now. The page headers and list counts are
    /// checked once during assembly, without decoding the fragment bodies.
    pub fn new(
        params: ProofParams,
        tokens: Vec<u32>,
        payload: Vec<u8>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let k = params.k();
        if params.group_id().is_none() || tokens.len() != 1usize << (k - INDEXED_BITS) {
            return Err(invalid("expected a complete indexed group member"));
        }
        let mut offsets = allocate(tokens.len() + 1)?;
        let mut end = 0u32;
        offsets.push(end);
        for (i, &word) in tokens.iter().enumerate() {
            if i % 4096 == 0 {
                check_cancelled(cancelled)?;
            }
            let size = page_bytes(k, unpack(word))?;
            end = end
                .checked_add(size as u32)
                .ok_or_else(|| invalid("indexed member offset overflow"))?;
            offsets.push(end);
        }
        if end as usize != payload.len() {
            return Err(invalid("indexed member payload length mismatch"));
        }
        check_cancelled(cancelled)?;
        Ok(Self {
            params,
            tokens,
            offsets,
            payload,
        })
    }

    /// Heap capacity retained by this member, including its page index.
    pub fn memory_bytes(&self) -> u64 {
        self.payload.capacity() as u64
            + (self.tokens.capacity() as u64 + self.offsets.capacity() as u64)
                * size_of::<u32>() as u64
    }

    fn split(&self, stripe: usize) -> Result<[List<'_>; LISTS]> {
        let start = self.offsets[stripe] as usize;
        let end = self.offsets[stripe + 1] as usize;
        let token = unpack(self.tokens[stripe]);
        let lists = page::split(self.params.k(), token, &self.payload[start..end])?;
        if lists.iter().any(|list| list.count > INDEXED_LIST_LIMIT) {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "indexed list exceeds accelerated assembly limit",
            ));
        }
        Ok(lists)
    }
}

#[derive(Default)]
struct JoinedPage {
    coder: Encoder,
    bytes: Vec<u8>,
    token: Token,
}

/// Transpose complete accelerated members into DGXT indexed group order.
/// Only the count splits and prefixes are recoded. List bodies are copied
/// verbatim, so the source must be produced by a trusted list encoder.
pub fn write_indexed_members(
    output: &mut (impl Write + Seek),
    members: &[IndexedMember],
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let first = members
        .first()
        .ok_or_else(|| invalid("empty indexed group"))?;
    let params = &first.params;
    let id = params
        .group_id()
        .ok_or_else(|| invalid("missing group ID"))?;
    let k = params.k();
    let group = members.len();
    let count = u16::try_from(group).map_err(|_| invalid("too many indexed members"))?;
    for (i, member) in members.iter().enumerate() {
        check_cancelled(cancelled)?;
        let expected = ProofParams::for_group(id, i as u16, meta_group, k, params.strength())?;
        if member.params != expected {
            return Err(invalid("indexed group member identity mismatch"));
        }
    }
    let mut writer = GroupWriter::new(output, params, meta_group, count, memo, cancelled)?;
    // Bound the encoded scratch even if a single stripe is wider than the
    // batch. Only the borrowed list descriptors then span the entire stripe.
    const BATCH: usize = 2048;
    let stripes = first.tokens.len();
    let step = (BATCH / group).max(1).min(stripes);
    let capacity = step * group;
    let mut source = allocate(capacity)?;
    source.resize(capacity, [List::default(); LISTS]);
    let mut joined = allocate(capacity.min(BATCH))?;
    joined.resize_with(capacity.min(BATCH), JoinedPage::default);
    for base in (0..stripes).step_by(step) {
        let pages = (stripes - base).min(step) * group;
        let source = &mut source[..pages];
        source
            .par_iter_mut()
            .enumerate()
            .try_for_each(|(i, row)| -> Result<()> {
                check_cancelled(cancelled)?;
                *row = members[i % group].split(base + i / group)?;
                Ok(())
            })?;
        for start in (0..pages).step_by(BATCH) {
            let batch = &mut joined[..(pages - start).min(BATCH)];
            batch
                .par_iter_mut()
                .enumerate()
                .try_for_each(|(i, dst)| -> Result<()> {
                    check_cancelled(cancelled)?;
                    let page = start + i;
                    let stripe = page / group * group;
                    let slot = (page - stripe) * LISTS;
                    let mut region = slot / group;
                    let mut member = slot % group;
                    let lists = std::array::from_fn(|_| {
                        let list = source[stripe + member][region];
                        member += 1;
                        if member == group {
                            member = 0;
                            region += 1;
                        }
                        list
                    });
                    dst.token = page::join(k, lists, &mut dst.coder, &mut dst.bytes)?;
                    Ok(())
                })?;
            for page in batch {
                check_cancelled(cancelled)?;
                writer.output.write_all(&page.bytes[2..])?;
                writer.index.push(k, page.token)?;
            }
        }
    }
    writer.finish()
}

/// Publish a complete single-member k28 payload using the CPU directory format.
pub fn write_indexed_encoded<W: Write + Seek>(
    output: &mut W,
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    tokens: &[u32],
    cancelled: &AtomicBool,
    payload: impl FnOnce(&mut W) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    if params.k() != K || tokens.len() != PAGES {
        return Err(invalid("expected one full k28 indexed plot"));
    }
    let mut index = directory::Writer::default();
    let mut end = group::HEADER_BYTES + memo.len() as u64;
    for (i, &word) in tokens.iter().enumerate() {
        if i % 4096 == 0 {
            check_cancelled(cancelled)?;
        }
        let token = unpack(word);
        end += page_bytes(K, token)? as u64;
        index.push(K, token)?;
    }
    check_cancelled(cancelled)?;
    group::write_header(output, INDEXED_MAGIC, params, meta_group, 1, memo, end)?;
    payload(output)?;
    check_cancelled(cancelled)?;
    if output.stream_position()? != end {
        return Err(invalid("indexed payload length mismatch"));
    }
    index.finish(output, cancelled)
}

#[cfg(test)]
mod tests {
    use super::super::{page::PageEncoder, write_indexed_compact};
    use super::*;
    use dg_xch_pos2::compact::CompactPlot;
    use std::io::Cursor;
    static RUN: AtomicBool = AtomicBool::new(false);

    fn fixture(member: u16, first: usize) -> (CompactPlot, IndexedMember) {
        let params = ProofParams::for_group([1; 32].into(), member, 7, 18, 2).unwrap();
        let mut encoder = PageEncoder::default();
        let mut bytes = Vec::new();
        let mut fragments = Vec::new();
        let mut payload = Vec::new();
        let mut tokens = Vec::new();
        for stripe in 0..1usize << (18 - INDEXED_BITS) {
            let lists: [Vec<u64>; LISTS] = std::array::from_fn(|slot| {
                let region = stripe * LISTS + slot;
                let n = if region == 0 {
                    first
                } else {
                    1 + (region + usize::from(member)) % 7
                };
                let base = ((region as u64) << 24) + u64::from(member);
                (0..n as u64).map(|i| base + i * 65537).collect()
            });
            let token = encoder
                .encode(18, lists.each_ref().map(Vec::as_slice), &mut bytes)
                .unwrap();
            tokens.push(((token.count as u32) << 16) | u32::from(token.prefix));
            payload.extend_from_slice(&bytes);
            fragments.extend(lists.into_iter().flatten());
        }
        let counts = [1 << 18, 0, 0, fragments.len()];
        let plot =
            CompactPlot::from_sorted_fragments(params.clone(), fragments, counts, &RUN).unwrap();
        let retained = payload.capacity() + 4 * (tokens.capacity() + tokens.len() + 1);
        let encoded = IndexedMember::new(params, tokens, payload, &RUN).unwrap();
        assert!(encoded.memory_bytes() >= retained as u64);
        (plot, encoded)
    }

    #[test]
    fn assembled_members_match_cpu_bytes_across_page_and_batch_boundaries() {
        let (plots, mut members): (Vec<_>, Vec<_>) =
            (0..17).map(|i| fixture(i, INDEXED_LIST_LIMIT)).unzip();
        for count in [1, 3, 16, 17] {
            let mut actual = Cursor::new(Vec::new());
            let mut expected = Cursor::new(Vec::new());
            write_indexed_members(&mut actual, &members[..count], 7, &[0; 112], &RUN).unwrap();
            write_indexed_compact(&mut expected, &plots[..count], 7, &[0; 112], &RUN).unwrap();
            assert_eq!(actual.position(), actual.get_ref().len() as u64);
            assert!(actual.get_ref() == expected.get_ref(), "group size {count}");
        }
        members.swap(1, 2);
        let mut output = Cursor::new(Vec::new());
        assert!(write_indexed_members(&mut output, &members, 7, &[0; 112], &RUN).is_err());
        assert!(output.get_ref().is_empty());
    }

    #[test]
    fn assembly_rejects_bad_offsets_headers_and_unsupported_lists() {
        let params = ProofParams::for_group([1; 32].into(), 0, 7, 18, 2).unwrap();
        let mut tokens = vec![(LISTS as u32) << 16; 1 << (18 - INDEXED_BITS)];
        let size = MODEL.page(18, LISTS).bytes * tokens.len();
        for len in [size - 1, size + 1] {
            assert!(
                IndexedMember::new(params.clone(), tokens.clone(), vec![0; len], &RUN).is_err()
            );
        }
        tokens[0] |= u32::from(u16::MAX);
        assert!(IndexedMember::new(params.clone(), tokens.clone(), vec![0; size], &RUN).is_err());
        tokens[0] = tokens[1];
        let cancelled = AtomicBool::new(true);
        assert!(
            IndexedMember::new(params.clone(), tokens.clone(), vec![0; size], &cancelled).is_err()
        );
        // A zero header assigns zero values to the first list.
        let bad = IndexedMember::new(params, tokens, vec![0; size], &RUN).unwrap();
        let mut output = Cursor::new(Vec::new());
        assert!(write_indexed_members(&mut output, &[bad], 7, &[0; 112], &RUN).is_err());
        let (_, oversized) = fixture(0, INDEXED_LIST_LIMIT + 1);
        let mut output = Cursor::new(Vec::new());
        let err = write_indexed_members(&mut output, &[oversized], 7, &[0; 112], &RUN).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn device_tables_cover_every_split_and_shape() {
        let (shapes, cuts) = indexed_encoding_tables();
        assert_eq!(shapes.len(), INDEXED_LIST_LIMIT + 2 + MAX);
        for (n, &packed) in shapes.iter().enumerate() {
            let shape = if n <= INDEXED_LIST_LIMIT {
                MODEL.list(K, n)
            } else {
                MODEL.page(K, n - INDEXED_LIST_LIMIT - 1)
            };
            assert_eq!(packed >> 16, shape.radix);
            assert_eq!(packed as u16 as usize, shape.bytes);
        }
        assert_eq!(MODEL.splits.len(), MAX + 1);
        for (n, split) in MODEL.splits.iter().enumerate() {
            let start = n * (n + 3) / 2;
            for i in 0..=n + 1 {
                assert_eq!(cuts[start + i], split.cut(i));
            }
        }
    }

    #[test]
    fn indexed_writer_rejects_bad_tokens_and_short_payloads() {
        let params = ProofParams::for_group([1; 32].into(), 0, 0, K, 2).unwrap();
        let mut tokens = vec![1024 << 16; PAGES];
        let rejected_at = |tokens: &[u32]| {
            let mut output = Cursor::new(Vec::new());
            write_indexed_encoded(&mut output, &params, 0, &[0; 112], tokens, &RUN, |_| Ok(()))
                .unwrap_err();
            output.position()
        };
        assert_eq!(rejected_at(&tokens[1..]), 0);
        for word in [0, 2049 << 16, (1024 << 16) | MODEL.page(K, 1024).radix] {
            tokens[0] = word;
            assert_eq!(rejected_at(&tokens), 0);
        }
        tokens[0] = 1024 << 16;
        assert_eq!(rejected_at(&tokens), group::HEADER_BYTES + 112);
    }
}
