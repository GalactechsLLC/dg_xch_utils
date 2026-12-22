// Finish each high-16-bit partition with a local 12-bit counting sort.
// Matching consumes all hits, independent of the order within equal keys.
var<workgroup> counts: array<atomic<u32>, 4096>;
var<workgroup> bounds: array<u32, 2>;

@compute @workgroup_size(256)
fn finish_keys(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(subgroup_invocation_id) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
    @builtin(subgroup_size) width: u32,
    @builtin(num_subgroups) subgroups: u32,
) {
    if !supported_shape(width, subgroups, lane, subgroup) { return; }
    let local = subgroup * width + lane;
    let high = (group.y * 256u + group.x) << 12u;
    // The two radix passes ordered the prefixes, including across shards.
    // Find both ends independently so empty prefixes need no special case.
    if local < 2u {
        let key = high + local * 4096u;
        var lo = 0u;
        var hi = configuration.count;
        while lo < hi {
            let mid = (lo + hi) >> 1u;
            if match_info(load_entry(mid)) < key {
                lo = mid + 1u;
            } else {
                hi = mid;
            }
        }
        bounds[local] = lo;
    }
    for (var i = local; i < 4096u; i += 256u) {
        atomicStore(&counts[i], 0u);
    }
    workgroupBarrier();
    let first = workgroupUniformLoad(&bounds[0]);
    let end = workgroupUniformLoad(&bounds[1]);
    // Keep the work bounded for adversarial skew. No group modifies
    // the input, so the host can retry with the full radix sort.
    if end - first > 16384u {
        atomicOr(&errors[0], 16u);
        return;
    }
    for (var pos = first + local; pos < end; pos += 256u) {
        let key = match_info(load_entry(pos));
        atomicAdd(&counts[key & 4095u], 1u);
    }
    workgroupBarrier();
    // Scan 16 consecutive counts per lane. Binding 11 is the reusable
    // dense match index for this pass. Leave the starts there and use
    // workgroup memory for the insertion cursors.
    let start = local * 16u;
    var subtotal = 0u;
    for (var j = 0u; j < 16u; j += 1u) {
        subtotal += atomicLoad(&counts[start + j]);
    }
    let inclusive = block_inclusive(subtotal, lane, subgroup, width, subgroups);
    var base = first + inclusive - subtotal;
    for (var j = 0u; j < 16u; j += 1u) {
        let slot = start + j;
        let n = atomicLoad(&counts[slot]);
        histogram[high + slot] = base;
        atomicStore(&counts[slot], base);
        base += n;
    }
    if high == 0u && local == 0u {
        histogram[0x10000000u] = configuration.count;
    }
    workgroupBarrier();
    for (var pos = first + local; pos < end; pos += 256u) {
        let entry = load_entry(pos);
        let key = match_info(entry);
        let dest = atomicAdd(&counts[key & 4095u], 1u);
        if dest < end && (key >> 12u) == (high >> 12u) {
            store_entry(dest, entry);
        } else {
            atomicOr(&errors[0], 2u);
        }
    }
}
