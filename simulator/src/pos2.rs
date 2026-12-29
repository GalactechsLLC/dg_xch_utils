use crate::plots::{PlotKeys, PlotSigning};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::traits::SizedBytes;
use dg_xch_plotter::reader::PlotReader;
use dg_xch_pos::pos2::chainer::{Chain, SearchLimits};
use dg_xch_pos::pos2::compact::CompactPlot;
use dg_xch_pos::pos2::params::ProofParams;
use dg_xch_pos::pos2::plotting::PlotLimits;
use std::io::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Plots a simulated chain farms against.
///
/// A fixed set of small plots with deterministic ids, written once into a directory and reused on
/// later runs. The id and the filename both come from `(campaign_seed, plot_index)`, so a second
/// run of the same campaign finds its plots already on disk.
#[derive(Debug, Clone)]
pub struct PlotSet<K = PlotKeys> {
    pub dir: PathBuf,
    pub k: u8,
    pub strength: u8,
    pub testnet: bool,
    pub plots: Vec<Plot<K>>,
}

#[derive(Debug, Clone)]
pub struct Plot<K = PlotKeys> {
    pub path: PathBuf,
    pub plot_id: Bytes32,
    pub keys: K,
    /// False when the plot was already on disk and was reused.
    pub created: bool,
}

impl PlotSet {
    /// Use the same plot identity and format as the chain being simulated.
    pub fn setup_for_constants(
        dir: &Path,
        campaign_seed: u64,
        count: u32,
        strength: u8,
        constants: &dg_xch_core::consensus::constants::ConsensusConstants,
    ) -> Result<Self, Error> {
        let keys = (0..count)
            .map(|index| PlotKeys::derive(campaign_seed, index))
            .collect::<Result<Vec<_>, _>>()?;
        Self::setup_keys_for_constants(dir, keys, strength, constants)
    }

    /// Create or reuse `count` plots under `dir`.
    pub fn setup(
        dir: &Path,
        campaign_seed: u64,
        count: u32,
        k: u8,
        strength: u8,
        testnet: bool,
    ) -> Result<Self, Error> {
        let keys = (0..count)
            .map(|index| PlotKeys::derive(campaign_seed, index))
            .collect::<Result<Vec<_>, _>>()?;
        Self::setup_keys(dir, keys, k, strength, testnet)
    }
}

impl<K: PlotSigning> PlotSet<K> {
    pub fn setup_keys_for_constants(
        dir: &Path,
        keys: Vec<K>,
        strength: u8,
        constants: &dg_xch_core::consensus::constants::ConsensusConstants,
    ) -> Result<Self, Error> {
        let create = |keys| {
            Self::setup_keys(
                dir,
                keys,
                constants.plot_size_v2,
                strength,
                constants.is_testnet,
            )
        };
        if !constants.uses_chia_hf2() {
            return create(keys);
        }
        let grouped_keys = keys
            .iter()
            .cloned()
            .map(PlotSigning::with_group_format)
            .collect::<Result<Vec<_>, _>>()?;
        let mut grouped = create(grouped_keys)?;
        if constants.uses_chia_pos2_at(0) {
            return Ok(grouped);
        }
        let mut legacy = create(keys)?;
        legacy.plots.append(&mut grouped.plots);
        Ok(legacy)
    }

    pub fn setup_keys(
        dir: &Path,
        keys: Vec<K>,
        k: u8,
        strength: u8,
        testnet: bool,
    ) -> Result<Self, Error> {
        std::fs::create_dir_all(dir)?;
        let mut plots = Vec::with_capacity(keys.len());
        for (index, keys) in keys.into_iter().enumerate() {
            let group = keys.group_id(strength);
            let plot_index = if group.is_some() {
                0
            } else {
                u16::try_from(index).map_err(|_| Error::other("plot index exceeds u16"))?
            };
            // The id a v2 proof will derive from its fields; created under anything else, the plot
            // would farm proofs no verifier accepts.
            let plot_id = keys.plot_id(strength, plot_index, 0);
            let mut path = dir.join(Self::file_name(k, strength, testnet, plot_id));
            if group.is_some() {
                path.set_extension("gplot");
            }
            let existed = path.exists();
            if !existed {
                let cancelled = AtomicBool::new(false);
                let params = if let Some(group) = group {
                    ProofParams::for_group(group, plot_index, 0, k, strength)?
                } else {
                    ProofParams::new(plot_id, k, strength, testnet)?
                };
                let native = CompactPlot::build(params, PlotLimits::default(), &cancelled)?;
                let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
                dg_xch_plotter::format::write_compact(
                    temporary.as_file_mut(),
                    &native,
                    plot_index,
                    0,
                    &keys.memo(),
                    &cancelled,
                )?;
                temporary.as_file().sync_all()?;
                temporary.persist_noclobber(&path).map_err(|e| e.error)?;
            }
            plots.push(Plot {
                path,
                plot_id,
                keys,
                created: !existed,
            });
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            k,
            strength,
            testnet,
            plots,
        })
    }

    /// Deterministic, so a plot already on disk is recognised rather than remade.
    fn file_name(k: u8, strength: u8, testnet: bool, plot_id: Bytes32) -> String {
        let id: String = plot_id.bytes().iter().map(|b| format!("{b:02x}")).collect();
        let net = if testnet { "-testnet" } else { "" };
        format!("plot-k{k}-s{strength}{net}-{id}.plot")
    }

    /// Every quality chain this plot set holds for a challenge, tagged with the plot it came from.
    ///
    /// A challenge usually yields nothing: that is the plot filter doing its job, and it is why a
    /// simulated chain needs several plots to produce a proof at most signage points.
    pub fn qualities_for_challenge(
        &self,
        challenge: Bytes32,
    ) -> Result<Vec<(usize, Chain)>, Error> {
        let mut found = Vec::new();
        for index in 0..self.plots.len() {
            for quality in self.qualities_for_plot(index, challenge)? {
                found.push((index, quality));
            }
        }
        Ok(found)
    }

    /// Search only the selected plot. A signage point derives a different challenge for each plot,
    /// so farming that challenge does not require reading the rest of the plot set.
    pub fn qualities_for_plot(
        &self,
        plot_index: usize,
        challenge: Bytes32,
    ) -> Result<Vec<Chain>, Error> {
        let plot = self
            .plots
            .get(plot_index)
            .ok_or_else(|| Error::other("invalid plot index"))?;
        let mut prover =
            PlotReader::open(&plot.path, self.testnet, PlotLimits::default().memory_bytes)?;
        prover.qualities(
            challenge,
            SearchLimits {
                max_hashes: 1_000_000_000,
                max_results: 4096,
            },
            &AtomicBool::new(false),
        )
    }

    /// Expand a quality chain into a full proof, in the packed form a block carries.
    pub fn solve(
        &self,
        plot_index: usize,
        quality: &Chain,
        challenge: Bytes32,
    ) -> Result<Vec<u8>, Error> {
        let plot = self
            .plots
            .get(plot_index)
            .ok_or_else(|| Error::other("invalid plot index"))?;
        let limits = PlotLimits::default();
        let mut reader = PlotReader::open(&plot.path, self.testnet, limits.memory_bytes)?;
        reader.prove(quality, challenge, limits, &AtomicBool::new(false))
    }
}

#[cfg(test)]
#[path = "../tests/unit/pos2/tests.rs"]
mod tests;
