// One invocation owns one k28 region. Each 512-byte slot carries a byte
// count followed by the canonical ANS stream and the Rice-coded suffixes.
@group(0) @binding(0) var<uniform> parameters: vec4<u32>;
@group(0) @binding(1) var<storage, read> table0: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read> table1: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read> table2: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> table3: array<vec4<u32>>;
@group(0) @binding(5) var<storage, read> table4: array<vec4<u32>>;
@group(0) @binding(6) var<storage, read> transforms: array<vec4<u32>>;
@group(0) @binding(7) var<storage, read> states: array<u32>;
@group(0) @binding(8) var<storage, read_write> slots: array<u32>;

const SLOT_WORDS = 128u;
const WORKGROUP = 128u;
var<workgroup> boundaries: array<u32, 129>;

fn fragment_at(position: u32) -> vec2<u32> {
    let offset = position & 0x03ffffffu;
    switch position >> 26u {
        case 0u: { return table0[offset].xy; }
        case 1u: { return table1[offset].xy; }
        case 2u: { return table2[offset].xy; }
        case 3u: { return table3[offset].xy; }
        default: { return table4[offset].xy; }
    }
}

fn lower_bound(region: u32) -> u32 {
    var lo = 0u;
    var hi = parameters.x;
    while lo < hi {
        let mid = lo + (hi - lo) / 2u;
        if (fragment_at(mid).y >> 2u) < region {
            lo = mid + 1u;
        } else {
            hi = mid;
        }
    }
    return lo;
}

struct Stream {
    start: u32,
    bits: u32,
    pending: u32,
    first: u32,
}

// Width is at most 32. The first byte is reserved until the ANS size is known.
fn put(stream: ptr<function, Stream>, value: u32, width: u32) -> bool {
    let shift = (*stream).bits & 31u;
    let word = (*stream).bits >> 5u;
    (*stream).bits += width;
    if (*stream).bits > (SLOT_WORDS - 1u) * 32u {
        return false;
    }
    let packed = (*stream).pending | (value << shift);
    if shift + width < 32u {
        (*stream).pending = packed;
    } else {
        if word == 0u {
            (*stream).first = packed;
        } else {
            slots[(*stream).start + word] = packed;
        }
        (*stream).pending = 0u;
        if shift != 0u {
            (*stream).pending = value >> (32u - shift);
        }
    }
    return true;
}

// The difference is a 34-bit integer. Return the low 20 bits and the
// remaining 14 bits, including a possible borrow across the word boundary.
fn delta_parts(curr: vec2<u32>, prev: vec2<u32>) -> vec2<u32> {
    let low = curr.x - prev.x;
    let high = curr.y - prev.y - u32(curr.x < prev.x);
    return vec2<u32>(low & 0xfffffu, (low >> 20u) | (high << 12u));
}

fn suffix(stream: ptr<function, Stream>, delta: vec2<u32>) -> bool {
    var q = delta.y / 178u;
    if q < 12u {
        return put(stream, delta.x | (((1u << q) - 1u) << 20u), q + 21u);
    }
    if q >= 64u || !put(stream, delta.x, 20u) {
        return false;
    }
    if q >= 32u {
        if !put(stream, 0xffffffffu, 32u) {
            return false;
        }
        q -= 32u;
    }
    return put(stream, (1u << q) - 1u, q + 1u);
}

fn encode(region: u32, first: u32, end: u32, slot: u32) -> u32 {
    if first >= end || end - first > 512u ||
       (region == 0u && first != 0u) ||
       (region == 0x3fffffu && end != parameters.x) {
        return 0u;
    }
    let base = vec2<u32>(0u, region << 2u);
    var stream = Stream(slot + 1u, 8u, 0u, 0u);
    var a = 0u;
    var b = 0u;
    var symbols = 0u;
    var pos = end;
    var curr = fragment_at(end - 1u);

    // Encode distinct fragments in reverse order. A zero delta at the
    // region boundary is a valid first symbol, not a duplicate.
    while pos > first {
        pos -= 1u;
        var prev = base;
        if pos != first {
            prev = fragment_at(pos - 1u);
        }
        if (curr.y >> 2u) != region || curr.y < prev.y || (curr.y == prev.y && curr.x < prev.x) {
            return 0u;
        }
        if pos == first || any(curr != prev) {
            let symbol = delta_parts(curr, prev).y % 178u;
            let transform = transforms[symbol];
            if symbols == 0u {
                a = transform.z;
            } else if symbols == 1u {
                b = transform.z;
            } else {
                let width = (a + transform.x) >> 16u;
                if width > 11u || !put(&stream, a & ((1u << width) - 1u), width) {
                    return 0u;
                }
                let next = (a >> width) + transform.y;
                if next >= 2048u {
                    return 0u;
                }
                a = b;
                b = states[next];
            }
            symbols += 1u;
        }
        curr = prev;
    }
    if symbols <= 2u {
        return 0u;
    }
    // Both final states, the stop bit, then zero padding to the next byte.
    let trailer = (a & 2047u) | ((b & 2047u) << 11u) | (1u << 22u);
    let aligned = (stream.bits + 30u) & ~7u;
    let ans_bytes = (aligned >> 3u) - 1u;
    if ans_bytes > 127u || !put(&stream, trailer, aligned - stream.bits) {
        return 0u;
    }
    var previous = base;
    for (var i = first; i < end; i += 1u) {
        let value = fragment_at(i);
        if i == first || any(value != previous) {
            if !suffix(&stream, delta_parts(value, previous)) {
                return 0u;
            }
        }
        previous = value;
    }
    slots[stream.start] = stream.first | ans_bytes;
    if (stream.bits & 31u) != 0u {
        slots[stream.start + (stream.bits >> 5u)] = stream.pending;
    }
    return (stream.bits + 7u) >> 3u;
}

@compute @workgroup_size(WORKGROUP)
fn encode_group(
    @builtin(global_invocation_id) invocation: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let region = parameters.y + invocation.x;
    let slot = invocation.x * SLOT_WORDS;
    boundaries[lane] = lower_bound(region);
    if lane == WORKGROUP - 1u {
        boundaries[WORKGROUP] = lower_bound(region + 1u);
    }
    workgroupBarrier();
    let size = encode(region, boundaries[lane], boundaries[lane + 1u], slot);
    slots[slot] = size;
}
