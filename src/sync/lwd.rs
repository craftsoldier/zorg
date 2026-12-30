//! lightwalletd transport and gRPC download helpers for the sync
//! engine.
//!
//! Everything in this module is an `async` call that talks to the
//! lightwalletd backend via tonic: opening the gRPC channel (TLS for
//! `https://`, plaintext for local `http://` regtest), pulling down the
//! sapling + orchard subtree roots, and streaming compact blocks for
//! one scan batch. The orchestration loop in `sync`
//! treats this module as its network edge — it calls the helpers
//! here, hands their outputs to librustzcash (`put_*_subtree_roots`,
//! `scan_cached_blocks`), and never talks to tonic itself.
//!
//! Error mapping is kept local: every call site wraps tonic / parsing
//! failures into `SyncError::net` or `SyncError::parse`, so the outer
//! loop only ever deals with the typed `SyncError` taxonomy.

use std::{future::Future, time::Duration};

use tonic::{
    transport::{Channel, ClientTlsConfig, Endpoint},
    Request, Response, Status,
};
use zcash_client_backend::{
    data_api::{chain::CommitmentTreeRoot, wallet::ConfirmationsPolicy, WalletCommitmentTrees},
    proto::service::{
        self, compact_tx_streamer_client::CompactTxStreamerClient, BlockId, BlockRange, ChainSpec,
        GetAddressUtxosArg, GetAddressUtxosReply, GetSubtreeRootsArg, RawTransaction, SendResponse,
        TransparentAddressBlockFilter, TreeState, TxFilter,
    },
};
use zcash_protocol::consensus::BlockHeight;

use crate::{db::with_wallet_db_write_lock, network::WalletNetwork};

use super::block_source::MemoryBlockSource;
use super::{SyncError, WalletDatabase};

/// A connection to a lightwalletd server that passed the network check.
pub type LwdClient = CompactTxStreamerClient<Channel>;

/// Connects to `explicit`, or to the first of `network`'s built-in servers
/// that answers and serves `network`.
pub async fn connect_endpoint(
    network: WalletNetwork,
    explicit: Option<&str>,
) -> Result<LwdClient, SyncError> {
    let defaults;
    let urls = match explicit.as_ref() {
        Some(url) => std::slice::from_ref(url),
        None => {
            defaults = network.default_lightwalletd_urls();
            defaults
        }
    };
    let mut last_error = SyncError::net("no server to connect to");
    for (i, url) in urls.iter().enumerate() {
        match connect(network, url).await {
            Ok(client) => {
                if i > 0 {
                    log::warn!("failing over to {url}");
                }
                return Ok(client);
            }
            Err(e) => {
                last_error = e;
                if i + 1 < urls.len() {
                    log::warn!("{url} unreachable ({last_error}); trying next endpoint");
                }
            }
        }
    }
    Err(last_error)
}

/// The server's current chain tip height.
pub async fn chain_tip(client: &mut LwdClient) -> Result<u64, String> {
    get_latest_block(client)
        .await
        .map(|tip| tip.height)
        .map_err(|e| e.to_string())
}

const LIGHTWALLETD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LIGHTWALLETD_UNARY_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const LIGHTWALLETD_STREAM_START_TIMEOUT: Duration = Duration::from_secs(20);
const LIGHTWALLETD_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

fn timed_request<T>(message: T, timeout: Duration) -> Request<T> {
    let mut request = Request::new(message);
    request.set_timeout(timeout);
    request
}

fn timeout_status(label: &str, timeout: Duration) -> Status {
    Status::deadline_exceeded(format!("{label}: timed out after {}s", timeout.as_secs()))
}

fn status_to_network_error(label: &str, status: Status) -> SyncError {
    SyncError::net(format!("{label}: {status}"))
}

async fn await_tonic_response<T, F>(label: &str, timeout: Duration, future: F) -> Result<T, Status>
where
    F: Future<Output = Result<Response<T>, Status>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(response)) => Ok(response.into_inner()),
        Ok(Err(status)) => Err(status),
        Err(_) => Err(timeout_status(label, timeout)),
    }
}

// Server-streaming calls intentionally use plain `Request::new` at
// their call sites. A `grpc-timeout` header would bound the whole
// stream lifetime; here we only bound stream start and per-message idle
// waits locally.

/// Opens a channel to `lightwalletd_url` and rejects a server that does not
/// serve `network`.
async fn connect(
    network: WalletNetwork,
    lightwalletd_url: &str,
) -> Result<CompactTxStreamerClient<Channel>, SyncError> {
    use zcash_client_backend::proto::service::Empty;
    if !lightwalletd_url.starts_with("https://") && !lightwalletd_url.starts_with("http://") {
        return Err(SyncError::net(format!(
            "{lightwalletd_url} is not a server URL; it must start with https:// or http://"
        )));
    }
    let endpoint = Endpoint::from_shared(lightwalletd_url.to_string())
        .map_err(|e| SyncError::net(format!("invalid URL: {e}")))?
        .connect_timeout(LIGHTWALLETD_CONNECT_TIMEOUT);
    let endpoint = if lightwalletd_url.starts_with("https://") {
        endpoint
            .tls_config(ClientTlsConfig::new().with_webpki_roots())
            .map_err(|e| SyncError::net(format!("TLS error: {e}")))?
    } else {
        endpoint
    };
    let channel = endpoint
        .connect()
        .await
        .map_err(|e| SyncError::net(format!("gRPC connect failed: {e}")))?;
    let mut client = CompactTxStreamerClient::new(channel);
    let info = await_tonic_response(
        "get_lightd_info",
        LIGHTWALLETD_CONNECT_TIMEOUT,
        client.get_lightd_info(timed_request(Empty {}, LIGHTWALLETD_CONNECT_TIMEOUT)),
    )
    .await
    .map_err(|e| status_to_network_error("get_lightd_info", e))?;
    let served = WalletNetwork::from_sapling_activation_height(info.sapling_activation_height);
    if served != Some(network) {
        let served = served.map_or("an unknown network".to_string(), |net| {
            format!("the {} network", net.as_str())
        });
        return Err(SyncError::WrongNetwork(format!(
            "{lightwalletd_url} serves {served}, but this database is on {}",
            network.as_str()
        )));
    }
    Ok(client)
}

/// Return the current chain tip with a bounded response wait.
pub(crate) async fn get_latest_block(
    client: &mut CompactTxStreamerClient<Channel>,
) -> Result<BlockId, SyncError> {
    await_tonic_response(
        "get_latest_block",
        LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        client.get_latest_block(timed_request(
            ChainSpec::default(),
            LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        )),
    )
    .await
    .map_err(|e| status_to_network_error("get_latest_block", e))
}

/// Return the note commitment tree state for a block with a bounded
/// response wait.
pub(super) async fn get_tree_state(
    client: &mut CompactTxStreamerClient<Channel>,
    height: u64,
) -> Result<TreeState, SyncError> {
    await_tonic_response(
        "get_tree_state",
        LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        client.get_tree_state(timed_request(
            BlockId {
                height,
                hash: vec![],
            },
            LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        )),
    )
    .await
    .map_err(|e| status_to_network_error("get_tree_state", e))
}

/// Return a raw transaction response. This keeps the original tonic
/// `Status` so callers that distinguish `NotFound` from transient
/// network failures can make that decision after the timeout wrapper.
pub(crate) async fn get_transaction(
    client: &mut CompactTxStreamerClient<Channel>,
    hash: Vec<u8>,
) -> Result<RawTransaction, Status> {
    await_tonic_response(
        "get_transaction",
        LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        client.get_transaction(timed_request(
            TxFilter {
                block: None,
                index: 0,
                hash,
            },
            LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        )),
    )
    .await
}

/// Submit a raw transaction with a bounded response wait and map tonic
/// errors into the sync error taxonomy.
pub(crate) async fn send_transaction(
    client: &mut CompactTxStreamerClient<Channel>,
    data: &[u8],
) -> Result<SendResponse, SyncError> {
    await_tonic_response(
        "send_transaction",
        LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        client.send_transaction(timed_request(
            RawTransaction {
                data: data.to_vec(),
                height: 0,
            },
            LIGHTWALLETD_UNARY_RPC_TIMEOUT,
        )),
    )
    .await
    .map_err(|e| status_to_network_error("send_transaction", e))
}

/// Open the deprecated transparent-address transaction stream with a
/// bounded wait for response headers. Individual stream messages must
/// still be read with [`next_stream_message`] to bound an idle stream.
pub(crate) async fn get_taddress_txids(
    client: &mut CompactTxStreamerClient<Channel>,
    address: String,
    start_height: u64,
    end_height: u64,
) -> Result<tonic::Streaming<RawTransaction>, SyncError> {
    await_tonic_response(
        "get_taddress_txids",
        LIGHTWALLETD_STREAM_START_TIMEOUT,
        client.get_taddress_txids(Request::new(TransparentAddressBlockFilter {
            address,
            range: Some(BlockRange {
                start: Some(BlockId {
                    height: start_height,
                    hash: vec![],
                }),
                end: Some(BlockId {
                    height: end_height,
                    hash: vec![],
                }),
                pool_types: vec![],
            }),
        })),
    )
    .await
    .map_err(|e| status_to_network_error("get_taddress_txids", e))
}

/// Open a transparent UTXO stream with a bounded wait for response headers.
/// Callers should read individual messages with [`next_stream_message`] so a
/// stalled lightwalletd stream cannot pin the sync loop indefinitely.
pub(super) async fn get_address_utxos_stream(
    client: &mut CompactTxStreamerClient<Channel>,
    addresses: Vec<String>,
    start_height: BlockHeight,
) -> Result<tonic::Streaming<GetAddressUtxosReply>, SyncError> {
    await_tonic_response(
        "get_address_utxos_stream",
        LIGHTWALLETD_STREAM_START_TIMEOUT,
        client.get_address_utxos_stream(Request::new(GetAddressUtxosArg {
            addresses,
            start_height: u32::from(start_height) as u64,
            max_entries: 0,
        })),
    )
    .await
    .map_err(|e| status_to_network_error("get_address_utxos_stream", e))
}

/// Read the next server-streaming message with a bounded idle wait.
/// `Ok(None)` remains the server's normal EOF signal.
pub(crate) async fn next_stream_message<T>(
    stream: &mut tonic::Streaming<T>,
    label: &str,
) -> Result<Option<T>, SyncError> {
    let timeout = LIGHTWALLETD_STREAM_IDLE_TIMEOUT;
    match tokio::time::timeout(timeout, stream.message()).await {
        Ok(Ok(message)) => Ok(message),
        Ok(Err(status)) => Err(status_to_network_error(label, status)),
        Err(_) => Err(SyncError::net(format!(
            "{label}: timed out after {}s waiting for next message",
            timeout.as_secs()
        ))),
    }
}

/// Streams the `protocol` subtree roots from `start`, decoding each 32-byte root with `decode`.
async fn fetch_subtree_roots<N>(
    client: &mut CompactTxStreamerClient<Channel>,
    name: &str,
    protocol: service::ShieldedProtocol,
    start: u64,
    decode: impl Fn([u8; 32]) -> Option<N>,
) -> Result<Vec<CommitmentTreeRoot<N>>, SyncError> {
    let label = format!("{name} subtree roots");
    let mut stream = await_tonic_response(
        &label,
        LIGHTWALLETD_STREAM_START_TIMEOUT,
        client.get_subtree_roots(Request::new(GetSubtreeRootsArg {
            start_index: start as u32,
            shielded_protocol: protocol.into(),
            max_entries: 0,
        })),
    )
    .await
    .map_err(|e| status_to_network_error(&label, e))?;

    let mut roots = Vec::new();
    while let Some(root) = next_stream_message(&mut stream, &format!("{label} stream")).await? {
        // A note commitment tree has at most 2^16 subtrees.
        if roots.len() == 1 << 16 {
            return Err(SyncError::parse(format!("too many {label}")));
        }
        let bytes: [u8; 32] = root.root_hash.as_slice().try_into().map_err(|_| {
            SyncError::parse(format!(
                "{name} subtree root: expected 32 bytes, got {}",
                root.root_hash.len()
            ))
        })?;
        let node = decode(bytes)
            .ok_or_else(|| SyncError::parse(format!("{name} subtree root: bad node bytes")))?;
        roots.push(CommitmentTreeRoot::from_parts(
            BlockHeight::from_u32(root.completing_block_height as u32),
            node,
        ));
    }
    log::info!("sync: downloaded {} {name} subtree roots", roots.len());
    Ok(roots)
}

/// Pulls the latest shielded subtree roots from lightwalletd
/// and writes them into `db` via `put_*_subtree_roots`. The starting
/// index for each protocol comes from `db`'s wallet summary, so a
/// follow-up sync only fetches roots for subtrees the wallet has not
/// seen yet.
///
/// Every byte slice from the wire is length-checked: a subtree root
/// is exactly 32 bytes, and a short or long payload is rejected as a
/// `SyncError::parse` rather than being sliced with a hard-coded
/// range (which would panic before `try_into` could catch the
/// mismatch).
pub(super) async fn download_subtree_roots(
    client: &mut CompactTxStreamerClient<Channel>,
    db: &mut WalletDatabase,
) -> Result<(), SyncError> {
    let (sap_start, orch_start, ironwood_start) = {
        let snapshot = db
            .get_wallet_snapshot(ConfirmationsPolicy::default())
            .map_err(|e| SyncError::db(e.to_string()))?;
        match snapshot {
            Some(s) => (
                s.next_sapling_subtree_index(),
                s.next_orchard_subtree_index(),
                s.next_ironwood_subtree_index(),
            ),
            None => (0, 0, 0),
        }
    };
    log::info!(
        "sync: subtree roots start: sapling={}, orchard={}, ironwood={}",
        sap_start,
        orch_start,
        ironwood_start
    );

    let roots = fetch_subtree_roots(
        client,
        "sapling",
        service::ShieldedProtocol::Sapling,
        sap_start,
        |bytes| Option::from(sapling_crypto::Node::from_bytes(bytes)),
    )
    .await?;
    if !roots.is_empty() {
        with_wallet_db_write_lock("sync_engine.put_sapling_subtree_roots", || {
            db.put_sapling_subtree_roots(sap_start, roots.as_slice())
                .map_err(|e| SyncError::db(format!("put_sapling_subtree_roots: {e}")))
        })?;
    }

    let orchard_node =
        |bytes: [u8; 32]| Option::from(orchard::tree::MerkleHashOrchard::from_bytes(&bytes));
    let roots = fetch_subtree_roots(
        client,
        "orchard",
        service::ShieldedProtocol::Orchard,
        orch_start,
        orchard_node,
    )
    .await?;
    if !roots.is_empty() {
        with_wallet_db_write_lock("sync_engine.put_orchard_subtree_roots", || {
            db.put_orchard_subtree_roots(orch_start, roots.as_slice())
                .map_err(|e| SyncError::db(format!("put_orchard_subtree_roots: {e}")))
        })?;
    }

    let roots = fetch_subtree_roots(
        client,
        "ironwood",
        service::ShieldedProtocol::Ironwood,
        ironwood_start,
        orchard_node,
    )
    .await?;
    if !roots.is_empty() {
        with_wallet_db_write_lock("sync_engine.put_ironwood_subtree_roots", || {
            db.put_ironwood_subtree_roots(ironwood_start, roots.as_slice())
                .map_err(|e| SyncError::db(format!("put_ironwood_subtree_roots: {e}")))
        })?;
    }

    log::info!("sync: subtree roots done");
    Ok(())
}

/// True when a gRPC status says the wallet asked for a block newer than
/// the ones this backend can currently serve. `GetLatestBlock` is answered
/// from the backing node while `GetBlockRange` is served from the
/// compact-block cache, and the two can disagree on fast-moving chains
/// (testnet in particular) or behind a load balancer. That is a
/// clamp-and-retry condition, not a real failure.
fn is_newer_than_latest(status: &Status) -> bool {
    status.code() == tonic::Code::OutOfRange
}

/// How many times `download_blocks` will re-fetch the server tip and clamp
/// its requested range after OUT_OF_RANGE replies before giving up and
/// letting the outer retry wrapper take over.
const BLOCK_RANGE_CLAMP_RETRIES: usize = 4;

/// Single attempt: stream `[start, end]` from lightwalletd into an
/// in-memory [`MemoryBlockSource`]. Returns the raw tonic `Status` on
/// failure so the caller can inspect the gRPC code before it is flattened
/// into a `SyncError` string.
async fn download_blocks_once(
    client: &mut CompactTxStreamerClient<Channel>,
    start: BlockHeight,
    end: BlockHeight,
) -> Result<MemoryBlockSource, Status> {
    let mut stream = await_tonic_response(
        "get_block_range",
        LIGHTWALLETD_STREAM_START_TIMEOUT,
        client.get_block_range(Request::new(BlockRange {
            start: Some(BlockId {
                height: u32::from(start) as u64,
                hash: vec![],
            }),
            end: Some(BlockId {
                height: u32::from(end) as u64,
                hash: vec![],
            }),
            pool_types: vec![
                service::PoolType::Sapling as i32,
                service::PoolType::Orchard as i32,
                service::PoolType::Ironwood as i32,
            ],
        })),
    )
    .await?;

    let expected = (u32::from(end) - u32::from(start) + 1) as usize;
    let mut blocks = Vec::new();
    loop {
        match tokio::time::timeout(LIGHTWALLETD_STREAM_IDLE_TIMEOUT, stream.message()).await {
            Ok(Ok(Some(_))) if blocks.len() == expected => {
                return Err(Status::internal("server sent more blocks than requested"))
            }
            Ok(Ok(Some(block))) => blocks.push(block),
            Ok(Ok(None)) => break,
            Ok(Err(status)) => return Err(status),
            Err(_) => {
                return Err(timeout_status(
                    "get_block_range stream",
                    LIGHTWALLETD_STREAM_IDLE_TIMEOUT,
                ))
            }
        }
    }

    Ok(MemoryBlockSource::new(blocks))
}

/// lightwalletd into an in-memory [`MemoryBlockSource`] that the scan
/// loop can hand straight to `scan_cached_blocks`. No file I/O — the
/// batch lives in RAM for exactly one scan call and is dropped
/// immediately after.
///
/// The wallet derives its scan target from `GetLatestBlock`, but the
/// server streams compact blocks from a cache that may lag that tip. When
/// the range crosses the cache's current head the server replies
/// OUT_OF_RANGE ("newer than the latest block"); rather than failing the
/// whole sync we re-fetch the tip, clamp the range down to what the server
/// can actually serve, and retry with backoff. The tail of the range is
/// picked up by later batches once the cache catches up.
pub(super) async fn download_blocks(
    client: &mut CompactTxStreamerClient<Channel>,
    start: BlockHeight,
    end: BlockHeight,
) -> Result<MemoryBlockSource, SyncError> {
    let mut end = end;
    let mut attempt = 0;
    loop {
        match download_blocks_once(client, start, end).await {
            Ok(source) => return Ok(source),
            Err(status) if is_newer_than_latest(&status) => {
                attempt += 1;
                if attempt > BLOCK_RANGE_CLAMP_RETRIES {
                    return Err(SyncError::net(format!("get_block_range: {status}")));
                }
                log::warn!(
                    "get_block_range: block {} is newer than the server's latest; \
                     re-fetching tip and retrying (attempt {attempt}/{BLOCK_RANGE_CLAMP_RETRIES})",
                    u32::from(end),
                );
                match get_latest_block(client).await {
                    Ok(tip) => {
                        let tip_h = u32::try_from(tip.height).unwrap_or(u32::MAX);
                        let clamped = std::cmp::min(end, BlockHeight::from_u32(tip_h));
                        // Only clamp downward, and never below `start`: a fresh
                        // tip at or above `end` means the cache is merely lagging
                        // behind the node, in which case we wait and retry as-is.
                        if clamped < end && clamped >= start {
                            end = clamped;
                        }
                    }
                    Err(e) => {
                        log::warn!("tip refresh during clamp retry failed: {e}");
                    }
                }
                tokio::time::sleep(Duration::from_millis(250 * (1 << (attempt - 1)))).await;
            }
            Err(status) => return Err(SyncError::net(format!("get_block_range: {status}"))),
        }
    }
}
