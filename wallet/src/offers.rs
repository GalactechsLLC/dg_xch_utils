mod encoding;

#[cfg(test)]
use crate::Wallet;
use crate::assets::{AssetCoin, AssetKind, ParsedAsset, parse_asset, validate_tree};
use crate::conditions::{Conditions, announcement_id};
use crate::memory_wallet::MemoryWallet;
use crate::signing::TransactionWallet;
use dg_xch_core::blockchain::{
    coin::Coin, coin_record::CoinRecord, coin_spend::CoinSpend, sized_bytes::Bytes32,
    spend_bundle::SpendBundle,
};
use dg_xch_core::clvm::{program::Program, sexp::SExp};
use dg_xch_core::traits::SizedBytes;
use dg_xch_puzzles::nft::{NftCoin, NftInfo};
use dg_xch_puzzles::{
    cats::{CatCoin, CatSpend, puzzle_for_cat, spend_ring},
    programs::SETTLEMENT_PAYMENT_PROGRAM,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Error;

const MAX_OFFER_BYTES: usize = 1024 * 1024;
const MAX_SPENDS: usize = 64;
const MAX_COST: u64 = 500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OfferAsset {
    Xch,
    Cat2(Bytes32),
    Nft1(Bytes32),
}

impl Ord for OfferAsset {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let key = |asset: &Self| match asset {
            Self::Xch => (0u8, Bytes32::default()),
            Self::Cat2(id) => (1, *id),
            Self::Nft1(id) => (2, *id),
        };
        let a = key(self);
        let b = key(other);
        a.0.cmp(&b.0).then_with(|| a.1.bytes().cmp(&b.1.bytes()))
    }
}

impl PartialOrd for OfferAsset {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferAmount {
    pub asset: OfferAsset,
    pub amount: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OfferTerms {
    pub offered: Vec<OfferAmount>,
    pub requested: Vec<OfferAmount>,
    #[serde(default)]
    pub royalties: Vec<OfferRoyalty>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OfferRoyalty {
    pub nft: Bytes32,
    pub payment: OfferAmount,
    pub destination: Bytes32,
    pub additional_taker_payment: bool,
}

pub struct PreparedOffer {
    pub text: String,
    pub maker_bundle: SpendBundle,
}

#[derive(Clone)]
struct Input {
    coin: Coin,
    asset: OfferAsset,
    owner: Bytes32,
    cat: Option<CatCoin>,
    nft: Option<NftCoin>,
}

struct Offer {
    bundle: SpendBundle,
    requested: BTreeMap<OfferAsset, Vec<SExp<'static>>>,
    drivers: HashMap<Bytes32, NftInfo>,
    offered: Vec<Input>,
}

fn settlement(
    asset: OfferAsset,
    drivers: &HashMap<Bytes32, NftInfo>,
) -> Result<Program<'static>, Error> {
    Ok(match asset {
        OfferAsset::Xch => SETTLEMENT_PAYMENT_PROGRAM.to_owned(),
        OfferAsset::Cat2(id) => puzzle_for_cat(id, &SETTLEMENT_PAYMENT_PROGRAM),
        OfferAsset::Nft1(id) => drivers
            .get(&id)
            .ok_or_else(|| Error::other("NFT metadata is required to construct this offer"))?
            .puzzle(&SETTLEMENT_PAYMENT_PROGRAM),
    })
}

fn settlement_asset(
    puzzle: &Program<'_>,
    drivers: &mut HashMap<Bytes32, NftInfo>,
) -> Result<OfferAsset, Error> {
    if puzzle.tree_hash() == SETTLEMENT_PAYMENT_PROGRAM.tree_hash() {
        return Ok(OfferAsset::Xch);
    }
    if let Some((info, inner, _)) = NftInfo::from_puzzle(puzzle)? {
        if inner.tree_hash() != SETTLEMENT_PAYMENT_PROGRAM.tree_hash() {
            return Err(Error::other("unsupported NFT settlement puzzle"));
        }
        let id = info.launcher_id;
        drivers.insert(id, info);
        return Ok(OfferAsset::Nft1(id));
    }
    let (module, args) = puzzle.uncurry()?;
    if module.tree_hash() != dg_xch_puzzles::cats::CAT_2_TREE_HASH || !args.sexp().arg_count_is(3) {
        return Err(Error::other(
            "offers support XCH, CAT2 and standard NFT1 only",
        ));
    }
    let args = dg_xch_puzzles::cats::CatPuzzleCurriedArgs::try_from(args.sexp())?;
    if args.mod_hash != dg_xch_puzzles::cats::CAT_2_TREE_HASH
        || args.inner_puzzle.tree_hash() != SETTLEMENT_PAYMENT_PROGRAM.tree_hash()
    {
        return Err(Error::other("unsupported CAT settlement puzzle"));
    }
    Ok(OfferAsset::Cat2(args.tail_program_hash))
}

fn nft_amount(amount: &OfferAmount) -> Result<(), Error> {
    if matches!(amount.asset, OfferAsset::Nft1(_)) && amount.amount != 1 {
        return Err(Error::other("NFT offers require exactly one mojo per NFT"));
    }
    Ok(())
}

fn royalty_payment(info: &NftInfo, amount: u64) -> Result<(u64, SExp<'static>), Error> {
    if info.royalty_basis_points > 10_000 {
        return Err(Error::other("invalid NFT royalty"));
    }
    let royalty =
        u64::try_from(u128::from(amount) * u128::from(info.royalty_basis_points) / 10_000)
            .map_err(Error::other)?;
    if royalty >= amount {
        return Err(Error::other(
            "NFT royalty must be less than the trade price",
        ));
    }
    Ok((
        royalty,
        SExp::from(info.launcher_id).cons(SExp::from(vec![SExp::from(vec![
            SExp::from(info.royalty_puzzle_hash),
            SExp::from(royalty),
            SExp::from(vec![SExp::from(info.royalty_puzzle_hash)]),
        ])])),
    ))
}

fn payment_total(payments: &[SExp<'static>]) -> Result<u64, Error> {
    let mut amount = 0u64;
    for payment in payments {
        let nonce = payment.first()?;
        Bytes32::try_from(nonce)?;
        let entries = payment.rest()?;
        for entry in entries.ref_list() {
            let fields = entry.ref_list();
            if !(2..=3).contains(&fields.len()) || !entry.arg_count_is(fields.len()) {
                return Err(Error::other("invalid offer payment"));
            }
            Bytes32::try_from(fields[0])?;
            let value = fields[1]
                .as_int()?
                .to_u64()
                .filter(|v| *v > 0)
                .ok_or_else(|| Error::other("invalid offer amount"))?;
            amount = amount
                .checked_add(value)
                .ok_or_else(|| Error::other("requested offer amount overflow"))?;
        }
        if !entries.arg_count_is(entries.ref_list().len()) {
            return Err(Error::other("invalid payment list"));
        }
    }
    Ok(amount)
}

fn offered_coins(bundle: &SpendBundle) -> Result<Vec<Input>, Error> {
    offered_coins_with_budget(bundle, MAX_COST)
}

fn offered_coins_with_budget(
    bundle: &SpendBundle,
    mut remaining: u64,
) -> Result<Vec<Input>, Error> {
    let spent: HashSet<_> = bundle.removals().iter().map(Coin::name).collect();
    if spent.len() != bundle.coin_spends.len() {
        return Err(Error::other("offer repeats an input coin"));
    }
    let mut offered = Vec::new();
    let owners = HashSet::from([SETTLEMENT_PAYMENT_PROGRAM.tree_hash()]);
    for parent in &bundle.coin_spends {
        let puzzle = parent.puzzle_reveal.to_program()?;
        if puzzle.tree_hash() != parent.coin.puzzle_hash {
            return Err(Error::other("offer input puzzle hash mismatch"));
        }
        let module = puzzle.uncurry()?.0.tree_hash();
        if remaining == 0 {
            return Err(Error::other("offer execution budget exhausted"));
        }
        let (additions, cost) = parent.compute_additions_with_cost(remaining)?;
        remaining = remaining
            .checked_sub(cost)
            .ok_or_else(|| Error::other("offer exceeds execution budget"))?;
        if additions.len() > 4096 {
            return Err(Error::other("offer has too many outputs"));
        }
        for coin in additions {
            if spent.contains(&coin.name()) {
                continue;
            }
            if coin.puzzle_hash == SETTLEMENT_PAYMENT_PROGRAM.tree_hash() {
                offered.push(Input {
                    coin,
                    asset: OfferAsset::Xch,
                    owner: coin.puzzle_hash,
                    cat: None,
                    nft: None,
                });
            } else if module == dg_xch_puzzles::cats::CAT_2_TREE_HASH
                && let Some(cat) =
                    CatCoin::parse_child_with_budget(coin, parent, &owners, &mut remaining)?
            {
                offered.push(Input {
                    coin,
                    asset: OfferAsset::Cat2(cat.asset_id),
                    owner: cat.inner_puzzle_hash,
                    cat: Some(cat),
                    nft: None,
                });
            } else if module == dg_xch_puzzles::programs::SINGLETON_TOP_LAYER_V1_1_TREE_HASH
                && let Some(nft) =
                    NftCoin::parse_child_with_budget(coin, parent, &owners, &mut remaining)?
            {
                if coin.amount != 1 {
                    return Err(Error::other("invalid NFT settlement amount"));
                }
                offered.push(Input {
                    coin,
                    asset: OfferAsset::Nft1(nft.info.launcher_id),
                    owner: nft.owner_puzzle_hash,
                    cat: None,
                    nft: Some(nft),
                });
            }
        }
    }
    if offered.len() > MAX_SPENDS {
        return Err(Error::other("offer has too many settlement coins"));
    }
    Ok(offered)
}

fn decode(text: &str) -> Result<Offer, Error> {
    let mut bundle = encoding::decode(text)?;
    if bundle.coin_spends.is_empty() || bundle.coin_spends.len() > MAX_SPENDS {
        return Err(Error::other("offer must contain 1 to 64 spends"));
    }
    let mut requested: BTreeMap<OfferAsset, Vec<SExp<'static>>> = BTreeMap::new();
    let mut actual = Vec::new();
    let mut drivers = HashMap::new();
    for spend in bundle.coin_spends {
        if spend.puzzle_reveal.as_ref().len() > 256 * 1024
            || spend.solution.as_ref().len() > 256 * 1024
        {
            return Err(Error::other("offer puzzle exceeds size limit"));
        }
        let puzzle = spend.puzzle_reveal.to_program()?;
        let solution = spend.solution.to_program()?;
        validate_tree(puzzle.sexp())?;
        validate_tree(solution.sexp())?;
        if spend.coin.parent_coin_info == Bytes32::default() {
            if spend.coin.amount != 0 || spend.coin.puzzle_hash != puzzle.tree_hash() {
                return Err(Error::other("invalid requested payment placeholder"));
            }
            let asset = settlement_asset(&puzzle, &mut drivers)?;
            let entries = solution.sexp().ref_list();
            if !solution.sexp().arg_count_is(entries.len()) {
                return Err(Error::other("invalid notarized payments"));
            }
            requested
                .entry(asset)
                .or_default()
                .extend(entries.into_iter().map(SExp::to_owned));
        } else {
            drop(puzzle);
            drop(solution);
            actual.push(spend);
        }
    }
    bundle.coin_spends = actual;
    if bundle.coin_spends.is_empty() {
        return Err(Error::other("offer has no inputs"));
    }
    for payments in requested.values() {
        payment_total(payments)?;
    }
    let offered = offered_coins(&bundle)?;
    for input in &offered {
        if let Some(nft) = &input.nft {
            drivers.insert(nft.info.launcher_id, nft.info.clone());
        }
    }
    for (asset, payments) in &requested {
        nft_amount(&OfferAmount {
            asset: *asset,
            amount: payment_total(payments)?,
        })?;
    }
    Ok(Offer {
        bundle,
        requested,
        drivers,
        offered,
    })
}

impl Offer {
    fn terms(&self) -> Result<OfferTerms, Error> {
        let mut totals = BTreeMap::<OfferAsset, i128>::new();
        for input in &self.offered {
            *totals.entry(input.asset).or_default() += i128::from(input.coin.amount);
        }
        for (asset, payments) in &self.requested {
            *totals.entry(*asset).or_default() -= i128::from(payment_total(payments)?);
        }
        let mut result = OfferTerms {
            offered: Vec::new(),
            requested: Vec::new(),
            royalties: Vec::new(),
        };
        for (asset, total) in totals {
            if total == 0 {
                continue;
            }
            let amount = u64::try_from(total.abs()).map_err(Error::other)?;
            if total > 0 {
                result.offered.push(OfferAmount { asset, amount });
            } else {
                result.requested.push(OfferAmount { asset, amount });
            }
        }
        let nfts: Vec<_> = result
            .offered
            .iter()
            .chain(&result.requested)
            .filter_map(|a| match a.asset {
                OfferAsset::Nft1(id) => Some(id),
                _ => None,
            })
            .collect();
        if !nfts.is_empty() {
            if nfts.len() != 1 || result.offered.len() != 1 || result.requested.len() != 1 {
                return Err(Error::other(
                    "NFT offers require one NFT and one payment asset",
                ));
            }
            let id = nfts[0];
            let additional = matches!(result.offered[0].asset, OfferAsset::Nft1(_));
            let price = if additional {
                &result.requested[0]
            } else {
                &result.offered[0]
            };
            let info = self
                .drivers
                .get(&id)
                .ok_or_else(|| Error::other("NFT driver missing"))?;
            let (amount, _) = royalty_payment(info, price.amount)?;
            if amount > 0 {
                result.royalties.push(OfferRoyalty {
                    nft: id,
                    payment: OfferAmount {
                        asset: price.asset,
                        amount,
                    },
                    destination: info.royalty_puzzle_hash,
                    additional_taker_payment: additional,
                });
            }
        }
        Ok(result)
    }
}

pub fn review(text: &str) -> Result<OfferTerms, Error> {
    decode(text)?.terms()
}

pub fn inputs(text: &str) -> Result<Vec<Coin>, Error> {
    let offer = decode(text)?;
    let removed: HashSet<_> = offer.bundle.removals().iter().map(Coin::name).collect();
    let inputs: Vec<_> = offer
        .bundle
        .removals()
        .into_iter()
        .filter(|coin| !removed.contains(&coin.parent_coin_info))
        .collect();
    if inputs.is_empty() {
        return Err(Error::other("offer has no external input coins"));
    }
    Ok(inputs)
}

/// Return the latest observed version of a singleton. Several revisions can be
/// confirmed in a single block. In that case only the end of its lineage is usable.
pub fn latest_known_nft(assets: &[AssetCoin], id: Bytes32) -> Result<&AssetCoin, Error> {
    let matching = assets
        .iter()
        .filter(|a| a.kind == AssetKind::Nft1 && a.asset_id == id);
    let rank = |a: &AssetCoin| (!a.record.spent, a.record.confirmed_block_index);
    let newest = matching
        .clone()
        .map(rank)
        .max()
        .ok_or_else(|| Error::other("Import the NFT metadata before creating a bid"))?;
    let mut candidates = matching.filter(|entry| rank(entry) == newest);
    let parents: HashSet<_> = candidates
        .clone()
        .map(|entry| entry.record.coin.parent_coin_info)
        .collect();
    let mut tips = candidates
        .by_ref()
        .filter(|entry| !parents.contains(&entry.record.coin.name()));
    let tip = tips
        .next()
        .ok_or_else(|| Error::other("NFT history has no latest coin"))?;
    if tips.next().is_some() {
        return Err(Error::other("NFT history has conflicting latest coins"));
    }
    Ok(tip)
}

pub struct OfferInputs<'a, W: TransactionWallet = MemoryWallet> {
    pub wallet: &'a W,
    pub height: u32,
    pub coins: &'a [CoinRecord],
    pub assets: &'a [AssetCoin],
    pub reserved: &'a HashSet<Bytes32>,
    pub change: Bytes32,
}

impl<W: TransactionWallet> OfferInputs<'_, W> {
    fn select(&self, amounts: &[OfferAmount], fee: u64) -> Result<Vec<Input>, Error> {
        let mut needs = BTreeMap::from([(OfferAsset::Xch, fee)]);
        for amount in amounts {
            let total = needs.entry(amount.asset).or_default();
            *total = total
                .checked_add(amount.amount)
                .ok_or_else(|| Error::other("offer funding overflow"))?;
        }
        let mut inputs = Vec::new();
        for (asset, needed) in needs {
            let mut total = 0u64;
            match asset {
                OfferAsset::Xch => {
                    for record in self
                        .coins
                        .iter()
                        .filter(|r| !r.spent && !self.reserved.contains(&r.coin.name()))
                    {
                        if total >= needed {
                            break;
                        }
                        total = total
                            .checked_add(record.coin.amount)
                            .ok_or_else(|| Error::other("XCH funding overflow"))?;
                        inputs.push(Input {
                            coin: record.coin,
                            asset,
                            owner: record.coin.puzzle_hash,
                            cat: None,
                            nft: None,
                        });
                    }
                }
                OfferAsset::Cat2(id) => {
                    for entry in self.assets.iter().filter(|a| {
                        a.kind == AssetKind::Cat2
                            && a.asset_id == id
                            && !a.record.spent
                            && !self.reserved.contains(&a.record.coin.name())
                    }) {
                        if total >= needed {
                            break;
                        }
                        let Some(ParsedAsset::Cat(cat)) = parse_asset(
                            &entry.record,
                            &entry.parent_spend,
                            &HashSet::from([entry.owner_puzzle_hash]),
                        )?
                        else {
                            return Err(Error::other("invalid CAT lineage"));
                        };
                        if cat.asset_id != id {
                            return Err(Error::other("CAT asset mismatch"));
                        }
                        total = total
                            .checked_add(cat.coin.amount)
                            .ok_or_else(|| Error::other("CAT funding overflow"))?;
                        inputs.push(Input {
                            coin: cat.coin,
                            asset,
                            owner: cat.inner_puzzle_hash,
                            cat: Some(cat),
                            nft: None,
                        });
                    }
                }
                OfferAsset::Nft1(id) => {
                    if needed != 1 {
                        return Err(Error::other("NFT offers require one indivisible NFT"));
                    }
                    let entry = self
                        .assets
                        .iter()
                        .find(|a| {
                            a.kind == AssetKind::Nft1
                                && a.asset_id == id
                                && !a.record.spent
                                && !self.reserved.contains(&a.record.coin.name())
                        })
                        .ok_or_else(|| Error::other("NFT unavailable or reserved"))?;
                    let Some(ParsedAsset::Nft(nft)) = parse_asset(
                        &entry.record,
                        &entry.parent_spend,
                        &HashSet::from([entry.owner_puzzle_hash]),
                    )?
                    else {
                        return Err(Error::other("invalid NFT lineage"));
                    };
                    if nft.coin.amount != 1 {
                        return Err(Error::other("invalid NFT amount"));
                    }
                    total = 1;
                    inputs.push(Input {
                        coin: nft.coin,
                        asset,
                        owner: nft.owner_puzzle_hash,
                        cat: None,
                        nft: Some(nft),
                    });
                }
            }
            if total < needed {
                return Err(Error::other("insufficient unreserved coins for offer"));
            }
        }
        if inputs.len() > MAX_SPENDS
            || inputs
                .iter()
                .map(|i| i.coin.name())
                .collect::<HashSet<_>>()
                .len()
                != inputs.len()
        {
            return Err(Error::other("invalid offer input count or duplicate coin"));
        }
        Ok(inputs)
    }

    async fn sign(&self, spends: Vec<CoinSpend>) -> Result<SpendBundle, Error> {
        if spends.is_empty() {
            return Ok(SpendBundle::empty());
        }
        let bundle = self.wallet.authorize(spends, self.height).await?;
        crate::signing::finalize_authorization(
            bundle,
            self.wallet.consensus_constants(),
            self.height,
        )
        .await
    }

    async fn build(
        &self,
        inputs: Vec<Input>,
        outputs: &[(OfferAsset, Bytes32, u64)],
        fee: u64,
        required: Vec<SExp<'static>>,
        trade_prices: Vec<SExp<'static>>,
    ) -> Result<SpendBundle, Error> {
        let ids: Vec<_> = inputs.iter().map(|i| i.coin.name()).collect();
        let mut groups: BTreeMap<OfferAsset, Vec<Input>> = BTreeMap::new();
        for input in inputs {
            groups.entry(input.asset).or_default().push(input);
        }
        let mut spends = Vec::new();
        for (asset, group) in groups {
            let total = group.iter().try_fold(0u64, |sum, input| {
                sum.checked_add(input.coin.amount)
                    .ok_or_else(|| Error::other("input amount overflow"))
            })?;
            let mut payments = Conditions::new();
            let mut used = if asset == OfferAsset::Xch { fee } else { 0 };
            for (_, destination, amount) in outputs.iter().filter(|(kind, _, _)| *kind == asset) {
                used = used
                    .checked_add(*amount)
                    .ok_or_else(|| Error::other("output amount overflow"))?;
                payments = payments.create_coin(*destination, *amount, None);
            }
            let change = total
                .checked_sub(used)
                .ok_or_else(|| Error::other("insufficient offer funding"))?;
            if change > 0 {
                payments = payments.create_coin(self.change, change, Some(self.change));
            }
            if asset == OfferAsset::Xch {
                payments = payments.reserve_fee(fee);
            }
            let mut cats = Vec::new();
            for (index, input) in group.iter().enumerate() {
                let input_id = input.coin.name();
                let mut conditions = if index == 0 {
                    payments.clone()
                } else {
                    Conditions::new()
                };
                for id in &ids {
                    if *id != input_id {
                        conditions =
                            conditions.with(SExp::from(vec![SExp::from(64), (*id).into()]));
                    }
                }
                conditions = conditions.extend(required.clone());
                if input.nft.is_some() && !outputs.is_empty() {
                    conditions = conditions.with(SExp::from(vec![
                        SExp::from(-10),
                        SExp::from(0),
                        SExp::from(trade_prices.clone()),
                        SExp::from(0),
                    ]));
                }
                let puzzle = self.wallet.owner_puzzle(&input.owner).await?;
                let solution = self.wallet.conditions_solution(conditions.program())?;
                if let Some(cat) = input.cat {
                    cats.push(CatSpend {
                        coin: input.coin,
                        asset_id: cat.asset_id,
                        lineage_proof: cat.lineage_proof(),
                        inner_puzzle: puzzle,
                        inner_solution: solution,
                    });
                } else if let Some(nft) = &input.nft {
                    spends.push(nft.info.spend(
                        input.coin,
                        nft.lineage_proof.clone(),
                        &puzzle,
                        &solution,
                    )?);
                } else {
                    spends.push(CoinSpend {
                        coin: input.coin,
                        puzzle_reveal: puzzle.serialized()?,
                        solution: solution.serialized()?,
                    });
                }
            }
            if !cats.is_empty() {
                spends.extend(spend_ring(&cats, MAX_COST)?);
            }
        }
        self.sign(spends).await
    }

    pub async fn make(
        &self,
        give: OfferAmount,
        receive: OfferAmount,
        fee: u64,
    ) -> Result<PreparedOffer, Error> {
        if give.amount == 0 || receive.amount == 0 || give.asset == receive.asset {
            return Err(Error::other(
                "offer needs positive amounts of two different assets",
            ));
        }
        nft_amount(&give)?;
        nft_amount(&receive)?;
        if matches!(
            (give.asset, receive.asset),
            (OfferAsset::Nft1(_), OfferAsset::Nft1(_))
        ) {
            return Err(Error::other("NFT-for-NFT offers are not supported"));
        }
        let mut drivers = HashMap::new();
        let mut funded = give.clone();
        let bid_royalty = if let OfferAsset::Nft1(id) = receive.asset {
            let entry = latest_known_nft(self.assets, id)?;
            let Some(ParsedAsset::Nft(mut nft)) = parse_asset(
                &entry.record,
                &entry.parent_spend,
                &HashSet::from([entry.owner_puzzle_hash]),
            )?
            else {
                return Err(Error::other("invalid NFT lineage"));
            };
            if nft.info.launcher_id != id {
                return Err(Error::other("NFT launcher ID does not match the bid"));
            }
            nft.info.current_owner = None;
            let info = drivers.entry(id).or_insert(nft.info);
            let (amount, payment) = royalty_payment(info, give.amount)?;
            funded.amount = funded
                .amount
                .checked_add(amount)
                .ok_or_else(|| Error::other("royalty funding overflow"))?;
            Some((amount, payment))
        } else {
            None
        };
        let inputs = self.select(std::slice::from_ref(&funded), fee)?;
        let mut ids: Vec<_> = inputs.iter().map(|input| input.coin.name()).collect();
        ids.sort_by_key(|a| a.bytes());
        let nonce = Program::to(ids.into_iter().map(SExp::from).collect::<Vec<_>>()).tree_hash();
        let payment = SExp::from(nonce).cons(SExp::from(vec![SExp::from(vec![
            SExp::from(self.change),
            SExp::from(receive.amount),
            SExp::from(vec![SExp::from(self.change)]),
        ])]));
        let requested_puzzle = settlement(receive.asset, &drivers)?;
        let assertion = announcement_id(requested_puzzle.tree_hash(), payment.tree_hash().as_ref());
        let mut required = vec![SExp::from(vec![SExp::from(63), assertion.into()])];
        let mut outputs = vec![(
            give.asset,
            SETTLEMENT_PAYMENT_PROGRAM.tree_hash(),
            give.amount,
        )];
        if let Some((amount, payment)) = &bid_royalty
            && *amount > 0
        {
            outputs.push((give.asset, SETTLEMENT_PAYMENT_PROGRAM.tree_hash(), *amount));
            let id = announcement_id(
                settlement(give.asset, &drivers)?.tree_hash(),
                payment.tree_hash().as_ref(),
            );
            required.push(SExp::from(vec![SExp::from(63), id.into()]));
        }
        let prices = if matches!(give.asset, OfferAsset::Nft1(_)) {
            vec![SExp::from(vec![
                SExp::from(receive.amount),
                SExp::from(requested_puzzle.tree_hash()),
            ])]
        } else {
            Vec::new()
        };
        let mut maker_bundle = self.build(inputs, &outputs, fee, required, prices).await?;
        if let Some((amount, payment)) = bid_royalty
            && amount > 0
        {
            let input = offered_coins(&maker_bundle)?
                .into_iter()
                .find(|i| i.asset == give.asset && i.coin.amount == amount)
                .ok_or_else(|| Error::other("royalty escrow missing"))?;
            maker_bundle
                .coin_spends
                .extend(spend_settlement(vec![input], vec![payment])?);
        }
        let mut exported = maker_bundle.clone();
        exported.coin_spends.push(CoinSpend {
            coin: Coin {
                parent_coin_info: Bytes32::default(),
                puzzle_hash: requested_puzzle.tree_hash(),
                amount: 0,
            },
            puzzle_reveal: requested_puzzle.serialized()?,
            solution: Program::to(vec![payment]).serialized()?,
        });
        let text = encoding::encode(&exported)?;
        review(&text)?;
        Ok(PreparedOffer { text, maker_bundle })
    }

    pub async fn take(&self, text: &str, fee: u64) -> Result<SpendBundle, Error> {
        let mut offer = decode(text)?;
        let terms = offer.terms()?;
        if terms.offered.is_empty() {
            return Err(Error::other("offer gives the taker no assets"));
        }
        let mut funding = terms.requested.clone();
        let mut royalties = Vec::new();
        let offered_nfts: Vec<_> = offer
            .offered
            .iter()
            .filter_map(|i| i.nft.as_ref())
            .collect();
        if !offered_nfts.is_empty() {
            if offered_nfts.len() != 1
                || funding.len() != 1
                || matches!(funding[0].asset, OfferAsset::Nft1(_))
            {
                return Err(Error::other(
                    "NFT offers require one NFT and one payment asset",
                ));
            }
            let (royalty, payment) = royalty_payment(&offered_nfts[0].info, funding[0].amount)?;
            if royalty > 0 {
                royalties.push((funding[0].asset, payment));
                funding[0].amount = funding[0]
                    .amount
                    .checked_add(royalty)
                    .ok_or_else(|| Error::other("royalty funding overflow"))?;
            }
        }
        let prices = if terms
            .requested
            .iter()
            .any(|a| matches!(a.asset, OfferAsset::Nft1(_)))
        {
            if terms.offered.len() != 1 || terms.requested.len() != 1 {
                return Err(Error::other("NFT bids require one payment asset"));
            }
            vec![SExp::from(vec![
                SExp::from(terms.offered[0].amount),
                SExp::from(settlement(terms.offered[0].asset, &offer.drivers)?.tree_hash()),
            ])]
        } else {
            Vec::new()
        };
        for (asset, payment) in royalties {
            offer.requested.entry(asset).or_default().push(payment);
        }
        let selected = self.select(&funding, fee)?;
        // Requested NFT drivers must match the taker's actual NFT after clearing its DID owner.
        for input in &selected {
            if let Some(nft) = &input.nft {
                let mut info = nft.info.clone();
                info.current_owner = None;
                if info.puzzle(&SETTLEMENT_PAYMENT_PROGRAM).tree_hash()
                    != settlement(input.asset, &offer.drivers)?.tree_hash()
                {
                    return Err(Error::other("NFT bid driver does not match the owned NFT"));
                }
            }
        }
        let outputs: Vec<_> = funding
            .iter()
            .map(|a| (a.asset, SETTLEMENT_PAYMENT_PROGRAM.tree_hash(), a.amount))
            .collect();
        let own = self
            .build(selected, &outputs, fee, Vec::new(), prices)
            .await?;
        offer.offered.extend(offered_coins(&own)?);
        let mut groups: BTreeMap<OfferAsset, Vec<Input>> = BTreeMap::new();
        for input in offer.offered {
            groups.entry(input.asset).or_default().push(input);
        }
        let mut settlement_spends = Vec::new();
        for (asset, group) in groups {
            let mut payments = offer.requested.remove(&asset).unwrap_or_default();
            if let Some(profit) = terms.offered.iter().find(|a| a.asset == asset) {
                let nonce = Program::to(
                    group
                        .iter()
                        .map(|input| SExp::from(input.coin.name()))
                        .collect::<Vec<_>>(),
                )
                .tree_hash();
                payments.push(SExp::from(nonce).cons(SExp::from(vec![SExp::from(vec![
                    SExp::from(self.change),
                    SExp::from(profit.amount),
                    SExp::from(vec![SExp::from(self.change)]),
                ])])));
            }
            settlement_spends.extend(spend_settlement(group, payments)?);
        }
        if !offer.requested.is_empty() {
            return Err(Error::other("unfunded offer payments"));
        }
        let mut completed = if self.wallet.consensus_constants().signature_profile.is_bls() {
            SpendBundle::aggregate(vec![offer.bundle, own])?
        } else {
            #[cfg(feature = "falcon")]
            {
                crate::falcon::combine(
                    &[offer.bundle, own],
                    self.wallet.consensus_constants(),
                    self.height,
                )?
            }
            #[cfg(not(feature = "falcon"))]
            {
                return Err(Error::other("Falcon offers require the falcon feature"));
            }
        };
        completed.coin_spends.extend(settlement_spends);
        completed.validate(Some(MAX_COST), 0, self.wallet.consensus_constants(), false)?;
        crate::signing::finalize_authorization(
            completed,
            self.wallet.consensus_constants(),
            self.height,
        )
        .await
    }

    pub async fn cancel(&self, maker: &SpendBundle, fee: u64) -> Result<SpendBundle, Error> {
        let removed: HashSet<_> = maker.removals().iter().map(Coin::name).collect();
        let expected: HashSet<_> = maker
            .removals()
            .iter()
            .filter(|coin| !removed.contains(&coin.parent_coin_info))
            .map(Coin::name)
            .collect();
        let coins: Vec<_> = self
            .coins
            .iter()
            .filter(|r| !r.spent && expected.contains(&r.coin.name()))
            .copied()
            .collect();
        let assets: Vec<_> = self
            .assets
            .iter()
            .filter(|a| !a.record.spent && expected.contains(&a.record.coin.name()))
            .cloned()
            .collect();
        let available: HashSet<_> = coins
            .iter()
            .map(|r| r.coin.name())
            .chain(assets.iter().map(|a| a.record.coin.name()))
            .collect();
        if available != expected || available.is_empty() {
            return Err(Error::other(
                "offer inputs changed or are missing; reconcile before cancellation",
            ));
        }
        let amounts: Vec<_> = coins
            .iter()
            .map(|r| OfferAmount {
                asset: OfferAsset::Xch,
                amount: r.coin.amount,
            })
            .chain(assets.iter().map(|a| OfferAmount {
                asset: if a.kind == AssetKind::Nft1 {
                    OfferAsset::Nft1(a.asset_id)
                } else {
                    OfferAsset::Cat2(a.asset_id)
                },
                amount: a.record.coin.amount,
            }))
            .collect();
        let reserved = HashSet::new();
        let source = OfferInputs {
            coins: &coins,
            assets: &assets,
            reserved: &reserved,
            ..*self
        };
        let selected = source.select(&amounts, 0)?;
        if fee > 0 && !selected.iter().any(|i| i.asset == OfferAsset::Xch) {
            return Err(Error::other("cancellation fee needs XCH inputs"));
        }
        let bundle = source
            .build(selected, &[], fee, Vec::new(), Vec::new())
            .await?;
        bundle.validate(Some(MAX_COST), 0, self.wallet.consensus_constants(), false)?;
        Ok(bundle)
    }
}
fn spend_settlement(
    group: Vec<Input>,
    payments: Vec<SExp<'static>>,
) -> Result<Vec<CoinSpend>, Error> {
    let mut spends = Vec::new();
    let mut cats = Vec::new();
    for (index, input) in group.into_iter().enumerate() {
        let solution = Program::to(if index == 0 {
            payments.clone()
        } else {
            Vec::new()
        });
        if let Some(cat) = input.cat {
            cats.push(CatSpend {
                coin: input.coin,
                asset_id: cat.asset_id,
                lineage_proof: cat.lineage_proof(),
                inner_puzzle: SETTLEMENT_PAYMENT_PROGRAM.to_owned(),
                inner_solution: solution,
            });
        } else if let Some(nft) = input.nft {
            spends.push(nft.info.spend(
                input.coin,
                nft.lineage_proof,
                &SETTLEMENT_PAYMENT_PROGRAM,
                &solution,
            )?);
        } else {
            spends.push(CoinSpend {
                coin: input.coin,
                puzzle_reveal: SETTLEMENT_PAYMENT_PROGRAM.serialized()?,
                solution: solution.serialized()?,
            });
        }
    }
    if !cats.is_empty() {
        spends.extend(spend_ring(&cats, MAX_COST)?);
    }
    Ok(spends)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::{AssetAction, build_transaction, discover_asset};
    use dg_xch_clients::rpc::full_node::FullnodeClient;
    use dg_xch_core::consensus::constants::{ConsensusConstants, TESTNET_11};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn wallet(seed: u8) -> MemoryWallet {
        MemoryWallet::new(
            blst::min_pk::SecretKey::key_gen_v3(&[seed; 32], &[]).unwrap(),
            &FullnodeClient::new_simulator("127.0.0.1", 1, 1).unwrap(),
            Arc::new(ConsensusConstants {
                simulated: true,
                ..TESTNET_11
            }),
        )
        .unwrap()
    }

    fn record(coin: dg_xch_core::blockchain::coin::Coin) -> CoinRecord {
        CoinRecord {
            coin,
            confirmed_block_index: 1,
            spent_block_index: 0,
            spent: false,
            coinbase: false,
            timestamp: 1,
        }
    }

    #[test]
    fn nft_and_cat_offer_parsing_shares_the_parent_execution_budget() {
        let reference: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/reference_nft_offers.json"))
                .unwrap();
        for trade in ["sale", "cat_bid"] {
            let mut bundle =
                encoding::decode(reference["offers"][trade].as_str().unwrap()).unwrap();
            bundle
                .coin_spends
                .retain(|spend| spend.coin.parent_coin_info != Bytes32::default());
            let parent_cost = bundle
                .coin_spends
                .iter()
                .map(|spend| spend.compute_additions_with_cost(MAX_COST).unwrap().1)
                .sum();
            assert!(offered_coins_with_budget(&bundle, parent_cost).is_err());
            assert!(offered_coins(&bundle).is_ok());
        }
    }

    #[tokio::test]
    async fn nft_sale_bid_royalties_and_cancellation() {
        let seller = wallet(91);
        let buyer = wallet(92);
        let seller_hash = seller.get_puzzle_hash(false).await.unwrap();
        let buyer_hash = buyer.get_puzzle_hash(false).await.unwrap();
        let royalty_hash = Bytes32::from([93; 32]);
        let mut chain = dg_xch_simulator_lib::coinset::CoinsetSimulator::new();
        let funding = record(chain.new_coin(seller_hash, 1000));
        let buyer_coins = [record(chain.new_coin(buyer_hash, 2000))];
        let mint = build_transaction(
            &seller,
            &[funding],
            &[],
            &HashSet::new(),
            &AssetAction::LaunchNft(crate::assets::NftLaunch {
                data_uri: "https://example.org/nft.png".into(),
                data_hash: [7; 32].into(),
                royalty_basis_points: 500,
                royalty_puzzle_hash: royalty_hash,
                edition_number: 1,
                edition_total: 1,
            }),
            0,
            seller_hash,
        )
        .await
        .unwrap();
        chain.new_transaction(mint.clone()).unwrap();
        let mut assets = Vec::new();
        for spend in &mint.coin_spends {
            for coin in spend.additions().unwrap() {
                if let Some(asset) =
                    discover_asset(record(coin), spend.clone(), &HashSet::from([seller_hash]))
                        .unwrap()
                {
                    assets.push(asset);
                }
            }
        }
        let id = assets[0].asset_id;
        let cat_funding = record(chain.new_coin(buyer_hash, 2000));
        let cat_mint = build_transaction(
            &buyer,
            &[cat_funding],
            &[],
            &HashSet::new(),
            &AssetAction::LaunchCat2 { amount: 1000 },
            0,
            buyer_hash,
        )
        .await
        .unwrap();
        chain.new_transaction(cat_mint.clone()).unwrap();
        let mut cats = Vec::new();
        for spend in &cat_mint.coin_spends {
            for coin in spend.additions().unwrap() {
                if let Some(asset) =
                    discover_asset(record(coin), spend.clone(), &HashSet::from([buyer_hash]))
                        .unwrap()
                {
                    cats.push(asset);
                }
            }
        }
        let empty = HashSet::new();
        let seller_inputs = OfferInputs {
            wallet: &seller,
            height: 0,
            coins: &[],
            assets: &assets,
            reserved: &empty,
            change: seller_hash,
        };
        let buyer_inputs = OfferInputs {
            wallet: &buyer,
            height: 0,
            coins: &buyer_coins,
            assets: &[],
            reserved: &empty,
            change: buyer_hash,
        };
        let nft = OfferAmount {
            asset: OfferAsset::Nft1(id),
            amount: 1,
        };
        let price = OfferAmount {
            asset: OfferAsset::Xch,
            amount: 100,
        };
        let sale = seller_inputs
            .make(nft.clone(), price.clone(), 0)
            .await
            .unwrap();
        assert!(
            chain
                .clone()
                .new_transaction(sale.maker_bundle.clone())
                .is_err()
        );
        let complete = buyer_inputs.take(&sale.text, 1).await.unwrap();
        chain.clone().new_transaction(complete.clone()).unwrap();
        assert!(
            complete
                .additions()
                .unwrap()
                .iter()
                .any(|c| c.puzzle_hash == royalty_hash && c.amount == 5)
        );
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join("wallet.sqlite");
        let account_id = hex::encode([91; 32]);
        let genesis = Bytes32::from([92; 32]);
        let mut stored = crate::storage::StoredWallet::default();
        stored.snapshot.assets = assets.clone();
        stored.transactions.push(crate::storage::StoredTransaction {
            bundle: sale.maker_bundle.clone(),
            created_at: 1,
            broadcast: crate::storage::BroadcastStatus::Offered,
            inputs_spent: false,
            offer: Some(sale.text.clone()),
        });
        let mut database =
            crate::storage::WalletDatabase::open(&database_path, &account_id, genesis)
                .await
                .unwrap();
        database.save(&stored).await.unwrap();
        drop(database);
        let mut database =
            crate::storage::WalletDatabase::open(&database_path, &account_id, genesis)
                .await
                .unwrap();
        let restored = database.load().await.unwrap().unwrap();
        assert!(
            restored
                .reserved_coins()
                .contains(&assets[0].record.coin.name())
        );
        assert_eq!(
            restored.transactions[0].offer.as_deref(),
            Some(sale.text.as_str())
        );
        let cancel = seller_inputs
            .cancel(&restored.transactions[0].bundle, 0)
            .await
            .unwrap();
        chain.clone().new_transaction(cancel).unwrap();
        // A known NFT driver allows a buyer to construct a bid without owning the NFT.
        // History can contain older spent coins of the same launcher, in either order.
        let current = assets[0].clone();
        let mut obsolete = current.clone();
        obsolete.record.spent = true;
        obsolete.record.coin.parent_coin_info = [7; 32].into();
        for history in [
            [current.clone(), obsolete.clone()],
            [obsolete.clone(), current.clone()],
        ] {
            let bidder = OfferInputs {
                assets: &history,
                ..buyer_inputs
            };
            let bid = bidder.make(price.clone(), nft.clone(), 1).await.unwrap();
            assert!(seller_inputs.take(&bid.text, 0).await.is_ok());
        }
        // Within one block the last spent revision is identified by parentage.
        let mut earlier = obsolete.clone();
        earlier.record.coin.parent_coin_info = [8; 32].into();
        obsolete.record.coin.parent_coin_info = earlier.record.coin.name();
        for history in [
            [earlier.clone(), obsolete.clone()],
            [obsolete.clone(), earlier.clone()],
        ] {
            assert_eq!(
                latest_known_nft(&history, id).unwrap().record.coin,
                obsolete.record.coin
            );
        }
        let bidder = OfferInputs {
            assets: &assets,
            ..buyer_inputs
        };
        let bid = bidder.make(price, nft, 1).await.unwrap();
        let accepted = seller_inputs.take(&bid.text, 0).await.unwrap();
        chain.clone().new_transaction(accepted.clone()).unwrap();
        assert!(
            accepted
                .additions()
                .unwrap()
                .iter()
                .any(|c| c.puzzle_hash == royalty_hash && c.amount == 5)
        );
        let cat_price = OfferAmount {
            asset: OfferAsset::Cat2(cats[0].asset_id),
            amount: 100,
        };
        let cat_buyer = OfferInputs {
            assets: &cats,
            ..buyer_inputs
        };
        let cat_sale = seller_inputs
            .make(
                OfferAmount {
                    asset: OfferAsset::Nft1(id),
                    amount: 1,
                },
                cat_price.clone(),
                0,
            )
            .await
            .unwrap();
        let cat_complete = cat_buyer.take(&cat_sale.text, 0).await.unwrap();
        chain.clone().new_transaction(cat_complete.clone()).unwrap();
        let royalty_cat_hash =
            crate::assets::cat_puzzle_hash(AssetKind::Cat2, cats[0].asset_id, royalty_hash);
        assert!(
            cat_complete
                .additions()
                .unwrap()
                .iter()
                .any(|c| c.puzzle_hash == royalty_cat_hash && c.amount == 5)
        );
        let mut known = cats.clone();
        known.extend(assets.clone());
        let cat_bidder = OfferInputs {
            assets: &known,
            ..buyer_inputs
        };
        let cat_bid = cat_bidder
            .make(
                cat_price,
                OfferAmount {
                    asset: OfferAsset::Nft1(id),
                    amount: 1,
                },
                0,
            )
            .await
            .unwrap();
        let cat_accepted = seller_inputs.take(&cat_bid.text, 0).await.unwrap();
        chain.clone().new_transaction(cat_accepted.clone()).unwrap();
        // Chia reference wallet parsed/re-encoded these offers and finalized the paired trades.
        let reference: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/reference_nft_offers.json"))
                .unwrap();
        for value in reference["completed"].as_object().unwrap().values() {
            let bundle: SpendBundle = serde_json::from_value(value.clone()).unwrap();
            chain.clone().new_transaction(bundle).unwrap();
        }
        for (name, source) in [
            ("sale", &buyer_inputs),
            ("bid", &seller_inputs),
            ("cat_sale", &cat_buyer),
            ("cat_bid", &seller_inputs),
        ] {
            let bundle = source
                .take(reference["offers"][name].as_str().unwrap(), 0)
                .await
                .unwrap();
            chain.clone().new_transaction(bundle).unwrap();
        }
        assert!(
            cat_accepted
                .additions()
                .unwrap()
                .iter()
                .any(|c| c.puzzle_hash == royalty_cat_hash && c.amount == 5)
        );
        if let Some(path) = std::env::var_os("DGX_NFT_OFFER_FIXTURE") {
            std::fs::write(path, serde_json::to_vec(&serde_json::json!({"sale":sale.text,"bid":bid.text,"cat_sale":cat_sale.text,"cat_bid":cat_bid.text})).unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn xch_cat_offer_round_trip_passes_native_consensus() {
        let maker = wallet(81);
        let taker = wallet(82);
        let maker_hash = maker.get_puzzle_hash(false).await.unwrap();
        let taker_hash = taker.get_puzzle_hash(false).await.unwrap();
        let mut simulator = dg_xch_simulator_lib::coinset::CoinsetSimulator::new();
        let maker_coins = [record(simulator.new_coin(maker_hash, 1000))];
        let mint_coin = record(simulator.new_coin(taker_hash, 1000));
        let mint = build_transaction(
            &taker,
            &[mint_coin],
            &[],
            &HashSet::new(),
            &AssetAction::LaunchCat2 { amount: 100 },
            0,
            taker_hash,
        )
        .await
        .unwrap();
        simulator.new_transaction(mint.clone()).unwrap();
        let mut assets = Vec::new();
        for spend in &mint.coin_spends {
            for addition in spend.compute_additions_with_cost(MAX_COST).unwrap().0 {
                if let Some(asset) = discover_asset(
                    record(addition),
                    spend.clone(),
                    &HashSet::from([taker_hash]),
                )
                .unwrap()
                {
                    assets.push(asset);
                }
            }
        }
        let cat = assets
            .iter()
            .find(|asset| asset.kind == AssetKind::Cat2)
            .unwrap()
            .asset_id;
        let empty = HashSet::new();
        let maker_inputs = OfferInputs {
            wallet: &maker,
            coins: &maker_coins,
            assets: &[],
            reserved: &empty,
            change: maker_hash,
            height: 0,
        };
        let give = OfferAmount {
            asset: OfferAsset::Xch,
            amount: 50,
        };
        let receive = OfferAmount {
            asset: OfferAsset::Cat2(cat),
            amount: 10,
        };
        let prepared = maker_inputs
            .make(give.clone(), receive.clone(), 1)
            .await
            .unwrap();
        let terms = review(&prepared.text).unwrap();
        assert_eq!(terms.offered, vec![give.clone()]);
        assert_eq!(terms.requested, vec![receive.clone()]);
        assert!(
            simulator
                .clone()
                .new_transaction(prepared.maker_bundle.clone())
                .is_err()
        );
        let taker_inputs = OfferInputs {
            wallet: &taker,
            coins: &[],
            assets: &assets,
            reserved: &empty,
            change: taker_hash,
            height: 0,
        };
        let references: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/reference_offers.json")).unwrap();
        for (text, inputs) in [
            (references["forward"].as_str().unwrap(), &taker_inputs),
            (references["reverse"].as_str().unwrap(), &maker_inputs),
        ] {
            let completed = inputs.take(text, 0).await.unwrap();
            simulator.clone().new_transaction(completed).unwrap();
        }
        let completed = taker_inputs.take(&prepared.text, 0).await.unwrap();
        let received = completed
            .additions()
            .unwrap()
            .into_iter()
            .find(|coin| {
                coin.puzzle_hash == crate::assets::cat_puzzle_hash(AssetKind::Cat2, cat, maker_hash)
            })
            .unwrap();
        let memos: HashMap<_, _> = completed
            .coin_spends
            .iter()
            .flat_map(|spend| crate::compute_memos_for_spend(spend).unwrap())
            .collect();
        assert_eq!(memos[&received.name()], vec![maker_hash.bytes().to_vec()]);
        let reverse = taker_inputs.make(receive, give, 0).await.unwrap();
        let reverse_completed = maker_inputs.take(&reverse.text, 1).await.unwrap();
        simulator
            .clone()
            .new_transaction(reverse_completed.clone())
            .unwrap();
        let reverse_cancellation = taker_inputs.cancel(&reverse.maker_bundle, 0).await.unwrap();
        let mut reverse_cancelled = simulator.clone();
        reverse_cancelled
            .new_transaction(reverse_cancellation.clone())
            .unwrap();
        assert!(
            reverse_cancelled
                .new_transaction(reverse_completed.clone())
                .is_err()
        );
        let cancellation = maker_inputs
            .cancel(&prepared.maker_bundle, 1)
            .await
            .unwrap();
        let mut cancelled = simulator.clone();
        cancelled.new_transaction(cancellation.clone()).unwrap();
        assert!(cancelled.new_transaction(completed.clone()).is_err());
        simulator.new_transaction(completed.clone()).unwrap();
        assert!(review("offer1invalid").is_err());
        assert!(review(&"a".repeat(MAX_OFFER_BYTES + 1)).is_err());
        let reserved = HashSet::from([maker_coins[0].coin.name()]);
        let blocked = OfferInputs {
            reserved: &reserved,
            ..maker_inputs
        };
        assert!(
            blocked
                .make(
                    OfferAmount {
                        asset: OfferAsset::Xch,
                        amount: 50
                    },
                    OfferAmount {
                        asset: OfferAsset::Cat2(cat),
                        amount: 10
                    },
                    0
                )
                .await
                .is_err()
        );
    }
}
