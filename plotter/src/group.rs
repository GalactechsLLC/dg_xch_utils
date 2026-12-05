//! Chia 3.0.0-b1 PoS2 plot groups. Index and chunk suffix bits are little endian.
use crate::{PlotInfo, invalid};
use dg_xch_pos_common::finite_state_entropy::{
    compress::{CTable, build_ctable, compress_using_ctable},
    decompress::{DTable, build_dtable, decompress_using_dtable},
};
use dg_xch_pos2::{
    compute::{allocate, check_cancelled},
    params::ProofParams,
};
use std::io::{Error, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, atomic::AtomicBool};

const HEADER_BYTES: u64 = 51;
const LOG: u32 = 11;
const MAX_SYMBOL: u32 = 177;

fn normalized_counts() -> [i16; 256] {
    // The plot format specifies round(2048 * exp(-i/256) / sum(weights)),
    // adjusting symbol zero to make the normalized table total exactly 2048.
    let weights: [f64; 178] = std::array::from_fn(|i| (-(i as f64) / 256.0).exp());
    let total: f64 = weights.iter().sum();
    let mut counts = [0i16; 256];
    for (count, weight) in counts.iter_mut().zip(weights) {
        *count = (2048.0 * weight / total).round() as i16;
    }
    counts[0] += 2048 - counts.iter().sum::<i16>();
    counts
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    position: usize,
}

impl Writer {
    fn put(&mut self, mut value: u64, mut count: u32) {
        while count > 0 {
            let shift = self.position % 8;
            if shift == 0 {
                self.bytes.push(0);
            }
            let n = count.min(8 - shift as u32);
            self.bytes[self.position / 8] |= ((value & ((1 << n) - 1)) as u8) << shift;
            self.position += n as usize;
            value >>= n;
            count -= n;
        }
    }

    fn unary(&mut self, q: u64) -> Result<(), Error> {
        if q >= 64 {
            return Err(invalid("plot group unary quotient too large"));
        }
        self.put((1u64 << q) - 1, q as u32 + 1);
        Ok(())
    }
}

pub(crate) struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(crate) fn take(&mut self, mut count: u32) -> Result<u64, Error> {
        let mut value = 0;
        let mut written = 0;
        while count > 0 {
            let byte = *self
                .bytes
                .get(self.position / 8)
                .ok_or_else(|| invalid("truncated group bitstream"))?;
            let shift = self.position % 8;
            let n = count.min(8 - shift as u32);
            value |= (u64::from(byte >> shift) & ((1 << n) - 1)) << written;
            self.position += n as usize;
            count -= n;
            written += n;
        }
        Ok(value)
    }

    fn unary(&mut self) -> Result<u64, Error> {
        for count in 0..64 {
            if self.take(1)? == 0 {
                return Ok(count);
            }
        }
        Err(invalid("invalid plot group unary quotient"))
    }

    fn finish(&mut self) -> Result<(), Error> {
        let padding = (8 - self.position % 8) % 8;
        if self.take(padding as u32)? != 0 || self.position / 8 != self.bytes.len() {
            return Err(invalid("unexpected trailing group bitstream data"));
        }
        Ok(())
    }
}

fn index_params(group_size: u16) -> (u64, u32) {
    let g = u64::from(group_size);
    let median = (357 * g).isqrt();
    let floor = median.ilog2();
    let rice = floor + u32::from(median * median >= 1 << (2 * floor + 1));
    ((g * 60301) >> 8, rice)
}

pub(crate) fn inspect(input: &mut (impl Read + Seek), file_bytes: u64) -> Result<PlotInfo, Error> {
    input.rewind()?;
    let mut header = [0; HEADER_BYTES as usize];
    input.read_exact(&mut header)?;
    let group_id: [u8; 32] = header[5..37]
        .try_into()
        .map_err(|_| invalid("invalid plot group ID"))?;
    let k = header[37];
    let strength = header[38];
    let group_size = u16::from_le_bytes([header[39], header[40]]);
    let meta_group = header[41];
    let index_offset = u64::from_le_bytes(
        header[42..50]
            .try_into()
            .map_err(|_| invalid("invalid group index offset"))?,
    );
    let memo_len = header[50] as usize;
    if &header[..5] != b"PoS2\x02" || group_size == 0 || ![112, 128].contains(&memo_len) {
        return Err(invalid("invalid PoS2 group header or farming memo length"));
    }
    let params = ProofParams::for_group(group_id.into(), 0, meta_group, k, strength)?;
    let chunks = 1u64 << (k - 6);
    if index_offset <= HEADER_BYTES + memo_len as u64 || index_offset >= file_bytes {
        return Err(invalid("invalid group index offset"));
    }
    let (_, rice) = index_params(group_size);
    let index_bytes = file_bytes - index_offset;
    if !((chunks * u64::from(rice + 2)).div_ceil(8)..=(chunks * u64::from(rice + 65)).div_ceil(8))
        .contains(&index_bytes)
    {
        return Err(invalid("invalid group index length"));
    }
    let mut memo = zeroize::Zeroizing::new(vec![0; memo_len]);
    input.read_exact(&mut memo)?;
    let signature_profile = if memo.starts_with(b"DGXFAL02")
        && crate::falcon_group_id(&memo, strength).is_ok_and(|id| id.const_bytes() == group_id)
    {
        crate::SignatureProfile::FnDsa512V2
    } else {
        crate::SignatureProfile::Bls12381Aug
    };
    if crate::group_id_for_profile(&memo, strength, signature_profile)?.as_ref() != group_id {
        return Err(invalid("plot group ID does not match farming memo"));
    }
    Ok(PlotInfo {
        signature_profile,
        group_id: Some(group_id),
        group_size,
        plot_id: params.plot_id().const_bytes(),
        k,
        strength,
        index: 0,
        meta_group,
        portable: memo_len == 112,
        chunks,
        file_bytes,
    })
}

pub(crate) struct Directory {
    offsets: Vec<u64>,
    table: Arc<DTable>,
}

impl Directory {
    pub(crate) fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        budget: u64,
    ) -> Result<Self, Error> {
        input.seek(SeekFrom::Start(42))?;
        let index_offset = crate::read_u64(input)?;
        let index_bytes = info
            .file_bytes
            .checked_sub(index_offset)
            .ok_or_else(|| invalid("group index past end of file"))?;
        let count = info.chunks + 1;
        if index_bytes.saturating_add(count * 8) + 65536 > budget {
            return Err(invalid("plot group index exceeds memory budget"));
        }
        input.seek(SeekFrom::Start(index_offset))?;
        let len = usize::try_from(index_bytes).map_err(Error::other)?;
        let mut bytes = allocate(len)?;
        bytes.resize(len, 0);
        input.read_exact(&mut bytes)?;
        let mut bits = Bits::new(&bytes);
        let (expected, rice) = index_params(info.group_size);
        let mut offsets = allocate(count as usize)?;
        let mut offset = HEADER_BYTES + if info.portable { 112 } else { 128 };
        offsets.push(offset);
        for _ in 0..info.chunks {
            let negative = bits.take(1)? != 0;
            let low = bits.take(rice)?;
            let magnitude = (bits.unary()? << rice) | low;
            let size = if negative {
                expected.checked_sub(magnitude)
            } else {
                expected.checked_add(magnitude)
            }
            .filter(|s| *s > 0)
            .ok_or_else(|| invalid("invalid group chunk size"))?;
            offset = offset
                .checked_add(size)
                .filter(|o| *o <= index_offset)
                .ok_or_else(|| invalid("group chunk outside payload"))?;
            offsets.push(offset);
        }
        bits.finish()?;
        if offset != index_offset {
            return Err(invalid("group chunk sizes do not cover the payload"));
        }
        let table = Arc::new(build_dtable(&normalized_counts(), MAX_SYMBOL, LOG)?);
        Ok(Self { offsets, table })
    }

    pub(crate) fn read(
        &self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        chunk: usize,
        budget: u64,
    ) -> Result<Vec<u64>, Error> {
        let pair = self
            .offsets
            .get(chunk..)
            .and_then(|tail| tail.get(..2))
            .ok_or_else(|| invalid("group chunk out of range"))?;
        let size = pair[1] - pair[0];
        let scratch_budget = budget.saturating_sub(65536 + self.offsets.len() as u64 * 8);
        // A decoded high byte requires at least k-7 suffix bits; the two
        // decoded vectors together use at most nine bytes per high byte.
        if size.saturating_mul(10) > scratch_budget {
            return Err(invalid("group chunk exceeds memory budget"));
        }
        input.seek(SeekFrom::Start(pair[0]))?;
        let size = usize::try_from(size).map_err(Error::other)?;
        let mut buf = allocate(size)?;
        buf.resize(size, 0);
        input.read_exact(&mut buf)?;
        decode_chunk(
            &buf,
            info.k,
            info.group_size,
            info.index,
            chunk as u64,
            self.table.clone(),
        )
    }
}

fn decode_chunk(
    bytes: &[u8],
    k: u8,
    group_size: u16,
    member: u16,
    chunk: u64,
    table: Arc<DTable>,
) -> Result<Vec<u64>, Error> {
    let mut ans_size = 0u64;
    let mut cursor = 0;
    loop {
        let b = *bytes
            .get(cursor)
            .ok_or_else(|| invalid("truncated group ANS size"))?;
        if cursor == 9 && b > 1 {
            return Err(invalid("group ANS size overflow"));
        }
        ans_size |= u64::from(b & 127) << (cursor * 7);
        cursor += 1;
        if b < 128 {
            break;
        }
    }
    let (ans, tail) = bytes[cursor..]
        .split_at_checked(usize::try_from(ans_size).map_err(Error::other)?)
        .ok_or_else(|| invalid("group ANS size exceeds chunk"))?;
    if ans.is_empty() || tail.is_empty() {
        return Err(invalid("missing group chunk data"));
    }
    let capacity = tail
        .len()
        .checked_mul(8)
        .ok_or_else(|| invalid("group chunk size overflow"))?
        / usize::from(k - 7);
    let mut high = allocate(capacity)?;
    high.resize(capacity, 0);
    let count = decompress_using_dtable(&mut high, capacity, ans, ans.len(), table)?;
    let mut bits = Bits::new(tail);
    let low_bits = u32::from(k - 8);
    let threshold = 178u64 << low_bits;
    let span = 1u64 << (k + 6);
    let mut prev = 0u64;
    let mut last_member = 0;
    let mut fragments = Vec::new();
    for (i, h) in high[..count].iter().enumerate() {
        let remainder = (u64::from(*h) << low_bits) | bits.take(low_bits)?;
        let delta = bits.unary()? * threshold + remainder;
        prev = prev
            .checked_add(delta)
            .ok_or_else(|| invalid("group fragment overflow"))?;
        let plot = prev / span;
        if plot >= u64::from(group_size)
            || (i == 0 && plot != 0)
            || plot > last_member + 1
            || (i > 0 && delta == 0)
        {
            return Err(invalid("invalid grouped fragment sequence"));
        }
        last_member = plot;
        if plot == u64::from(member) {
            fragments.push(chunk * span + (prev % span));
        }
    }
    bits.finish()?;
    if count == 0 || last_member + 1 != u64::from(group_size) {
        return Err(invalid("group chunk missing member fragments"));
    }
    Ok(fragments)
}

fn encode_chunk(
    output: &mut impl Write,
    values: &[u64],
    k: u8,
    table: &CTable,
) -> Result<u64, Error> {
    let low_bits = u32::from(k - 8);
    let threshold = 178u64 << low_bits;
    let mut low = Writer::default();
    let mut high = Vec::with_capacity(values.len());
    let mut prev = 0;
    for (i, &v) in values.iter().enumerate() {
        if i > 0 && v == prev {
            continue;
        }
        let delta = v
            .checked_sub(prev)
            .ok_or_else(|| invalid("unsorted group fragments"))?;
        prev = v;
        let rem = delta % threshold;
        high.push((rem >> low_bits) as u8);
        low.put(rem, low_bits);
        low.unary(delta / threshold)?;
    }
    let ans = compress_using_ctable(&high, table)?;
    if ans.is_empty() {
        return Err(invalid("group chunk has too few fragments for FSE"));
    }
    let mut len = ans.len();
    let mut prefix = Vec::new();
    loop {
        let value = (len & 127) as u8;
        len >>= 7;
        prefix.push(if len == 0 { value } else { value | 128 });
        if len == 0 {
            break;
        }
    }
    output.write_all(&prefix)?;
    output.write_all(&ans)?;
    output.write_all(&low.bytes)?;
    Ok((prefix.len() + ans.len() + low.bytes.len()) as u64)
}

pub(crate) fn write(
    output: &mut (impl Write + Seek),
    params: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut fill: impl FnMut(u64, &mut Vec<u64>) -> Result<(), Error>,
) -> Result<(), Error> {
    let group = params
        .group_id()
        .ok_or_else(|| invalid("missing plot group ID"))?;
    if group_size == 0 || ![112, 128].contains(&memo.len()) {
        return Err(invalid("invalid plot group size or memo"));
    }
    output.write_all(b"PoS2\x02")?;
    output.write_all(group.as_ref())?;
    output.write_all(&[params.k(), params.strength()])?;
    output.write_all(&group_size.to_le_bytes())?;
    output.write_all(&[meta_group])?;
    output.write_all(&0u64.to_le_bytes())?;
    output.write_all(&[memo.len() as u8])?;
    output.write_all(memo)?;
    let mut offset = HEADER_BYTES + memo.len() as u64;
    let table = build_ctable(&normalized_counts(), MAX_SYMBOL, LOG)?;
    let chunks = 1u64 << (params.k() - 6);
    let (expected, rice) = index_params(group_size);
    let mut index = Writer::default();
    let mut values = Vec::new();
    for chunk in 0..chunks {
        check_cancelled(cancelled)?;
        values.clear();
        fill(chunk, &mut values)?;
        let size = encode_chunk(output, &values, params.k(), &table)?;
        offset = offset
            .checked_add(size)
            .ok_or_else(|| invalid("group index offset overflow"))?;
        index.put(u64::from(size < expected), 1);
        let magnitude = size.abs_diff(expected);
        index.put(magnitude, rice);
        index.unary(magnitude >> rice)?;
    }
    output.write_all(&index.bytes)?;
    output.seek(SeekFrom::Start(42))?;
    output.write_all(&offset.to_le_bytes())?;
    output.seek(SeekFrom::Start(offset + index.bytes.len() as u64))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::PlotReader;
    use blst::min_pk::SecretKey;
    use dg_xch_pos2::params::Range;
    use std::io::Cursor;

    fn memo() -> Vec<u8> {
        let farmer = SecretKey::key_gen_v3(&[13; 32], &[]).unwrap();
        let master = SecretKey::key_gen_v3(&[29; 32], &[]).unwrap();
        [
            vec![4; 32],
            farmer.sk_to_pk().to_bytes().to_vec(),
            master.to_bytes().to_vec(),
        ]
        .concat()
    }

    fn fixture(size: u16) -> (Vec<u8>, Vec<u64>) {
        fixture_for_memo(size, memo(), crate::SignatureProfile::Bls12381Aug)
    }
    fn fixture_for_memo(
        size: u16,
        memo: Vec<u8>,
        profile: crate::SignatureProfile,
    ) -> (Vec<u8>, Vec<u64>) {
        let id = crate::group_id_for_profile(&memo, 2, profile).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let mut value = 0;
        let values: Vec<_> = (0..64u64)
            .map(|i| {
                value += (11 + (i % 19) * 7003 + (i % 7) * 5107) * u64::from(size);
                value
            })
            .collect();
        let mut dest = Cursor::new(Vec::new());
        write(
            &mut dest,
            &params,
            0,
            size,
            &memo,
            &AtomicBool::new(false),
            |_, region| {
                for i in 0..size {
                    region.extend(values.iter().map(|v| v + u64::from(i) * ((1 << 24) + 13)));
                }
                Ok(())
            },
        )
        .unwrap();
        (dest.into_inner(), values)
    }

    #[test]
    fn reference_group_chunk_and_directory_match_chia_pos2_1_0_1() {
        // Chia's PlotGroupFile::writeData with the same 64 fragments per
        // region emits this exact payload and Rice-coded directory at k18.
        let (bytes, values) = fixture(1);
        assert_eq!(
            hex::encode(dg_xch_core::utils::hash_256(&bytes[51 + 112..])),
            "11798b4f1822854380efcface7ca831bcfd687844d09ce87ca8c3c958ecd0548"
        );
        let mut reader = PlotReader::from_reader(Cursor::new(&bytes), false, 1 << 20).unwrap();
        assert_eq!(reader.info.chunks, 4096);
        let base = 4095 * (1u64 << 24);
        assert_eq!(
            reader
                .fragments_in_range(
                    Range {
                        start: base,
                        end: base + (1 << 24) - 1
                    },
                    &AtomicBool::new(false)
                )
                .unwrap(),
            values.iter().map(|v| v + base).collect::<Vec<_>>()
        );
        let mut invalid_bytes = bytes.clone();
        *invalid_bytes.last_mut().unwrap() ^= 16;
        assert!(PlotReader::from_reader(Cursor::new(invalid_bytes), false, 1 << 20).is_err());
        let mut invalid_bytes = bytes;
        invalid_bytes[5] ^= 1;
        assert!(crate::inspect_reader(&mut Cursor::new(invalid_bytes)).is_err());
    }

    #[test]
    fn grouped_falcon_memo_binds_each_member_to_public_key_commitments() {
        let req = crate::falcon::FalconPlotRequest {
            plot_public_key_id: [7; 48],
            pool: crate::PoolBinding::Contract([13; 32]),
            k: 18,
            strength: 2,
            index: 0,
            meta_group: 0,
            testnet: true,
        };
        let (base, memo) = req.identity_for_format(true).unwrap();
        let (bytes, _) = fixture_for_memo(2, memo.clone(), crate::SignatureProfile::FnDsa512V2);
        let mut disk = PlotReader::from_reader(Cursor::new(&bytes), true, 1 << 20).unwrap();
        assert_eq!(disk.params(), &base);
        assert_eq!(
            disk.info.signature_profile,
            crate::SignatureProfile::FnDsa512V2
        );
        disk.select_group_member(1).unwrap();
        assert_ne!(disk.params().plot_id(), base.plot_id());
        let mut corrupt = bytes;
        corrupt[51 + 40] ^= 1;
        assert!(crate::inspect_reader(&mut Cursor::new(corrupt)).is_err());
    }
    #[test]
    fn group_member_selection_returns_its_own_fragments_and_plot_id() {
        let (bytes, values) = fixture(2);
        let mut reader = PlotReader::from_reader(Cursor::new(bytes), true, 1 << 20).unwrap();
        let first = reader.info.plot_id;
        let range = Range {
            start: 0,
            end: (1 << 24) - 1,
        };
        assert_eq!(
            reader
                .fragments_in_range(range, &AtomicBool::new(false))
                .unwrap(),
            values
        );
        reader.select_group_member(1).unwrap();
        assert_ne!(first, reader.info.plot_id);
        assert_eq!(reader.params().plot_id().const_bytes(), reader.info.plot_id);
        assert_eq!(
            reader
                .fragments_in_range(range, &AtomicBool::new(false))
                .unwrap(),
            values.iter().map(|v| v + 13).collect::<Vec<_>>()
        );
        assert!(reader.select_group_member(2).is_err());
    }
}
