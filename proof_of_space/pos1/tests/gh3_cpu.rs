use dg_xch_pos1::gigahorse::{Gh3Reader, challenge_for};
use dg_xch_pos1::gigahorse_cpu::{finish_c30_proofs_checked, reconstruct_gh3_table5_checked};
use dg_xch_pos1::verifier::validate_proof;
use std::fs::File;

#[test]
#[ignore = "requires GH3_PLOT and sufficient GH3_MEMORY_MIB; run with --release"]
fn reconstructs_real_gh3_proof() {
    let path = std::env::var_os("GH3_PLOT")
        .or_else(|| std::env::var_os("GH_C30_PLOT"))
        .expect("Set GH3_PLOT to a C29-C33 plot");
    let memory_mib = std::env::var("GH3_MEMORY_MIB")
        .map(|value| {
            value
                .parse::<u64>()
                .expect("GH3_MEMORY_MIB must be an integer")
        })
        .unwrap_or(12288);
    let memory_bytes = memory_mib.checked_mul(1024 * 1024).unwrap();
    let mut reader = Gh3Reader::new(File::open(path).unwrap()).unwrap();
    let (challenge, index) = (0..10000)
        .find_map(|counter| {
            let challenge = challenge_for(counter);
            reader
                .matching_f7_indices(&challenge)
                .unwrap()
                .first()
                .map(|index| (challenge, *index))
        })
        .expect("plot has no matching challenges");
    let started = std::time::Instant::now();
    let check = || {
        if started.elapsed() > std::time::Duration::from_secs(600) {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "proof test exceeded ten minutes",
            ))
        } else {
            Ok(())
        }
    };
    let mut entries = Vec::new();
    for bucket in reader.bucket_indices(index).unwrap() {
        let bitmap = reader.bitmap(bucket).unwrap();
        let recovered =
            reconstruct_gh3_table5_checked(&reader.header().plot_id, &bitmap, memory_bytes, &check)
                .unwrap();
        let shift = reader.header().compression_parameters[2] + 6;
        entries.extend(
            recovered
                .into_iter()
                .filter(|entry| entry.f_value >> shift == bucket),
        );
    }
    let proofs = finish_c30_proofs_checked(entries, &challenge, &check).unwrap();
    assert!(!proofs.is_empty());
    for proof in proofs {
        validate_proof(&reader.header().plot_id, 32, &proof, &challenge).unwrap();
    }
}
