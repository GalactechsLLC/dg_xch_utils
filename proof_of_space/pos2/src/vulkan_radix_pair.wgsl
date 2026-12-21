// Generation needs (x, match info). Final grouping needs only the 56-bit
// fragment. Keep the same entry counts per shard for both representations.
alias Row = vec2<u32>;

fn load_entry(index: u32) -> Row {
    let shard = index >> 26u;
    let offset = index & SHARD_MASK;
    if configuration.shift != 0u {
        return load_row(shard, offset);
    }
    let low = load_row(shard, offset * 2u);
    if configuration.final_table != 0u {
        return low;
    }
    return vec2<u32>(low.x, load_row(shard, offset * 2u + 1u).x);
}

fn store_entry(index: u32, value: Row) {
    let shard = index >> 26u;
    let offset = index & SHARD_MASK;
    let fragment = configuration.final_table != 0u;
    if configuration.shift != select(24u, 48u, fragment) {
        store_row(shard, offset, value);
        return;
    }
    // Restore the ordinary four-word stride on the final scatter.
    store_row(shard, offset * 2u, vec2<u32>(value.x, select(0u, value.y, fragment)));
    store_row(shard, offset * 2u + 1u, vec2<u32>(select(value.y, 0u, fragment), 0u));
}

fn match_info(entry: Row) -> u32 {
    return entry.y;
}
