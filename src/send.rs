//! Software-wallet send, shield, and resubmit flows.
//!
//! Uses `zcash_client_backend`'s `propose_transfer` + `create_proposed_transactions`
//! pipeline.

use std::convert::Infallible;
use std::num::NonZeroUsize;

use rand::{rand_core::UnwrapErr, rngs::SysRng};
use secrecy::{ExposeSecret, SecretVec};

use zcash_address::ZcashAddress;
use zcash_client_backend::data_api::wallet::input_selection::{
    GreedyInputSelector, LockedInputPolicy, SpendPolicy,
};
use zcash_client_backend::{
    data_api::{
        error::Error as WalletError,
        wallet::{
            self, create_proposed_transactions, ConfirmationsPolicy, LockRequest, SpendingKeys,
        },
        Account as _, CoinbaseFilter, MaxSpendMode, OutputLockStore, TransparentKeyOrigin,
        WalletRead,
    },
    fees::{zip317::MultiOutputChangeStrategy, DustOutputPolicy, SplitPolicy, StandardFeeRule},
    proposal::{MaxTransactionSize, Proposal, ProposalError},
    wallet::{LockOwner, OutputRef, OvkPolicy},
    zip321::{Payment, TransactionRequest},
};
use zcash_client_sqlite::{util::SystemClock, AccountUuid, ReceivedNoteId};
use zcash_keys::{
    address::TransparentReceiver,
    keys::{transparent::TransparentKeyScope, UnifiedSpendingKey},
};
use zcash_primitives::transaction::TxId;
use zcash_protocol::{
    consensus::BlockHeight, memo::MemoBytes, value::Zatoshis, PoolType, ShieldedPool,
};

use crate::account::{parse_account_uuid, Account};
use crate::db::{open_readonly_conn, open_wallet_db, with_wallet_db_write_lock, WalletDatabase};
use crate::network::WalletNetwork;

mod broadcast;
mod proposal_locks;

pub(crate) use proposal_locks::recover_previous_process;

pub type WalletFeeRule = StandardFeeRule;

type TreeError =
    shardtree::error::ShardTreeError<zcash_client_sqlite::wallet::commitment_tree::Error>;

const SEND_PROPOSAL_LOCK_BLOCKS: u32 = 40;

const SAPLING_FUNDS_NEEDED: &str =
    "This is a Sapling address, which can only be paid from Sapling \
     funds, and this account doesn't have enough of them. Ask for a unified address instead.";

const TOO_MANY_NOTES: &str =
    "This account's funds are in too many small notes to send that much at once. \
     Try a smaller amount.";

// ======================== Result Structs ========================

/// A send proposal whose inputs are locked to `owner` until it is executed or released.
pub struct ProposalResult<N = ReceivedNoteId> {
    proposal: Proposal<WalletFeeRule, N>,
    network: WalletNetwork,
    account_id: AccountUuid,
    db_path: String,
    owner: LockOwner,
    pub fee_zatoshi: u64,
}

impl<N> ProposalResult<N> {
    /// The value of the proposal's transparent inputs.
    pub fn transparent_input_zatoshi(&self) -> u64 {
        transparent_input_value(&self.proposal)
    }
}

pub struct ExecuteProposalResult {
    pub txids: Vec<TxId>,
}

/// The file at `path`, opened and rewound, if its BLAKE2b-512 hash is `expected`.
fn open_verified(path: &std::path::Path, expected: &str) -> Option<std::fs::File> {
    use blake2b_simd::Params;
    use std::io::Seek;

    let mut file = std::fs::File::open(path).ok()?;
    let mut state = Params::new().hash_length(64).to_state();
    std::io::copy(&mut file, &mut state).ok()?;
    if state.finalize().to_hex().as_str() != expected {
        return None;
    }
    file.rewind().ok()?;
    Some(file)
}

/// The Sapling parameter file `filename`, opened from ZcashParams if its hash
/// matches, otherwise from zorg.app/Contents/Resources.
fn open_param(
    home: &std::path::Path,
    filename: &str,
    expected_hash: &str,
) -> Result<std::fs::File, String> {
    let user = home
        .join("Library/Application Support/ZcashParams")
        .join(filename);
    if let Some(file) = open_verified(&user, expected_hash) {
        return Ok(file);
    }

    // Otherwise, use the copy bundled in zorg.app/Contents/Resources
    let exe = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|e| format!("Failed to locate the zorg executable: {e}"))?;
    if let Some(contents) = exe.parent().and_then(|macos| macos.parent()) {
        if let Some(file) = open_verified(&contents.join("Resources").join(filename), expected_hash)
        {
            return Ok(file);
        }
    }

    Err(format!(
        "Sapling parameter {} not found in ZcashParams or the zorg app, or hash was invalid.",
        filename
    ))
}

// ======================== Helpers ========================

fn zip317_helper() -> (
    MultiOutputChangeStrategy<WalletFeeRule, WalletDatabase>,
    GreedyInputSelector<WalletDatabase>,
) {
    let change_strategy = MultiOutputChangeStrategy::new(
        StandardFeeRule::Zip317,
        None,
        ShieldedPool::Orchard,
        DustOutputPolicy::default(),
        SplitPolicy::with_min_output_value(
            NonZeroUsize::new(4).unwrap(),
            Zatoshis::const_from_u64(10_000_000),
        ),
    );
    (change_strategy, GreedyInputSelector::new())
}

fn parse_address(address: &str) -> Result<ZcashAddress, String> {
    address.parse().map_err(|e| format!("Bad address: {e}"))
}

fn build_send_request(
    to: &ZcashAddress,
    amount_zatoshi: u64,
    memo_str: Option<&str>,
) -> Result<TransactionRequest, String> {
    let value = Zatoshis::from_u64(amount_zatoshi).map_err(|_| "Bad amount")?;
    let memo_bytes = memo_str
        .map(|m| MemoBytes::from_bytes(m.as_bytes()))
        .transpose()
        .map_err(|e| format!("Bad memo: {e}"))?;
    let payment = Payment::new(to.clone(), Some(value), memo_bytes, None, None, vec![])
        .map_err(|e| format!("Cannot create payment: {e}"))?;
    TransactionRequest::new(vec![payment]).map_err(|e| format!("{e:?}"))
}

fn send_proposal_lock_expiry(min_target: BlockHeight) -> BlockHeight {
    min_target + SEND_PROPOSAL_LOCK_BLOCKS
}

fn send_proposal_is_expired(min_target: BlockHeight, current: BlockHeight) -> bool {
    current > send_proposal_lock_expiry(min_target)
}

pub(super) async fn live_send_expiry_height(
    client: &mut crate::sync::LwdClient,
    min_target: BlockHeight,
) -> Result<BlockHeight, String> {
    let tip = crate::sync::get_latest_block(client)
        .await
        .map_err(|e| format!("Get tip: {e}"))?;
    let tip_h = BlockHeight::from_u32(u32::try_from(tip.height).unwrap_or(0));
    Ok(std::cmp::max(tip_h, min_target) + SEND_PROPOSAL_LOCK_BLOCKS)
}

pub(super) fn proposal_input_refs<N>(proposal: &Proposal<WalletFeeRule, N>) -> Vec<OutputRef> {
    proposal
        .steps()
        .iter()
        .flat_map(|step| {
            step.shielded_inputs()
                .into_iter()
                .flat_map(|inputs| {
                    inputs.notes().iter().map(|note| {
                        OutputRef::new(
                            *note.txid(),
                            PoolType::Shielded(note.note().pool()),
                            u32::from(note.output_index()),
                        )
                    })
                })
                .chain(step.transparent_inputs().iter().map(|utxo| {
                    let op = utxo.outpoint();
                    OutputRef::new(TxId::from_bytes(*op.hash()), PoolType::TRANSPARENT, op.n())
                }))
        })
        .collect()
}

/// Whether a payment to `to` is delivered as a Sapling output, which since NU8
/// only Sapling funds can pay for.
fn pays_sapling(to: &ZcashAddress) -> bool {
    to.can_receive_as(PoolType::SAPLING) && !to.can_receive_as(PoolType::ORCHARD)
}

/// The pools a send to `to` may spend from.
fn spend_pools(to: &ZcashAddress) -> Vec<ShieldedPool> {
    if pays_sapling(to) {
        vec![ShieldedPool::Sapling]
    } else {
        vec![
            ShieldedPool::Sapling,
            ShieldedPool::Orchard,
            ShieldedPool::Ironwood,
        ]
    }
}

/// The fee `proposal` pays, in zatoshis.
fn proposal_fee<N>(proposal: &Proposal<WalletFeeRule, N>) -> u64 {
    proposal
        .steps()
        .iter()
        .map(|s| u64::from(s.balance().fee_required()))
        .sum()
}

/// The value of `proposal`'s transparent inputs, in zatoshis.
fn transparent_input_value<N>(proposal: &Proposal<WalletFeeRule, N>) -> u64 {
    proposal
        .steps()
        .iter()
        .flat_map(|s| s.transparent_inputs())
        .map(|utxo| u64::from(utxo.value()))
        .sum()
}

// ======================== Send ========================

/// A proposal paying `to_address` from `account_id`'s shielded funds, locking
/// its inputs under `lock_inputs` when given.
fn transfer_proposal(
    db: &mut WalletDatabase,
    network: WalletNetwork,
    account_id: AccountUuid,
    to_address: &str,
    amount_zatoshi: u64,
    memo_str: Option<&str>,
    lock_inputs: Option<LockRequest>,
) -> Result<Proposal<WalletFeeRule, ReceivedNoteId>, String> {
    let to = parse_address(to_address)?;
    let request = build_send_request(&to, amount_zatoshi, memo_str)?;
    let (change_strategy, input_selector) = zip317_helper();
    wallet::propose_transfer::<_, _, _, _, TreeError>(
        db,
        &network,
        account_id,
        &input_selector,
        &change_strategy,
        request,
        ConfirmationsPolicy::default(),
        &SpendPolicy::shielded_pools(spend_pools(&to)),
        MaxTransactionSize::default(),
        lock_inputs,
        None,
    )
    .map_err(|e| match e {
        WalletError::InsufficientFunds { .. } if pays_sapling(&to) => SAPLING_FUNDS_NEEDED.into(),
        WalletError::InsufficientFunds { .. } => "Not enough spendable funds for this amount \
             and its fee. Pending funds can be sent once they confirm."
            .to_string(),
        WalletError::Proposal(
            ProposalError::TransactionTooLarge { .. }
            | ProposalError::ShieldedActionLimitExceeded(_),
        ) => TOO_MANY_NOTES.into(),
        e => format!("Propose: {e}"),
    })
}

pub fn propose_send(
    account: &Account,
    to_address: &str,
    amount_zatoshi: u64,
    memo_str: Option<&str>,
) -> Result<ProposalResult, String> {
    let db_path = account.db_path.as_str();
    let network = account.network;
    with_wallet_db_write_lock("send.propose_send", || {
        let mut db = open_wallet_db(db_path, network)?;
        let account_id = parse_account_uuid(&account.uuid)?;
        let owner = LockOwner::random(&mut UnwrapErr(SysRng));
        let proposal = transfer_proposal(
            &mut db,
            network,
            account_id,
            to_address,
            amount_zatoshi,
            memo_str,
            Some(LockRequest::new(owner, SEND_PROPOSAL_LOCK_BLOCKS)),
        )?;
        let input_refs = proposal_input_refs(&proposal);
        if let Err(e) = proposal_locks::persist(db_path, owner, &input_refs) {
            let _ = wallet::unlock_proposal_inputs(&mut db, &proposal, owner);
            return Err(e);
        }

        Ok(ProposalResult {
            fee_zatoshi: proposal_fee(&proposal),
            proposal,
            network,
            account_id,
            db_path: db_path.to_string(),
            owner,
        })
    })
}

pub fn estimate_fee(
    account: &Account,
    to_address: &str,
    amount_zatoshi: u64,
    memo_str: Option<&str>,
) -> Result<u64, String> {
    let mut db = open_wallet_db(&account.db_path, account.network)?;
    let account_id = parse_account_uuid(&account.uuid)?;
    let proposal = transfer_proposal(
        &mut db,
        account.network,
        account_id,
        to_address,
        amount_zatoshi,
        memo_str,
        None,
    )?;
    Ok(proposal_fee(&proposal))
}

/// The most `account` can send to `to_address` in one transaction: its
/// spendable shielded funds minus the fee. Locks nothing.
pub fn max_amount(account: &Account, to_address: &str) -> Result<u64, String> {
    let network = account.network;
    let mut db = open_wallet_db(&account.db_path, network)?;
    let account_id = parse_account_uuid(&account.uuid)?;
    let to = parse_address(to_address)?;
    let proposal = wallet::propose_send_max_transfer::<_, _, _, TreeError>(
        &mut db,
        &network,
        account_id,
        &spend_pools(&to),
        &StandardFeeRule::Zip317,
        to.clone(),
        None,
        MaxSpendMode::MaxSpendable,
        ConfirmationsPolicy::default(),
        &LockedInputPolicy::Exclude,
        MaxTransactionSize::default(),
        None,
    )
    .map_err(|e| match e {
        WalletError::InsufficientFunds { .. } if pays_sapling(&to) => SAPLING_FUNDS_NEEDED.into(),
        WalletError::InsufficientFunds { .. } => {
            "Not enough spendable funds to cover the fee. Pending funds can be sent once they \
             confirm."
                .to_string()
        }
        WalletError::Proposal(
            ProposalError::TransactionTooLarge { .. }
            | ProposalError::ShieldedActionLimitExceeded(_),
        ) => TOO_MANY_NOTES.into(),
        e => format!("Max amount: {e}"),
    })?;
    Ok(proposal
        .steps()
        .iter()
        .flat_map(|s| s.transaction_request().payments().values())
        .filter_map(|p| p.amount())
        .map(u64::from)
        .sum())
}

// ======================== Execute ========================

/// Forgets `stored`'s lock record, first unlocking its inputs when `release_inputs`.
fn finish_proposal<N>(stored: &ProposalResult<N>, release_inputs: bool) -> Result<(), String> {
    if !release_inputs {
        return proposal_locks::remove(&stored.db_path, stored.owner);
    }
    with_wallet_db_write_lock("sync.unlock_proposal", || {
        let mut db = open_wallet_db(&stored.db_path, stored.network)?;
        wallet::unlock_proposal_inputs(&mut db, &stored.proposal, stored.owner)
            .map_err(|e| format!("Unlock abandoned send proposal inputs: {e}"))?;
        proposal_locks::remove(&stored.db_path, stored.owner)
    })
}

pub async fn execute_proposal_with_seed_loader<F, N: std::fmt::Display>(
    client: &mut crate::sync::LwdClient,
    stored: ProposalResult<N>,
    load_seed: F,
    on_broadcast: &dyn Fn(),
) -> Result<ExecuteProposalResult, String>
where
    F: FnOnce(WalletNetwork, AccountUuid) -> Result<SecretVec<u8>, String>,
{
    let seed = load_seed(stored.network, stored.account_id).inspect_err(|_| {
        let _ = finish_proposal(&stored, true);
    })?;
    execute_stored(client, stored, seed, on_broadcast).await
}

async fn execute_stored<N: std::fmt::Display>(
    client: &mut crate::sync::LwdClient,
    stored: ProposalResult<N>,
    seed: SecretVec<u8>,
    on_broadcast: &dyn Fn(),
) -> Result<ExecuteProposalResult, String> {
    let network = stored.network;
    let db_path = stored.db_path.as_str();
    let min_target = BlockHeight::from(stored.proposal.min_target_height());
    let live_expiry = live_send_expiry_height(client, min_target)
        .await
        .inspect_err(|_| {
            let _ = finish_proposal(&stored, true);
        })?;

    let create_result = with_wallet_db_write_lock("send.execute", || {
        let mut db = open_wallet_db(db_path, network)?;
        let (target_h, _) = db
            .get_target_and_anchor_heights(ConfirmationsPolicy::default().trusted())
            .map_err(|e| format!("Read heights: {e}"))?
            .ok_or("Wallet must sync")?;
        if send_proposal_is_expired(min_target, BlockHeight::from(target_h)) {
            return Err("Proposal expired".into());
        }
        db.lock_outputs(
            &proposal_input_refs(&stored.proposal),
            stored.owner,
            live_expiry,
        )
        .map_err(|e| format!("Relock: {e:?}"))?;

        let account = db
            .get_account(stored.account_id)
            .map_err(|e| format!("{e}"))?
            .ok_or("Account not found")?;
        let zip32_index = account
            .source()
            .key_derivation()
            .ok_or("No key derivation")?
            .account_index();
        let usk = UnifiedSpendingKey::from_seed(&network, seed.expose_secret(), zip32_index)
            .map_err(|e| format!("USK: {e:?}"))?;
        drop(seed);

        let home = std::env::home_dir().ok_or("Could not find your home directory")?;
        let spend_file = open_param(
            &home,
            "sapling-spend.params",
            "8270785a1a0d0bc77196f000ee6d221c9c9894f55307bd9357c3f0105d31ca63991ab91324160d8f53e2bbd3c2633a6eb8bdf5205d822e7f3f73edac51b2b70c",
        )?;
        let output_file = open_param(
            &home,
            "sapling-output.params",
            "657e3d38dbb5cb5e7dd2970e8b03d69b4787dd907285b5a7f0790dcc8072f60bf593b32cc2d1c030e00ff5ae64bf84c5c3beb84ddc841d48264b4a171744d028",
        )?;

        let spend_prover = sapling_crypto::circuit::SpendParameters::read(
            std::io::BufReader::new(spend_file),
            false,
        )
        .map_err(|e| format!("Failed to read sapling-spend.params: {}", e))?;
        let output_prover = sapling_crypto::circuit::OutputParameters::read(
            std::io::BufReader::new(output_file),
            false,
        )
        .map_err(|e| format!("Failed to read sapling-output.params: {}", e))?;

        let txids = create_proposed_transactions::<
            _,
            _,
            std::convert::Infallible,
            _,
            std::convert::Infallible,
            _,
        >(
            &mut db,
            &network,
            &SystemClock,
            &mut UnwrapErr(SysRng),
            &spend_prover,
            &output_prover,
            &SpendingKeys::from_unified_spending_key(usk),
            OvkPolicy::Sender,
            &stored.proposal,
            Some(live_expiry),
        )
        .map_err(|e| format!("Create TX: {e}"))?;
        Ok::<_, String>(txids)
    });

    let txids = match create_result {
        Ok(txids) => {
            let _ = finish_proposal(&stored, false);
            txids
        }
        Err(e) => {
            let _ = finish_proposal(&stored, true);
            return Err(e);
        }
    };

    // Broadcast
    on_broadcast();
    let txids: Vec<TxId> = txids.iter().cloned().collect();
    let read_conn = open_readonly_conn(db_path)?;
    let mut broadcast_ok = Vec::new();
    for txid in &txids {
        let raw_tx: Vec<u8> = read_conn
            .query_row(
                "SELECT raw FROM v_transactions WHERE txid = ?1 AND raw IS NOT NULL LIMIT 1",
                rusqlite::params![txid.as_ref()],
                |r| r.get(0),
            )
            .map_err(|e| format!("Get raw tx: {e}"))?;
        let resp = crate::sync::send_transaction(client, &raw_tx)
            .await
            .map_err(|e| format!("Broadcast: {e}"))?;
        if let Some(err) = broadcast::send_response_rejection_error(&resp) {
            return Err(err);
        }
        broadcast_ok.push(*txid);
        log::info!("send: broadcast {txid}");
    }
    Ok(ExecuteProposalResult {
        txids: broadcast_ok,
    })
}

// ======================== Shield ========================

/// The least transparent value worth shielding, 0.001 ZEC, in zatoshis.
pub const SHIELDING_THRESHOLD: u64 = 100_000;

/// A proposal moving `account_id`'s transparent funds into its shielded balance,
/// locking its inputs under `lock_inputs` when given. All external and change
/// addresses are shielded together; ephemeral addresses are shielded one per
/// transaction, so they are never linked.
fn shielding_proposal(
    db: &mut WalletDatabase,
    network: WalletNetwork,
    account_id: AccountUuid,
    lock_inputs: Option<LockRequest>,
) -> Result<Proposal<WalletFeeRule, Infallible>, String> {
    let tip = db
        .chain_height()
        .map_err(|e| format!("Read chain height: {e}"))?
        .ok_or("Sync this account before shielding")?;
    let balances = db
        .get_transparent_balances(account_id, (tip + 1).into(), ConfirmationsPolicy::MIN)
        .map_err(|e| format!("Read transparent balances: {e}"))?;
    let (ephemeral, regular): (Vec<_>, Vec<_>) = balances
        .into_iter()
        .map(|(address, (origin, balance))| (address, origin, balance.spendable_value()))
        .filter(|(_, _, value)| *value > Zatoshis::ZERO)
        .partition(|(_, origin, _)| {
            matches!(
                origin,
                TransparentKeyOrigin::Derived {
                    scope: TransparentKeyScope::EPHEMERAL
                }
            )
        });
    let from_addrs: Vec<TransparentReceiver> = if regular.is_empty() {
        ephemeral
            .into_iter()
            .max_by_key(|(_, _, value)| u64::from(*value))
            .map(|(address, _, _)| address)
            .into_iter()
            .collect()
    } else {
        regular.into_iter().map(|(address, _, _)| address).collect()
    };
    if from_addrs.is_empty() {
        return Err("No transparent funds to shield".into());
    }
    let (change_strategy, input_selector) = zip317_helper();
    wallet::propose_shielding::<_, _, _, _, TreeError>(
        db,
        &network,
        &input_selector,
        &change_strategy,
        Zatoshis::const_from_u64(SHIELDING_THRESHOLD),
        &from_addrs,
        account_id,
        ConfirmationsPolicy::MIN,
        CoinbaseFilter::AllTransparentOutputs,
        MaxTransactionSize::default(),
        lock_inputs,
    )
    .map_err(|e| format!("Propose shielding: {e}"))
}

/// The amount and fee of shielding the account's transparent funds now,
/// without locking anything.
pub fn estimate_shield(account: &Account) -> Result<(u64, u64), String> {
    let db_path = account.db_path.as_str();
    let network = account.network;
    let mut db = open_wallet_db(db_path, network)?;
    let account_id = parse_account_uuid(&account.uuid)?;
    let proposal = shielding_proposal(&mut db, network, account_id, None)?;
    let fee = proposal_fee(&proposal);
    Ok((transparent_input_value(&proposal).saturating_sub(fee), fee))
}

/// Proposes moving the account's transparent funds into its shielded balance.
pub fn propose_shield(account: &Account) -> Result<ProposalResult<Infallible>, String> {
    let db_path = account.db_path.as_str();
    let network = account.network;
    with_wallet_db_write_lock("send.propose_shield", || {
        let mut db = open_wallet_db(db_path, network)?;
        let account_id = parse_account_uuid(&account.uuid)?;
        let owner = LockOwner::random(&mut UnwrapErr(SysRng));
        let proposal = shielding_proposal(
            &mut db,
            network,
            account_id,
            Some(LockRequest::new(owner, SEND_PROPOSAL_LOCK_BLOCKS)),
        )?;
        let input_refs = proposal_input_refs(&proposal);
        if let Err(e) = proposal_locks::persist(db_path, owner, &input_refs) {
            let _ = wallet::unlock_proposal_inputs(&mut db, &proposal, owner);
            return Err(e);
        }
        Ok(ProposalResult {
            fee_zatoshi: proposal_fee(&proposal),
            proposal,
            network,
            account_id,
            db_path: db_path.to_string(),
            owner,
        })
    })
}

// ======================== Resubmit ========================

pub(crate) async fn resubmit_pending_transactions(
    db_path: &str,
    client: &mut zcash_client_backend::proto::service::compact_tx_streamer_client::CompactTxStreamerClient<tonic::transport::Channel>,
    current_height: u32,
) -> Result<(), String> {
    let txs = crate::history::get_resubmittable_txs(db_path, current_height)?;
    for tx in txs {
        let resp = crate::sync::send_transaction(client, &tx.raw_tx).await;
        match resp {
            Ok(resp) => {
                if let Some(err) = broadcast::send_response_rejection_error(&resp) {
                    log::warn!("resubmit: {} rejected: {err}", tx.txid);
                }
            }
            Err(e) => {
                log::warn!("resubmit: {} failed: {e}", tx.txid);
            }
        }
    }
    Ok(())
}
