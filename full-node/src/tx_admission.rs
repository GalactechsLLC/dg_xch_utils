// The ONE spend-bundle admission seam. Every transaction ingress shares it: HTTP `push_tx`
// (rpc.rs), the gossip validator worker, and the wallet's p2p
// `SendTransaction` (code 48). One path means one set of semantics: the bundle→conditions CLVM
// run (mempool mode, next-block height) + aggregate-signature check happen server-side,
// admission goes through `Mempool::admit`, and a NEWLY resident item queues its `NewTransaction`
// re-broadcast — only on SUCCESS (broadcasting pending transactions is a DoS vector).
//
// Idempotence: a bundle already in the mempool short-circuits to success without re-validating
// and WITHOUT re-queueing an announce; the concurrent-submit race is covered by rechecking
// residency under the same mempool lock that admits.

use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::blockchain::spend_bundle::SpendBundle;
use dg_xch_core::blockchain::tx_status::TXStatus;
use dg_xch_core::consensus::block_generator::{
    conditions_from_spend_bundle, mempool_execution_height, validate_block_authorization,
};
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::errors::ChiaError;
use dg_xch_core::protocols::full_node::NewTransaction;
use dg_xch_core::signatures::AuthorizationWitness;
use dg_xch_node::{Mempool, MempoolError};
use dg_xch_stores::{BlockStore, CoinStore, StoreError};
use std::fmt;
use tokio::sync::Mutex;

// Why a submitted bundle was not admitted, keeping the source error so each ingress surface can
// shape its own reply: `push_tx` maps to `RpcError` (HTTP 400/500 + human string), the p2p arm
// maps to the `TransactionAck` `(status, error name)`.
#[derive(Debug)]
pub(crate) enum TxAdmissionError {
    // The CLVM conditions run or the aggregate-signature check rejected the bundle.
    Validation(ChiaError),
    // `Mempool::admit` rejected it (double-spend, conflict, timelock, fee, ...).
    Mempool(MempoolError),
    // The peak lookup failed.
    Store(StoreError),
    // The store served a peak hash without its record.
    Corrupt(String),
}

impl fmt::Display for TxAdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TxAdmissionError::Validation(e) => write!(f, "invalid spend bundle: {e:?}"),
            TxAdmissionError::Mempool(e) => write!(f, "mempool rejected: {e}"),
            TxAdmissionError::Store(e) => write!(f, "store error: {e}"),
            TxAdmissionError::Corrupt(s) => write!(f, "corrupt store: {s}"),
        }
    }
}

impl TxAdmissionError {
    /// The `(status, error name)` for this reject — what goes in the `TransactionAck`.
    /// Validation rejects are always FAILED; mempool rejects follow [`MempoolError::ack`]'s
    /// pend-vs-fail split; infrastructure failures ack FAILED UNKNOWN.
    pub(crate) fn ack(&self) -> (TXStatus, &'static str) {
        match self {
            TxAdmissionError::Validation(e) => (TXStatus::FAILED, chia_validation_err_name(e)),
            TxAdmissionError::Mempool(e) => e.ack(),
            TxAdmissionError::Store(_) | TxAdmissionError::Corrupt(_) => {
                (TXStatus::FAILED, "UNKNOWN")
            }
        }
    }
}

// The wire error name for a validation-stage reject. Anything the mempool path cannot produce a
// precise name for falls back to INVALID_SPEND_BUNDLE, the soft-failure catch-all.
fn chia_validation_err_name(e: &ChiaError) -> &'static str {
    match e {
        ChiaError::BadAggregateSignature => "BAD_AGGREGATE_SIGNATURE",
        ChiaError::WrongPuzzleHash => "WRONG_PUZZLE_HASH",
        ChiaError::DoubleSpend => "DOUBLE_SPEND",
        ChiaError::DuplicateOutput => "DUPLICATE_OUTPUT",
        ChiaError::BlockCostExceedsMax => "BLOCK_COST_EXCEEDS_MAX",
        ChiaError::InvalidCondition => "INVALID_CONDITION",
        ChiaError::CoinAmountExceedsMaximum => "COIN_AMOUNT_EXCEEDS_MAXIMUM",
        ChiaError::MintingCoin => "MINTING_COIN",
        ChiaError::ReserveFeeConditionFailed => "RESERVE_FEE_CONDITION_FAILED",
        _ => "INVALID_SPEND_BUNDLE",
    }
}

/// Validate `bundle` using the chain's mempool rules and admit it, queueing the
/// `NewTransaction` announce iff it became NEWLY resident. Returns the bundle name (the txid the
/// caller acks/serves). Idempotent: an already-resident bundle is success with no re-validation
/// and no duplicate announce.
///
/// # Errors
/// [`TxAdmissionError`] with the validation, mempool, or store reason — see its `ack()` for the
/// wire mapping.
pub(crate) async fn admit_spend_bundle<S>(
    store: &S,
    mempool: &Mutex<Mempool>,
    constants: &ConsensusConstants,
    tx_announce: &Mutex<Vec<NewTransaction>>,
    bundle: SpendBundle,
) -> Result<Bytes32, TxAdmissionError>
where
    S: BlockStore + CoinStore + Sync + ?Sized,
{
    let name = bundle
        .name()
        .map_err(|e| TxAdmissionError::Mempool(MempoolError::Name(e.to_string())))?;
    // Already in the mempool → SUCCESS immediately (and the seen entry clears so a post-block
    // resubmit revalidates); otherwise a SEEN id (recently validated, or known-invalid from a
    // prior validation reject) short-circuits FAILED ALREADY_INCLUDING_TRANSACTION — no second
    // CLVM/signature run.
    {
        let mut mp = mempool.lock().await;
        if mp.get(&name).is_some() {
            mp.remove_seen(&name);
            return Ok(name);
        }
        if mp.seen(&name) {
            return Err(TxAdmissionError::Mempool(MempoolError::AlreadyIncluding(
                name,
            )));
        }
    }
    let height = match store.get_peak().await.map_err(TxAdmissionError::Store)? {
        Some((hh, _)) => {
            let peak = store
                .get_block_record(&hh)
                .await
                .map_err(TxAdmissionError::Store)?
                .ok_or_else(|| TxAdmissionError::Corrupt(format!("peak record {hh} missing")))?;
            mempool_execution_height(
                constants,
                peak.height.saturating_add(1),
                peak.latest_transaction_height(),
            )
        }
        None => 0,
    };
    // A validation-class reject stays in the seen cache: known-invalid bundles are not
    // re-validated.
    let conds = match conditions_from_spend_bundle(&bundle, height, constants) {
        Ok(conds) => conds,
        Err(e) => {
            mempool.lock().await.add_seen(name);
            return Err(TxAdmissionError::Validation(e));
        }
    };
    let authorization = if constants.signature_profile.is_bls() {
        if bundle.authorization.is_none() {
            validate_block_authorization(
                &conds,
                &AuthorizationWitness::BlsAggregate(&bundle.aggregated_signature),
                constants,
            )
        } else {
            Err(ChiaError::BadAggregateSignature)
        }
    } else if let Some(auth) = bundle.authorization.as_ref() {
        if auth.genesis != constants.genesis_challenge
            || !auth.header.is_empty()
            || (auth.labrador.is_some()
                && constants.falcon_aggregation
                    != Some(dg_xch_core::signatures::labrador::LabradorProfile::Packed11ZkV2))
            || bundle.aggregated_signature
                != dg_xch_core::signatures::falcon_condition::transaction_reference(
                    constants.genesis_challenge,
                    &conds.falcon_signatures,
                )
        {
            Err(ChiaError::BadAggregateSignature)
        } else {
            if auth.labrador.is_some() {
                // Native proof verification must not occupy an async executor thread.
                let conds = conds.clone();
                let auth = auth.clone();
                let constants = *constants;
                tokio::task::spawn_blocking(move || {
                    let witness = auth
                        .transaction_witness()
                        .map_err(|_| ChiaError::BadAggregateSignature)?;
                    validate_block_authorization(&conds, &witness, &constants)
                })
                .await
                .unwrap_or(Err(ChiaError::BadAggregateSignature))
            } else {
                auth.transaction_witness()
                    .map_err(|_| ChiaError::BadAggregateSignature)
                    .and_then(|witness| validate_block_authorization(&conds, &witness, constants))
            }
        }
    } else {
        Err(ChiaError::BadAggregateSignature)
    };
    if let Err(e) = authorization {
        mempool.lock().await.add_seen(name);
        return Err(TxAdmissionError::Validation(e));
    }
    let cost = conds.cost;
    let fees = u64::try_from(conds.removal_amount.saturating_sub(conds.addition_amount))
        .unwrap_or(u64::MAX);
    {
        // One lock scope for recheck + admit: the concurrent-duplicate loser sees the winner's
        // item and returns success without queueing a second announce.
        let mut mp = mempool.lock().await;
        if mp.get(&name).is_some() {
            return Ok(name);
        }
        mp.admit(store, bundle, conds)
            .await
            .map_err(TxAdmissionError::Mempool)?;
        mp.add_seen(name);
    }
    tx_announce.lock().await.push(NewTransaction {
        transaction_id: name,
        cost,
        fees,
    });
    Ok(name)
}
