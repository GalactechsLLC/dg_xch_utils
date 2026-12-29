use crate::device::{self, Config, Record};
use crate::radix_kernels::{
    T0_SLOTS, T1_SLOTS, T2_SLOTS, T2_WORDS, t2_bucket_slot, t2_row_offsets,
};
use cuda_device::atomic::{AtomicOrdering, BlockAtomicU32, DeviceAtomicU32};
use cuda_device::{SharedArray, cuda_module, kernel, thread, warp};

const INFO_COUNT: u32 = 1 << 28;
// configuration[25] flags. Other tables always use full four-word rows.
pub(super) const TESTNET: u32 = 1;
pub(super) const PACK_ENDPOINTS: u32 = 2;
pub(super) const PACKED_INDEX_INPUT: u32 = 4;

const SECTION_KEYS: u32 = INFO_COUNT / 4;
const CHECKPOINT_SHIFT: u32 = 7;
// One low byte per boundary, including the sentinel. Align the absolute
// positions for groups of 128 keys to the next word.
const CHECKPOINT_BASE: usize = SECTION_KEYS as usize / 4 + 1;
pub(super) const SECTION_INDEX_WORDS: usize =
    CHECKPOINT_BASE + (SECTION_KEYS >> CHECKPOINT_SHIFT) as usize;
const LOCAL_OUTPUT_CAPACITY: usize = 512;
const MAX_RANGE: u32 = 64;
const WARP_GROUPS: u32 = 16;
pub(super) const SECTION_WARP_ROWS: u32 = WARP_GROUPS * 32;

// Each k28 strength-2 target uses 24 hash bits. The device supplies
// two partner-section bits and two slot bits when it forms the key.
#[inline(always)]
pub(super) fn target_words([x, y, z]: [u32; 3]) -> [u32; 4] {
    [
        x & 0x00ff_ffff,
        ((x >> 24) | (y << 8)) & 0x00ff_ffff,
        ((y >> 16) | (z << 16)) & 0x00ff_ffff,
        z >> 8,
    ]
}

// The host launches one warp per WARP_GROUPS groups of 32 rows.
// Rotate the starting group by an odd stride between blocks so nearby
// warps reach the CPU-prepared prefix at different times.
#[inline(always)]
fn first_group(block: u32, warp_in_block: u32) -> u32 {
    (block * 5 + warp_in_block) % WARP_GROUPS
}

#[test]
fn strided_warps_cover_every_group_once() {
    for threads in [192u32, 256, 384, 416, 512] {
        for rows in [1, 31, 32, 33, 8191, 8192, 8193, 32769] {
            let blocks = u32::div_ceil(rows, threads * WARP_GROUPS);
            let stride = blocks * threads;
            let mut visited = vec![false; rows.div_ceil(32) as usize];
            for block in 0..blocks {
                for warp in 0..threads / 32 {
                    let base = block * threads + warp * 32;
                    let phase = first_group(block, warp);
                    for group in 0..WARP_GROUPS {
                        let offset = base + ((phase + group) % WARP_GROUPS) * stride;
                        if offset < rows {
                            assert!(!std::mem::replace(
                                &mut visited[(offset / 32) as usize],
                                true
                            ));
                        }
                    }
                }
            }
            assert!(visited.iter().all(|&b| b));
        }
    }
}
pub(super) const MAX_MATCH_ROWS: u32 = u32::MAX / (4 * MAX_RANGE);
// A full index can certify a tighter bound on the number of partners
// per target. Keep the same worst-case u32 reservation limit in both cases.
const SHORT_RANGE: u32 = 16;
pub(super) const LARGE_DISPATCH: u32 = u32::MAX / (4 * SHORT_RANGE);

#[inline(always)]
fn range_limit(rows: u32) -> u32 {
    if rows > MAX_MATCH_ROWS {
        SHORT_RANGE
    } else {
        MAX_RANGE
    }
}

#[test]
fn carry_dispatch_bounds_all_four_reservations() {
    for rows in [MAX_MATCH_ROWS, MAX_MATCH_ROWS + 1, LARGE_DISPATCH] {
        assert!(rows.checked_mul(4 * range_limit(rows)).is_some());
    }
    assert_eq!(range_limit(MAX_MATCH_ROWS), 64);
    assert!((LARGE_DISPATCH + 1).checked_mul(4 * SHORT_RANGE).is_none());
}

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
fn aes_lookup<const REPLICAS: usize>(
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
    word: u32,
    shift: u32,
) -> u32 {
    if REPLICAS != 32 {
        return table[((word >> shift) & 255) as usize][replica];
    }
    use cuda_device::{dotprod::dp4a_u32, shared::cvta_generic_to_shared_u32};
    // Each row has 32 replicas in consecutive shared-memory banks. The
    // dot product selects the desired byte and scales it by the row stride.
    let ptr = table.as_ptr().cast::<u32>();
    // SAFETY: the carry matchers supply their own shared allocation.
    let base = unsafe { cvta_generic_to_shared_u32(ptr.cast()) };
    let address = dp4a_u32(word, 128 << shift, base + (replica as u32 & 31) * 4);
    // SAFETY: only carry matchers pass 32 replicas. Their shared allocation
    // spans all 256 rows, and both the row and bank offsets are in range.
    unsafe { *ptr.byte_add(address.wrapping_sub(base) as usize) }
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
    if REPLICAS == 32 {
        use cuda_device::prmt::prmt;

        let load = |word: u32, shift: u32| aes_lookup(table, replica, word, shift);
        // PRMT selectors list the source bytes from high to low output
        // byte, implementing the same 8, 16 and 24 bit rotations below.
        return load(first, 0)
            ^ prmt(load(second, 8), 0, 0x2103)
            ^ prmt(load(third, 16), 0, 0x1032)
            ^ prmt(load(fourth, 24), 0, 0x0321);
    }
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
    // Unroll four round pairs in the carry matchers. Further unrolling
    // increases the instruction footprint of the four target calculations.
    let pair = |state| {
        let state = aes_round(state, keys[0], table, replica);
        aes_round(state, keys[1], table, replica)
    };
    if REPLICAS == 32 {
        for _ in 0..ROUNDS / 4 {
            state = pair(pair(pair(pair(state))));
        }
        for _ in 0..ROUNDS % 4 {
            state = pair(state);
        }
    } else {
        for _ in 0..ROUNDS as u32 {
            state = pair(state);
        }
    }
    state
}

// The initial matcher reads 28-bit positions, so both high words
// of the pair input are zero. Use the fixed table value directly for
// those eight byte lookups and keep the same first round and key.
#[inline(always)]
fn initial_pair_round<const REPLICAS: usize>(
    left: u32,
    right: u32,
    key: [u32; 4],
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
) -> [u32; 4] {
    let byte = |word: u32, shift: u32| aes_lookup(table, replica, word, shift);
    let zero = device::AES_TABLE[0];
    let odd = zero.rotate_left(8) ^ zero.rotate_left(24);
    let even = zero ^ zero.rotate_left(16);
    [
        byte(left, 0) ^ byte(right, 16).rotate_left(16) ^ odd ^ key[0],
        byte(right, 8).rotate_left(8) ^ byte(left, 24).rotate_left(24) ^ even ^ key[1],
        byte(right, 0) ^ byte(left, 16).rotate_left(16) ^ odd ^ key[2],
        byte(left, 8).rotate_left(8) ^ byte(right, 24).rotate_left(24) ^ even ^ key[3],
    ]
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
        let low = meta as u32;
        let high = (meta >> 32) as u32;
        let byte = |word: u32, shift: u32| aes_lookup(table, replica, word, shift);
        let zero = device::AES_TABLE[0];
        let [k0, k1, k2, k3] = keys[0];
        // The table number fits in one byte. Defer the slot contribution
        // to word(), which adds it back separately for each of the four slots.
        let a = byte(number, 0)
            ^ zero.rotate_left(8)
            ^ byte(low, 16).rotate_left(16)
            ^ byte(high, 24).rotate_left(24)
            ^ k0;
        let first = byte(low, 8).rotate_left(8)
            ^ byte(high, 16).rotate_left(16)
            ^ zero.rotate_left(24)
            ^ k1;
        let c = byte(low, 0)
            ^ byte(high, 8).rotate_left(8)
            ^ zero.rotate_left(16)
            ^ zero.rotate_left(24)
            ^ k2;
        let d = byte(high, 0)
            ^ zero.rotate_left(8)
            ^ zero.rotate_left(16)
            ^ byte(low, 24).rotate_left(24)
            ^ k3;
        let second = [
            byte(a, 0) ^ byte(c, 16).rotate_left(16) ^ byte(d, 24).rotate_left(24) ^ keys[1][0],
            byte(c, 8).rotate_left(8)
                ^ byte(d, 16).rotate_left(16)
                ^ byte(a, 24).rotate_left(24)
                ^ keys[1][1],
            byte(c, 0) ^ byte(d, 8).rotate_left(8) ^ byte(a, 16).rotate_left(16) ^ keys[1][2],
            byte(d, 0) ^ byte(a, 8).rotate_left(8) ^ byte(c, 24).rotate_left(24) ^ keys[1][3],
        ];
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
    compact_keys: bool,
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
    let infos = if compact_keys {
        let low = warp::shuffle_sync(u32::MAX, infos[0], owner);
        [low & 255, (low >> 8) & 255, (low >> 16) & 255, low >> 24]
    } else {
        [
            warp::shuffle_sync(u32::MAX, infos[0], owner),
            warp::shuffle_sync(u32::MAX, infos[1], owner),
            warp::shuffle_sync(u32::MAX, infos[2], owner),
            warp::shuffle_sync(u32::MAX, infos[3], owner),
        ]
    };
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
fn packed_position_round_matches_full_words() {
    let table = device::AES_TABLE.map(|value| [value; 4]);
    let key = [0x1b34_a209, 0x7712_0000, 0, 0xa4a5_c2c3];
    for (lane, (left, right)) in [
        (0, 0),
        (1, 0x0fff_ffff),
        (0x0fff_ffff, 1),
        (0x0123_4567, 0x089a_bcde),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            initial_pair_round(left, right, key, &table, lane),
            aes_round([left, 0, right, 0], key, &table, lane)
        );
    }
}

#[test]
fn shared_target_prefix_preserves_all_four_hash_words() {
    // Keep this host reference on the scalar path. The hardware matching
    // test checks both 32-replica kernels against CPU targets and pairs.
    let table = device::AES_TABLE.map(|word| [word; 16]);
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

    // The CPU consumes the metadata half of a full T2 row. Gather it
    // into consecutive words to halve the transfer for T3.
    #[kernel]
    pub fn resident_stage_meta(input: &[[u32; 4]], start: u32, rows: u32, dest: *mut u64) {
        let i = thread::index_1d().get();
        if i < rows as usize {
            let row = input[start as usize + i];
            unsafe {
                dest.add(i)
                    .write(u64::from(row[0]) | u64::from(row[1]) << 32);
            }
        }
    }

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
        generate::<1, false>(
            configuration,
            output,
            counters,
            shared_aes.cast(),
            thread::index_1d().get(),
            core::ptr::null_mut(),
        );
    }

    #[kernel]
    pub fn resident_generate_replicated(
        configuration: [u32; 32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 16], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        generate::<16, false>(
            configuration,
            output,
            counters,
            shared_aes,
            thread::index_1d().get(),
            core::ptr::null_mut(),
        );
    }

    // A small grid can run alongside group encoding. Each block reuses
    // its shared table across multiple batches of T0 rows.
    #[kernel]
    pub fn resident_generate_ahead(
        configuration: [u32; 32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 16], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        generate::<16, true>(
            configuration,
            output,
            counters,
            shared_aes,
            thread::index_1d().get(),
            core::ptr::null_mut(),
        );
    }

    // T0 has 2^18 counters. Each record includes the low ten key bits.
    #[inline(always)]
    fn scatter_initial(
        position: u32,
        info: u32,
        bins: *mut u32,
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        if position >= INFO_COUNT || info >= INFO_COUNT {
            unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) }
                .fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let bucket = (info >> 10) as usize;
        let slot = unsafe { DeviceAtomicU32::from_ptr(bins.add(bucket)) }
            .fetch_add(1, AtomicOrdering::Relaxed) as usize;
        if slot >= T0_SLOTS {
            unsafe { DeviceAtomicU32::from_ptr(counters.add(3)) }
                .fetch_or(1, AtomicOrdering::Relaxed);
            return;
        }
        let value = u64::from(position) | (u64::from(info) << 54);
        unsafe {
            output
                .cast::<u64>()
                .add(bucket * T0_SLOTS + slot)
                .write(value)
        };
    }

    #[kernel]
    pub fn resident_generate_bins(
        configuration: [u32; 32],
        output: *mut [u32; 4],
        counters: *mut u32,
        bins: *mut u32,
        prefix: *const u64,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        let i = thread::index_1d().get();
        generate::<32, true>(configuration, output, counters, shared_aes, i, bins);
        // The prefetched rows remain intact until the histogram succeeds,
        // so a rare overflowing bucket can retry the ordinary generation.
        let mut pos = i;
        while pos < configuration[26] as usize {
            let v = unsafe { prefix.add(pos).read() };
            scatter_initial(v as u32, (v >> 32) as u32, bins, output, counters);
            pos += thread::gridDim_x() as usize * thread::blockDim_x() as usize;
        }
    }

    // SAFETY: shared_aes points to a full shared lookup table of 256
    // rows. Every thread must call this and reach a barrier before use.
    #[inline(always)]
    unsafe fn initialize_lookup(shared_aes: *mut [u32; 32], local: usize) {
        // A warp initializes all 32 replicas of one word in adjacent banks.
        let mut idx = local;
        while idx < 256 * 32 {
            unsafe {
                shared_aes
                    .cast::<u32>()
                    .add(idx)
                    .write(device::AES_TABLE[idx / 32]);
            }
            idx += thread::blockDim_x() as usize;
        }
    }

    #[inline(always)]
    fn generate<const LANES: usize, const REPEAT: bool>(
        configuration: [u32; 32],
        output: *mut [u32; 4],
        counters: *mut u32,
        shared_aes: *mut [u32; LANES],
        offset: usize,
        bins: *mut u32,
    ) {
        if LANES == 32 {
            // SAFETY: resident_generate_bins supplies the full shared array.
            unsafe { initialize_lookup(shared_aes.cast(), thread::threadIdx_x() as usize) };
        } else {
            let mut table_index = thread::threadIdx_x() as usize;
            while table_index < 256 {
                unsafe {
                    shared_aes
                        .add(table_index)
                        .write([device::AES_TABLE[table_index]; LANES]);
                }
                table_index += thread::blockDim_x() as usize;
            }
        }
        thread::sync_threads();
        let mut offset = offset;
        while offset < configuration[27] as usize {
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
            // Bucketed T0 has the same input shape as a T1 pair with
            // right position zero. Only word zero supplies the sort key.
            let lanes = if LANES == 32 {
                let keys = hash_keys(&configuration);
                let bank = thread::threadIdx_x() as usize % LANES;
                let first = initial_pair_round(input, 0, keys[0], table, bank);
                let state = aes_round(first, keys[1], table, bank);
                [target_word::<LANES, 14>(keys, state, table, bank), 0, 0, 0]
            } else {
                resident_hash::<LANES, 16>(
                    hash_keys(&configuration),
                    [input, 0, 0, 0],
                    table,
                    thread::threadIdx_x() as usize % LANES,
                )
            };
            let generated = device::generate_from_hash(PAIR_CONFIG, position, lanes);
            unsafe {
                if !bins.is_null() {
                    scatter_initial(position, generated.info, bins, output, counters);
                } else if configuration[25] & PACK_ENDPOINTS != 0 {
                    output
                        .cast::<u64>()
                        .add(offset)
                        .write(u64::from(position) | (u64::from(generated.info) << 32));
                } else {
                    output.add(offset).write([position, 0, generated.info, 0]);
                }
            }
            if !REPEAT {
                break;
            }
            offset += thread::gridDim_x() as usize * thread::blockDim_x() as usize;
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
        let packed = configuration[25] & PACKED_INDEX_INPUT != 0;
        if position < configuration[26]
            || position >= configuration[28]
            || (position >> u32::from(packed)) as usize >= input.len()
        {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let info_at = |i: u32| {
            if packed {
                // All lookbacks are bounded by the checked position.
                let row = unsafe { initial_record(input, i as usize) };
                if row.meta >= u64::from(INFO_COUNT) {
                    errors.fetch_or(4, AtomicOrdering::Relaxed);
                }
                row.info
            } else {
                input[i as usize][2]
            }
        };
        let info = info_at(position);
        if info >= INFO_COUNT {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        // Equal endpoints in a sorted run imply at least 17 rows. Signal
        // the host to use the usual smaller dispatch for this entire table.
        if position >= SHORT_RANGE && info_at(position - SHORT_RANGE) == info {
            unsafe { DeviceAtomicU32::from_ptr(counters.add(3)) }
                .fetch_or(1, AtomicOrdering::Relaxed);
        }
        let mut lower = 0;
        if position != 0 {
            let previous = info_at(position - 1);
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
        match_warps::<true, false>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (core::ptr::null(), 0),
            None,
        );
    }

    // SAFETY: input must be a CUDA-aligned table containing a packed
    // [x, info] pair at position. Each input element holds two such pairs.
    #[inline(always)]
    unsafe fn initial_record(input: &[[u32; 4]], position: usize) -> Record {
        let pair = unsafe { input.as_ptr().cast::<u64>().add(position).read() };
        record([pair as u32, 0, (pair >> 32) as u32, 0])
    }

    // SAFETY: position must be in bounds. All full input slices start on
    // 16-byte boundaries, including the two slices of a windowed match.
    #[inline(always)]
    unsafe fn full_record(input: &[[u32; 4]], position: usize) -> Record {
        let row = unsafe { input.as_ptr().add(position).cast::<u128>().read() };
        record([
            row as u32,
            (row >> 32) as u32,
            (row >> 64) as u32,
            (row >> 96) as u32,
        ])
    }

    #[kernel]
    pub fn resident_match_initial(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<false, true>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (core::ptr::null(), 0),
            None,
        );
    }

    #[kernel]
    pub fn resident_match_initial_bins(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        bins: *mut u32,
        capacity: u32,
        targets: *const [u32; 3],
        target_count: u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<false, true>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (targets, target_count),
            Some((bins, capacity, None)),
        );
    }

    // Compact T1 rows carry only the low byte of the key. A monotone
    // index agreeing with every bucket boundary proves that all 256
    // ranges in each bucket have the correct high bits. Check once in
    // order, before the matcher does four random lookups per input.
    #[kernel]
    pub fn resident_check_t1(index: &[u32], starts: *const u32, count: u32, counters: *mut u32) {
        let i = thread::index_1d().get();
        if i >= INFO_COUNT as usize {
            return;
        }
        let first = index[i];
        let last = index[i + 1];
        // SAFETY: starts has one entry per 256 keys and a final sentinel.
        if first > last
            || (i & 255 == 0 && first != unsafe { starts.add(i >> 8).read() })
            || (i == 0 && first != 0)
            || (i + 1 == INFO_COUNT as usize
                && (last != count || last != unsafe { starts.add((i >> 8) + 1).read() }))
        {
            let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
            errors.fetch_or(4, AtomicOrdering::Relaxed);
        }
        // Use the fourth status word for the dispatch bound, as in
        // resident_build_index. A long run is valid and selects a smaller grid.
        if last.wrapping_sub(first) > SHORT_RANGE {
            unsafe { DeviceAtomicU32::from_ptr(counters.add(3)) }
                .fetch_or(1, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn resident_match_middle_bins(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        bins: *mut u32,
        capacity: u32,
        targets: *const [u32; 3],
        target_count: u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<false, false>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (targets, target_count),
            Some((bins, capacity, None)),
        );
    }

    #[kernel]
    pub fn resident_match_wide_bins(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        bins: *mut u32,
        capacity: u32,
        spill: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<false, false>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (core::ptr::null(), 0),
            Some((bins, capacity, Some(spill))),
        );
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
        match_warps::<false, false>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (core::ptr::null(), 0),
            None,
        );
    }

    #[kernel]
    pub fn resident_match_prepared(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        targets: *const [u32; 3],
        target_count: u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        match_warps::<false, false>(
            configuration,
            input,
            None,
            index,
            output,
            counters,
            shared_aes,
            (targets, target_count),
            None,
        );
    }

    // Only the live left window and its right partner are borrowed.
    // The host can emit T2 rows into a disjoint retired prefix or an
    // unused tail beyond the boundary index on the same CUDA stream.
    #[kernel]
    pub fn resident_match_window(
        configuration: [u32; 32],
        input: *const [u32; 4],
        partner: [u32; 2],
        index: *const u32,
        output: *mut [u32; 4],
        counters: *mut u32,
    ) {
        static mut AES: SharedArray<[u32; 32], 256> = SharedArray::UNINIT;
        let shared_aes = unsafe { SharedArray::as_raw_mut_ptr(&raw mut AES) };
        let left = unsafe {
            core::slice::from_raw_parts(
                input.add(configuration[26] as usize),
                configuration[27] as usize,
            )
        };
        let right = unsafe {
            core::slice::from_raw_parts(input.add(partner[0] as usize), partner[1] as usize)
        };
        let index = unsafe { core::slice::from_raw_parts(index, INFO_COUNT as usize + 1) };
        match_warps::<false, false>(
            configuration,
            left,
            Some((partner[0], right)),
            index,
            output,
            counters,
            shared_aes,
            (core::ptr::null(), 0),
            None,
        );
    }

    // Carry partially occupied warps across groups of 32 inputs. T1 can
    // read [x, info] pairs and T2 can read compact metadata and key bytes.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn match_warps<const SECTIONS: bool, const INITIAL: bool>(
        configuration: [u32; 32],
        input: &[[u32; 4]],
        partner: Option<(u32, &[[u32; 4]])>,
        index: &[u32],
        output: *mut [u32; 4],
        counters: *mut u32,
        shared_aes: *mut [u32; 32],
        targets: (*const [u32; 3], u32),
        bins: Option<(*mut u32, u32, Option<*mut u32>)>,
    ) {
        let errors = unsafe { DeviceAtomicU32::from_ptr(counters.add(2)) };
        let bad_index = configuration[31] != 0
            || if SECTIONS {
                index.len() < SECTION_INDEX_WORDS
            } else {
                index.len() <= INFO_COUNT as usize
            };
        let middle = !INITIAL && bins.is_some();
        let (target_base, target_count) = targets;
        let input_rows = if partner.is_some() {
            configuration[27]
        } else if INITIAL || middle {
            configuration[28].div_ceil(2)
        } else {
            configuration[28]
        };
        if thread::blockDim_x() & 31 != 0
            || configuration[27] > LARGE_DISPATCH
            || target_count > configuration[27]
            || (target_count != 0 && (target_base.is_null() || target_base as usize & 3 != 0))
            || input_rows as usize > input.len()
            || configuration[26] > configuration[28]
            || configuration[27] > configuration[28] - configuration[26]
            || bad_index
            || (INITIAL && configuration[24] != 1)
            || (middle && configuration[24] != 2)
            || !(1..=3).contains(&configuration[24])
        {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        let local = thread::threadIdx_x() as usize;
        // SAFETY: this kernel has one 32-bank row per table word.
        unsafe { initialize_lookup(shared_aes, local) };
        thread::sync_threads();
        let table = unsafe { &*shared_aes.cast::<[[u32; 32]; 256]>() };
        let output_count = unsafe { DeviceAtomicU32::from_ptr(counters) };
        let pair_evaluations = unsafe { DeviceAtomicU32::from_ptr(counters.add(1)) };
        let keys = hash_keys(&configuration);
        let lane = (local & 31) as u32;
        let replica = local % 32;
        let number = if INITIAL { 1 } else { configuration[24] };
        let packed = number == 3 && configuration[25] & PACK_ENDPOINTS != 0;
        let lookup = |key: u32| {
            if SECTIONS {
                unsafe { section_range(index, key) }
            } else {
                (key, index[key as usize], index[key as usize + 1])
            }
        };
        // Take one contiguous group per warp from each grid-sized strip.
        // This shares both the prepared prefix and the more expensive
        // suffix across the grid. Empty groups must still carry any pending
        // candidates until the final iteration drains them.
        let block = thread::blockIdx_x();
        let base = block * thread::blockDim_x() + (local as u32 & !31);
        let stride = thread::gridDim_x() * thread::blockDim_x();
        let phase = first_group(block, local as u32 >> 5);
        let mut group = 0;
        let mut pending = (0u32, 0u32, record([0; 4]));
        let mut held = 0u32;
        // configure clears the dispatch counter. With enough budget even
        // for four maximum-length ranges per row, one add per warp suffices.
        // The launch bounds above guarantee that this product fits in u32.
        let max_pairs = configuration[27] * (4 * range_limit(configuration[27]));
        let prepaid = configuration[30] >= max_pairs;
        // A bin reserves its own physical slots. The warp can account
        // for their logical output capacity once at dispatch completion.
        // A null counter still selects linear output for a T2 retry.
        let scatter = bins.is_some_and(|(heads, _, _)| !heads.is_null());
        let mut emitted = 0u32;
        let mut evaluated = 0u32;
        while group < WARP_GROUPS {
            let offset = base + ((phase + group) % WARP_GROUPS) * stride;
            let end = configuration[27];

            let mut left = record([0; 4]);
            let mut ranges = [[0u32; 2]; 4];
            let mut match_infos = [0u32; 4];
            let mut pair_count = 0u32;
            if offset + lane < end {
                let origin = if partner.is_some() {
                    0
                } else {
                    configuration[26]
                };
                let i = (origin + offset + lane) as usize;
                left = if INITIAL {
                    unsafe { initial_record(input, i) }
                } else if middle {
                    // Only the section bits of a left key enter T2.
                    let v = unsafe { input.as_ptr().cast::<u64>().add(i).read() };
                    let section = u32::from(i as u32 >= index[1 << 26])
                        + u32::from(i as u32 >= index[2 << 26])
                        + u32::from(i as u32 >= index[3 << 26]);
                    record([v as u32, (v >> 32) as u32 & 0x00ff_ffff, section << 26, 0])
                } else {
                    // The validated left window bounds offset + lane.
                    unsafe { full_record(input, i) }
                };
                let find = |slot, word| {
                    lookup(device::target_from_hash(
                        PAIR_CONFIG,
                        number,
                        left,
                        slot,
                        word,
                    ))
                };
                // The prefix starts at this dispatch's first row. Keep
                // section selection, index lookup and validation on-device.
                let (a, b, c, d) = if offset + lane < target_count {
                    // SAFETY: the host keeps target_count aligned rows in a
                    // separate device buffer until this dispatch completes.
                    let packed = unsafe { target_base.add((offset + lane) as usize).read() };
                    let [a, b, c, d] = target_words(packed);
                    (find(0, a), find(1, b), find(2, c), find(3, d))
                } else {
                    let prefix = TargetPrefix::new(number, left.meta, keys, table, replica);
                    let target = |slot| find(slot, prefix.word(slot, keys, table, replica));
                    // Issue the independent index reads before checking
                    // their bounds. Fixed indices keep the ranges in registers.
                    (target(0), target(1), target(2), target(3))
                };
                let mut range = |(key, first, last): (u32, u32, u32)| {
                    let outside = if let Some((base, right)) = partner {
                        first < base || last.wrapping_sub(base) as usize > right.len()
                    } else {
                        last > configuration[28]
                    };
                    if first > last || outside {
                        errors.fetch_or(4, AtomicOrdering::Relaxed);
                    } else if last - first > range_limit(configuration[27]) {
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
            if middle {
                // Each pair still checks its own low byte from the T1 row.
                // One register holds all four targets across the pair loop.
                let [a, b, c, d] = match_infos;
                match_infos = [
                    (a & 255) | ((b & 255) << 8) | ((c & 255) << 16) | (d << 24),
                    0,
                    0,
                    0,
                ];
            }
            let (start, count) = warp_span(pair_count);
            if prepaid {
                evaluated += count;
            } else {
                let mut allowed = 0;
                if lane == 0 {
                    allowed = u32::from(
                        reserve(pair_evaluations, count, configuration[30], errors, 2).is_some(),
                    );
                }
                if warp::shuffle_sync(u32::MAX, allowed, 0) == 0 {
                    break;
                }
            }
            group += 1;
            let total = held + count;
            for iter in 0..total.div_ceil(32) {
                let i = (iter << 5) + lane;
                let new = warp_candidate(
                    i.saturating_sub(held),
                    start,
                    ranges,
                    match_infos,
                    middle,
                    left,
                );
                let (candidate, wanted, left) = if i < held { pending } else { new };
                // Keep the trailing candidates in the low lanes. The next
                // group fills the gaps before we evaluate another warp.
                if (iter + 1) * 32 > total && group < WARP_GROUPS {
                    pending = (candidate, wanted, left);
                    break;
                }
                let valid = i < total;
                let right = if valid && INITIAL {
                    unsafe { initial_record(input, candidate as usize) }
                } else if valid && middle {
                    let v = unsafe { input.as_ptr().cast::<u64>().add(candidate as usize).read() };
                    record([
                        v as u32,
                        (v >> 32) as u32 & 0x00ff_ffff,
                        (v >> 56) as u32,
                        0,
                    ])
                } else if valid {
                    // The checked index range bounds every live candidate.
                    // CUDA allocations and the row stride are 16-byte aligned.
                    let (base, right) = partner.unwrap_or((0, input));
                    let relative = candidate.wrapping_sub(base) as usize;
                    unsafe { full_record(right, relative) }
                } else {
                    record([0; 4])
                };
                if valid && right.info != wanted {
                    errors.fetch_or(4, AtomicOrdering::Relaxed);
                }
                // The carry matcher is always strength 2, pass zero. Only
                // the last column controls acceptance. T1 obtains its metadata
                // from the input pair and packed T3 emits only the fragment.
                let input_words = [
                    left.meta as u32,
                    (left.meta >> 32) as u32,
                    right.meta as u32,
                    (right.meta >> 32) as u32,
                ];
                let state = if INITIAL {
                    let first =
                        initial_pair_round(input_words[0], input_words[2], keys[0], table, replica);
                    let state = aes_round(first, keys[1], table, replica);
                    resident_hash::<32, 14>(keys, state, table, replica)
                } else {
                    resident_hash::<32, 15>(keys, input_words, table, replica)
                };
                let [a, b, c, d] = aes_round(state, keys[0], table, replica);
                let test = aes_column(table, replica, d, a, b, c) ^ keys[1][3];
                let accepted = test & ((1 << PAIR_CONFIG.strength) - 1) == 0;
                let destination = if scatter {
                    emitted += u32::from(valid && accepted);
                    0
                } else {
                    let mask = warp::ballot_sync(u32::MAX, valid && accepted);
                    if mask == 0 {
                        continue;
                    }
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
                    if dst == u32::MAX {
                        continue;
                    }
                    (dst + (mask & warp::lanemask_lt()).count_ones()) as usize
                };
                if valid && accepted {
                    let mut fields = [0, 0, 0, test];
                    if !packed {
                        fields[0] = aes_column(table, replica, a, b, c, d) ^ keys[1][0];
                        if number == 2 {
                            fields[1] = aes_column(table, replica, b, c, d, a) ^ keys[1][1];
                            fields[2] = aes_column(table, replica, c, d, a, b) ^ keys[1][2];
                        }
                    }
                    let pair = device::pair_fields_from_hash(
                        PAIR_CONFIG,
                        if number == 3 { 2 } else { number },
                        left,
                        right,
                        fields,
                    );
                    let meta = if number == 3 {
                        fragment(&configuration, left.x_bits, right.x_bits)
                    } else {
                        pair.meta
                    };
                    if let Some((bins, capacity, spill)) = bins
                        && !bins.is_null()
                    {
                        if pair.info >= INFO_COUNT || meta >> 56 != 0 || capacity < INFO_COUNT {
                            errors.fetch_or(4, AtomicOrdering::Relaxed);
                            continue;
                        }
                        let bucket = (pair.info >> if INITIAL { 8 } else { 9 }) as usize;
                        let head = unsafe { DeviceAtomicU32::from_ptr(bins.add(bucket)) };
                        let pos = head.fetch_add(1, AtomicOrdering::Relaxed) as usize;
                        if pos >= if INITIAL { T1_SLOTS } else { T2_SLOTS } {
                            // Preserve input and index for a linear retry.
                            unsafe { DeviceAtomicU32::from_ptr(counters.add(3)) }
                                .fetch_or(1, AtomicOrdering::Relaxed);
                            continue;
                        }
                        let low = meta | (u64::from(pair.info) << 56);
                        unsafe {
                            if INITIAL {
                                output.cast::<u64>().add(bucket * T1_SLOTS + pos).write(low);
                            } else if let Some(spill) = spill {
                                // One 16-byte store for the common case. The spare
                                // index holds another 168 compact rows per bucket.
                                let x = pair.x_bits | ((pair.info & 256) << 20);
                                if pos < T1_SLOTS {
                                    output
                                        .cast::<u128>()
                                        .add(bucket * T1_SLOTS + pos)
                                        .write(u128::from(low) | (u128::from(x) << 64));
                                } else {
                                    let ext = spill.add(bucket * T1_SLOTS);
                                    let i = pos - T1_SLOTS;
                                    ext.cast::<u64>().add(i).write(low);
                                    ext.add((T2_SLOTS - T1_SLOTS) * 2 + i).write(x);
                                }
                            } else {
                                let base =
                                    output.cast::<u32>().add(t2_bucket_slot(bucket) * T2_WORDS);
                                let (lo, x) = t2_row_offsets(pos);
                                base.add(lo).cast::<u64>().write(low);
                                base.add(x).write(pair.x_bits | ((pair.info & 256) << 20));
                            }
                        }
                        continue;
                    }
                    let value = [meta as u32, (meta >> 32) as u32, pair.info, pair.x_bits];
                    write_match(output, destination, value, packed, errors);
                }
            }
            held = total & 31;
        }
        if lane == 0 && evaluated != 0 {
            pair_evaluations.fetch_add(evaluated, AtomicOrdering::Relaxed);
        }
        if scatter {
            let (_, emitted) = warp_span(emitted);
            if lane == 0 {
                let _ = reserve(output_count, emitted, configuration[29], errors, 1);
            }
        }
    }

    #[inline(always)]
    fn write_match(
        output: *mut [u32; 4],
        index: usize,
        value: [u32; 4],
        packed: bool,
        errors: &DeviceAtomicU32,
    ) {
        // Validate the CUB key while it is still in a register. The host
        // checks this dispatch before submitting the next sort.
        if (packed && value[1] >> 24 != 0) || (!packed && value[2] >= INFO_COUNT) {
            errors.fetch_or(4, AtomicOrdering::Relaxed);
        }
        unsafe {
            if packed {
                output
                    .cast::<u64>()
                    .add(index)
                    .write(u64::from(value[0]) | (u64::from(value[1]) << 32));
            } else {
                // SAFETY: A full row starts on a 16-byte boundary in every
                // workspace, including retired inputs and the aligned spill.
                // Use one vector store for its four little-endian words.
                let row = u128::from(value[0])
                    | (u128::from(value[1]) << 32)
                    | (u128::from(value[2]) << 64)
                    | (u128::from(value[3]) << 96);
                output.cast::<u128>().add(index).write(row);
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
                        let pair =
                            warp_candidate(slot, warp_start, ranges, match_infos, false, left);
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
                        write_match(output, destination as usize, value, packed, errors);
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
            write_match(output, start as usize + position, value, packed, errors);
            position += thread::blockDim_x() as usize;
        }
    }
}
