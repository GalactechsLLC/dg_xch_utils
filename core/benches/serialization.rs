use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::clvm::sexp::SExp;
use dg_xch_core::consensus::merkle_set::MerkleSet;
use dg_xch_core::curry_and_treehash::{curried_values_tree_hash, shatree_atom, shatree_pair};
use dg_xch_core::protocols::full_node::RespondBlocks;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::hint::black_box;

fn serialization(criterion: &mut Criterion) {
    let wire = include_bytes!("../tests/fixtures/respond_blocks_mainnet_9138873_9138904.bin");
    let version = ChiaProtocolVersion::default();
    let response = RespondBlocks::from_bytes_exact(wire, version).unwrap();
    let mut group = criterion.benchmark_group("block_serialization");
    group.throughput(Throughput::Bytes(wire.len() as u64));
    group.bench_function("fresh_buffer", |bench| {
        bench.iter(|| black_box(response.to_bytes(version).unwrap()));
    });
    let mut bytes = Vec::with_capacity(wire.len());
    group.bench_function("reused_buffer", |bench| {
        bench.iter(|| {
            bytes.clear();
            response.append_bytes(&mut bytes, version).unwrap();
            black_box(&bytes);
        });
    });
    group.finish();
}

fn consensus_hashing(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("consensus_hashing");
    let left = Bytes32::from([17; 32]);
    let right = Bytes32::from([42; 32]);
    group.bench_function("pair", |bench| {
        bench.iter(|| shatree_pair(black_box(&left), black_box(&right)));
    });
    let atom = vec![7; 8192];
    group.bench_function("atom_8192", |bench| {
        bench.iter(|| shatree_atom(black_box(&atom)));
    });
    let arguments = vec![left; 16];
    group.bench_function("curry_16", |bench| {
        bench.iter(|| curried_values_tree_hash(black_box(&arguments)));
    });
    let list: SExp = (0..64).map(SExp::from).collect::<Vec<_>>().into();
    group.bench_function("tree_hash_list_64", |bench| {
        bench.iter(|| black_box(&list).tree_hash());
    });
    let leaves: Vec<_> = (0_u32..4096)
        .map(|index| dg_xch_core::utils::hash_256(index.to_be_bytes()))
        .collect();
    group.bench_function("merkle_set_4096", |bench| {
        bench.iter_batched(
            || leaves.clone(),
            |mut leaves| MerkleSet::from_leafs(black_box(&mut leaves)),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

criterion_group!(benches, serialization, consensus_hashing);
criterion_main!(benches);
