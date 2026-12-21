alias Row = vec4<u32>;

fn load_entry(index: u32) -> Row {
    let position = configuration.source_start + index;
    return load_row(position >> 26u, position & SHARD_MASK);
}

fn store_entry(index: u32, value: Row) {
    let position = configuration.target_start + index;
    store_row(position >> 26u, position & SHARD_MASK, value);
}

fn match_info(entry: Row) -> u32 {
    return entry.z;
}
