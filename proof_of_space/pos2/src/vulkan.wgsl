struct Configuration {
    keys: array<vec4<u32>, 2>,
    rounds: u32,
    count: u32,
    start: u32,
    domain: u32,
}

struct GenerationHits {
    count: atomic<u32>,
    rows: array<vec2<u32>>,
}

@group(0) @binding(0) var<uniform> configuration: Configuration;
@group(0) @binding(1) var<storage, read> inputs: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read_write> outputs: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read> aes_table_source: array<u32, 256>;
@group(0) @binding(4) var<storage, read_write> hits: GenerationHits;
@group(0) @binding(5) var<storage, read> bitmap: array<u32>;
var<workgroup> aes_table: array<u32, 256>;

fn initialize(local_index: u32) {
    for (var table_index = local_index; table_index < 256u; table_index += 64u) {
        aes_table[table_index] = aes_table_source[table_index];
    }
    workgroupBarrier();
}

fn hash_value(input: vec4<u32>) -> vec4<u32> {
    var state = input;
    let first_key = configuration.keys[0];
    let second_key = configuration.keys[1];
    for (var round = 0u; round < configuration.rounds; round += 1u) {
        state = aes_round(state, first_key);
        state = aes_round(state, second_key);
    }
    return state;
}

@compute @workgroup_size(64)
fn hash(
    @builtin(global_invocation_id) invocation: vec3<u32>,
    @builtin(local_invocation_index) local_index: u32,
) {
    initialize(local_index);
    if invocation.x < configuration.count {
        outputs[invocation.x] = hash_value(inputs[invocation.x]);
    }
}

// The k28 proof solver only needs rows that pass its target bitmap.
@compute @workgroup_size(64)
fn scan_generation(
    @builtin(global_invocation_id) invocation: vec3<u32>,
    @builtin(local_invocation_index) local_index: u32,
) {
    initialize(local_index);
    if invocation.x >= configuration.count {
        return;
    }
    let right = configuration.start + invocation.x;
    let info = hash_value(vec4<u32>(right ^ configuration.domain, 0u, 0u, 0u)).x & 0x0fffffffu;
    if (bitmap[info >> 5u] & (1u << (info & 31u))) != 0u {
        let index = atomicAdd(&hits.count, 1u);
        hits.rows[index] = vec2<u32>(right, info);
    }
}
