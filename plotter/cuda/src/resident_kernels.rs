use crate::device::{self, Config, Record};
use cuda_device::atomic::{AtomicOrdering, BlockAtomicU32, DeviceAtomicU32};
use cuda_device::{SharedArray, cuda_module, kernel, thread, warp};

const INFO_COUNT: u32 = 1 << 28;
// configuration[25] flags. Other tables always use full four-word rows.
pub(super) const TESTNET: u32 = 1;
pub(super) const PACK_ENDPOINTS: u32 = 2;

const SECTION_KEYS: u32 = INFO_COUNT / 4;
const CHECKPOINT_SHIFT: u32 = 7;
// One low byte per boundary, including the sentinel. Align the absolute
// positions for groups of 128 keys to the next word.
const CHECKPOINT_BASE: usize = SECTION_KEYS as usize / 4 + 1;
pub(super) const SECTION_INDEX_WORDS: usize =
    CHECKPOINT_BASE + (SECTION_KEYS >> CHECKPOINT_SHIFT) as usize;
const LOCAL_OUTPUT_CAPACITY: usize = 512;
const MAX_RANGE: u32 = 64;
pub(super) const SECTION_WARP_ROWS: u32 = 16 * 32;
pub(super) const MAX_MATCH_ROWS: u32 = u32::MAX / (4 * MAX_RANGE);
const PAIR_CONFIG: Config = Config {
    plot_id: [0; 32],
    k: 28,
    strength: 2,
    testnet: 0,
    fragment_keys: [[0; 4]; 4],
};

// Each dispatch handles four consecutive match keys. Parameter 31 stores
// the first key (a multiple of four) and the strength offset in its low
// bits. Zero preserves the original strength-2 single-dispatch behavior,
// including the host-sorted resident pipeline.
#[derive(Clone, Copy)]
pub(super) struct MatchPass(pub u32);

impl MatchPass {
    #[inline(always)]
    fn config(self) -> Config {
        Config {
            strength: 2 + (self.0 & 3),
            ..PAIR_CONFIG
        }
    }

    #[inline(always)]
    pub fn units(self, number: u32) -> u32 {
        if number == 1 { 1 << (self.0 & 3) } else { 1 }
    }

    // Table one always has four keys. Its prescribed round count is
    // 16, 32 or 64. Use the existing 16-round routine for all but the
    // final unit, which the original target and pair paths handle below.
    #[inline(always)]
    fn prepare<const REPLICAS: usize>(
        self,
        number: u32,
        keys: [[u32; 4]; 2],
        mut words: [u32; 4],
        table: &[[u32; REPLICAS]; 256],
        replica: usize,
    ) -> [u32; 4] {
        for _ in 1..self.units(number) {
            words = resident_hash::<REPLICAS, 16>(keys, words, table, replica);
        }
        words
    }

    #[inline(always)]
    fn target<const REPLICAS: usize, const COMPACT: bool>(
        self,
        number: u32,
        left: Record,
        slot: u32,
        keys: [[u32; 4]; 2],
        table: &[[u32; REPLICAS]; 256],
        replica: usize,
    ) -> u32 {
        let key = (self.0 & !3) | slot;
        let input = [number, key, left.meta as u32, (left.meta >> 32) as u32];
        let words = self.prepare(number, keys, input, table, replica);
        let word = if COMPACT {
            target_word::<REPLICAS, 15>(keys, words, table, replica)
        } else {
            resident_hash::<REPLICAS, 16>(keys, words, table, replica)[0]
        };
        device::target_from_hash(self.config(), number, left, key, word)
    }

    #[inline(always)]
    fn pair<const REPLICAS: usize>(
        self,
        number: u32,
        left: Record,
        right: Record,
        keys: [[u32; 4]; 2],
        table: &[[u32; REPLICAS]; 256],
        replica: usize,
    ) -> Record {
        let input = [
            left.meta as u32,
            (left.meta >> 32) as u32,
            right.meta as u32,
            (right.meta >> 32) as u32,
        ];
        let words = self.prepare(number, keys, input, table, replica);
        let lanes = resident_hash::<REPLICAS, 16>(keys, words, table, replica);
        // The final fragment is assembled separately from the member keys.
        device::pair_fields_from_hash(
            self.config(),
            if number == 3 { 2 } else { number },
            left,
            right,
            lanes,
        )
    }
}

#[inline]
fn hash_keys(configuration: &[u32; 32]) -> [[u32; 4]; 2] {
    [
        [
            configuration[0],
            configuration[1],
            configuration[2],
            configuration[3],
        ],
        [
            configuration[4],
            configuration[5],
            configuration[6],
            configuration[7],
        ],
    ]
}

#[inline(always)]
fn aes_column<const REPLICAS: usize>(
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
    first: u32,
    second: u32,
    third: u32,
    fourth: u32,
) -> u32 {
    table[(first & 255) as usize][replica]
        ^ table[((second >> 8) & 255) as usize][replica].rotate_left(8)
        ^ table[((third >> 16) & 255) as usize][replica].rotate_left(16)
        ^ table[(fourth >> 24) as usize][replica].rotate_left(24)
}

#[inline(always)]
fn aes_round<const REPLICAS: usize>(
    state: [u32; 4],
    key: [u32; 4],
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
) -> [u32; 4] {
    [
        aes_column(table, replica, state[0], state[1], state[2], state[3]) ^ key[0],
        aes_column(table, replica, state[1], state[2], state[3], state[0]) ^ key[1],
        aes_column(table, replica, state[2], state[3], state[0], state[1]) ^ key[2],
        aes_column(table, replica, state[3], state[0], state[1], state[2]) ^ key[3],
    ]
}

#[inline(always)]
fn resident_hash<const REPLICAS: usize, const ROUNDS: usize>(
    keys: [[u32; 4]; 2],
    words: [u32; 4],
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
) -> [u32; 4] {
    let mut state = words;
    for _ in 0..ROUNDS as u32 {
        state = aes_round(state, keys[0], table, replica);
        state = aes_round(state, keys[1], table, replica);
    }
    state
}

#[inline(always)]
fn target_word<const REPLICAS: usize, const PAIRS: usize>(
    keys: [[u32; 4]; 2],
    words: [u32; 4],
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
) -> u32 {
    // A target consumes only the first column of the final AES round.
    let state = resident_hash::<REPLICAS, PAIRS>(keys, words, table, replica);
    let state = aes_round(state, keys[0], table, replica);
    aes_column(table, replica, state[0], state[1], state[2], state[3]) ^ keys[1][0]
}

// The four strength-2 inputs differ only in byte zero of word one.
// After one AES round only word one differs. In the next round the
// other three words contribute the same twelve lookups to every target.
#[derive(Clone, Copy)]
struct TargetPrefix {
    first: u32,
    second: [u32; 4],
}

impl TargetPrefix {
    #[inline(always)]
    fn new<const REPLICAS: usize>(
        number: u32,
        meta: u64,
        keys: [[u32; 4]; 2],
        table: &[[u32; REPLICAS]; 256],
        replica: usize,
    ) -> Self {
        let input = [number, 0, meta as u32, (meta >> 32) as u32];
        let mut state = aes_round(input, keys[0], table, replica);
        // Remove the zero-byte contribution from each placeholder.
        let zero = device::AES_TABLE[0];
        let first = state[1] ^ zero;
        state[1] = 0;
        let mut second = aes_round(state, keys[1], table, replica);
        second[0] ^= zero.rotate_left(8);
        second[1] ^= zero;
        second[2] ^= zero.rotate_left(24);
        second[3] ^= zero.rotate_left(16);
        Self { first, second }
    }

    #[inline(always)]
    fn word<const REPLICAS: usize>(
        self,
        slot: u32,
        keys: [[u32; 4]; 2],
        table: &[[u32; REPLICAS]; 256],
        replica: usize,
    ) -> u32 {
        let word = self.first ^ device::AES_TABLE[slot as usize];
        let state = [
            self.second[0] ^ table[((word >> 8) & 255) as usize][replica].rotate_left(8),
            self.second[1] ^ table[(word & 255) as usize][replica],
            self.second[2] ^ table[(word >> 24) as usize][replica].rotate_left(24),
            self.second[3] ^ table[((word >> 16) & 255) as usize][replica].rotate_left(16),
        ];
        // One of the sixteen round pairs is already complete.
        target_word::<REPLICAS, 14>(keys, state, table, replica)
    }
}

#[inline(always)]
fn lane_candidate(ordinal: u32, ranges: [[u32; 2]; 4], infos: [u32; 4]) -> (u32, u32) {
    // Fixed indices keep the four ranges eligible for registers. Repeated
    // cumulative ends from empty ranges are skipped automatically.
    let (base, info) = if ordinal < ranges[0][1] {
        (ranges[0][0], infos[0])
    } else if ordinal < ranges[1][1] {
        (ranges[1][0], infos[1])
    } else if ordinal < ranges[2][1] {
        (ranges[2][0], infos[2])
    } else {
        (ranges[3][0], infos[3])
    };
    (base.wrapping_add(ordinal), info)
}

#[inline(always)]
fn warp_span(count: u32) -> (u32, u32) {
    let lane = thread::threadIdx_x() & 31;
    let mut end = count;
    let mut distance = 1;
    while distance < 32 {
        let previous = warp::shuffle_up_sync(u32::MAX, end, distance);
        if lane >= distance {
            end = end.wrapping_add(previous);
        }
        distance *= 2;
    }
    (
        end.wrapping_sub(count),
        warp::shuffle_sync(u32::MAX, end, 31),
    )
}

// Every lane, including padding lanes, must participate in all shuffles. The
// caller masks out the final partial round before any candidate memory access.
#[inline(always)]
fn warp_candidate(
    ordinal: u32,
    start: u32,
    ranges: [[u32; 2]; 4],
    infos: [u32; 4],
    left: Record,
) -> (u32, u32, Record) {
    // Find the last lane starting at or before this ordinal. This skips lanes
    // with no pairs even when several lanes have identical starting offsets.
    let mut owner = 0;
    let mut bit = 16;
    while bit != 0 {
        let probe = owner | bit;
        let first = warp::shuffle_sync(u32::MAX, start, probe);
        if first <= ordinal {
            owner = probe;
        }
        bit >>= 1;
    }
    let relative = ordinal.wrapping_sub(warp::shuffle_sync(u32::MAX, start, owner));
    // Each validated target contains at most 64 candidates. The first three
    // cumulative ends fit in one byte each (64, 128, 192). No fourth end is needed.
    let ends = ranges[0][1] | (ranges[1][1] << 8) | (ranges[2][1] << 16);
    let ends = warp::shuffle_sync(u32::MAX, ends, owner);
    let ranges = [
        [
            warp::shuffle_sync(u32::MAX, ranges[0][0], owner),
            ends & 255,
        ],
        [
            warp::shuffle_sync(u32::MAX, ranges[1][0], owner),
            (ends >> 8) & 255,
        ],
        [
            warp::shuffle_sync(u32::MAX, ranges[2][0], owner),
            ends >> 16,
        ],
        [warp::shuffle_sync(u32::MAX, ranges[3][0], owner), 0],
    ];
    let infos = [
        warp::shuffle_sync(u32::MAX, infos[0], owner),
        warp::shuffle_sync(u32::MAX, infos[1], owner),
        warp::shuffle_sync(u32::MAX, infos[2], owner),
        warp::shuffle_sync(u32::MAX, infos[3], owner),
    ];
    let source = record([
        warp::shuffle_sync(u32::MAX, left.meta as u32, owner),
        warp::shuffle_sync(u32::MAX, (left.meta >> 32) as u32, owner),
        warp::shuffle_sync(u32::MAX, left.info, owner),
        warp::shuffle_sync(u32::MAX, left.x_bits, owner),
    ]);
    let (candidate, wanted) = lane_candidate(relative, ranges, infos);
    (candidate, wanted, source)
}

#[inline]
fn record(entry: [u32; 4]) -> Record {
    Record {
        meta: u64::from(entry[0]) | (u64::from(entry[1]) << 32),
        fragment: 0,
        info: entry[2],
        x_bits: entry[3],
        xs: [0; 8],
        valid: 1,
        reserved: 0,
    }
}

#[inline]
fn fragment(configuration: &[u32; 32], left: u32, right: u32) -> u64 {
    let (left, right) = device::fragment_round_halves(
        28,
        left,
        right,
        [configuration[8], configuration[9], configuration[10], 0],
    );
    let (left, right) = device::fragment_round_halves(
        28,
        left,
        right,
        [configuration[12], configuration[13], configuration[14], 0],
    );
    let (left, right) = device::fragment_round_halves(
        28,
        left,
        right,
        [configuration[16], configuration[17], configuration[18], 0],
    );
    let (left, right) = device::fragment_round_halves(
        28,
        left,
        right,
        [configuration[20], configuration[21], configuration[22], 0],
    );
    (u64::from(left) << 28) | u64::from(right)
}

#[test]
fn shared_target_prefix_preserves_all_four_hash_words() {
    let table = device::AES_TABLE.map(|word| [word; 32]);
    let keys = [
        [0xdead_beef, 0x789a_bcde, 0xaaaa_5555, 0xfedc_ba98],
        [0x5a5a_dbdb, 0xa5a5_3535, 0x1234_5678, 0xcafe_babe],
    ];
    for number in 1..=3 {
        for (lane, meta) in [
            0,
            1,
            0x0fff_ffff,
            0x0012_3456_789a_bcde,
            0x00ff_ffff_ffff_ffff,
        ]
        .into_iter()
        .enumerate()
        {
            let prefix = TargetPrefix::new(number, meta, keys, &table, lane);
            for slot in 0..4 {
                let input = [number, slot, meta as u32, (meta >> 32) as u32];
                assert_eq!(
                    prefix.word(slot, keys, &table, lane),
                    device::hash_with_keys(keys, input, 16, &device::AES_TABLE)[0]
                );
            }
        }
    }
}

#[test]
fn k28_match_passes_cover_the_standard_targets_and_pairs() {
    use crate::full_resident::match_passes;
    use dg_xch_pos2::{ProofParams, compute, device as reference};

    let table = device::AES_TABLE.map(|word| [word]);
    for strength in 2..=4 {
        let params = ProofParams::for_group([91; 32].into(), 2, 5, 28, strength).unwrap();
        let config = compute::config(&params);
        let mut words = [0u32; 32];
        for (dst, bytes) in words[..8].iter_mut().zip(config.plot_id.as_chunks::<4>().0) {
            *dst = u32::from_le_bytes(*bytes);
        }
        words[8..24].copy_from_slice(config.fragment_keys.as_flattened());
        let keys = hash_keys(&words);
        let mut cost = 1u64;
        for number in 1..=3 {
            let bits = params.num_meta_bits(number as usize);
            let left = Record {
                meta: 0x007b_1245_6712_3456 & ((1u64 << bits) - 1),
                info: 0x0f01_2345,
                x_bits: 0x0abc_def0,
                valid: 1,
                ..Record::default()
            };
            let public = |v: Record| reference::Record {
                meta: v.meta,
                info: v.info,
                x_bits: v.x_bits,
                valid: 1,
                ..reference::Record::default()
            };
            let mut key = 0;
            let mut accepted = 0;
            for pass in match_passes(&params, number) {
                if strength == 2 {
                    assert_eq!(pass.0, 0);
                }
                // Four target hashes plus four pairs for a uniform table.
                cost += u64::from(pass.units(number)) * 8;
                for slot in 0..4 {
                    let info = reference::target(config, number, public(left), key);
                    assert_eq!(
                        pass.target::<1, true>(number, left, slot, keys, &table, 0),
                        info
                    );
                    assert_eq!(
                        pass.target::<1, false>(number, left, slot, keys, &table, 0),
                        info
                    );
                    for i in 0..32 {
                        let right = Record {
                            meta: u64::from(key * 32 + i),
                            info,
                            x_bits: 257 * i,
                            valid: 1,
                            ..Record::default()
                        };
                        let expected = reference::pair(config, number, public(left), public(right));
                        let got = pass.pair(number, left, right, keys, &table, 0);
                        assert_eq!(got.valid, expected.valid);
                        if expected.valid != 0 {
                            accepted += 1;
                            assert_eq!(got.info, expected.info);
                            assert_eq!(got.meta, expected.meta);
                            assert_eq!(got.x_bits, expected.x_bits);
                            if number == 3 {
                                assert_eq!(
                                    fragment(&words, left.x_bits, right.x_bits),
                                    expected.fragment
                                );
                            }
                        }
                    }
                    key += 1;
                }
            }
            assert_eq!(u64::from(key), params.num_match_keys(number as usize));
            assert!(accepted > 0);
        }
        assert_eq!(cost, 1 + 6 * (1 << strength));
    }
}

#[inline]
fn reserve(
    counter: &DeviceAtomicU32,
    amount: u32,
    limit: u32,
    errors: &DeviceAtomicU32,
    flag: u32,
) -> Option<u32> {
    if amount == 0 {
        return Some(0);
    }
    // Four bounded ranges per row and at most one output per pair keep
    // even the sum of all attempted reservations within a u32.
    let start = counter.fetch_add(amount, AtomicOrdering::Relaxed);
    if start + amount <= limit {
        return Some(start);
    }
    // Saturate a failed dispatch so a late block cannot reuse a live range.
    counter.fetch_min(limit, AtomicOrdering::Relaxed);
    errors.fetch_or(flag, AtomicOrdering::Relaxed);
    None
}

#[inline(always)]
unsafe fn section_range(index: &[u32], key: u32) -> (u32, u32, u32) {
    let local = key & (SECTION_KEYS - 1);
    // The launch checks SECTION_INDEX_WORDS. Masking the key bounds both
    // the adjacent bytes (including the sentinel) and the checkpoint.
    let (base, low, high) = unsafe {
        let bytes = index.as_ptr().cast::<u8>().add(local as usize);
        let block = CHECKPOINT_BASE + (local >> CHECKPOINT_SHIFT) as usize;
        (
            *index.get_unchecked(block),
            bytes.read(),
            bytes.add(1).read(),
        )
    };
    // A group spans at most 255 rows, so subtraction modulo 256 recovers
    // both offsets even if the low byte wraps within this group.
    (
        key,
        base.wrapping_add(u32::from(low.wrapping_sub(base as u8))),
        base.wrapping_add(u32::from(high.wrapping_sub(base as u8))),
    )
}

#[test]
#[ignore = "requires an explicitly selected CUDA device"]
fn cuda_sections_index_wraps_bytes_and_rejects_checkpoint_overflow() {
    use cuda_core::{CudaContext, DeviceBuffer, simt::LaunchConfig};

    let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
        .unwrap()
        .parse()
        .unwrap();
    let context = CudaContext::new(ordinal).unwrap();
    let stream = context.default_stream();
    let module = kernels::load(&context).unwrap();
    let index = DeviceBuffer::<u32>::zeroed(&stream, SECTION_INDEX_WORDS).unwrap();
    let mut counters = DeviceBuffer::<u32>::zeroed(&stream, 4).unwrap();
    let start = 253;
    let origin = 3 * SECTION_KEYS;
    let mut rows = vec![[0u32; 4]; start];
    let mut build = |rows: &[[u32; 4]]| {
        let input = DeviceBuffer::from_host(&stream, rows).unwrap();
        let mut params = [0; 32];
        params[26] = start as u32;
        params[27] = (rows.len() - start) as u32;
        params[28] = rows.len() as u32;
        params[29] = 3;
        counters.zero_async(&stream).unwrap();
        unsafe {
            module.resident_build_section(
                &stream,
                LaunchConfig::for_num_elems(params[27].max(65536)),
                params,
                &input,
                index.cu_deviceptr() as *mut u32,
                counters.cu_deviceptr() as *mut u32,
            )
        }
        .unwrap();
        stream.synchronize().unwrap();
        counters.to_host_vec(&stream).unwrap()[2]
    };
    let check = |rows: &[[u32; 4]]| {
        let offsets = index.to_host_vec(&stream).unwrap();
        for key in [0, 1, 63, 127, 128, 129, 2047, 2048, SECTION_KEYS - 1] {
            let info = origin + key;
            let first = rows.partition_point(|e| e[2] < info) as u32;
            let last = rows.partition_point(|e| e[2] <= info) as u32;
            assert_eq!(
                unsafe { section_range(&offsets, info) },
                (info, first, last)
            );
        }
    };
    assert_eq!(build(&rows), 0);
    check(&rows);
    // The first 128 keys span exactly 255 rows and wrap the low byte.
    rows.extend((0..255).map(|i| [0, 0, origin + i / 2, 0]));
    rows.extend(
        (2048..SECTION_KEYS)
            .step_by(2048)
            .map(|i| [0, 0, origin + i, 0]),
    );
    rows.push([0, 0, origin + SECTION_KEYS - 1, 0]);
    assert_eq!(build(&rows), 0);
    check(&rows);
    rows.insert(start, [0, 0, origin, 0]);
    assert_eq!(build(&rows), 8);
}

// k28 rows have a 56-bit meta (or fragment) and two 28-bit fields.
// The spill is temporary. Sorting and matching still use aligned u128 rows.
#[inline(always)]
fn pack_spill(row: u128) -> (u64, u32, u16) {
    let info = (row >> 64) as u32;
    let x = (row >> 96) as u32;
    (
        row as u64 | (u64::from(info) << 56),
        (info >> 8) | (x << 20),
        (x >> 12) as u16,
    )
}

#[inline(always)]
fn unpack_spill(low: u64, middle: u32, high: u16) -> u128 {
    let meta = low & 0x00ff_ffff_ffff_ffff;
    let info = (low >> 56) as u32 | ((middle & 0x000f_ffff) << 8);
    let x = (middle >> 20) | (u32::from(high) << 12);
    u128::from(meta) | (u128::from(info) << 64) | (u128::from(x) << 96)
}

#[test]
fn section_spill_preserves_every_k28_bit() {
    let mask = 0x0fff_ffff_0fff_ffff_00ff_ffff_ffff_ffff_u128;
    for bit in 0..128 {
        let single = mask & (1u128 << bit);
        for row in [single, mask ^ single] {
            let (low, middle, high) = pack_spill(row);
            assert_eq!(unpack_spill(low, middle, high), row);
        }
    }
}

#[cuda_module]
pub mod kernels {
    use super::*;

    #[kernel]
    pub fn resident_save_spill(
        rows: *const [u32; 4],
        low: *mut u64,
        middle: *mut u32,
        high: *mut u16,
        count: u32,
    ) {
        let i = thread::index_1d().get();
        if i < count as usize {
            unsafe {
                let (a, b, c) = pack_spill(rows.cast::<u128>().add(i).read());
                low.add(i).write(a);
                middle.add(i).write(b);
                high.add(i).write(c);
            }
        }
    }

    #[kernel]
    pub fn resident_restore_spill(
        rows: *mut [u32; 4],
        low: *const u64,
        middle: *const u32,
        high: *const u16,
        count: u32,
    ) {
        let i = thread::index_1d().get();
        if i < count as usize {
            unsafe {
                let row = unpack_spill(low.add(i).read(), middle.add(i).read(), high.add(i).read());
                rows.cast::<u128>().add(i).write(row);
            }
        }
    }

    #[kernel]
    pub fn resident_extract_fragments(
        input: &[[u32; 4]],
        start: u32,
        count: u32,
        output: *mut u64,
        counters: *mut u32,
    ) {
        let offset = thread::index_1d().get();
        if offset >= count as usize {
            return;
        }
        let position = start as usize + offset;
        if position >= input.len() {
            let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let entry = input[position];
        unsafe {
            output
                .add(offset)
                .write(u64::from(entry[0]) | (u64::from(entry[1]) << 32));
        }
    }

    #[kernel]
    pub fn resident_generate(configuration: [u32; 32], output: *mut [u32; 4], counters: *mut u32) {
        static mut AES: SharedArray<u32, 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        generate::<1>(
            configuration,
            output,
            counters,
            shared_aes.cast(),
            thread::index_1d().get(),
        );
    }

    #[kernel]
    pub fn resident_generate_sections(
        configuration: [u32; 32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 16], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        generate::<16>(
            configuration,
            output,
            counters,
            shared_aes,
            thread::index_1d().get(),
        );
    }

    #[inline(always)]
    fn generate<const LANES: usize>(
        configuration: [u32; 32],
        output: *mut [u32; 4],
        counters: *mut u32,
        shared_aes: *mut [u32; LANES],
        offset: usize,
    ) {
        let mut table_index = thread::threadIdx_x() as usize;
        while table_index < 256 {
            unsafe {
                shared_aes
                    .add(table_index)
                    .write([device::AES_TABLE[table_index]; LANES]);
            }
            table_index += thread::blockDim_x() as usize;
        }
        thread::sync_threads();
        if offset >= configuration[27] as usize {
            return;
        }
        let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
        if offset >= configuration[29] as usize {
            errors.fetch_or(1, AtomicOrdering::Relaxed);
            return;
        }
        let position = configuration[26].wrapping_add(offset as u32);
        if position < configuration[26] || position >= INFO_COUNT {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let input = position
            ^ if configuration[25] & TESTNET != 0 {
                0xa3b1c4d7
            } else {
                0
            };
        let table = unsafe { &*shared_aes.cast::<[[u32; LANES]; 256]>() };
        let lanes = resident_hash::<LANES, 16>(
            hash_keys(&configuration),
            [input, 0, 0, 0],
            table,
            thread::threadIdx_x() as usize % LANES,
        );
        let generated = device::generate_from_hash(PAIR_CONFIG, position, lanes);
        unsafe {
            if configuration[25] & PACK_ENDPOINTS != 0 {
                output
                    .cast::<u64>()
                    .add(offset)
                    .write(u64::from(position) | (u64::from(generated.info) << 32));
            } else {
                output.add(offset).write([position, 0, generated.info, 0]);
            }
        }
    }

    #[kernel]
    pub fn resident_build_index(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: *mut u32,
        counters: *mut u32,
    ) {
        let offset = thread::index_1d().get();
        if offset >= configuration[27] as usize {
            return;
        }
        let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
        let position = configuration[26].wrapping_add(offset as u32);
        if position < configuration[26]
            || position >= configuration[28]
            || position as usize >= input.len()
        {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let info = input[position as usize][2];
        if info >= INFO_COUNT {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let mut lower = 0;
        if position != 0 {
            let previous = input[position as usize - 1][2];
            if previous > info {
                errors.fetch_or(4, AtomicOrdering::Relaxed);
                return;
            }
            lower = previous + 1;
        }
        if lower <= info {
            if info - lower >= 4096 {
                errors.fetch_or(4, AtomicOrdering::Relaxed);
                return;
            }
            for value in lower..=info {
                unsafe {
                    index.add(value as usize).write(position);
                }
            }
        }
        if position + 1 == configuration[28] {
            if INFO_COUNT - info > 4096 {
                errors.fetch_or(4, AtomicOrdering::Relaxed);
                return;
            }
            for value in info + 1..=INFO_COUNT {
                unsafe {
                    index.add(value as usize).write(configuration[28]);
                }
            }
        }
    }

    #[kernel]
    pub fn resident_build_section(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: *mut u32,
        counters: *mut u32,
    ) {
        let offset = thread::index_1d().get();
        let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
        let first = configuration[26];
        let len = configuration[27];
        let count = configuration[28];
        let section = configuration[29];
        if section >= 4 || count as usize > input.len() || first > count || len > count - first {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        if len == 0 {
            // There is no row to initialize the index. The host may launch
            // just one block, so stride to cover every key and checkpoint.
            let stride = thread::gridDim_x() as usize * thread::blockDim_x() as usize;
            let repeated = (first & 255) * 0x01010101;
            let mut i = offset;
            while i < SECTION_INDEX_WORDS {
                unsafe {
                    index
                        .add(i)
                        .write(if i < CHECKPOINT_BASE { repeated } else { first })
                };
                i += stride;
            }
            return;
        }
        if offset >= len as usize {
            return;
        }
        let position = first + offset as u32;
        let origin = section * SECTION_KEYS;
        let info = input[position as usize][2].wrapping_sub(origin);
        if info >= SECTION_KEYS {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        // Every boundary of a group must be representable relative to the
        // first row. This also catches 256 copies of a single key.
        if offset >= 255
            && input[position as usize - 255][2] >> CHECKPOINT_SHIFT
                == (origin + info) >> CHECKPOINT_SHIFT
        {
            errors.fetch_or(8, AtomicOrdering::Relaxed);
            return;
        }
        let mut lower = 0;
        if offset != 0 {
            let previous = input[position as usize - 1][2].wrapping_sub(origin);
            if previous > info {
                errors.fetch_or(4, AtomicOrdering::Relaxed);
                return;
            }
            lower = previous + 1;
        }
        let write = |value: u32, row: u32| unsafe {
            index.cast::<u8>().add(value as usize).write(row as u8);
            if value & ((1 << CHECKPOINT_SHIFT) - 1) == 0 {
                let block = CHECKPOINT_BASE + (value >> CHECKPOINT_SHIFT) as usize;
                index.add(block).write(row);
            }
        };
        if info >= lower + 4096 {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        for value in lower..=info {
            write(value, position);
        }
        if offset + 1 == len as usize {
            if SECTION_KEYS - info > 4096 {
                errors.fetch_or(4, AtomicOrdering::Relaxed);
                return;
            }
            for value in info + 1..SECTION_KEYS {
                write(value, position + 1);
            }
            // The one-past-end byte has no checkpoint of its own.
            unsafe {
                index
                    .cast::<u8>()
                    .add(SECTION_KEYS as usize)
                    .write((position + 1) as u8);
            }
        }
    }

    #[kernel]
    pub fn resident_match_table(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 1], 256> = SharedArray::UNINIT;
        static mut OUTPUT: SharedArray<[u32; 4], LOCAL_OUTPUT_CAPACITY> = SharedArray::UNINIT;
        static mut STATE: SharedArray<u32, 5> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        let shared_output = unsafe { SharedArray::as_raw_mut_ptr(&raw mut OUTPUT) };
        let state = unsafe { SharedArray::as_raw_mut_ptr(&raw mut STATE) };
        match_table::<1, false>(
            configuration,
            input,
            index,
            output,
            counters,
            shared_aes,
            shared_output,
            state,
        );
    }

    #[kernel]
    pub fn resident_match_table_replicated(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 8], 256> = SharedArray::UNINIT;
        static mut OUTPUT: SharedArray<[u32; 4], LOCAL_OUTPUT_CAPACITY> = SharedArray::UNINIT;
        static mut STATE: SharedArray<u32, 5> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        let shared_output = unsafe { SharedArray::as_raw_mut_ptr(&raw mut OUTPUT) };
        let state = unsafe { SharedArray::as_raw_mut_ptr(&raw mut STATE) };
        match_table::<8, false>(
            configuration,
            input,
            index,
            output,
            counters,
            shared_aes,
            shared_output,
            state,
        );
    }

    #[kernel]
    pub fn resident_match_table_warp(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        if thread::blockDim_x() & 31 != 0 {
            unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) }
                .fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        static mut AES: SharedArray<[u32; 16], 256> = SharedArray::UNINIT;
        static mut OUTPUT: SharedArray<[u32; 4], LOCAL_OUTPUT_CAPACITY> = SharedArray::UNINIT;
        static mut STATE: SharedArray<u32, 5> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        let shared_output = unsafe { SharedArray::as_raw_mut_ptr(&raw mut OUTPUT) };
        let state = unsafe { SharedArray::as_raw_mut_ptr(&raw mut STATE) };
        match_table::<16, true>(
            configuration,
            input,
            index,
            output,
            counters,
            shared_aes,
            shared_output,
            state,
        );
    }

    #[kernel]
    pub fn resident_match_sections(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<true>(configuration, input, index, output, counters, shared_aes);
    }

    #[kernel]
    pub fn resident_match_full_warps(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<false>(configuration, input, index, output, counters, shared_aes);
    }

    // Carry partially occupied warps across groups of 32 inputs. Only the
    // index representation differs between layouts.
    #[inline(always)]
    fn match_warps<const SECTIONS: bool>(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        shared_aes: *mut [u32; 32],
    ) {
        let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
        let bad_index = configuration[31] != 0
            || if SECTIONS {
                index.len() < SECTION_INDEX_WORDS
            } else {
                index.len() <= INFO_COUNT as usize
            };
        if thread::blockDim_x() & 31 != 0
            || configuration[27] > MAX_MATCH_ROWS
            || configuration[28] as usize > input.len()
            || configuration[26] > configuration[28]
            || configuration[27] > configuration[28] - configuration[26]
            || bad_index
            || !(1..=3).contains(&configuration[24])
        {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let local = thread::threadIdx_x() as usize;
        let mut idx = local;
        while idx < 256 {
            unsafe {
                shared_aes.add(idx).write([device::AES_TABLE[idx]; 32]);
            }
            idx += thread::blockDim_x() as usize;
        }
        thread::sync_threads();
        let table = unsafe { &*shared_aes.cast::<[[u32; 32]; 256]>() };
        let output_count = unsafe { DeviceAtomicU32::from_ptr(counters) };
        let pair_evaluations = unsafe { DeviceAtomicU32::from_ptr(counters.add(1)) };
        let keys = hash_keys(&configuration);
        let lane = (local & 31) as u32;
        let replica = local % 32;
        let number = configuration[24];
        let pass = MatchPass(0);
        let packed = number == 3 && configuration[25] & PACK_ENDPOINTS != 0;
        let lookup = |key: u32| {
            if SECTIONS {
                unsafe { section_range(index, key) }
            } else {
                (key, index[key as usize], index[key as usize + 1])
            }
        };
        // A warp owns several groups of consecutive inputs. All its lanes
        // stay live for the shuffles, including the final partial group.
        let warp = (thread::blockIdx_x() * thread::blockDim_x() + local as u32) >> 5;
        let mut offset = warp * SECTION_WARP_ROWS;
        let end = (offset + SECTION_WARP_ROWS).min(configuration[27]);
        let mut pending = (0u32, 0u32, record([0; 4]));
        let mut held = 0u32;
        while offset < end {
            let mut left = record([0; 4]);
            let mut ranges = [[0u32; 2]; 4];
            let mut match_infos = [0u32; 4];
            let mut pair_count = 0u32;
            if offset + lane < end {
                left = record(input[(configuration[26] + offset + lane) as usize]);
                // Expose the four independent index reads before checking
                // their bounds. Dynamically indexed arrays spill to local memory.
                let prefix = if SECTIONS {
                    Some(TargetPrefix::new(number, left.meta, keys, table, replica))
                } else {
                    None
                };
                let target = |slot| {
                    if let Some(prefix) = prefix {
                        let word = prefix.word(slot, keys, table, replica);
                        device::target_from_hash(PAIR_CONFIG, number, left, slot, word)
                    } else {
                        pass.target::<32, true>(number, left, slot, keys, table, replica)
                    }
                };
                let a = lookup(target(0));
                let b = lookup(target(1));
                let c = lookup(target(2));
                let d = lookup(target(3));
                let mut range = |(key, first, last): (u32, u32, u32)| {
                    if first > last || last > configuration[28] {
                        errors.fetch_or(4, AtomicOrdering::Relaxed);
                    } else if last - first > MAX_RANGE {
                        errors.fetch_or(8, AtomicOrdering::Relaxed);
                    } else {
                        let start = first.wrapping_sub(pair_count);
                        pair_count += last - first;
                        return ([start, pair_count], key);
                    }
                    ([0, pair_count], 0)
                };
                (ranges[0], match_infos[0]) = range(a);
                (ranges[1], match_infos[1]) = range(b);
                (ranges[2], match_infos[2]) = range(c);
                (ranges[3], match_infos[3]) = range(d);
            }
            let (start, count) = warp_span(pair_count);
            let mut allowed = 0;
            if lane == 0 {
                allowed = u32::from(
                    reserve(pair_evaluations, count, configuration[30], errors, 2).is_some(),
                );
            }
            if warp::shuffle_sync(u32::MAX, allowed, 0) == 0 {
                return;
            }
            offset += 32;
            let total = held + count;
            for iter in 0..total.div_ceil(32) {
                let i = (iter << 5) + lane;
                let new = warp_candidate(i.saturating_sub(held), start, ranges, match_infos, left);
                let (candidate, wanted, left) = if i < held { pending } else { new };
                // Keep the trailing candidates in the low lanes. The next
                // group fills the gaps before we evaluate another warp.
                if (iter + 1) * 32 > total && offset < end {
                    pending = (candidate, wanted, left);
                    break;
                }
                let valid = i < total;
                let right = if valid {
                    // The checked index range bounds every live candidate.
                    // CUDA allocations and the row stride are 16-byte aligned.
                    let row =
                        unsafe { input.as_ptr().add(candidate as usize).cast::<u128>().read() };
                    record([
                        row as u32,
                        (row >> 32) as u32,
                        (row >> 64) as u32,
                        (row >> 96) as u32,
                    ])
                } else {
                    record([0; 4])
                };
                if valid && right.info != wanted {
                    errors.fetch_or(4, AtomicOrdering::Relaxed);
                }
                let pair = pass.pair(number, left, right, keys, table, replica);
                let mask = warp::ballot_sync(u32::MAX, valid && pair.valid != 0);
                if mask == 0 {
                    continue;
                }
                // One reservation per warp. The set bits preceding this
                // lane give its position in the contiguous output range.
                let mut dst = u32::MAX;
                if lane == 0 {
                    dst = reserve(
                        output_count,
                        mask.count_ones(),
                        configuration[29],
                        errors,
                        1,
                    )
                    .unwrap_or(u32::MAX);
                }
                let dst = warp::shuffle_sync(u32::MAX, dst, 0);
                if (mask & (1 << lane)) != 0 && dst != u32::MAX {
                    let meta = if number == 3 {
                        fragment(&configuration, left.x_bits, right.x_bits)
                    } else {
                        pair.meta
                    };
                    let value = [meta as u32, (meta >> 32) as u32, pair.info, pair.x_bits];
                    write_match(
                        output,
                        (dst + (mask & warp::lanemask_lt()).count_ones()) as usize,
                        value,
                        packed,
                    );
                }
            }
            held = total & 31;
        }
    }

    #[inline(always)]
    fn write_match(output: *mut [u32; 4], index: usize, value: [u32; 4], packed: bool) {
        unsafe {
            if packed {
                output
                    .cast::<u64>()
                    .add(index)
                    .write(u64::from(value[0]) | (u64::from(value[1]) << 32));
            } else {
                output.add(index).write(value);
            }
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)] // Shared kernel implementation carries separate buffers.
    fn match_table<const REPLICAS: usize, const COMPACT: bool>(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        shared_aes: *mut [u32; REPLICAS],
        shared_output: *mut [u32; 4],
        state: *mut u32,
    ) {
        if configuration[27] > MAX_MATCH_ROWS {
            let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let local = thread::threadIdx_x() as usize;
        let replica = local % REPLICAS;
        let mut table_index = local;
        while table_index < 256 {
            unsafe {
                shared_aes
                    .add(table_index)
                    .write([device::AES_TABLE[table_index]; REPLICAS]);
            }
            table_index += thread::blockDim_x() as usize;
        }
        if local == 0 {
            for offset in 0..5 {
                unsafe {
                    state.add(offset).write(0);
                }
            }
        }
        thread::sync_threads();
        let group_output_count = unsafe { BlockAtomicU32::from_ptr(state) };
        let group_pair_count = unsafe { BlockAtomicU32::from_ptr(state.add(1)) };
        let output_count = unsafe { DeviceAtomicU32::from_ptr(counters) };
        let pair_evaluations = unsafe { DeviceAtomicU32::from_ptr(counters.add(1)) };
        let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
        let table = unsafe { &*shared_aes.cast::<[[u32; REPLICAS]; 256]>() };
        let keys = hash_keys(&configuration);
        let offset = thread::blockIdx_x() as usize * thread::blockDim_x() as usize + local;
        let position = configuration[26].wrapping_add(offset as u32);
        let is_active = offset < configuration[27] as usize;
        let number = configuration[24];
        let packed = number == 3 && configuration[25] & PACK_ENDPOINTS != 0;
        let pass = MatchPass(configuration[31]);
        let mut left = record([0; 4]);
        let mut ranges = [[0u32; 2]; 4];
        let mut match_infos = [0u32; 4];
        let mut pair_count = 0;
        if is_active {
            if position < configuration[26]
                || position >= configuration[28]
                || position as usize >= input.len()
                || !(1..=3).contains(&number)
                || index.len() <= INFO_COUNT as usize
            {
                errors.fetch_or(4, AtomicOrdering::Relaxed);
            } else {
                left = record(input[position as usize]);
                // Keep target slots statically addressed. A variable subscript
                // forces these per-lane ranges into CUDA local memory.
                macro_rules! collect_range {
                    ($target:expr) => {{
                        let wanted = pass.target::<REPLICAS, COMPACT>(
                            number,
                            left,
                            $target as u32,
                            keys,
                            table,
                            replica,
                        );
                        let first = index[wanted as usize];
                        let last = index[wanted as usize + 1];
                        if first > last || last > configuration[28] || last as usize > input.len() {
                            errors.fetch_or(4, AtomicOrdering::Relaxed);
                        } else if last - first > MAX_RANGE {
                            errors.fetch_or(8, AtomicOrdering::Relaxed);
                        } else {
                            // Compact ranges store an offset and an exclusive cumulative end.
                            // Adding an ordinal in this interval recovers first..last.
                            let start = if COMPACT {
                                first.wrapping_sub(pair_count)
                            } else {
                                first
                            };
                            pair_count += last - first;
                            ranges[$target] = [start, if COMPACT { pair_count } else { last }];
                            match_infos[$target] = wanted;
                        }
                    }};
                }
                if COMPACT {
                    collect_range!(0);
                    collect_range!(1);
                    collect_range!(2);
                    collect_range!(3);
                } else {
                    for target in 0..4 {
                        collect_range!(target);
                    }
                }
            }
        }
        let (warp_start, warp_count) = if COMPACT {
            // Tail lanes contributed zero pairs but remain available for hashing.
            let (start, count) = warp_span(pair_count);
            if local & 31 == 0 {
                group_pair_count.fetch_add(count, AtomicOrdering::Relaxed);
            }
            (start, count)
        } else {
            group_pair_count.fetch_add(pair_count, AtomicOrdering::Relaxed);
            (0, 0)
        };
        thread::sync_threads();
        if local == 0 {
            let amount = group_pair_count.load(AtomicOrdering::Relaxed);
            let allowed = errors.load(AtomicOrdering::Relaxed) == 0
                && reserve(pair_evaluations, amount, configuration[30], errors, 2).is_some();
            unsafe {
                state.add(2).write(u32::from(allowed));
            }
        }
        thread::sync_threads();
        if (COMPACT || is_active) && unsafe { state.add(2).read() } != 0 {
            // Compact warps process up to 32 pairs per iteration, irrespective
            // of the distribution across original left records.
            let passes = if COMPACT { 1 } else { 4 };
            for target in 0..passes {
                let range = if COMPACT {
                    0..warp_count.div_ceil(32)
                } else {
                    ranges[target][0]..ranges[target][1]
                };
                for ordinal in range {
                    let (candidate, wanted, left) = if COMPACT {
                        let slot = (ordinal << 5) | (local as u32 & 31);
                        let pair = warp_candidate(slot, warp_start, ranges, match_infos, left);
                        if slot >= warp_count {
                            continue;
                        }
                        pair
                    } else {
                        (ordinal, match_infos[target], left)
                    };
                    let right = record(input[candidate as usize]);
                    if right.info != wanted {
                        errors.fetch_or(4, AtomicOrdering::Relaxed);
                        continue;
                    }
                    let paired = pass.pair(number, left, right, keys, table, replica);
                    if paired.valid == 0 {
                        continue;
                    }
                    let meta = if number == 3 {
                        fragment(&configuration, left.x_bits, right.x_bits)
                    } else {
                        paired.meta
                    };
                    let value = [meta as u32, (meta >> 32) as u32, paired.info, paired.x_bits];
                    let location = group_output_count.fetch_add(1, AtomicOrdering::Relaxed);
                    if (location as usize) < LOCAL_OUTPUT_CAPACITY {
                        unsafe {
                            shared_output.add(location as usize).write(value);
                        }
                    } else if let Some(destination) =
                        reserve(output_count, 1, configuration[29], errors, 1)
                    {
                        write_match(output, destination as usize, value, packed);
                    }
                }
            }
        }
        thread::sync_threads();
        if local == 0 {
            let length = group_output_count
                .load(AtomicOrdering::Relaxed)
                .min(LOCAL_OUTPUT_CAPACITY as u32);
            if let Some(destination) = reserve(output_count, length, configuration[29], errors, 1) {
                unsafe {
                    state.add(3).write(destination);
                    state.add(4).write(length);
                }
            }
        }
        thread::sync_threads();
        let start = unsafe { state.add(3).read() };
        let length = unsafe { state.add(4).read() } as usize;
        let mut position = local;
        while position < length {
            let value = unsafe { shared_output.add(position).read() };
            write_match(output, start as usize + position, value, packed);
            position += thread::blockDim_x() as usize;
        }
    }
}
