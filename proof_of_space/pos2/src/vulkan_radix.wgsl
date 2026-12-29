struct Configuration {
    count: u32,
    blocks: u32,
    chunks: u32,
    shift: u32,
    final_table: u32,
    source_start: u32,
    target_start: u32,
    histogram_stride: u32,
}

@group(0) @binding(0) var<uniform> configuration: Configuration;
@group(0) @binding(1) var<storage, read> input_first: array<Row>;
@group(0) @binding(2) var<storage, read> input_second: array<Row>;
@group(0) @binding(3) var<storage, read> input_third: array<Row>;
@group(0) @binding(4) var<storage, read> input_fourth: array<Row>;
@group(0) @binding(5) var<storage, read> input_fifth: array<Row>;
@group(0) @binding(6) var<storage, read_write> output_first: array<Row>;
@group(0) @binding(7) var<storage, read_write> output_second: array<Row>;
@group(0) @binding(8) var<storage, read_write> output_third: array<Row>;
@group(0) @binding(9) var<storage, read_write> output_fourth: array<Row>;
@group(0) @binding(10) var<storage, read_write> output_fifth: array<Row>;
@group(0) @binding(11) var<storage, read_write> histogram: array<u32>;
@group(0) @binding(12) var<storage, read_write> sums: array<u32>;
@group(0) @binding(13) var<storage, read_write> bins: array<u32>;
@group(0) @binding(14) var<storage, read_write> errors: array<atomic<u32>>;

var<workgroup> group_histogram: array<atomic<u32>, 2048>;
var<workgroup> group_ranks: array<u32, 1024>;
var<workgroup> global_bases: array<u32, 256>;
var<workgroup> local_bases: array<u32, 256>;
var<workgroup> scan_totals: array<u32, 8>;
var<workgroup> sorted_entries: array<Row, 1024>;

const ITEMS: u32 = 1024u;
const BINS: u32 = 256u;
const SHARD_MASK: u32 = 0x03ffffffu;

// Metal reports a range of SIMD widths. Check each pipeline's actual width
// before indexing the eight histograms or scan totals. All threads must take
// the same branch because the radix passes synchronize the whole workgroup.
override metal: bool = false;
var<workgroup> bad_shape: atomic<u32>;

fn supported_shape(width: u32, subgroups: u32, lane: u32, subgroup: u32) -> bool {
    if !metal { return true; }
    // Metal skips automatic workgroup initialization. Finish the reset
    // before any subgroup can flag an unsupported width.
    if subgroup == 0u && lane == 0u {
        atomicStore(&bad_shape, 0u);
    }
    workgroupBarrier();
    if width < 32u || width > 128u || width * subgroups != 256u {
        atomicStore(&bad_shape, 1u);
    }
    if workgroupUniformLoad(&bad_shape) != 0u {
        atomicOr(&errors[0], 8u);
        return false;
    }
    return true;
}

fn load_row(shard: u32, offset: u32) -> Row {
    switch shard {
        case 0u: { return input_first[offset]; }
        case 1u: { return input_second[offset]; }
        case 2u: { return input_third[offset]; }
        case 3u: { return input_fourth[offset]; }
        case 4u: { return input_fifth[offset]; }
        default: {
            atomicOr(&errors[0], 4u);
            return Row(0u);
        }
    }
    return Row(0u);
}

fn store_row(shard: u32, offset: u32, value: Row) {
    switch shard {
        case 0u: { output_first[offset] = value; }
        case 1u: { output_second[offset] = value; }
        case 2u: { output_third[offset] = value; }
        case 3u: { output_fourth[offset] = value; }
        case 4u: { output_fifth[offset] = value; }
        default: { atomicOr(&errors[0], 4u); }
    }
}

fn digit(entry: Row) -> u32 {
    if configuration.final_table == 0u {
        return (match_info(entry) >> configuration.shift) & 255u;
    }
    if configuration.shift < 32u {
        return (entry.x >> configuration.shift) & 255u;
    }
    return (entry.y >> (configuration.shift - 32u)) & 255u;
}

fn matching_lanes(bucket: u32, valid: bool) -> vec4<u32> {
    var matching = subgroupBallot(valid);
    for (var bit = 0u; bit < 8u; bit += 1u) {
        let selected = (bucket & (1u << bit)) != 0u;
        let lanes = subgroupBallot(selected);
        matching &= select(~lanes, lanes, selected);
    }
    return matching;
}

fn lane_count(lanes: vec4<u32>) -> u32 {
    let counts = countOneBits(lanes);
    return counts.x + counts.y + counts.z + counts.w;
}

fn first_lane(lanes: vec4<u32>) -> u32 {
    if lanes.x != 0u { return firstTrailingBit(lanes.x); }
    if lanes.y != 0u { return 32u + firstTrailingBit(lanes.y); }
    if lanes.z != 0u { return 64u + firstTrailingBit(lanes.z); }
    if lanes.w != 0u { return 96u + firstTrailingBit(lanes.w); }
    return 0u;
}

fn preceding_lanes(lanes: vec4<u32>, lane: u32) -> u32 {
    var total = 0u;
    for (var word = 0u; word < 4u; word += 1u) {
        let start = word * 32u;
        if lane >= start + 32u {
            total += countOneBits(lanes[word]);
        } else if lane > start {
            total += countOneBits(lanes[word] & ((1u << (lane - start)) - 1u));
        }
    }
    return total;
}

fn block_inclusive(value: u32, lane: u32, subgroup: u32, width: u32, subgroups: u32) -> u32 {
    let inclusive = subgroupInclusiveAdd(value);
    if lane + 1u == width {
        scan_totals[subgroup] = inclusive;
    }
    workgroupBarrier();
    var subtotal = 0u;
    if subgroup == 0u && lane < subgroups {
        subtotal = scan_totals[lane];
    }
    let prefix = subgroupInclusiveAdd(subtotal);
    if subgroup == 0u && lane < subgroups {
        scan_totals[lane] = prefix;
    }
    workgroupBarrier();
    var preceding = 0u;
    if subgroup != 0u {
        preceding = scan_totals[subgroup - 1u];
    }
    let result = inclusive + preceding;
    workgroupBarrier();
    return result;
}

@compute @workgroup_size(256)
fn radix_histogram(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(num_workgroups) groups: vec3<u32>,
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let block = group.y * groups.x + group.x;
    if block >= configuration.blocks { return; }
    let local = subgroup * width + lane;
    // Counting needs no stable order. Metal can share one histogram and
    // skip the subgroup ballot for each of the eight digit bits.
    let histograms = select(subgroups, 1u, metal);
    for (var index = local; index < histograms * BINS; index += 256u) {
        atomicStore(&group_histogram[index], 0u);
    }
    workgroupBarrier();
    for (var iteration = 0u; iteration < 4u; iteration += 1u) {
        let position = block * ITEMS + subgroup * width * 4u + iteration * width + lane;
        let valid = position < configuration.count;
        var entry = Row(0u);
        if valid { entry = load_entry(position); }
        let bucket = digit(entry);
        if metal {
            if valid { atomicAdd(&group_histogram[bucket], 1u); }
        } else {
            let matching = matching_lanes(bucket, valid);
            if valid && lane == first_lane(matching) {
                atomicAdd(&group_histogram[subgroup * BINS + bucket], lane_count(matching));
            }
        }
        if valid && ((configuration.final_table == 0u && match_info(entry) >= 0x10000000u)
            || (configuration.final_table != 0u && entry.y >= 0x01000000u)) {
            atomicOr(&errors[0], 1u);
        }
    }
    workgroupBarrier();
    var total = 0u;
    for (var index = 0u; index < histograms; index += 1u) {
        total += atomicLoad(&group_histogram[index * BINS + local]);
    }
    histogram[local * configuration.histogram_stride + block] = total;
}

@compute @workgroup_size(256)
fn radix_prefix_chunks(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let local = subgroup * width + lane;
    let first = group.x * 1024u + local * 4u;
    let base = group.y * configuration.histogram_stride;
    var values = vec4<u32>(0u);
    for (var offset = 0u; offset < 4u; offset += 1u) {
        if first + offset < configuration.blocks {
            values[offset] = histogram[base + first + offset];
        }
    }
    let total = values.x + values.y + values.z + values.w;
    let inclusive = block_inclusive(total, lane, subgroup, width, subgroups);
    var prefix = inclusive - total;
    for (var offset = 0u; offset < 4u; offset += 1u) {
        if first + offset < configuration.blocks {
            histogram[base + first + offset] = prefix;
        }
        prefix += values[offset];
    }
    if local == 255u {
        sums[group.y * configuration.chunks + group.x] = inclusive;
    }
}

@compute @workgroup_size(256)
fn radix_prefix_totals(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let local = subgroup * width + lane;
    var start = 0u;
    var carry = 0u;
    while start < configuration.chunks {
        let position = start + local;
        var value = 0u;
        if position < configuration.chunks {
            value = sums[group.x * configuration.chunks + position];
        }
        let inclusive = block_inclusive(value, lane, subgroup, width, subgroups);
        if position < configuration.chunks {
            sums[group.x * configuration.chunks + position] = carry + inclusive - value;
        }
        carry += scan_totals[subgroups - 1u];
        workgroupBarrier();
        start += 256u;
    }
    if local == 0u { bins[group.x] = carry; }
}

@compute @workgroup_size(256)
fn radix_prefix_bins(
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let local = subgroup * width + lane;
    let value = bins[local];
    let inclusive = block_inclusive(value, lane, subgroup, width, subgroups);
    bins[local] = inclusive - value;
}

fn rank_tile(
    block: u32, tile_count: u32, lane: u32, subgroup: u32, width: u32, subgroups: u32,
) -> u32 {
    let local = subgroup * width + lane;
    for (var index = local; index < subgroups * BINS; index += 256u) {
        atomicStore(&group_histogram[index], 0u);
    }
    global_bases[local] = histogram[local * configuration.histogram_stride + block]
        + sums[local * configuration.chunks + block / 1024u] + bins[local];
    workgroupBarrier();
    for (var iteration = 0u; iteration < 4u; iteration += 1u) {
        let position = subgroup * width * 4u + iteration * width + lane;
        let valid = position < tile_count;
        var entry = Row(0u);
        if valid { entry = load_entry(block * ITEMS + position); }
        let bucket = digit(entry);
        let matching = matching_lanes(bucket, valid);
        let leader = first_lane(matching);
        var preceding = 0u;
        if valid && lane == leader {
            preceding = atomicAdd(&group_histogram[subgroup * BINS + bucket], lane_count(matching));
        }
        preceding = subgroupShuffle(preceding, leader);
        if valid { group_ranks[position] = preceding + preceding_lanes(matching, lane); }
    }
    workgroupBarrier();
    var preceding = 0u;
    for (var index = 0u; index < subgroups; index += 1u) {
        let count = atomicLoad(&group_histogram[index * BINS + local]);
        atomicStore(&group_histogram[index * BINS + local], preceding);
        preceding += count;
    }
    return preceding;
}

// The same lane ranks and writes its rows, so it can retain them across the scan.
struct RankedRow {
    entry: Row,
    bucket: u32,
    rank: u32,
}

fn rank_row(position: u32, lane: u32, subgroup: u32, width: u32) -> RankedRow {
    let valid = position < configuration.count;
    var row = Row(0u);
    if valid { row = load_entry(position); }
    let bucket = digit(row);
    let matching = matching_lanes(bucket, valid);
    var leader = 0u;
    var amount = 0u;
    var before = 0u;
    if width == 32u {
        leader = select(0u, firstTrailingBit(matching.x), matching.x != 0u);
        amount = countOneBits(matching.x);
        before = countOneBits(matching.x & ((1u << lane) - 1u));
    } else {
        leader = first_lane(matching);
        amount = lane_count(matching);
        before = preceding_lanes(matching, lane);
    }
    var base = 0u;
    if valid && lane == leader {
        base = atomicAdd(&group_histogram[subgroup * BINS + bucket], amount);
    }
    return RankedRow(row, bucket, subgroupShuffle(base, leader) + before);
}

fn scatter_ranked(row: RankedRow, subgroup: u32, position: u32) {
    if position >= configuration.count { return; }
    let destination = global_bases[row.bucket] + row.rank
        + atomicLoad(&group_histogram[subgroup * BINS + row.bucket]);
    if destination < configuration.count {
        store_entry(destination, row.entry);
    } else {
        atomicOr(&errors[0], 2u);
    }
}

@compute @workgroup_size(256)
fn radix_scatter_direct(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(num_workgroups) groups: vec3<u32>,
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let block = group.y * groups.x + group.x;
    if block >= configuration.blocks { return; }
    let local = subgroup * width + lane;
    for (var i = local; i < subgroups * BINS; i += 256u) {
        atomicStore(&group_histogram[i], 0u);
    }
    global_bases[local] = histogram[local * configuration.histogram_stride + block]
        + sums[local * configuration.chunks + block / 1024u] + bins[local];
    workgroupBarrier();
    let start = block * ITEMS + subgroup * width * 4u + lane;
    let r0 = rank_row(start, lane, subgroup, width);
    let r1 = rank_row(start + width, lane, subgroup, width);
    let r2 = rank_row(start + 2u * width, lane, subgroup, width);
    let r3 = rank_row(start + 3u * width, lane, subgroup, width);
    workgroupBarrier();
    var preceding = 0u;
    for (var i = 0u; i < subgroups; i += 1u) {
        let slot = i * BINS + local;
        let count = atomicLoad(&group_histogram[slot]);
        atomicStore(&group_histogram[slot], preceding);
        preceding += count;
    }
    workgroupBarrier();
    scatter_ranked(r0, subgroup, start);
    scatter_ranked(r1, subgroup, start + width);
    scatter_ranked(r2, subgroup, start + 2u * width);
    scatter_ranked(r3, subgroup, start + 3u * width);
}

@compute @workgroup_size(256)
fn radix_scatter(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(num_workgroups) groups: vec3<u32>,
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let block = group.y * groups.x + group.x;
    if block >= configuration.blocks { return; }
    let local = subgroup * width + lane;
    let tile_count = min(configuration.count - block * ITEMS, ITEMS);
    let preceding = rank_tile(block, tile_count, lane, subgroup, width, subgroups);
    let inclusive = block_inclusive(preceding, lane, subgroup, width, subgroups);
    local_bases[local] = inclusive - preceding;
    workgroupBarrier();
    for (var iteration = 0u; iteration < 4u; iteration += 1u) {
        let position = subgroup * width * 4u + iteration * width + lane;
        if position < tile_count {
            let entry = load_entry(block * ITEMS + position);
            let bucket = digit(entry);
            let destination = group_ranks[position]
                + atomicLoad(&group_histogram[subgroup * BINS + bucket]) + local_bases[bucket];
            if destination < tile_count {
                sorted_entries[destination] = entry;
            } else {
                atomicOr(&errors[0], 2u);
            }
        }
    }
    workgroupBarrier();
    for (var iteration = 0u; iteration < 4u; iteration += 1u) {
        let position = iteration * 256u + local;
        if position < tile_count {
            let entry = sorted_entries[position];
            let bucket = digit(entry);
            let destination = global_bases[bucket] + position - local_bases[bucket];
            if destination < configuration.count {
                store_entry(destination, entry);
            } else {
                atomicOr(&errors[0], 2u);
            }
        }
    }
}
