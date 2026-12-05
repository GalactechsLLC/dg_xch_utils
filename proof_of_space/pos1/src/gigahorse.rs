use crate::chacha8::{ChachaContext, chacha8_get_keystream, chacha8_keysetup};
use crate::constants::{K_C3R, K_CHECKPOINT1INTERVAL};
use crate::encoding::ans_decode_deltas;
use crate::verifier::validate_proof;
use dg_xch_core::utils::hash_256;
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};

const MAGIC: &[u8; 19] = b"Proof of Space Plot";
const FORMAT: &[u8; 8] = b"mmx-v3.0";

/// Canonical bitmap layouts emitted by the GH 3.0 K32 plotter.
/// The F1 bitmap has 2^19 bits at every level; T5 bucket and T7 pointer
/// widths vary with the third header parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gh3Compression {
    level: u8,
}

impl Gh3Compression {
    pub fn from_level(level: u8) -> Result<Self, Error> {
        if !(29..=33).contains(&level) {
            return Err(invalid("Unsupported GH 3.0 compression level"));
        }
        Ok(Self { level })
    }

    pub fn from_parameters(parameters: [u8; 3]) -> Result<Self, Error> {
        let level = 38_u8
            .checked_sub(parameters[1])
            .ok_or_else(|| invalid("Invalid GH 3.0 compression parameters"))?;
        let layout = Self::from_level(level)?;
        if parameters != layout.parameters() {
            return Err(invalid("Unsupported GH 3.0 compression parameters"));
        }
        Ok(layout)
    }

    pub fn level(self) -> u8 {
        self.level
    }

    pub fn parameters(self) -> [u8; 3] {
        [0, 38 - self.level, self.level - 19]
    }

    pub fn bucket_bits(self) -> u8 {
        51 - self.level
    }

    pub fn bucket_count(self) -> u64 {
        1_u64 << self.bucket_bits()
    }

    pub fn pointer_bits(self) -> usize {
        usize::from(self.bucket_bits()) * 2
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gh3Header {
    pub plot_id: [u8; 32],
    pub compression_level: u8,
    pub compression_parameters: [u8; 3],
    pub encoding_parameters: [u8; 14],
    pub table_offsets: [u64; 5],
    pub header_size: u64,
    pub file_size: u64,
    encrypted_memo: Vec<u8>,
}

impl Gh3Header {
    pub fn read(reader: &mut (impl Read + Seek)) -> Result<Self, Error> {
        let file_size = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;
        if &read_array::<19>(reader)? != MAGIC {
            return Err(invalid("Invalid GH 3.0 plot magic"));
        }
        let plot_id = read_array(reader)?;
        if read_array::<1>(reader)? != [32] {
            return Err(invalid("GH 3.0 requires K32"));
        }
        if u16::from_be_bytes(read_array(reader)?) != FORMAT.len() as u16
            || &read_array::<8>(reader)? != FORMAT
        {
            return Err(invalid("Unsupported GH plot format; expected mmx-v3.0"));
        }
        let memo_size = usize::from(u16::from_be_bytes(read_array(reader)?));
        if !(1..=4096).contains(&memo_size) {
            return Err(invalid("Invalid GH 3.0 encrypted memo length"));
        }
        let mut encrypted_memo = vec![0; memo_size];
        reader.read_exact(&mut encrypted_memo)?;
        let compression_parameters: [u8; 3] = read_array(reader)?;
        let compression_level = Gh3Compression::from_parameters(compression_parameters)?.level();
        let encoding_parameters = read_array(reader)?;
        let mut table_offsets = [0; 5];
        for offset in &mut table_offsets {
            *offset = u64::from_be_bytes(read_array(reader)?);
        }
        let header_size = reader.stream_position()?;
        if table_offsets[0] < header_size
            || table_offsets.iter().any(|offset| *offset >= file_size)
            || table_offsets.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid("Invalid GH 3.0 table offsets"));
        }
        Ok(Self {
            plot_id,
            compression_level,
            compression_parameters,
            encoding_parameters,
            table_offsets,
            header_size,
            file_size,
            encrypted_memo,
        })
    }

    pub fn compression(&self) -> Result<Gh3Compression, Error> {
        let layout = Gh3Compression::from_parameters(self.compression_parameters)?;
        if layout.level() != self.compression_level {
            return Err(invalid("Inconsistent GH 3.0 compression level"));
        }
        Ok(layout)
    }

    #[must_use]
    pub fn encrypted_memo(&self) -> &[u8] {
        &self.encrypted_memo
    }

    pub fn decrypt_og_memo(&self) -> Result<Gh3OgMemo, Error> {
        match self.decrypt_memo()? {
            Gh3Memo::Og(memo) => Ok(memo),
            Gh3Memo::Portable(_) => Err(invalid("Expected a GH 3.0 OG memo")),
        }
    }

    pub fn decrypt_memo(&self) -> Result<Gh3Memo, Error> {
        self.compression()?;
        if !matches!(self.encrypted_memo.len(), 112 | 128) {
            return Err(invalid("GH 3.0 memo must contain 112 or 128 bytes"));
        }
        let stream = memo_stream(&self.plot_id);
        let mut plaintext = [0; 128];
        for ((output, encrypted), mask) in
            plaintext.iter_mut().zip(&self.encrypted_memo).zip(stream)
        {
            *output = encrypted ^ mask;
        }
        if self.encrypted_memo.len() == 112 {
            Ok(Gh3Memo::Portable(Gh3PortableMemo {
                pool_contract_puzzle_hash: plaintext[..32].try_into().unwrap(),
                farmer_public_key: plaintext[32..80].try_into().unwrap(),
                local_master_secret_key: plaintext[80..112].try_into().unwrap(),
            }))
        } else {
            Ok(Gh3Memo::Og(Gh3OgMemo {
                pool_public_key: plaintext[..48].try_into().unwrap(),
                farmer_public_key: plaintext[48..96].try_into().unwrap(),
                local_master_secret_key: plaintext[96..].try_into().unwrap(),
            }))
        }
    }

    pub fn verify_proof(
        &self,
        challenge: &[u8; 32],
        proof: &[u8],
        expected_quality: &[u8; 32],
    ) -> Result<(), Error> {
        let quality = validate_proof(&self.plot_id, 32, proof, challenge)?;
        if quality != (*expected_quality).into() {
            return Err(invalid(
                "GH proof quality does not match the expected quality",
            ));
        }
        Ok(())
    }
}

pub enum Gh3Memo {
    Og(Gh3OgMemo),
    Portable(Gh3PortableMemo),
}

pub struct Gh3PortableMemo {
    pub pool_contract_puzzle_hash: [u8; 32],
    pub farmer_public_key: [u8; 48],
    pub local_master_secret_key: [u8; 32],
}

pub struct Gh3OgMemo {
    pub pool_public_key: [u8; 48],
    pub farmer_public_key: [u8; 48],
    pub local_master_secret_key: [u8; 32],
}

pub fn encode_og_memo(plot_id: &[u8; 32], memo: &[u8; 128]) -> [u8; 128] {
    let mut result = memo_stream(plot_id);
    for (byte, plain) in result.iter_mut().zip(memo) {
        *byte ^= plain;
    }
    result
}

pub fn encode_portable_memo(plot_id: &[u8; 32], memo: &[u8; 112]) -> [u8; 112] {
    let stream = memo_stream(plot_id);
    std::array::from_fn(|index| memo[index] ^ stream[index])
}

fn memo_stream(plot_id: &[u8; 32]) -> [u8; 128] {
    let mut seed = [0_u8; 62];
    for (index, byte) in seed.iter_mut().enumerate() {
        *byte = u8::try_from(index).unwrap().wrapping_mul(201);
    }
    seed[14..46].copy_from_slice(plot_id);
    let key = hash_256(seed);
    let mut context = ChachaContext { input: [0; 16] };
    chacha8_keysetup(&mut context, &key, None);
    let mut stream = Vec::with_capacity(192);
    chacha8_get_keystream(&context, 29_489, 3, &mut stream);
    stream[1..129].try_into().unwrap()
}

pub struct Gh3Reader<Reader> {
    reader: Reader,
    header: Gh3Header,
    checkpoint_count: u64,
}

impl<Reader: Read + Seek> Gh3Reader<Reader> {
    pub fn new(mut reader: Reader) -> Result<Self, Error> {
        let header = Gh3Header::read(&mut reader)?;
        let checkpoint_bytes = header.table_offsets[3] - header.table_offsets[2];
        if checkpoint_bytes < 8 || checkpoint_bytes % 4 != 0 {
            return Err(invalid("Invalid GH 3.0 C1 table size"));
        }
        let checkpoint_count = checkpoint_bytes / 4 - 1;
        let mut result = Self {
            reader,
            header,
            checkpoint_count,
        };
        if result.checkpoint(checkpoint_count)? != 0 {
            return Err(invalid("Missing GH 3.0 C1 terminator"));
        }
        Ok(result)
    }

    #[must_use]
    pub fn header(&self) -> &Gh3Header {
        &self.header
    }

    pub fn matching_f7_indices(&mut self, challenge: &[u8; 32]) -> Result<Vec<u64>, Error> {
        let target = u32::from_be_bytes(challenge[..4].try_into().unwrap());
        let mut lower = 0;
        let mut upper = self.checkpoint_count;
        while lower < upper {
            let middle = lower + (upper - lower) / 2;
            if self.checkpoint(middle)? < target {
                lower = middle + 1;
            } else {
                upper = middle;
            }
        }
        let mut park = lower.saturating_sub(1);
        let mut matches = Vec::new();
        while park < self.checkpoint_count {
            let base = self.checkpoint(park)?;
            if base > target {
                break;
            }
            for (position, value) in self.read_f7_park(park, base)?.into_iter().enumerate() {
                if value == target {
                    matches.push(park * u64::from(K_CHECKPOINT1INTERVAL) + position as u64);
                }
            }
            if matches.len() > 65536 {
                return Err(invalid("Excessive GH 3.0 F7 matches"));
            }
            park += 1;
        }
        Ok(matches)
    }

    fn checkpoint(&mut self, index: u64) -> Result<u32, Error> {
        if index > self.checkpoint_count {
            return Err(invalid("GH 3.0 checkpoint index out of range"));
        }
        self.reader
            .seek(SeekFrom::Start(self.header.table_offsets[2] + index * 4))?;
        Ok(u32::from_be_bytes(read_array(&mut self.reader)?))
    }

    pub fn c30_bucket_indices(&mut self, f7_index: u64) -> Result<Vec<u64>, Error> {
        self.require_c30()?;
        self.bucket_indices(f7_index)
    }

    pub fn c30_quality_bucket_indices(
        &mut self,
        f7_index: u64,
        challenge: &[u8; 32],
    ) -> Result<Vec<u64>, Error> {
        self.require_c30()?;
        self.quality_bucket_indices(f7_index, challenge)
    }

    fn require_c30(&self) -> Result<(), Error> {
        if self.header.compression()?.level() != 30 {
            return Err(invalid("C30 reader API requires C30 parameters"));
        }
        Ok(())
    }

    pub fn bucket_indices(&mut self, f7_index: u64) -> Result<Vec<u64>, Error> {
        self.selected_bucket_indices(f7_index, None)
    }

    pub fn quality_bucket_indices(
        &mut self,
        f7_index: u64,
        challenge: &[u8; 32],
    ) -> Result<Vec<u64>, Error> {
        self.selected_bucket_indices(f7_index, Some((challenge[31] >> 4) & 1))
    }

    fn selected_bucket_indices(
        &mut self,
        f7_index: u64,
        quality_side: Option<u8>,
    ) -> Result<Vec<u64>, Error> {
        let layout = self.header.compression()?;
        let pointer_bits = layout.pointer_bits();
        let park_size = u64::from(u32::from_le_bytes(
            self.header.encoding_parameters[4..8].try_into().unwrap(),
        ));
        let address = self.header.table_offsets[1]
            .checked_add(
                (f7_index / 16384)
                    .checked_mul(park_size)
                    .ok_or_else(|| invalid("T7 offset overflow"))?,
            )
            .ok_or_else(|| invalid("T7 offset overflow"))?;
        let park = self.read_region(address, park_size as usize, self.header.table_offsets[2])?;
        let bit = (f7_index % 16384) as usize * pointer_bits;
        let encoded = read_bits(&park, bit, pointer_bits)?;
        let point = encoded >> 1;
        if point == 0 {
            return Err(invalid("Invalid GH 3.0 line point"));
        }
        let mut lower = 1_u64;
        let mut upper = layout.bucket_count() + 2;
        while lower + 1 < upper {
            let middle = (lower + upper) / 2;
            if middle * (middle - 1) / 2 <= point {
                lower = middle;
            } else {
                upper = middle;
            }
        }
        let remainder = point - lower * (lower - 1) / 2;
        let (first, second) = if remainder == 0 {
            (lower - 2, lower - 2)
        } else {
            (lower - 1, remainder - 1)
        };
        let flags_offset = pointer_bits * 16384 / 8;
        let compressed_size = u16::from_be_bytes(
            park.get(flags_offset..flags_offset + 2)
                .ok_or_else(|| invalid("Truncated T7 flags"))?
                .try_into()
                .unwrap(),
        ) as usize;
        let flags = if compressed_size == 0 {
            vec![0; 32768]
        } else {
            let payload = park
                .get(flags_offset + 2..flags_offset + 2 + compressed_size)
                .ok_or_else(|| invalid("Invalid T7 flags size"))?;
            decode_binary(
                payload,
                32768,
                u16::from_le_bytes(self.header.encoding_parameters[12..14].try_into().unwrap()),
            )?
        };
        let mut indices = Vec::with_capacity(4);
        let position = (f7_index % 16384) as usize * 2;
        if quality_side.is_none_or(|side| u64::from(side) != encoded & 1) {
            indices.push(first);
            if flags[position] != 0 {
                indices.push(first + 1);
            }
        }
        if quality_side.is_none_or(|side| u64::from(side) == encoded & 1) {
            indices.push(second);
            if flags[position + 1] != 0 {
                indices.push(second + 1);
            }
        }
        indices.sort_unstable();
        indices.dedup();
        if indices.iter().any(|index| *index >= layout.bucket_count()) {
            return Err(invalid("Invalid GH 3.0 bucket index"));
        }
        Ok(indices)
    }

    pub fn c30_bitmap(&mut self, index: u64) -> Result<Vec<u64>, Error> {
        self.require_c30()?;
        self.bitmap(index)
    }

    pub fn bitmap(&mut self, index: u64) -> Result<Vec<u64>, Error> {
        if index >= self.header.compression()?.bucket_count() {
            return Err(invalid("Invalid GH 3.0 bitmap request"));
        }
        let base = self.header.table_offsets[0];
        let limit = self.header.table_offsets[1];
        let prefix = self.read_region(base, 8, limit)?;
        let sizes_offset = u64::from_be_bytes(prefix.try_into().unwrap());
        if sizes_offset > limit - base {
            return Err(invalid("Invalid bitmap sizes offset"));
        }
        let group = self.read_region(base + 8 + (index / 1024) * 8, 8, limit)?;
        let mut offset = u64::from_be_bytes(group.try_into().unwrap());
        if offset > limit - base {
            return Err(invalid("Invalid bitmap group offset"));
        }
        let sizes = self.read_region(
            base + sizes_offset + (index / 1024) * 2048,
            (index as usize % 1024 + 1) * 2,
            limit,
        )?;
        let mut length = 0;
        for pair in sizes.as_chunks::<2>().0 {
            offset += length;
            length = u64::from(u16::from_le_bytes(*pair) ^ 0x1337);
        }
        let max_size = u32::from_le_bytes(self.header.encoding_parameters[..4].try_into().unwrap());
        if length == 0 || length > u64::from(max_size) {
            return Err(invalid("Invalid GH 3.0 bitmap length"));
        }
        let payload = self.read_region(base + offset, length as usize, limit)?;
        let bits = decode_binary(
            &payload,
            1 << 19,
            u16::from_le_bytes(self.header.encoding_parameters[10..12].try_into().unwrap()),
        )?;
        let mut bitmap = vec![0_u64; 1 << 13];
        for (position, bit) in bits.into_iter().enumerate() {
            bitmap[position / 64] |= u64::from(bit) << (position % 64);
        }
        Ok(bitmap)
    }

    fn read_region(&mut self, address: u64, length: usize, limit: u64) -> Result<Vec<u8>, Error> {
        if length > 1 << 20
            || address
                .checked_add(length as u64)
                .is_none_or(|end| end > limit)
        {
            return Err(invalid("GH region lies outside its table"));
        }
        self.reader.seek(SeekFrom::Start(address))?;
        let mut bytes = vec![0; length];
        self.reader.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn read_f7_park(&mut self, index: u64, base: u32) -> Result<Vec<u32>, Error> {
        let park_size = u64::from(u16::from_le_bytes(
            self.header.encoding_parameters[8..10].try_into().unwrap(),
        ));
        if park_size < 2 {
            return Err(invalid("Invalid GH 3.0 C3 park size"));
        }
        let address = self.header.table_offsets[4]
            .checked_add(
                index
                    .checked_mul(park_size)
                    .ok_or_else(|| invalid("C3 offset overflow"))?,
            )
            .ok_or_else(|| invalid("C3 offset overflow"))?;
        if address == self.header.file_size && index + 1 == self.checkpoint_count {
            return Ok(vec![base]);
        }
        if address > self.header.file_size || self.header.file_size - address < 2 {
            return Err(invalid("GH 3.0 C3 park lies outside the file"));
        }
        self.reader.seek(SeekFrom::Start(address))?;
        let compressed_size = usize::from(u16::from_be_bytes(read_array(&mut self.reader)?));
        if compressed_size == 0 {
            if index + 1 != self.checkpoint_count {
                return Err(invalid("Empty nonfinal GH 3.0 C3 park"));
            }
            return Ok(vec![base]);
        }
        if compressed_size as u64 > park_size - 2
            || compressed_size as u64 > self.header.file_size - address - 2
        {
            return Err(invalid("Invalid GH 3.0 C3 payload length"));
        }
        let mut compressed = vec![0; compressed_size];
        self.reader.read_exact(&mut compressed)?;
        let (count, deltas) = ans_decode_deltas(
            &compressed,
            compressed_size,
            K_CHECKPOINT1INTERVAL as usize,
            K_C3R,
        )?;
        if count >= K_CHECKPOINT1INTERVAL as usize || count > deltas.len() {
            return Err(invalid("Invalid GH 3.0 C3 delta count"));
        }
        let mut values = Vec::with_capacity(count + 1);
        values.push(base);
        let mut previous = base;
        for delta in &deltas[..count] {
            previous = previous
                .checked_add(u32::from(*delta))
                .ok_or_else(|| invalid("GH 3.0 F7 overflow"))?;
            values.push(previous);
        }
        Ok(values)
    }
}

#[must_use]
pub fn challenge_for(counter: u64) -> [u8; 32] {
    let mut seed = [0; 24];
    seed[..14].copy_from_slice(b"dg-gh3-diag-v1");
    seed[16..].copy_from_slice(&counter.to_le_bytes());
    hash_256(seed)
}

fn transport_key(plot_id: &[u8; 32], salt: u64) -> [u8; 32] {
    let mut seed = [0; 41];
    seed[..8].copy_from_slice(&salt.to_le_bytes());
    seed[8..40].copy_from_slice(plot_id);
    hash_256(seed)
}

#[must_use]
pub fn encrypt_challenge(plot_id: &[u8; 32], challenge: &[u8; 32], salt: u64) -> [u8; 32] {
    let mut encrypted = transport_key(plot_id, salt);
    for (byte, challenge_byte) in encrypted.iter_mut().zip(challenge) {
        *byte ^= challenge_byte;
    }
    encrypted
}

#[must_use]
pub fn decrypt_signature(plot_id: &[u8; 32], signature: &[u8; 96], salt: u64) -> [u8; 96] {
    let mut context = ChachaContext { input: [0; 16] };
    chacha8_keysetup(&mut context, &transport_key(plot_id, salt), None);
    let mut stream = Vec::with_capacity(128);
    chacha8_get_keystream(&context, 0, 2, &mut stream);
    let mut decrypted = *signature;
    for (byte, mask) in decrypted.iter_mut().zip(stream.iter().skip(1)) {
        *byte ^= mask;
    }
    decrypted
}

fn read_array<const SIZE: usize>(reader: &mut impl Read) -> Result<[u8; SIZE], Error> {
    let mut bytes = [0; SIZE];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

fn read_bits(bytes: &[u8], start: usize, count: usize) -> Result<u64, Error> {
    if count > 64
        || start
            .checked_add(count)
            .is_none_or(|end| end > bytes.len() * 8)
    {
        return Err(invalid("Invalid packed bit range"));
    }
    let mut value = 0;
    for bit in start..start + count {
        value = (value << 1) | u64::from((bytes[bit / 8] >> (7 - bit % 8)) & 1);
    }
    Ok(value)
}

fn decode_binary(input: &[u8], size: usize, frequency: u16) -> Result<Vec<u8>, Error> {
    use crate::finite_state_entropy::decompress::{build_dtable, decompress_using_dtable};
    use std::sync::Arc;
    if frequency == 0 || frequency >= 16384 {
        return Err(invalid("Invalid binary FSE frequency"));
    }
    let table = Arc::new(build_dtable(
        &[(16384 - frequency) as i16, frequency as i16],
        1,
        14,
    )?);
    let mut decoded = vec![0; size];
    let count = decompress_using_dtable(&mut decoded, size, input, input.len(), table)?;
    if count != size || decoded.iter().any(|value| *value > 1) {
        return Err(invalid("Invalid binary FSE output"));
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn header_bytes() -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&[7; 32]);
        bytes.push(32);
        bytes.extend_from_slice(&8_u16.to_be_bytes());
        bytes.extend_from_slice(FORMAT);
        bytes.extend_from_slice(&128_u16.to_be_bytes());
        bytes.extend_from_slice(&[9; 128]);
        bytes.extend_from_slice(&[0, 8, 11]);
        bytes.extend_from_slice(&[0; 14]);
        for offset in [256_u64, 512, 768, 1024, 1280] {
            bytes.extend_from_slice(&offset.to_be_bytes());
        }
        bytes.resize(1536, 0);
        bytes
    }

    #[test]
    fn reads_opaque_memo_and_compression() {
        let header = Gh3Header::read(&mut Cursor::new(header_bytes())).unwrap();
        assert_eq!(header.plot_id, [7; 32]);
        assert_eq!(header.compression_level, 30);
        assert_eq!(header.header_size, 249);
        assert_eq!(header.encrypted_memo(), &[9; 128]);
    }

    #[test]
    fn challenge_seed_is_stable() {
        assert_eq!(
            hex::encode(challenge_for(0)),
            "2bf7e386a39727dbe96f68be56425ed920c5d585bba606c2e73642602a24eee6"
        );
    }

    #[test]
    fn rejects_invalid_memo_variants() {
        let mut header = Gh3Header::read(&mut Cursor::new(header_bytes())).unwrap();
        header.compression_level = 28;
        assert!(header.decrypt_og_memo().is_err());
        header.compression_level = 30;
        header.compression_parameters = [0, 8, 10];
        assert!(header.decrypt_og_memo().is_err());
        header.compression_parameters = [0, 8, 11];
        header.encrypted_memo.resize(112, 0);
        assert!(header.decrypt_og_memo().is_err());
        for size in [0, 111, 113, 127, 129] {
            header.encrypted_memo.resize(size, 0);
            assert!(header.decrypt_memo().is_err());
        }
    }

    #[test]
    fn decrypts_reference_plotter_memos_for_every_level() {
        // Captured from upstream cuda_plot_k32_v3 fced558 at make_plot, before
        // any GPU work, using the public BLS generator as both synthetic keys.
        // The independent expected plot IDs also validate the recovered master key.
        let public_key = hex::decode(
            "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb",
        ).unwrap();
        let vectors = [
            (
                29,
                "afc854706bfdd864bbb957cf136c00f0179f4cb5c9f7e93ce86a6924063644ed",
                "879bb9a25abd3da458303916977d6bbbc5916ffaaadf0fe6ecb507eb5ffb50ad439536f963ffdf9dd0aa7b84d51d89ec881dcbcdb2259db5484c8ab9559ca3cf74584955e542a47a95af8b42d916f852f6b99b0438cf48bf20398336aba84e2f0edfc279a02bff8ca94f63a3c3a8a3333e77d37446b46db64289ebe1cd1ef617",
            ),
            (
                30,
                "68355f1bd18f47bb9044a2aae23e5d69b4a60937a77900d29cba0e5734fc5765",
                "8101535c45b8f56537c3e867aa23158e755668b708b779b87d473f67cfce90809c6be905ccab6f3886e2145c319c995f19e568b3b1923672ad0a7f7b3912634797be1175fef11108b7fcd7231ba73c4f9f1e2201ad1a65160b1c7738ee878e8a981c39d67b6f53325eefa8ca1414f9aba1f1596d32a4b9ebc5138298d50ff028",
            ),
            (
                31,
                "711b20f43a4d52dc3bd3b991466851a71c2a153805f9b7df2d06a8efa77f6365",
                "1a65017379370c8db8687d1d523d1cbb41790429ce09ba2d98be4414b35133acd17ba0f4e36250950b9472e063e7c3cd62d168090a9bde72e80c4265fc5312e3603f1e22864f32591471b15275a12a03f6bca256ca88b43aec3121f46bc22b3ebcec8268dd367aac6cc1e7660d5302afac333a2ca2c95ec6b29ed5b99dd277cc",
            ),
            (
                32,
                "6f34c1a53b58748186e93fe31f1520d7f438244cd29efb7707193814184124dd",
                "0d3a6b6ad69d189c33a52f236c7eb122542974e7c1d597b930c489bddcb126427c8a817c8bf14726d30e2be4bd78dc2f86fb3f67d18800ae6a4359436f821afca2f00425d4dcc09627793b0f289ffbc767c7f333ee85e53da5ee0999ad9e2a8ba917c1f1185e3fdec625e652a99effacf577f89513830ead33c757e49badb3d1",
            ),
            (
                33,
                "ade3429234a4db20168b299f08f8d7b9255d32ffed5f56b27d7d23ec8901e026",
                "48ce4f59f96fe240f3a6b31655b3bbb67ae327c9e68536ecb7112f684004d39c7b4bd4a5c15250365450e23fead343e817eb58465147e4595efbcf83315a955c95631b269e7e8a508a1a8340aab18cf59001e6b657582ea01633fb10cad729a0c126200ddcd8014a64e4b5423f924db6d877d926006d45d5f51b35cb8a37bd91",
            ),
        ];
        for (level, plot_id, encrypted) in vectors {
            let mut header = Gh3Header::read(&mut Cursor::new(header_bytes())).unwrap();
            header.compression_level = level;
            header.compression_parameters = [0, 38 - level, level - 19];
            hex::decode_to_slice(plot_id, &mut header.plot_id).unwrap();
            header.encrypted_memo = hex::decode(encrypted).unwrap();
            let memo = header.decrypt_og_memo().unwrap();
            assert_eq!(memo.pool_public_key.as_slice(), public_key);
            assert_eq!(memo.farmer_public_key.as_slice(), public_key);
            let master =
                blst::min_pk::SecretKey::from_bytes(&memo.local_master_secret_key).unwrap();
            let local = dg_xch_keys::master_sk_to_local_sk(&master).unwrap();
            let farmer = blst::min_pk::PublicKey::from_bytes(&memo.farmer_public_key).unwrap();
            let plot_key = dg_xch_core::blockchain::proof_of_space::generate_plot_public_key(
                &local.sk_to_pk(),
                &farmer,
                false,
            )
            .unwrap();
            let mut identity = memo.pool_public_key.to_vec();
            identity.extend_from_slice(&plot_key.to_bytes());
            assert_eq!(hash_256(identity), header.plot_id, "C{level}");
        }
    }

    #[test]
    fn decrypts_reference_portable_memos_for_every_level() {
        // Upstream fced558 captures use a zero contract hash and public BLS generator.
        // Re-deriving the taproot plot ID checks the recovered secret, not just the keys.
        let public_key = hex::decode(
            "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb",
        ).unwrap();
        let vectors = [
            (
                29,
                "4f37ca16ed14dccea5fc19e583401b73a0e237ab3215776f06ff2028cc6ce3b3",
                "a471ebfba64e490c7ab3d2b6df8f2432bbd311d73863cee0ae9df8d911fab2a4f3f5d903819a5603a0dba4a7faa2b8bf5e4963204d5d28d70cb8bb7bd2d3587274efd78d31b44ff541757fb9acd104e9fe3b6552520c103bd486af1aa5880bac7b5f0a4d5abeb2eed4845baf50a45e44",
            ),
            (
                30,
                "cb9bf2e9d890f025204277d411b013e37c7c4c766828cc5ed03c689b92cfbaad",
                "4f83b03eeddf2d46d08ebbb4d76cd20df593f8531597f9dba9ba885659ebe3becddb7fd957c042bac575d56f3380741f9c2fad19713d354767f8cea1c83299f4e7a41437f1867063ca8eee29b4df25acc4b35583064091858bb89680a436e5d3591e64479bee6f00f5151518740f2ae0",
            ),
            (
                31,
                "d44a94b1307ea9085c84eda5da54a1ecf87a6336c2d83acb2e5b0cc62eee610d",
                "cc8d2dc78e7f70c737d6e1cc411ee5b2a2350c360e038a17e1bdb7f4a0967d97359afddc109b8ff8ef452c9d5b130e64457b357ce0d36253fc8ce76e2d8a500cd27583704741eac5471396765d70f58d74b0a9d4151172b422884e2ec341c18b8078485ad200f4995746893222fefb66",
            ),
            (
                32,
                "8b588e2a3541dd0a7afc8f0792b76fecf92d3e5176f426e4d8b331a9fd911a28",
                "53accba4cf64893b7c0ee4766cd0af45c222348d0ae1937e4e477f6ec703ced65a216b3dc677c162fb60c5af572bf2402186ba974b596ce0349afff93dad2ac968c79713ee8c02d640d23e97878a6696dd4d8c844dd45edd4b7c400872d204ec1ca47de8257cf390c927611432f63b23",
            ),
            (
                33,
                "ae9ef06416380b1318f3c8cb45c685379e19584f1f6eebb89ef6ab45fb1f05fd",
                "0a5bdef007e902c679d5dad5b56e8b1eb0f1fb00ba469f1b30149dba420bc01764bbe2b60e055b9b345bf1c135eb8808e93afb81be36e5974468d94314df8d1551dfa268311f8d1b9ba9552aaeab7e08fa075d78579dadd8aa2d7a209f9faf987e218dd894b2c690d4519177dd66614f",
            ),
        ];
        for (level, plot_id, encrypted) in vectors {
            let mut header = Gh3Header::read(&mut Cursor::new(header_bytes())).unwrap();
            header.compression_level = level;
            header.compression_parameters = [0, 38 - level, level - 19];
            hex::decode_to_slice(plot_id, &mut header.plot_id).unwrap();
            header.encrypted_memo = hex::decode(encrypted).unwrap();
            let Gh3Memo::Portable(memo) = header.decrypt_memo().unwrap() else {
                panic!("expected portable memo for C{level}");
            };
            assert_eq!(memo.pool_contract_puzzle_hash, [0; 32]);
            assert_eq!(memo.farmer_public_key.as_slice(), public_key);
            let master =
                blst::min_pk::SecretKey::from_bytes(&memo.local_master_secret_key).unwrap();
            let local = dg_xch_keys::master_sk_to_local_sk(&master).unwrap();
            let farmer = blst::min_pk::PublicKey::from_bytes(&memo.farmer_public_key).unwrap();
            let plot_key = dg_xch_core::blockchain::proof_of_space::generate_plot_public_key(
                &local.sk_to_pk(),
                &farmer,
                true,
            )
            .unwrap();
            let mut identity = memo.pool_contract_puzzle_hash.to_vec();
            identity.extend_from_slice(&plot_key.to_bytes());
            assert_eq!(hash_256(identity), header.plot_id, "C{level}");
            assert!(header.decrypt_og_memo().is_err());
        }
    }

    fn checkpoint_fixture() -> Vec<u8> {
        let deltas = [1, 0, 1, 3].repeat(30);
        let compressed = crate::encoding::ans_encode_deltas(&deltas, K_C3R).unwrap();
        let park_size = u16::try_from(compressed.len() + 2).unwrap();
        let mut bytes = header_bytes();
        bytes[203..205].copy_from_slice(&park_size.to_le_bytes());
        for (index, offset) in [256_u64, 512, 768, 776, 784].into_iter().enumerate() {
            bytes[209 + index * 8..217 + index * 8].copy_from_slice(&offset.to_be_bytes());
        }
        bytes[768..772].copy_from_slice(&100_u32.to_be_bytes());
        bytes[772..776].fill(0);
        bytes[784..786].copy_from_slice(&(compressed.len() as u16).to_be_bytes());
        bytes[786..786 + compressed.len()].copy_from_slice(&compressed);
        bytes.truncate(786 + compressed.len());
        bytes
    }

    #[test]
    fn decodes_c30_bucket_pairs_and_rejects_bad_offsets() {
        let mut bytes = header_bytes();
        bytes.resize(88536, 0);
        bytes[199..203].copy_from_slice(&88006_u32.to_le_bytes());
        for (index, offset) in [256_u64, 512, 88518, 88526, 88534].into_iter().enumerate() {
            bytes[209 + index * 8..217 + index * 8].copy_from_slice(&offset.to_be_bytes());
        }
        let packed = ((101_u64 * 100 / 2 + 18) << 1) << 6;
        bytes[512..518].copy_from_slice(&packed.to_be_bytes()[2..]);
        let mut reader = Gh3Reader::new(Cursor::new(bytes.clone())).unwrap();
        assert_eq!(reader.c30_bucket_indices(0).unwrap(), [17, 100]);
        assert_eq!(
            reader.c30_quality_bucket_indices(0, &[0; 32]).unwrap(),
            [17]
        );
        assert_eq!(
            reader.c30_quality_bucket_indices(0, &[16; 32]).unwrap(),
            [100]
        );
        bytes[517] |= 64;
        let mut reversed = Gh3Reader::new(Cursor::new(bytes.clone())).unwrap();
        assert_eq!(
            reversed.c30_quality_bucket_indices(0, &[0; 32]).unwrap(),
            [100]
        );
        assert_eq!(
            reversed.c30_quality_bucket_indices(0, &[16; 32]).unwrap(),
            [17]
        );
        assert!(reader.c30_bucket_indices(u64::MAX).is_err());
        bytes[512..518].fill(0);
        assert!(
            Gh3Reader::new(Cursor::new(bytes.clone()))
                .unwrap()
                .c30_bucket_indices(0)
                .is_err()
        );
        bytes[256..264].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(
            Gh3Reader::new(Cursor::new(bytes))
                .unwrap()
                .c30_bitmap(0)
                .is_err()
        );
    }

    #[test]
    fn finds_duplicate_f7_values_in_compressed_checkpoint() {
        let mut reader = Gh3Reader::new(Cursor::new(checkpoint_fixture())).unwrap();
        let mut challenge = [0; 32];
        challenge[..4].copy_from_slice(&101_u32.to_be_bytes());
        assert_eq!(reader.matching_f7_indices(&challenge).unwrap(), [1, 2]);
        challenge[..4].copy_from_slice(&99_u32.to_be_bytes());
        assert!(reader.matching_f7_indices(&challenge).unwrap().is_empty());
        challenge[..4].copy_from_slice(&100_u32.to_be_bytes());
        assert_eq!(reader.matching_f7_indices(&challenge).unwrap(), [0]);
    }

    #[test]
    fn rejects_checkpoint_payload_outside_park() {
        let mut bytes = checkpoint_fixture();
        bytes[784..786].copy_from_slice(&u16::MAX.to_be_bytes());
        let mut reader = Gh3Reader::new(Cursor::new(bytes)).unwrap();
        let mut challenge = [0; 32];
        challenge[..4].copy_from_slice(&101_u32.to_be_bytes());
        assert!(reader.matching_f7_indices(&challenge).is_err());
    }
    fn encode_binary_fixture(symbols: &[u8], frequency: u16) -> Vec<u8> {
        use crate::finite_state_entropy::compress::{build_ctable, compress_using_ctable};
        let table = build_ctable(&[(16384 - frequency) as i16, frequency as i16], 1, 14).unwrap();
        compress_using_ctable(symbols, &table).unwrap()
    }

    #[test]
    fn all_levels_decode_compressed_quality_spill_flags() {
        let mut flags = vec![0; 32768];
        flags[0] = 1;
        flags[32767] = 1;
        let payload = encode_binary_fixture(&flags, 100);
        for level in 29..=33 {
            let layout = Gh3Compression::from_level(level).unwrap();
            let mut bytes = bucket_fixture(level, 100, 17, false);
            let flags_offset = 512 + layout.pointer_bits() * 16384 / 8;
            let c1 = flags_offset + 2 + payload.len();
            bytes.resize(c1 + 18, 0);
            bytes[199..203].copy_from_slice(&((c1 - 512) as u32).to_le_bytes());
            bytes[207..209].copy_from_slice(&100_u16.to_le_bytes());
            for (index, offset) in [c1, c1 + 8, c1 + 16].into_iter().enumerate() {
                bytes[225 + index * 8..233 + index * 8]
                    .copy_from_slice(&(offset as u64).to_be_bytes());
            }
            bytes[flags_offset..flags_offset + 2]
                .copy_from_slice(&(payload.len() as u16).to_be_bytes());
            bytes[flags_offset + 2..c1].copy_from_slice(&payload);
            let mut reader = Gh3Reader::new(Cursor::new(bytes)).unwrap();
            assert_eq!(reader.bucket_indices(0).unwrap(), [17, 100, 101]);
            assert_eq!(
                reader.quality_bucket_indices(0, &[16; 32]).unwrap(),
                [100, 101]
            );
            assert_eq!(reader.quality_bucket_indices(0, &[0; 32]).unwrap(), [17]);
            assert_eq!(reader.bucket_indices(16383).unwrap(), [17, 18, 100]);
        }
    }

    #[test]
    fn all_levels_decode_bitmaps_across_size_groups() {
        let mut symbols = vec![0; 1 << 19];
        for bit in [0, 63, 64, (1 << 19) - 1] {
            symbols[bit] = 1;
        }
        let payload = encode_binary_fixture(&symbols, 100);
        for level in 29..=33 {
            for index in [1023_u64, 1024] {
                let mut bytes = bucket_fixture(level, 100, 17, false);
                let sizes_offset = 32 + payload.len();
                let t7 = 256 + sizes_offset + 4096;
                let c1 = t7 + 2;
                bytes.resize(c1 + 18, 0);
                bytes[195..199].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                bytes[205..207].copy_from_slice(&100_u16.to_le_bytes());
                for (slot, offset) in [256, t7, c1, c1 + 8, c1 + 16].into_iter().enumerate() {
                    bytes[209 + slot * 8..217 + slot * 8]
                        .copy_from_slice(&(offset as u64).to_be_bytes());
                }
                bytes[256..264].copy_from_slice(&(sizes_offset as u64).to_be_bytes());
                for group in 0..2 {
                    bytes[264 + group * 8..272 + group * 8].copy_from_slice(&32_u64.to_be_bytes());
                }
                bytes[288..288 + payload.len()].copy_from_slice(&payload);
                for pair in bytes[256 + sizes_offset..t7].as_chunks_mut::<2>().0 {
                    pair.copy_from_slice(&0x1337_u16.to_le_bytes());
                }
                let size = 256 + sizes_offset + index as usize * 2;
                bytes[size..size + 2]
                    .copy_from_slice(&((payload.len() as u16) ^ 0x1337).to_le_bytes());
                let mut reader = Gh3Reader::new(Cursor::new(bytes)).unwrap();
                let bitmap = reader.bitmap(index).unwrap();
                assert_eq!(bitmap.len(), 8192);
                assert_eq!(bitmap.iter().map(|word| word.count_ones()).sum::<u32>(), 4);
                assert_eq!(bitmap[0], 1 | (1 << 63));
                assert_eq!(bitmap[1], 1);
                assert_eq!(bitmap[8191], 1 << 63);
            }
        }
    }

    #[test]
    fn canonical_compression_layouts() {
        for (level, parameters, bits) in [
            (29, [0, 9, 10], 44),
            (30, [0, 8, 11], 42),
            (31, [0, 7, 12], 40),
            (32, [0, 6, 13], 38),
            (33, [0, 5, 14], 36),
        ] {
            let layout = Gh3Compression::from_parameters(parameters).unwrap();
            assert_eq!(layout.level(), level);
            assert_eq!(layout.pointer_bits(), bits);
            assert_eq!(layout.bucket_count(), 1 << (bits / 2));
            let mut bytes = header_bytes();
            bytes[192..195].copy_from_slice(&parameters);
            assert_eq!(
                Gh3Header::read(&mut Cursor::new(bytes))
                    .unwrap()
                    .compression()
                    .unwrap(),
                layout
            );
        }
        for parameters in [[0, 8, 12], [0, 9, 11], [5, 8, 11], [0, 0, 0], [0, 255, 0]] {
            let mut bytes = header_bytes();
            bytes[192..195].copy_from_slice(&parameters);
            assert!(Gh3Header::read(&mut Cursor::new(bytes)).is_err());
        }
    }

    fn bucket_fixture(level: u8, first: u64, second: u64, reverse: bool) -> Vec<u8> {
        let layout = Gh3Compression::from_level(level).unwrap();
        let park_size = layout.pointer_bits() * 16384 / 8 + 2;
        let c1 = 512 + park_size;
        let mut bytes = header_bytes();
        bytes.resize(c1 + 18, 0);
        bytes[192..195].copy_from_slice(&layout.parameters());
        bytes[199..203].copy_from_slice(&(park_size as u32).to_le_bytes());
        for (index, offset) in [256, 512, c1, c1 + 8, c1 + 16].into_iter().enumerate() {
            bytes[209 + index * 8..217 + index * 8].copy_from_slice(&(offset as u64).to_be_bytes());
        }
        let point = if first == second {
            (first + 2) * (first + 1) / 2
        } else {
            (first + 1) * first / 2 + second + 1
        };
        let encoded = point * 2 + u64::from(reverse);
        // Test the final entry as well as the first to exercise park boundaries.
        for entry in [0, 16383] {
            for bit in 0..layout.pointer_bits() {
                let position = entry * layout.pointer_bits() + bit;
                bytes[512 + position / 8] |= (((encoded >> (layout.pointer_bits() - bit - 1)) & 1)
                    as u8)
                    << (7 - position % 8);
            }
        }
        bytes
    }

    #[test]
    fn all_levels_decode_bucket_pairs_quality_sides_and_park_boundaries() {
        for level in 29..=33 {
            let layout = Gh3Compression::from_level(level).unwrap();
            for (first, second) in [(100, 17), (0, 0), (17, 17), (layout.bucket_count() - 1, 0)] {
                for reverse in [false, true] {
                    let mut reader =
                        Gh3Reader::new(Cursor::new(bucket_fixture(level, first, second, reverse)))
                            .unwrap();
                    for entry in [0, 16383] {
                        let expected = if first == second {
                            vec![first]
                        } else {
                            vec![second, first]
                        };
                        assert_eq!(reader.bucket_indices(entry).unwrap(), expected);
                        assert_eq!(
                            reader.quality_bucket_indices(entry, &[0; 32]).unwrap(),
                            [if reverse { first } else { second }]
                        );
                        assert_eq!(
                            reader.quality_bucket_indices(entry, &[16; 32]).unwrap(),
                            [if reverse { second } else { first }]
                        );
                    }
                    assert!(reader.bucket_indices(16384).is_err());
                    assert!(reader.bitmap(layout.bucket_count()).is_err());
                    if level != 30 {
                        assert!(reader.c30_bucket_indices(0).is_err());
                    }
                }
            }
        }
    }
}
