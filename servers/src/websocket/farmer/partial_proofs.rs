use super::new_proof_or_space::NewProofOfSpaceHandle;
use async_trait::async_trait;
use blst::min_pk::PublicKey;
use dg_xch_clients::api::pool::PoolClient;
use dg_xch_core::blockchain::proof_of_space::{
    ProofOfSpace, calculate_plot_group_id_v2, calculate_pos_challenge, passes_plot_filter_v2,
    plot_filter_bits_v2,
};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::consensus::constants::{CONSENSUS_CONSTANTS, ChiaNetwork, ConsensusConstants};
use dg_xch_core::consensus::pot_iterations::{
    calculate_iterations_quality_v2_at_height, calculate_sp_interval_iters,
};
use dg_xch_core::protocols::farmer::NewSignagePoint;
use dg_xch_core::protocols::harvester::{NewProofOfSpace, PartialProofsData};
use dg_xch_core::protocols::rate_limits::MAX_PARTIAL_PROOFS_BYTES;
use dg_xch_core::protocols::{ChiaMessage, MessageHandler, NodeType, PeerMap};
use dg_xch_pos::pos2::chainer::{Chain, Chainer};
use dg_xch_pos::pos2::core::ProofCore;
use dg_xch_pos::pos2::params::ProofParams;
use dg_xch_pos::pos2::plotting::PlotLimits;
use dg_xch_pos::pos2::quality::quality_hash;
use dg_xch_pos::pos2::solver::solve;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::timeout_at;

pub(super) struct PartialProofsHandle<T: PoolClient + Send + Sync + 'static> {
    proofs: Arc<NewProofOfSpaceHandle<T>>,
    requests: Semaphore,
    worker: Arc<Semaphore>,
    seen: Mutex<HashMap<(Bytes32, Bytes32, Bytes32), Instant>>,
}

impl<T: PoolClient + Send + Sync + 'static> PartialProofsHandle<T> {
    pub(super) fn new(proofs: Arc<NewProofOfSpaceHandle<T>>) -> Self {
        Self {
            proofs,
            requests: Semaphore::new(8),
            worker: Arc::new(Semaphore::new(1)),
            seen: Mutex::new(HashMap::new()),
        }
    }
}

fn valid_plot(
    data: &PartialProofsData,
    sp: &NewSignagePoint,
    constants: &ConsensusConstants,
) -> bool {
    if data.challenge_hash != sp.challenge_hash
        || data.sp_hash != sp.challenge_chain_sp
        || data.signage_point_index != sp.signage_point_index
        || !constants.chia_hf2_active(sp.last_tx_height)
        || data.plot_size != constants.plot_size_v2
        || data.pool_public_key.is_some() == data.pool_contract_puzzle_hash.is_some()
        || data.plot_group_id
            != calculate_plot_group_id_v2(
                data.strength,
                data.plot_public_key,
                data.pool_public_key,
                data.pool_contract_puzzle_hash,
            )
    {
        return false;
    }
    let Some((bits, filter)) =
        plot_filter_bits_v2(constants, sp.last_tx_height, data.strength).zip(sp.filter_challenge)
    else {
        return false;
    };
    passes_plot_filter_v2(
        data.plot_group_id,
        data.meta_group,
        bits,
        filter,
        data.signage_point_index,
        constants.filter_window_size,
    ) && PublicKey::key_validate(data.plot_public_key.as_ref()).is_ok()
        && data
            .pool_public_key
            .is_none_or(|key| PublicKey::key_validate(key.as_ref()).is_ok())
}

fn eligible_chains(
    data: &PartialProofsData,
    points: &[NewSignagePoint],
    constants: &ConsensusConstants,
    pool_difficulty: Option<u64>,
) -> Result<Vec<(Chain, Bytes32)>, Error> {
    let points: Vec<_> = points
        .iter()
        .filter(|sp| {
            valid_plot(
                data,
                sp,
                &constants.proof_rules_at_height(sp.last_tx_height),
            )
        })
        .collect();
    if points.is_empty() || data.partial_proofs.is_empty() {
        return Ok(Vec::new());
    }
    let challenge = calculate_pos_challenge(data.plot_group_id, data.challenge_hash, data.sp_hash);
    let core = ProofCore::new(params(data)?)?;
    let sets = core.select_challenge_sets(challenge);
    let chainer = Chainer::new(&core, challenge);
    let mut chains = Vec::new();
    for partial in &data.partial_proofs {
        let chain = Chain {
            fragments: partial.fragments,
        };
        if !chainer.validate(&chain, &sets.ranges) {
            continue;
        }
        let quality = quality_hash(&chain.fragments, data.strength);
        for sp in &points {
            let iters = |difficulty| {
                calculate_iterations_quality_v2_at_height(
                    constants,
                    data.strength,
                    quality,
                    difficulty,
                    sp.challenge_chain_sp,
                    sp.last_tx_height,
                )
            };
            if iters(sp.difficulty) < calculate_sp_interval_iters(constants, sp.sub_slot_iters)?
                || pool_difficulty.is_some_and(|d| {
                    calculate_sp_interval_iters(constants, constants.pool_sub_slot_iters)
                        .is_ok_and(|limit| iters(d) < limit)
                })
            {
                chains.push((chain, quality));
                break;
            }
        }
    }
    Ok(chains)
}

fn params(data: &PartialProofsData) -> Result<ProofParams, Error> {
    ProofParams::for_group(
        data.plot_group_id,
        data.plot_index,
        data.meta_group,
        data.plot_size,
        data.strength,
    )
}

fn full_proof(
    data: &PartialProofsData,
    challenge: Bytes32,
    quality: Bytes32,
    proof: Vec<u8>,
) -> NewProofOfSpace {
    NewProofOfSpace {
        challenge_hash: data.challenge_hash,
        sp_hash: data.sp_hash,
        plot_identifier: format!("{}{}", hex::encode(quality), data.plot_identifier),
        proof: ProofOfSpace {
            challenge,
            pool_public_key: data.pool_public_key,
            pool_contract_puzzle_hash: data.pool_contract_puzzle_hash,
            plot_public_key: data.plot_public_key,
            version: 1,
            plot_index: data.plot_index,
            meta_group: data.meta_group,
            strength: data.strength,
            size: 0,
            proof: proof.into(),
        },
        signage_point_index: data.signage_point_index,
        include_source_signature_data: false,
        farmer_reward_address_override: None,
        fee_info: None,
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[async_trait]
impl<T: PoolClient + Send + Sync + 'static> MessageHandler for PartialProofsHandle<T> {
    async fn handle(
        &self,
        msg: Arc<ChiaMessage>,
        peer_id: Arc<Bytes32>,
        peers: PeerMap,
    ) -> Result<(), Error> {
        let Some(peer) = peers.read().await.get(&peer_id).cloned() else {
            return Ok(());
        };
        let version = *peer.protocol_version.read().await;
        if version < ChiaProtocolVersion::Chia0_0_39
            || *peer.node_type.read().await != NodeType::Harvester
        {
            return Ok(());
        }
        if msg.data.as_slice().len() as u64 > MAX_PARTIAL_PROOFS_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "oversized partial proof collection",
            ));
        }
        let data = PartialProofsData::from_bytes_exact(msg.data.as_slice(), version)?;
        let Some(points) = self
            .proofs
            .signage_points
            .read()
            .await
            .get(&data.sp_hash)
            .cloned()
        else {
            return Ok(());
        };
        let Some(received) = self
            .proofs
            .cache_time
            .read()
            .await
            .get(&data.sp_hash)
            .copied()
        else {
            return Ok(());
        };
        let network =
            ChiaNetwork::from_str(&self.proofs.config.network).unwrap_or(ChiaNetwork::Mainnet);
        let constants = &CONSENSUS_CONSTANTS[network as usize];
        // Chia reserves one SP interval for proof and signature exchange before infusion.
        let horizon = Duration::from_secs(
            constants.sub_slot_time_target * constants.num_sp_intervals_extra.saturating_sub(1),
        ) / constants.num_sps_sub_slot;
        let deadline = received + horizon;
        if Instant::now() >= deadline {
            return Ok(());
        }
        let pool_difficulty = if let Some(contract) = data.pool_contract_puzzle_hash {
            self.proofs
                .pool_state
                .read()
                .await
                .get(&contract)
                .filter(|state| {
                    state
                        .pool_config
                        .as_ref()
                        .is_some_and(|cfg| !cfg.pool_url.is_empty())
                })
                .and_then(|state| state.current_difficulty)
        } else {
            None
        };
        let eligible = eligible_chains(&data, &points, constants, pool_difficulty)?;
        if eligible.is_empty() {
            return Ok(());
        }
        let Ok(_request) = self.requests.try_acquire() else {
            log::debug!("External harvester proof recovery queue full");
            return Ok(());
        };
        let params = params(&data)?;
        let challenge =
            calculate_pos_challenge(data.plot_group_id, data.challenge_hash, data.sp_hash);
        for (chain, quality) in eligible {
            let Ok(slot) = timeout_at(deadline.into(), self.worker.clone().acquire_owned()).await
            else {
                break;
            };
            let permit = slot.map_err(Error::other)?;
            if Instant::now() >= deadline {
                break;
            }
            {
                let mut seen = self.seen.lock().await;
                seen.retain(|_, expires| *expires > Instant::now());
                if seen.contains_key(&(data.sp_hash, params.plot_id(), quality)) {
                    continue;
                }
                seen.insert((data.sp_hash, params.plot_id(), quality), deadline);
            }
            let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
            let cancelled = cancel.0.clone();
            let work_params = params.clone();
            let worker = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                solve(
                    &work_params,
                    &chain,
                    challenge,
                    PlotLimits::default(),
                    &cancelled,
                )
            });
            let Ok(result) = timeout_at(deadline.into(), worker).await else {
                break;
            };
            let proof = match result.map_err(Error::other)? {
                Ok(proof) => proof,
                Err(err) => {
                    log::debug!("External harvester proof recovery failed: {err}");
                    continue;
                }
            };
            self.proofs
                .handle_proof(
                    &full_proof(&data, challenge, quality, proof),
                    version,
                    peer_id.clone(),
                    peers.clone(),
                )
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_core::consensus::constants::TESTNET_11;

    // Serialized by Chia 3.0.0-b1's PartialProofsData using a quality from its k18 Prover.
    const WIRE: &str = concat!(
        "0101010101010101010101010101010101010101010101010101010101010101",
        "0000000000000000000000000000000000000000000000000000000000000001",
        "000000122f706c6f74732f67726f75702e67706c6f7400000001",
        "0000000bce2e6314000000052be721a700000005c4dd1de50000000d4d1613cd",
        "0000000bce8a4821000000052b95070600000005c47fb6600000000d4daa5d38",
        "0000000bcec22943000000052b0c77be00000005c4dc3de90000000d4dc78602",
        "0000000bce2a83dc000000052b28d34700000005c46b6e160000000d4ddd5f9e",
        "001200000002026a52745700b14a1a697649647c210880e6c2ccec46ba26e2d99fd921d1848c0001",
        "0404040404040404040404040404040404040404040404040404040404040404",
        "abf26d82d96425e28a827a40c61f9336be7556134d61bf12bfb7e9394c2868d7353cef5ebad294e64e0bc2ce49aac497"
    );

    fn fixture() -> (PartialProofsData, NewSignagePoint, ConsensusConstants) {
        let version = ChiaProtocolVersion::Chia0_0_39;
        let wire = hex::decode(WIRE).unwrap();
        let data = PartialProofsData::from_bytes_exact(&wire, version).unwrap();
        assert_eq!(data.to_bytes(version).unwrap(), wire);
        let constants = ConsensusConstants {
            plot_size_v2: 18,
            hard_fork2_height: 10,
            number_zero_bits_plot_filter_v2: 0,
            difficulty_constant_factor: 1,
            ..TESTNET_11
        };
        let sp = NewSignagePoint {
            challenge_hash: data.challenge_hash,
            challenge_chain_sp: data.sp_hash,
            reward_chain_sp: [2; 32].into(),
            difficulty: 1,
            sub_slot_iters: 64 * 1024,
            signage_point_index: 0,
            peak_height: 10,
            last_tx_height: 10,
            sp_source_data: None,
            filter_challenge: Some([3; 32].into()),
        };
        (data, sp, constants)
    }

    #[test]
    fn stock_group_partial_recovers_reference_proof_and_signing_identifier() {
        let (data, sp, constants) = fixture();
        let eligible = eligible_chains(&data, std::slice::from_ref(&sp), &constants, None).unwrap();
        let [(chain, quality)] = eligible.as_slice() else {
            panic!("expected a single eligible chain")
        };
        assert_eq!(
            hex::encode(quality),
            "748561b11a1855580373b91cc454089ae77389c2e5479df56dea7f0a232d5c59"
        );
        let challenge =
            calculate_pos_challenge(data.plot_group_id, data.challenge_hash, data.sp_hash);
        let proof = solve(
            &params(&data).unwrap(),
            chain,
            challenge,
            PlotLimits::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            hex::encode(dg_xch_core::utils::hash_256(&proof)),
            "2f93db7c4d274a9d4d39fe7994eb8f709a768761c4be5f04cf15fd8a830df4bb"
        );
        let new_pos = full_proof(&data, challenge, *quality, proof);
        assert_eq!(
            new_pos.plot_identifier,
            format!("{}{}", hex::encode(quality), "/plots/group.gplot")
        );
        assert_eq!(
            dg_xch_pos::verify_at_signage_point(&new_pos.proof, &constants, &sp),
            Some(*quality)
        );
    }

    #[test]
    fn filters_before_solving_and_accepts_pool_only_qualities() {
        let (data, mut sp, constants) = fixture();
        let eligible = |data: &PartialProofsData, sp: &NewSignagePoint, difficulty| {
            !eligible_chains(data, std::slice::from_ref(sp), &constants, difficulty)
                .unwrap()
                .is_empty()
        };
        let mut invalid = data.clone();
        invalid.plot_index += 1;
        assert!(!eligible(&invalid, &sp, None));
        invalid = data.clone();
        invalid.plot_group_id = Bytes32::default();
        assert!(!eligible(&invalid, &sp, None));
        invalid = data.clone();
        invalid.partial_proofs[0].fragments[0] ^= 1;
        assert!(!eligible(&invalid, &sp, None));
        invalid = data.clone();
        invalid.plot_size = 28;
        assert!(!eligible(&invalid, &sp, None));
        sp.last_tx_height = 9;
        assert!(!eligible(&data, &sp, None));
        sp.last_tx_height = 10;
        sp.sub_slot_iters = u64::from(constants.num_sps_sub_slot);
        assert!(!eligible(&data, &sp, None));
        assert!(eligible(&data, &sp, Some(1)));
        sp.filter_challenge = None;
        assert!(!eligible(&data, &sp, Some(1)));
    }
}
