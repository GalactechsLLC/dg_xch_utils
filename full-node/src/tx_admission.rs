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
use dg_xch_core::blockchain::spend_bundle_conditions::SpendBundleConditions;
use dg_xch_core::blockchain::tx_status::TXStatus;
use dg_xch_core::consensus::block_generator::{
    conditions_from_spend_bundle, mempool_execution_height, validate_block_authorization,
    validate_spend_bundle_conditions,
};
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::errors::ChiaError;
use dg_xch_core::protocols::full_node::NewTransaction;
use dg_xch_core::signatures::AuthorizationWitness;
use dg_xch_node::{Mempool, MempoolError};
use dg_xch_stores::{BlockStore, CoinStore, StoreError};
use std::fmt;
use tokio::sync::Mutex;

/// Why a submitted bundle was refused or parked by mempool admission.
#[derive(Debug)]
pub enum TxAdmissionError {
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

impl std::error::Error for TxAdmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Validation(e) => Some(e),
            Self::Mempool(e) => Some(e),
            Self::Store(e) => Some(e),
            Self::Corrupt(_) => None,
        }
    }
}

impl TxAdmissionError {
    /// The `(status, error name)` for this reject — what goes in the `TransactionAck`.
    /// Validation rejects are always FAILED; mempool rejects follow [`MempoolError::ack`]'s
    /// pend-vs-fail split; infrastructure failures ack FAILED UNKNOWN.
    pub fn ack(&self) -> (TXStatus, String) {
        match self {
            TxAdmissionError::Validation(e) => (TXStatus::FAILED, chia_validation_err_name(e)),
            TxAdmissionError::Mempool(e) => {
                let (status, name) = e.ack();
                (status, name.to_owned())
            }
            TxAdmissionError::Store(_) | TxAdmissionError::Corrupt(_) => {
                (TXStatus::FAILED, "UNKNOWN".to_owned())
            }
        }
    }
}

// Chia uses SCREAMING_SNAKE_CASE. Code 148 has a different Rust variant name.
fn chia_validation_err_name(e: &ChiaError) -> String {
    if *e == ChiaError::ComplexGeneratorReceived {
        return "INVALID_TRANSACTIONS_GENERATOR_ENCODING".to_owned();
    }
    let mut name = String::new();
    let mut previous_lower = false;
    for c in format!("{e:?}").chars() {
        if previous_lower && c.is_ascii_uppercase() {
            name.push('_');
        }
        name.push(c.to_ascii_uppercase());
        previous_lower = c.is_ascii_lowercase();
    }
    name
}

/// Validate `bundle` using the chain's mempool rules and admit it, queueing the
/// `NewTransaction` announce iff it became NEWLY resident. Returns the bundle name (the txid the
/// caller acks/serves). Idempotent: an already-resident bundle is success with no re-validation
/// and no duplicate announce.
///
/// # Errors
/// [`TxAdmissionError`] with the validation, mempool, or store reason — see its `ack()` for the
/// wire mapping.
pub async fn admit_spend_bundle<S>(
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
    let parsed = conditions_from_spend_bundle(&bundle, height, constants);
    admit_parsed_bundle(store, mempool, constants, tx_announce, bundle, name, parsed).await
}

async fn admit_parsed_bundle<S: CoinStore + Sync + ?Sized>(
    store: &S,
    mempool: &Mutex<Mempool>,
    constants: &ConsensusConstants,
    tx_announce: &Mutex<Vec<NewTransaction>>,
    bundle: SpendBundle,
    name: Bytes32,
    parsed: Result<SpendBundleConditions, ChiaError>,
) -> Result<Bytes32, TxAdmissionError> {
    // A validation-class reject stays in the seen cache: known-invalid bundles are not
    // re-validated.
    let validation = parsed.and_then(|conds| {
        validate_spend_bundle_conditions(&conds)?;
        Ok(conds)
    });
    let conds = match validation {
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

#[cfg(test)]
#[path = "../tests/unit/tx_admission.rs"]
mod tests;
