#[test]
fn portable_hash_shader_validates_without_gpu() {
    let source = concat!(
        include_str!("../src/vulkan_aes.wgsl"),
        "\n",
        include_str!("../src/vulkan.wgsl")
    );
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .expect("PoS2 shader must use portable WGSL without optional capabilities");
}

#[test]
fn resident_k28_shader_validates_without_gpu() {
    let source = concat!(
        include_str!("../src/vulkan_aes.wgsl"),
        "\n",
        include_str!("../src/vulkan_compact.wgsl")
    );
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .expect("resident k28 shader must use portable WGSL");
}

#[test]
fn resident_radix_shader_validates_with_subgroups() {
    for (wide, source) in [
        (
            true,
            concat!(
                include_str!("../src/vulkan_radix_wide.wgsl"),
                "\n",
                include_str!("../src/vulkan_radix.wgsl"),
                "\n",
                include_str!("../src/vulkan_radix_finish.wgsl")
            ),
        ),
        (
            false,
            concat!(
                include_str!("../src/vulkan_radix_pair.wgsl"),
                "\n",
                include_str!("../src/vulkan_radix.wgsl")
            ),
        ),
    ] {
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::SUBGROUP | naga::valid::Capabilities::SUBGROUP_BARRIER,
        )
        .validate(&module)
        .expect("resident radix shader must validate with checked subgroup capabilities");
        let has = |name: &str| module.entry_points.iter().any(|p| p.name == name);
        for name in [
            "radix_histogram",
            "radix_scatter",
            "radix_scatter_direct",
            "radix_prefix_chunks",
            "radix_prefix_totals",
            "radix_prefix_bins",
        ] {
            assert!(has(name), "missing {name}");
        }
        assert_eq!(has("finish_keys"), wide);
    }
}

#[test]
fn resident_packing_shader_validates_without_optional_capabilities() {
    let source = include_str!("../src/vulkan_packing.wgsl");
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .expect("resident packing shader must use portable WGSL");
}
