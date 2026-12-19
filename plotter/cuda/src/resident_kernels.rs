use crate::device::{self, Config, Record};
use cuda_device::atomic::{AtomicOrdering, BlockAtomicU32, DeviceAtomicU32};
use cuda_device::{SharedArray, cuda_module, kernel, thread, warp};

const INFO_COUNT: u32 = 1 << 28;
const LOCAL_OUTPUT_CAPACITY: usize = 512;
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
            target_word(keys, words, table, replica)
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
    for _ in 0..ROUNDS {
        state = aes_round(state, keys[0], table, replica);
        state = aes_round(state, keys[1], table, replica);
    }
    state
}

#[inline(always)]
fn target_word<const REPLICAS: usize>(
    keys: [[u32; 4]; 2],
    words: [u32; 4],
    table: &[[u32; REPLICAS]; 256],
    replica: usize,
) -> u32 {
    // A target consumes only the first column of the final AES round.
    let state = resident_hash::<REPLICAS, 15>(keys, words, table, replica);
    let state = aes_round(state, keys[0], table, replica);
    aes_column(table, replica, state[0], state[1], state[2], state[3]) ^ keys[1][0]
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
    let mut observed = counter.load(AtomicOrdering::Relaxed);
    loop {
        if observed > limit || amount > limit - observed {
            errors.fetch_or(flag, AtomicOrdering::Relaxed);
            return None;
        }
        match counter.compare_exchange(
            observed,
            observed + amount,
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => return Some(observed),
            Err(current) => observed = current,
        }
    }
}

#[cuda_module]
pub mod kernels {
    use super::*;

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
        let mut table_index = thread::threadIdx_x() as usize;
        while table_index < 256 {
            unsafe {
                shared_aes
                    .add(table_index)
                    .write(device::AES_TABLE[table_index]);
            }
            table_index += thread::blockDim_x() as usize;
        }
        thread::sync_threads();
        let offset = thread::index_1d().get();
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
            ^ if configuration[25] != 0 {
                0xa3b1c4d7
            } else {
                0
            };
        let table = unsafe { &*shared_aes.cast::<[u32; 256]>() };
        let lanes = device::hash_with_keys(hash_keys(&configuration), [input, 0, 0, 0], 16, table);
        let generated = device::generate_from_hash(PAIR_CONFIG, position, lanes);
        unsafe {
            output.add(offset).write([position, 0, generated.info, 0]);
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
                for target in 0..4 {
                    let wanted = pass.target::<REPLICAS, COMPACT>(
                        number,
                        left,
                        target as u32,
                        keys,
                        table,
                        replica,
                    );
                    let first = index[wanted as usize];
                    let last = index[wanted as usize + 1];
                    if first > last || last > configuration[28] || last as usize > input.len() {
                        errors.fetch_or(4, AtomicOrdering::Relaxed);
                    } else if last - first > 64 {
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
                        ranges[target] = [start, if COMPACT { pair_count } else { last }];
                        match_infos[target] = wanted;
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
                        unsafe {
                            output.add(destination as usize).write(value);
                        }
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
            unsafe {
                output
                    .add(start as usize + position)
                    .write(shared_output.add(position).read());
            }
            position += thread::blockDim_x() as usize;
        }
    }
}
