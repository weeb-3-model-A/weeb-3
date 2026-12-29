use crate::{
    ChunkRetrieveSender, ConnectionId, Date, Duration, OutboundProtocolSession, OverlayPeerMap,
    PeerAccounting, PeerAccountingMap, PeerId, PhysicalConnectionMap,
    RETRIEVE_CHECK_CONFIRMATION_PEERS, RefreshmentInstruction, RetrieveCancelToken, StreamControl,
    TransferPause, apply_credit, bee_replica_address, cancel_reserve, encryption_segment_key,
    erasure_coding::{
        self, BEE_MAX_UPLOAD_TREE_LEVELS, CHUNK_SIZE, CHUNK_WITH_SPAN_SIZE, HASH_SIZE,
        RedundancyLevel, ReferenceLayout, encoded_reference_payload_len, reconstruct_data_indices,
        reference_layout, split_references,
    },
    feed::{FeedProbe, seek_sequence_feed_frontier},
    get_feed_address, mpsc, oneshot, price, reserve,
    retrieval_conventions::SingleflightRegistry,
    retrieval_conventions::{
        RetrieveAdmission, RetrieveHedgeDemand, SharedRetrieveHedgeDemand,
        retrieve_admission_current, retrieve_attempt_start_allowed, rolling_full_group_eligible,
        rolling_full_group_static_candidate,
    },
    retrieve_cancel_token_current, retrieve_handler, transfer_pause_enabled, valid_cac, valid_soc,
    wait_transfer_unpaused, weeb_3::etiquette_6,
};

use async_std::sync::Arc;
use bytes::Bytes;
use hashlink::LinkedHashMap;
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque, hash_map::RandomState},
    ops::Range,
    slice::ChunksExact,
};

const RETRIEVE_HEDGE_AFTER_MS: u64 = 1_000;
const RETRIEVE_RS_HEDGE_AFTER_MS: u64 = RETRIEVE_HEDGE_AFTER_MS * 2;
const RETRIEVE_RECOVERY_EXTRA_SHARDS: usize = 2;
const RETRIEVE_RECOVERY_PROGRESSIVE_BATCH: usize = 2;
const RETRIEVE_ATTEMPT_TIMEOUT_MS: u64 = 3_000;
const RETRIEVE_CHUNK_MAX_ATTEMPT_ERRORS: usize = 20;
const RETRIEVE_DATA_GROUP_CONCURRENCY: usize = 8;
const RETRIEVE_DECODED_CHUNK_CACHE_ENTRIES: usize = 2048;

enum RetrieveAttemptResult {
    Found(Bytes, bool),
    Empty,
    Failed(PeerId, ConnectionId),
}

impl RetrieveAttemptResult {
    fn complete(self, skiplist: &mut HashMap<PeerId, Option<ConnectionId>>) -> Option<(Bytes, bool)> {
        match self {
            Self::Found(chunk, soc) => Some((chunk, soc)),
            Self::Empty => None,
            Self::Failed(peer, connection) => {
                skiplist.insert(peer, Some(connection));
                None
            }
        }
    }
}

struct ReservedRetrievePeer {
    peer: PeerId,
    price: u64,
    accounting: Arc<RefCell<PeerAccounting>>,
    session: OutboundProtocolSession,
}

use libp2p::futures::{
    StreamExt,
    future::{Either, select},
    pin_mut,
    stream::FuturesUnordered,
};

fn select_retrieve_peer(
    caddr: &[u8],
    peers: &OverlayPeerMap,
    accounting: &PeerAccountingMap,
    physical_connections: &PhysicalConnectionMap,
    skiplist: &mut HashMap<PeerId, Option<ConnectionId>>,
) -> (Option<ReservedRetrievePeer>, bool) {
    let accounting = accounting.borrow();
    let peers = peers.borrow();
    let mut overdraft = false;
    for (&peer, proximity) in crate::closest_overlay_peers(&peers, caddr) {
        // None keeps in-flight and definitive responses excluded across reconnections.
        let previous = skiplist.get(&peer);
        if matches!(previous, Some(None)) {
            continue;
        }
        let Some(accounting_peer) = accounting.get(&peer) else {
            skiplist.entry(peer).or_insert(None);
            continue;
        };
        if let Some(Some(connection)) = previous
            && accounting_peer.borrow().connection_id
                .is_none_or(|id| id == *connection)
        {
            continue;
        }
        let req_price = price(proximity);
        let Some(connection_id) = reserve(accounting_peer, req_price) else {
            overdraft = true;
            continue;
        };
        skiplist.insert(peer, None);
        if let Some(session) =
            OutboundProtocolSession::capture(peer, connection_id, physical_connections.clone())
        {
            let selected = ReservedRetrievePeer {
                peer,
                price: req_price,
                accounting: accounting_peer.clone(),
                session,
            };
            return (Some(selected), false);
        }
        skiplist.insert(peer, Some(connection_id));
        cancel_reserve(accounting_peer, req_price);
    }
    (None, overdraft)
}

async fn retrieve_attempt(
    selected: ReservedRetrievePeer,
    caddr: Vec<u8>,
    control: StreamControl,
    refresh_chan: mpsc::Sender<RefreshmentInstruction>,
    admission: Option<RetrieveAdmission>,
    hedge_demand: Option<SharedRetrieveHedgeDemand>,
) -> RetrieveAttemptResult {
    let ReservedRetrievePeer {
        peer,
        price: req_price,
        accounting: accounting_peer,
        session,
    } = selected;
    let connection_id = session.connection_id();
    let request = etiquette_6::Request { addr: caddr };
    let retrieve_result = async_std::future::timeout(
        Duration::from_millis(RETRIEVE_ATTEMPT_TIMEOUT_MS),
        retrieve_handler(peer, &request, control, session),
    )
    .await;

    let retrieve_result = match retrieve_result {
        Ok(retrieve_result) => retrieve_result,
        Err(_) => {
            crate::accounting::retire_timed_out_session(&accounting_peer, connection_id, &refresh_chan);
            if let Some(admission) = admission.as_ref() {
                admission.record_physical_attempt_timeout();
            }
            if let Some(demand) = hedge_demand {
                demand.promote(RetrieveHedgeDemand::Ordinary);
            }
            None
        }
    };
    let confirmed_empty = retrieve_result.as_ref().is_some_and(Bytes::is_empty);
    if confirmed_empty && let Some(admission) = admission.as_ref() {
        admission.record_confirmed_empty_physical_attempt();
    }
    // Consumer cancellation never drops this owned attempt. Its original deadline ends
    // the exchange; every outcome settles the reserve before logical completion.
    if let Some(chunk) = retrieve_result {
        let (chunk_valid, soc) = verify_chunk(&request.addr, &chunk);
        if chunk_valid {
            apply_credit(&accounting_peer, req_price, &refresh_chan);
            return RetrieveAttemptResult::Found(chunk, soc);
        }
    }

    cancel_reserve(&accounting_peer, req_price);
    if confirmed_empty {
        RetrieveAttemptResult::Empty
    } else {
        RetrieveAttemptResult::Failed(peer, connection_id)
    }
}

fn chunk_address_parts(chunk_address: &[u8]) -> (&[u8], &[u8], bool) {
    if chunk_address.len() == 64 {
        return (&chunk_address[..32], &chunk_address[32..], true);
    }

    (chunk_address, &[], false)
}

fn decode_retrieved_chunk(
    chunk: Bytes,
    soc: bool,
    encryption_key: &[u8],
    encrypted: bool,
) -> Bytes {
    if encrypted {
        let ciphertext = if soc {
            chunk.get(97..).unwrap_or_default()
        } else {
            &chunk
        };
        return decrypt(ciphertext, encryption_key).into();
    }

    if soc && chunk.len() >= 97 + 8 {
        return chunk.slice(97..);
    }
    chunk
}

#[derive(Clone, Debug)]
pub(crate) struct DecodedJoinChunk {
    pub level: RedundancyLevel,
    pub span: u64,
    pub payload: Bytes,
}

#[derive(Default)]
struct CachedJoinChunk {
    raw: Option<Bytes>,
    decoded: Option<DecodedJoinChunk>,
}

#[derive(Default)]
struct DecodedChunkCache {
    chunks: LinkedHashMap<Box<[u8]>, CachedJoinChunk, RandomState>,
}

impl DecodedChunkCache {
    fn get_decoded(
        &mut self,
        reference: &[u8],
        include_raw: bool,
    ) -> Option<(DecodedJoinChunk, Option<Bytes>)> {
        let entry = self.chunks.to_back(reference)?;
        if entry.decoded.is_none() {
            entry.decoded = entry
                .raw
                .as_ref()
                .and_then(|raw| decode_shared_raw_join_chunk(raw.clone(), reference));
        }
        let decoded = entry.decoded.clone();
        let raw = include_raw.then(|| entry.raw.clone()).flatten();
        Some((decoded?, raw))
    }

    fn get_raw(&mut self, reference: &[u8]) -> Option<Bytes> {
        self.chunks.to_back(reference)?.raw.clone()
    }

    fn insert(
        &mut self,
        reference: Vec<u8>,
        raw: Option<Bytes>,
        decoded: Option<DecodedJoinChunk>,
    ) {
        let cached = self
            .chunks
            .entry(reference.into_boxed_slice())
            .or_insert_with(CachedJoinChunk::default);
        cached.raw = cached.raw.take().or(raw);
        cached.decoded = decoded.or(cached.decoded.take());
        while self.chunks.len() > RETRIEVE_DECODED_CHUNK_CACHE_ENTRIES {
            self.chunks.pop_front();
        }
    }
}

thread_local! {
    static RETRIEVE_DECODED_CHUNK_CACHE: RefCell<DecodedChunkCache> =
        RefCell::new(DecodedChunkCache::default());
}

pub(crate) fn cached_decoded_chunk(reference: &[u8]) -> Option<DecodedJoinChunk> {
    RETRIEVE_DECODED_CHUNK_CACHE
        .with(|cache| cache.borrow_mut().get_decoded(reference, false))
        .map(|(decoded, _)| decoded)
}

fn cached_raw_chunk(reference: &[u8]) -> Option<Bytes> {
    RETRIEVE_DECODED_CHUNK_CACHE.with(|cache| cache.borrow_mut().get_raw(reference))
}

fn remember_decoded_chunk(reference: Vec<u8>, chunk: &DecodedJoinChunk) {
    RETRIEVE_DECODED_CHUNK_CACHE.with(|cache| {
        cache.borrow_mut().insert(reference, None, Some(chunk.clone()));
    });
}

fn remember_raw_chunk(reference: Vec<u8>, raw: Bytes) {
    RETRIEVE_DECODED_CHUNK_CACHE.with(|cache| {
        cache.borrow_mut().insert(reference, Some(raw), None);
    });
}

fn transfer_is_paused(transfer_paused: &Option<Arc<TransferPause>>) -> bool {
    transfer_paused.as_ref().is_some_and(transfer_pause_enabled)
}

fn chunk_retrieve_admission_current(
    cancel: &Option<RetrieveCancelToken>,
    admission: &Option<RetrieveAdmission>,
) -> bool {
    let stream_generation_current = retrieve_cancel_token_current(cancel);
    retrieve_admission_current(stream_generation_current, admission)
}

async fn wait_retrieve_closed(
    cancel: &Option<RetrieveCancelToken>,
    admission: &Option<RetrieveAdmission>,
) {
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let closed = async {
        match admission {
            Some(admission) => admission.wait_closed().await,
            None => std::future::pending().await,
        }
    };
    pin_mut!(cancelled, closed);
    let _ = select(cancelled, closed).await;
}

async fn recv_raw_result_cancellable(
    receiver: &mpsc::Receiver<RawFetchResult>,
    cancel: &Option<RetrieveCancelToken>,
) -> Option<RawFetchResult> {
    let Some(cancel) = cancel else {
        return receiver.recv().await.ok();
    };
    if !cancel.is_current() {
        return None;
    }

    let result = receiver.recv();
    let cancelled = cancel.cancelled();
    pin_mut!(result, cancelled);
    match select(result, cancelled).await {
        Either::Left((result, _)) if cancel.is_current() => result.ok(),
        Either::Left(_) | Either::Right(_) => None,
    }
}

struct RawFetchResult {
    index: usize,
    chunk: Bytes,
    canonical_cac: bool,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct RawFetchKey {
    runtime_scope: usize,
    request_address: Bytes,
    expected_cac: Option<Bytes>,
    cancel_scope: Option<(Arc<str>, u64)>,
}

impl RawFetchKey {
    fn new(
        runtime_scope: usize,
        request_address: &[u8],
        expected_cac: &[u8],
        cancel: &Option<RetrieveCancelToken>,
    ) -> Self {
        let request_address = Bytes::copy_from_slice(request_address);
        let expected_cac = (request_address.as_ref() != expected_cac)
            .then(|| Bytes::copy_from_slice(expected_cac));
        Self {
            runtime_scope,
            request_address,
            expected_cac,
            cancel_scope: cancel
                .as_ref()
                .map(|cancel| (cancel.stream_key.clone(), cancel.generation)),
        }
    }
}

struct RawFetchWaiter {
    index: usize,
    result_chan: mpsc::Sender<RawFetchResult>,
}

struct RawFetchShared {
    admission: RetrieveAdmission,
    hedge_demand: Option<SharedRetrieveHedgeDemand>,
    // The flight owns references; boxing keeps each registry entry compact.
    cache_references: Box<Vec<Vec<u8>>>,
}

impl RawFetchShared {
    fn new(hedge_demand: RetrieveHedgeDemand) -> Self {
        Self {
            admission: RetrieveAdmission::new_with_attempt_limit(usize::MAX),
            hedge_demand: (hedge_demand == RetrieveHedgeDemand::DistinctShardManaged)
                .then(|| SharedRetrieveHedgeDemand::new(hedge_demand)),
            cache_references: Box::default(),
        }
    }

    fn remember_cache_reference(&mut self, reference: Option<&[u8]>) {
        if let Some(reference) = reference {
            let references = &mut self.cache_references;
            if !references.iter().any(|known| known.as_slice() == reference) {
                references.push(reference.to_vec());
            }
        }
    }
}

type RawFetchFlights = SingleflightRegistry<RawFetchKey, RawFetchWaiter, RawFetchShared>;

thread_local! {
    static RAW_FETCH_FLIGHTS: RefCell<RawFetchFlights> =
        RefCell::new(RawFetchFlights::default());
}

fn remove_raw_fetch_waiter(key: &RawFetchKey, flight_id: u64, waiter_id: u64) {
    let admission = RAW_FETCH_FLIGHTS.with_borrow_mut(|flights| {
        flights.remove_waiter(key, flight_id, waiter_id).map(|shared| shared.admission.clone())
    });
    if let Some(admission) = admission {
        // Keep the flight registered while dispatched accounting work drains.
        admission.close();
        if admission.claimed_physical_attempts() == Some(0) {
            RAW_FETCH_FLIGHTS.with_borrow_mut(|flights| flights.take(key, flight_id));
        }
    }
}

struct RawFetchQueue<'a> {
    chunks: &'a ChunkRetrieveSender,
    results: &'a mpsc::Sender<RawFetchResult>,
    cancel: &'a Option<RetrieveCancelToken>,
    waiters: Vec<(RawFetchKey, u64, u64)>,
}

impl<'a> RawFetchQueue<'a> {
    fn new(
        chunks: &'a ChunkRetrieveSender,
        results: &'a mpsc::Sender<RawFetchResult>,
        cancel: &'a Option<RetrieveCancelToken>,
    ) -> Self {
        Self {
            chunks,
            results,
            cancel,
            waiters: Vec::new(),
        }
    }

    fn close(&mut self) {
        for (key, flight_id, waiter_id) in self.waiters.drain(..) {
            remove_raw_fetch_waiter(&key, flight_id, waiter_id);
        }
    }

    fn queue_data_shard(
        &mut self,
        index: usize,
        reference: &[u8],
        hedge_demand: RetrieveHedgeDemand,
    ) {
        self.queue_drained_raw_chunk(
            index,
            &reference[..HASH_SIZE],
            &reference[..HASH_SIZE],
            Some(reference),
            hedge_demand,
        )
    }

    fn queue_root_batch(
        &mut self,
        requests: &[[u8; HASH_SIZE]],
        expected_cac: &[u8],
        cache_reference: &[u8],
        next: &mut usize,
        batch: usize,
    ) {
        let end = next.saturating_add(batch).min(requests.len());
        while *next < end {
            self.queue_drained_raw_chunk(
                *next,
                &requests[*next],
                expected_cac,
                Some(cache_reference),
                RetrieveHedgeDemand::Ordinary,
            );
            *next += 1;
        }
    }

    fn queue_drained_raw_chunk(
        &mut self,
        index: usize,
        request_address: &[u8],
        expected_cac: &[u8],
        cache_reference: Option<&[u8]>,
        hedge_demand: RetrieveHedgeDemand,
    ) {
        if let Some(reference) = cache_reference
            && let Some(chunk) = cached_raw_chunk(reference)
        {
            let _ = self.results.try_send(RawFetchResult {
                index,
                chunk,
                canonical_cac: true,
            });
            return;
        }

        let key = RawFetchKey::new(
            self.chunks.runtime_scope(),
            request_address,
            expected_cac,
            self.cancel,
        );
        let registration = RAW_FETCH_FLIGHTS.with_borrow_mut(|flights| {
            flights.register(
                key,
                RawFetchWaiter {
                    index,
                    result_chan: self.results.clone(),
                },
                || RawFetchShared::new(hedge_demand),
                |shared| {
                    shared.remember_cache_reference(cache_reference);
                    if let Some(shared_demand) = &shared.hedge_demand { shared_demand.promote(hedge_demand); }
                    (shared.admission.clone(), shared.hedge_demand.clone())
                },
            )
        });

        let flight_id = registration.flight_id;
        self.waiters
            .push((registration.key.clone(), flight_id, registration.waiter_id));

        if !registration.leader {
            return;
        }

        let completion_key = registration.key;
        let (admission, hedge_demand) = registration.shared;
        let _ = self.chunks.try_send(crate::ChunkRetrieveRequest {
            address: completion_key.request_address.to_vec(),
            chan: crate::ChunkRetrieveReply::Raw(RawFetchCompletion {
                key: completion_key,
                flight_id,
            }),
            cancel: self.cancel.clone(),
            admission: Some(admission),
            hedge_demand,
        });
    }
}

impl Drop for RawFetchQueue<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

// The detached dispatcher owns completion, including a dropped queued request.
pub(crate) struct RawFetchCompletion {
    key: RawFetchKey,
    flight_id: u64,
}

impl RawFetchCompletion {
    pub(crate) fn send(mut self, chunk: Bytes) {
        let flight_id = std::mem::replace(&mut self.flight_id, 0);
        complete_raw_fetch(&self.key, flight_id, chunk);
    }
}

impl Drop for RawFetchCompletion {
    fn drop(&mut self) {
        if self.flight_id != 0 {
            complete_raw_fetch(&self.key, self.flight_id, Bytes::new());
        }
    }
}

fn complete_raw_fetch(key: &RawFetchKey, flight_id: u64, chunk: Bytes) -> bool {
    let flight = RAW_FETCH_FLIGHTS.with_borrow_mut(|flights| flights.take(key, flight_id));
    let Some(flight) = flight else {
        return false;
    };
    flight.shared.admission.close();

    let usable = (erasure_coding::SPAN_SIZE..=CHUNK_WITH_SPAN_SIZE).contains(&chunk.len());
    let canonical_cac = usable
        && ((key.request_address.len() == HASH_SIZE
            && key.expected_cac.is_none()
            && flight.shared.admission.returned_cac())
            || valid_cac(&chunk, key.expected_cac.as_deref().unwrap_or(&key.request_address)));
    let delivered = if usable { chunk } else { Bytes::new() };

    // Cache ownership belongs to the physical flight, not to its current
    // logical waiters. A retired caller may have zero waiters when a canonical
    // late result arrives, and that result must still benefit a later caller.
    if canonical_cac {
        for reference in *flight.shared.cache_references {
            remember_raw_chunk(reference, delivered.clone());
        }
    }

    for (_, waiter) in flight.waiters {
        let _ = waiter.result_chan.try_send(RawFetchResult {
            index: waiter.index,
            chunk: delivered.clone(),
            canonical_cac,
        });
    }
    canonical_cac
}

fn decrypt_join_chunk(raw: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    if key.len() != HASH_SIZE {
        return None;
    }

    let mut span = *raw.first_chunk::<{ erasure_coding::SPAN_SIZE }>()?;
    let span_key = encryption_segment_key(key, (CHUNK_SIZE / key.len()) as u32);
    for (byte, mask) in span.iter_mut().zip(span_key) {
        *byte ^= mask;
    }
    let length = match u64::from_le_bytes(span) {
        length if length <= CHUNK_SIZE as u64 => raw.len().min(span.len() + length as usize),
        _ => raw.len(),
    };
    let mut plain = raw[..length].to_vec();
    plain[..span.len()].copy_from_slice(&span);

    for (segment_index, segment) in plain[erasure_coding::SPAN_SIZE..]
        .chunks_mut(key.len())
        .enumerate()
    {
        let segment_key = encryption_segment_key(key, segment_index as u32);
        for (byte, mask) in segment.iter_mut().zip(segment_key) {
            *byte ^= mask;
        }
    }
    Some(plain)
}

fn canonical_plain_chunk(plain: Bytes, encrypted: bool) -> Option<DecodedJoinChunk> {
    let (level, span) = erasure_coding::decode_span(&plain)?;
    let payload_len = if span <= CHUNK_SIZE as u64 {
        usize::try_from(span).ok()?
    } else {
        encoded_reference_payload_len(span, level, encrypted)?
    };
    let chunk_len = erasure_coding::SPAN_SIZE.checked_add(payload_len)?;
    if plain.len() < chunk_len {
        return None;
    }
    Some(DecodedJoinChunk {
        level,
        span,
        payload: plain.slice(erasure_coding::SPAN_SIZE..chunk_len),
    })
}

fn decode_shared_raw_join_chunk(raw: Bytes, reference: &[u8]) -> Option<DecodedJoinChunk> {
    if reference.len() != HASH_SIZE && reference.len() != erasure_coding::ENCRYPTED_REFERENCE_SIZE {
        return None;
    }
    if !(erasure_coding::SPAN_SIZE..=CHUNK_WITH_SPAN_SIZE).contains(&raw.len()) {
        return None;
    }

    let encrypted = reference.len() == erasure_coding::ENCRYPTED_REFERENCE_SIZE;
    if encrypted {
        let plain = decrypt_join_chunk(&raw, &reference[HASH_SIZE..])?;
        canonical_plain_chunk(Bytes::from(plain), true)
    } else {
        canonical_plain_chunk(raw, false)
    }
}

async fn retrieve_raw_root_cancellable(
    reference: &[u8],
    chunk_retrieve_chan: &ChunkRetrieveSender,
    cancel: &Option<RetrieveCancelToken>,
) -> Option<(Bytes, bool)> {
    let root_cac: [u8; HASH_SIZE] = reference.get(..HASH_SIZE)?.try_into().ok()?;
    let replicas = erasure_coding::replicas(
        &root_cac,
        RedundancyLevel::DEFAULT_DOWNLOAD,
        bee_replica_address,
    )?;
    let mut requests = Vec::with_capacity(1 + replicas.len());
    requests.push(root_cac);
    requests.extend(replicas.into_iter().map(|replica| replica.address));

    let (result_out, result_in) = mpsc::unbounded::<RawFetchResult>();
    let mut raw_fetches = RawFetchQueue::new(chunk_retrieve_chan, &result_out, cancel);
    let mut next = 0usize;
    let mut completed = 0usize;
    let mut next_batch = 2usize;

    let initial = requests.len().min(3); // original CAC plus Bee's first two replicas
    if !retrieve_cancel_token_current(cancel) {
        return None;
    }
    raw_fetches.queue_root_batch(
        &requests,
        &root_cac,
        reference,
        &mut next,
        initial,
    );
    let mut hedge_started = Date::now();
    let mut hedge_due = false;

    loop {
        if !retrieve_cancel_token_current(cancel) {
            return None;
        }
        if completed == next || hedge_due {
            if next == requests.len() {
                return None;
            }
            raw_fetches.queue_root_batch(
                &requests,
                &root_cac,
                reference,
                &mut next,
                next_batch,
            );
            next_batch = next_batch.saturating_mul(2);
            hedge_started = Date::now();
            hedge_due = false;
        }

        let result = if next < requests.len() {
            let elapsed = (Date::now() - hedge_started).max(0.0) as u64;
            let remaining = RETRIEVE_HEDGE_AFTER_MS.saturating_sub(elapsed).max(1);
            match async_std::future::timeout(Duration::from_millis(remaining), result_in.recv())
                .await
            {
                Ok(result) => result.ok(),
                Err(_) => {
                    hedge_due = true;
                    continue;
                }
            }
        } else {
            recv_raw_result_cancellable(&result_in, cancel).await
        };

        let result = result?;
        completed += 1;
        let accepted = !result.chunk.is_empty() && (result.index == 0 || result.canonical_cac);
        if accepted {
            raw_fetches.close();
        }
        if !retrieve_cancel_token_current(cancel) {
            return None;
        }
        if accepted {
            return Some((result.chunk, result.canonical_cac));
        }
    }
}

pub(crate) async fn retrieve_decoded_data_root(
    data_address: &[u8],
    chunk_retrieve_chan: &ChunkRetrieveSender,
    cancel: Option<RetrieveCancelToken>,
) -> Option<DecodedJoinChunk> {
    if data_address.len() != HASH_SIZE
        && data_address.len() != erasure_coding::ENCRYPTED_REFERENCE_SIZE
    {
        return None;
    }
    if !retrieve_cancel_token_current(&cancel) {
        return None;
    }
    if let Some(root) = cached_decoded_chunk(data_address) {
        return Some(root);
    }
    let (raw, canonical_cac) =
        retrieve_raw_root_cancellable(data_address, chunk_retrieve_chan, &cancel).await?;
    if !retrieve_cancel_token_current(&cancel) {
        return None;
    }
    if canonical_cac && let Some(root) = cached_decoded_chunk(data_address) {
        return Some(root);
    }
    let root = decode_shared_raw_join_chunk(raw, data_address)?;
    if canonical_cac {
        remember_decoded_chunk(data_address.to_vec(), &root);
    }
    Some(root)
}

fn dispatch_group_shards(
    data_references: ChunksExact<'_, u8>,
    parity_references: ChunksExact<'_, u8>,
    dispatched_shards: &mut [bool],
    raw_fetches: &mut RawFetchQueue<'_>,
    start_index: usize,
    limit: usize,
    hedge_demand: RetrieveHedgeDemand,
) -> usize {
    let data_count = data_references.len();
    let mut count = 0usize;
    for (index, reference) in data_references
        .chain(parity_references)
        .enumerate()
        .skip(start_index)
    {
        if count >= limit {
            break;
        }
        if dispatched_shards[index] {
            continue;
        }
        if index < data_count {
            raw_fetches.queue_data_shard(index, reference, hedge_demand);
        } else {
            raw_fetches.queue_drained_raw_chunk(index, reference, reference, None, hedge_demand);
        }
        dispatched_shards[index] = true;
        count += 1;
    }
    count
}

fn recovery_top_up_count(
    data_count: usize,
    successes: usize,
    dispatched: usize,
    completed: usize,
) -> usize {
    let active = dispatched.saturating_sub(completed);
    data_count
        .saturating_add(RETRIEVE_RECOVERY_EXTRA_SHARDS)
        .saturating_sub(successes.saturating_add(active))
}

async fn fetch_data_group_indices_streaming(
    payload: Bytes,
    layout: ReferenceLayout,
    encrypted: bool,
    requested_indices: Range<usize>,
    chunk_retrieve_chan: ChunkRetrieveSender,
    cancel: Option<RetrieveCancelToken>,
    child_emitter: GroupChildEmitter,
) -> Option<()> {
    let (data_references, parity_references) = split_references(&payload, layout, encrypted)?;
    let data_count = data_references.len();
    let parity_count = parity_references.len();
    let total_count = data_count.checked_add(parity_count)?;
    if data_count == 0 || total_count > 256 {
        return None;
    }
    if !retrieve_cancel_token_current(&cancel) {
        return None;
    }

    let requested_count = requested_indices.len();

    let (result_out, result_in) = mpsc::unbounded::<RawFetchResult>();
    let mut raw_fetches = RawFetchQueue::new(&chunk_retrieve_chan, &result_out, &cancel);
    let mut dispatched_shards = vec![false; total_count];
    let mut requested_ready = vec![false; data_count];
    let mut received_shards: Vec<Option<Bytes>> = vec![None; total_count];
    let static_rolling_candidate =
        rolling_full_group_static_candidate(requested_count, data_count, parity_count);
    let mut decoded_only_count = 0usize;
    let mut unresolved_count = requested_count;
    let mut successes = 0usize;
    if static_rolling_candidate {
        for index in requested_indices.clone() {
            let reference = data_references.clone().nth(index)?;
            let cached = RETRIEVE_DECODED_CHUNK_CACHE
                .with_borrow_mut(|cache| cache.get_decoded(reference, true));
            if let Some((decoded, raw)) = cached {
                unresolved_count -= 1;
                child_emitter.emit(index, decoded);
                requested_ready[index] = true;
                if let Some(raw) = raw {
                    received_shards[index] = Some(raw);
                    dispatched_shards[index] = true;
                    successes += 1;
                } else {
                    decoded_only_count += 1;
                }
            }
        }
    }
    let rolling = static_rolling_candidate
        && rolling_full_group_eligible(
            requested_count,
            data_count,
            parity_count,
            decoded_only_count,
            unresolved_count,
        );
    if !rolling && successes > 0 {
        received_shards.fill(None);
        dispatched_shards.fill(false);
        successes = 0;
    }
    let initial_hedge_demand = if rolling {
        RetrieveHedgeDemand::DistinctShardManaged
    } else {
        RetrieveHedgeDemand::Ordinary
    };
    let mut dispatched = 0usize;
    for index in requested_indices.clone() {
        let reference = data_references.clone().nth(index)?;
        if requested_ready[index] {
            continue;
        }
        if !static_rolling_candidate && let Some(decoded) = cached_decoded_chunk(reference) {
            child_emitter.emit(index, decoded);
            requested_ready[index] = true;
            unresolved_count -= 1;
            continue;
        }
        raw_fetches.queue_data_shard(index, reference, initial_hedge_demand);
        dispatched_shards[index] = true;
        dispatched += 1;
    }
    // Anchor both hedge policies after all initial registrations. This preserves the legacy
    // deadline and gives the rolling set a full hedge interval before parity can replace it.
    let started = Date::now();
    let hedge_after = if rolling {
        RETRIEVE_HEDGE_AFTER_MS
    } else {
        RETRIEVE_RS_HEDGE_AFTER_MS
    };

    let mut completed = 0usize;
    let mut recovery_dispatched = false;
    let mut next_result: Option<RawFetchResult> = None;

    loop {
        if !retrieve_cancel_token_current(&cancel) {
            return None;
        }
        while let Some(result) = next_result.take().or_else(|| {
            if rolling {
                result_in.try_recv().ok()
            } else {
                None
            }
        }) {
            completed += 1;
            if result.chunk.is_empty() || (!result.canonical_cac && parity_count > 0) {
                if !rolling && !recovery_dispatched {
                    if parity_count == 0 {
                        return None;
                    }
                    recovery_dispatched = true;
                }
                continue;
            }

            let index = result.index;
            let raw = received_shards.get_mut(index)?.insert(result.chunk);
            successes += 1;
            if index < data_count && requested_indices.contains(&index) && !requested_ready[index] {
                let reference = data_references.clone().nth(index)?;
                let chunk = if result.canonical_cac {
                    cached_decoded_chunk(reference).or_else(|| {
                        remember_raw_chunk(reference.to_vec(), raw.clone());
                        cached_decoded_chunk(reference)
                    })?
                } else {
                    decode_shared_raw_join_chunk(raw.clone(), reference)?
                };
                child_emitter.emit(index, chunk);
                requested_ready[index] = true;
                unresolved_count -= 1;
            }
        }

        // Re-evaluate terminal state before any replacement admission.
        let terminal = unresolved_count == 0 || (recovery_dispatched && successes >= data_count);
        if terminal {
            raw_fetches.close();
            if !retrieve_cancel_token_current(&cancel) {
                return None;
            }
            break;
        }
        let hedge_due = rolling && (Date::now() - started).max(0.0) as u64 >= hedge_after;
        if hedge_due {
            let active = dispatched - completed;
            let queued = dispatch_group_shards(
                data_references.clone(),
                parity_references.clone(),
                &mut dispatched_shards,
                &mut raw_fetches,
                data_count,
                data_count - active,
                RetrieveHedgeDemand::DistinctShardManaged,
            );
            dispatched += queued;
            recovery_dispatched |= queued > 0;
        } else if !rolling && recovery_dispatched {
            let top_up = recovery_top_up_count(data_count, successes, dispatched, completed);
            dispatched += dispatch_group_shards(
                data_references.clone(),
                parity_references.clone(),
                &mut dispatched_shards,
                &mut raw_fetches,
                0,
                top_up,
                RetrieveHedgeDemand::Ordinary,
            );
        }

        if completed == dispatched && (!rolling || hedge_due) {
            return None;
        }

        let waiting_for_hedge = if rolling {
            !hedge_due
        } else {
            !recovery_dispatched
        };
        let wait_ms = if waiting_for_hedge && parity_count > 0 {
            let elapsed = (Date::now() - started).max(0.0) as u64;
            Some(hedge_after.saturating_sub(elapsed).max(1))
        } else if !rolling && recovery_dispatched && dispatched < total_count {
            Some(RETRIEVE_RS_HEDGE_AFTER_MS)
        } else {
            None
        };
        let received = match wait_ms {
            Some(milliseconds) => {
                async_std::future::timeout(Duration::from_millis(milliseconds), result_in.recv())
                    .await
                    .map(Result::ok)
            }
            None => Ok(recv_raw_result_cancellable(&result_in, &cancel).await),
        };
        match received {
            Ok(result) => next_result = Some(result?),
            Err(_) => {
                if !retrieve_cancel_token_current(&cancel) {
                    return None;
                }
                if !rolling {
                    if waiting_for_hedge {
                        if requested_count == data_count {
                            dispatched += dispatch_group_shards(
                                data_references.clone(),
                                parity_references.clone(),
                                &mut dispatched_shards,
                                &mut raw_fetches,
                                data_count,
                                usize::MAX,
                                RetrieveHedgeDemand::Ordinary,
                            );
                        }
                        recovery_dispatched = true;
                    } else {
                        dispatched += dispatch_group_shards(
                            data_references.clone(),
                            parity_references.clone(),
                            &mut dispatched_shards,
                            &mut raw_fetches,
                            0,
                            RETRIEVE_RECOVERY_PROGRESSIVE_BATCH,
                            RetrieveHedgeDemand::Ordinary,
                        );
                    }
                }
            }
        }
    }

    let missing_indices = requested_indices
        .filter(|&index| !requested_ready[index])
        .collect::<Vec<_>>();
    if missing_indices.is_empty() {
        return Some(());
    }
    reconstruct_data_indices(
        &mut received_shards,
        data_count,
        &missing_indices,
        CHUNK_WITH_SPAN_SIZE,
    )
    .ok()?;

    for index in missing_indices {
        let reference = data_references.clone().nth(index)?;
        let raw = received_shards[index].take()?;
        if !valid_cac(&raw, &reference[..HASH_SIZE]) {
            return None;
        }
        remember_raw_chunk(reference.to_vec(), raw);
        child_emitter.emit(index, cached_decoded_chunk(reference)?);
    }
    Some(())
}

#[derive(Clone)]
struct TraversalNode {
    start: u64,
    depth: usize,
    chunk: DecodedJoinChunk,
}

#[derive(Clone, Copy)]
struct GroupTraversalContext {
    parent_start: u64,
    parent_span: u64,
    parent_depth: usize,
    child_capacity: u64,
    child_count: usize,
}

struct GroupChildEmitter {
    context: GroupTraversalContext,
    events: mpsc::Sender<(GroupTraversalContext, usize, DecodedJoinChunk)>,
}

impl GroupChildEmitter {
    fn emit(&self, index: usize, chunk: DecodedJoinChunk) {
        let _ = self.events.try_send((self.context, index, chunk));
    }
}

fn allocate_join_output(payload_len: u64, prefix: &[u8]) -> Option<Vec<u8>> {
    let payload_len = usize::try_from(payload_len).ok()?;
    let len = prefix.len().checked_add(payload_len)?;
    let mut output = Vec::new();
    output.try_reserve_exact(len).ok()?;
    output.resize(len, 0);
    output.get_mut(..prefix.len())?.copy_from_slice(prefix);
    Some(output)
}

pub(crate) async fn retrieve_data_range_from_root(
    root: DecodedJoinChunk,
    payload_start: u64,
    payload_end_inclusive: u64,
    encrypted: bool,
    chunk_retrieve_chan: &ChunkRetrieveSender,
    output_prefix: &[u8],
    cancel: Option<RetrieveCancelToken>,
) -> Option<Vec<u8>> {
    if !retrieve_cancel_token_current(&cancel) {
        return None;
    }
    if payload_start > payload_end_inclusive || payload_start >= root.span {
        return Some(output_prefix.to_vec());
    }
    let payload_end_inclusive = payload_end_inclusive.min(root.span.checked_sub(1)?);
    let requested_len = payload_end_inclusive
        .checked_sub(payload_start)?
        .checked_add(1)?;
    let mut output = allocate_join_output(requested_len, output_prefix)?;
    let mut written = 0u64;
    let mut pending = VecDeque::from([TraversalNode {
        start: 0,
        depth: 0,
        chunk: root,
    }]);
    let mut groups = FuturesUnordered::new();
    let (group_event_out, group_event_in) = mpsc::unbounded();

    loop {
        if !retrieve_cancel_token_current(&cancel) {
            return None;
        }
        while groups.len() < RETRIEVE_DATA_GROUP_CONCURRENCY {
            let Some(node) = pending.pop_front() else {
                break;
            };
            if node.depth > BEE_MAX_UPLOAD_TREE_LEVELS {
                return None;
            }

            if node.chunk.span <= CHUNK_SIZE as u64 {
                let leaf_end = node.start.checked_add(node.chunk.span)?.checked_sub(1)?;
                let copy_start = node.start.max(payload_start);
                let copy_end = leaf_end.min(payload_end_inclusive);
                if copy_start <= copy_end {
                    let source_start = usize::try_from(copy_start.checked_sub(node.start)?).ok()?;
                    let destination_start = output_prefix.len().checked_add(
                        usize::try_from(copy_start.checked_sub(payload_start)?).ok()?,
                    )?;
                    let copy_len =
                        usize::try_from(copy_end.checked_sub(copy_start)?.checked_add(1)?).ok()?;
                    let source_end = source_start.checked_add(copy_len)?;
                    let destination_end = destination_start.checked_add(copy_len)?;
                    output
                        .get_mut(destination_start..destination_end)?
                        .copy_from_slice(node.chunk.payload.get(source_start..source_end)?);
                    written = written.checked_add(copy_len as u64)?;
                }
                continue;
            }

            let layout = reference_layout(node.chunk.span, node.chunk.level, encrypted)?;
            let relative_start = payload_start.saturating_sub(node.start);
            let relative_end = payload_end_inclusive.checked_sub(node.start)?;
            let last_data_index = layout.data_shards.checked_sub(1)?;
            let first_index = usize::try_from(relative_start / layout.child_capacity)
                .ok()?
                .min(last_data_index);
            let last_index = usize::try_from(relative_end / layout.child_capacity)
                .ok()?
                .min(last_data_index);
            if first_index > last_index {
                return None;
            }
            let requested_indices = first_index..last_index + 1;
            let sender = chunk_retrieve_chan.clone();
            let group_cancel = cancel.clone();
            let emitter = GroupChildEmitter {
                context: GroupTraversalContext {
                    parent_start: node.start,
                    parent_span: node.chunk.span,
                    parent_depth: node.depth,
                    child_capacity: layout.child_capacity,
                    child_count: layout.data_shards,
                },
                events: group_event_out.clone(),
            };
            groups.push(fetch_data_group_indices_streaming(
                node.chunk.payload,
                layout,
                encrypted,
                requested_indices,
                sender,
                group_cancel,
                emitter,
            ));
        }

        // A completed group may still have children waiting to be traversed.
        if groups.is_empty() && group_event_in.is_empty() {
            break;
        }

        let (context, index, chunk) = if groups.is_empty() {
            group_event_in.recv().await.ok()?
        } else {
            let next_event = group_event_in.recv();
            let next_completion = groups.next();
            pin_mut!(next_event, next_completion);
            match select(next_event, next_completion).await {
                Either::Left((event, _)) => event.ok()?,
                Either::Right((completion, _)) => {
                    completion??;
                    continue;
                }
            }
        };
        if !retrieve_cancel_token_current(&cancel) {
            return None;
        }

        let index = u64::try_from(index).ok()?;
        let child_offset = context.child_capacity.checked_mul(index)?;
        let child_start = context.parent_start.checked_add(child_offset)?;
        let child_limit = if index as usize + 1 == context.child_count {
            context.parent_span.checked_sub(child_offset)?
        } else {
            context.child_capacity
        };
        if chunk.span > child_limit {
            return None;
        }
        let child_end = child_start.checked_add(child_limit)?.checked_sub(1)?;
        if child_start <= payload_end_inclusive && child_end >= payload_start {
            pending.push_back(TraversalNode {
                start: child_start,
                depth: context.parent_depth + 1,
                chunk,
            });
        }
    }

    (written == requested_len).then_some(output)
}

async fn retrieve_data_joined(
    data_address: &[u8],
    chunk_retrieve_chan: &ChunkRetrieveSender,
    include_span_prefix: bool,
) -> Vec<u8> {
    let encrypted = data_address.len() == erasure_coding::ENCRYPTED_REFERENCE_SIZE;
    let Some(root) = retrieve_decoded_data_root(data_address, chunk_retrieve_chan, None).await else {
        return vec![];
    };
    let span = root.span;
    let span_prefix = span.to_le_bytes();
    let output_prefix: &[u8] = if include_span_prefix {
        &span_prefix
    } else {
        &[]
    };
    if span == 0 {
        output_prefix.to_vec()
    } else {
        let Some(payload) = retrieve_data_range_from_root(
            root,
            0,
            span - 1,
            encrypted,
            chunk_retrieve_chan,
            output_prefix,
            None,
        )
        .await
        else {
            return vec![];
        };
        payload
    }
}

/// Retrieve Bee's historical joined representation (`span || payload`).
pub async fn retrieve_data(
    data_address: &[u8],
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> Vec<u8> {
    retrieve_data_joined(data_address, chunk_retrieve_chan, true).await
}

/// Retrieve a Bee bytes payload without its internal span.
pub(crate) async fn retrieve_data_payload(
    data_address: &[u8],
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> Vec<u8> {
    retrieve_data_joined(data_address, chunk_retrieve_chan, false).await
}

pub async fn retrieve_chunk(
    chunk_address: &[u8],
    control: StreamControl,
    peers: &OverlayPeerMap,
    accounting: &PeerAccountingMap,
    physical_connections: &PhysicalConnectionMap,
    refresh_chan: &mpsc::Sender<RefreshmentInstruction>,
    cancel: Option<RetrieveCancelToken>,
    admission: Option<RetrieveAdmission>,
    hedge_demand: Option<SharedRetrieveHedgeDemand>,
    transfer_paused: Option<Arc<TransferPause>>,
) -> Bytes {
    let (caddr, encryption_key, encrypted) = chunk_address_parts(chunk_address);

    let mut skiplist = HashMap::new();

    let mut attempt_count = 0;

    let mut retrieved = None;

    let (attempt_out, attempt_in) = mpsc::unbounded::<RetrieveAttemptResult>();
    let mut in_flight = 0_usize;
    let mut last_attempt_started = 0.0;
    let mut credit_changed = None;

    while attempt_count < RETRIEVE_CHUNK_MAX_ATTEMPT_ERRORS || in_flight > 0 {
        if in_flight > 0
            && let Ok(result) = attempt_in.try_recv()
        {
            in_flight = in_flight.saturating_sub(1);
            if let Some(success) = result.complete(&mut skiplist) {
                retrieved = Some(success);
                break;
            }

            continue;
        }

        let paused = transfer_is_paused(&transfer_paused);
        let admission_current = chunk_retrieve_admission_current(&cancel, &admission);
        if !admission_current && in_flight == 0 {
            break;
        }
        let cancelled = !admission_current;

        if paused && in_flight == 0 {
            let resumed = wait_transfer_unpaused(
                transfer_paused.as_ref().expect("paused transfer exists"),
            );
            let cancelled = wait_retrieve_closed(&cancel, &admission);
            pin_mut!(resumed, cancelled);
            if !matches!(select(resumed, cancelled).await, Either::Left(((), _))) {
                break;
            }
            continue;
        }

        let now = Date::now();
        let can_start_attempt = attempt_count < RETRIEVE_CHUNK_MAX_ATTEMPT_ERRORS
            && admission
                .as_ref()
                .is_none_or(RetrieveAdmission::physical_attempt_available);
        // Read the shared demand on every admission loop. An ordinary follower
        // can promote an already-running managed leader after dispatcher delay.
        let current_hedge_demand = hedge_demand
            .as_ref()
            .map(SharedRetrieveHedgeDemand::current)
            .unwrap_or(RetrieveHedgeDemand::Ordinary);
        let ordinary_hedge_due = now - last_attempt_started >= RETRIEVE_HEDGE_AFTER_MS as f64;
        let due = can_start_attempt
            && !paused
            && !cancelled
            && retrieve_attempt_start_allowed(current_hedge_demand, in_flight, ordinary_hedge_due);

        if due {
            let (selected, retry) = select_retrieve_peer(
                caddr,
                peers,
                accounting,
                physical_connections,
                &mut skiplist,
            );
            if let Some(selected) = selected {
                credit_changed = None;
                let cancelled = !chunk_retrieve_admission_current(&cancel, &admission);
                let paused = !cancelled && transfer_is_paused(&transfer_paused);
                if cancelled
                    || paused
                    || admission
                        .as_ref()
                        .is_some_and(|admission| !admission.try_claim_physical_attempt())
                {
                    cancel_reserve(&selected.accounting, selected.price);
                    skiplist.remove(&selected.peer);
                    if !paused && in_flight == 0 {
                        break;
                    }
                    continue;
                }

                let control = control.clone();
                let refresh_chan = refresh_chan.clone();
                let attempt_out = attempt_out.clone();
                let caddr = caddr.to_vec();
                let attempt_admission = admission.clone();
                let attempt_hedge = hedge_demand.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let result = retrieve_attempt(
                        selected,
                        caddr,
                        control,
                        refresh_chan,
                        attempt_admission,
                        attempt_hedge,
                    )
                    .await;
                    let _ = attempt_out.try_send(result);
                });
                attempt_count += 1;
                in_flight += 1;
                last_attempt_started = Date::now();
            } else {
                if !retry && in_flight == 0 && !skiplist.is_empty() {
                    break;
                }
                if credit_changed.is_none() {
                    credit_changed = Some(crate::CREDIT_AVAILABLE.listen());
                }
            }
        }

        if in_flight == 0 && credit_changed.is_none() {
            break;
        }

        let wake = async {
            if let Some(changed) = credit_changed.take() {
                let closed = wait_retrieve_closed(&cancel, &admission);
                pin_mut!(changed, closed);
                let _ = select(changed, closed).await;
            } else if current_hedge_demand == RetrieveHedgeDemand::DistinctShardManaged {
                hedge_demand
                    .as_ref()
                    .expect("managed demand is always shared")
                    .wait_until_ordinary()
                    .await;
            } else if !can_start_attempt || cancelled {
                std::future::pending::<()>().await;
            } else if paused {
                wait_transfer_unpaused(transfer_paused.as_ref().expect("paused transfer exists"))
                    .await;
            } else {
                let elapsed = Date::now() - last_attempt_started;
                let wait_ms = (RETRIEVE_HEDGE_AFTER_MS as f64 - elapsed).max(0.0).ceil() as u64;
                async_std::task::sleep(Duration::from_millis(wait_ms)).await;
            }
        };
        let result = attempt_in.recv();
        pin_mut!(result, wake);
        let result = match select(result, wake).await {
            Either::Left((result, _)) => result.ok(),
            Either::Right(_) => continue,
        };
        let Some(result) = result else { break };
        in_flight = in_flight.saturating_sub(1);
        if let Some(success) = result.complete(&mut skiplist) {
            retrieved = Some(success);
            break;
        }
    }

    let Some((chunk, soc)) = retrieved else {
        return Bytes::new();
    };
    if !soc && let Some(admission) = admission {
        admission.record_returned_cac();
    }
    decode_retrieved_chunk(chunk, soc, encryption_key, encrypted)
}

pub async fn retrieve_check_chunk(
    chunk_address: &[u8],
    control: StreamControl,
    peers: &OverlayPeerMap,
    accounting: &PeerAccountingMap,
    physical_connections: &PhysicalConnectionMap,
    refresh_chan: &mpsc::Sender<RefreshmentInstruction>,
    transfer_paused: Option<Arc<TransferPause>>,
) -> Vec<u8> {
    let (caddr, encryption_key, encrypted) = chunk_address_parts(chunk_address);

    let mut skiplist = HashMap::new();
    let mut successes = 0;
    let mut error_count = 0;
    let max_error = 21 - RETRIEVE_CHECK_CONFIRMATION_PEERS;

    let mut retrieved = None;

    while error_count < max_error && successes < RETRIEVE_CHECK_CONFIRMATION_PEERS {
        if let Some(paused) = &transfer_paused {
            wait_transfer_unpaused(paused).await;
        }

        let (Some(selected), _) = select_retrieve_peer(
            caddr,
            peers,
            accounting,
            physical_connections,
            &mut skiplist,
        ) else {
            crate::CREDIT_AVAILABLE.listen().await;
            continue;
        };

        if transfer_is_paused(&transfer_paused) {
            cancel_reserve(&selected.accounting, selected.price);
            skiplist.remove(&selected.peer);
            continue;
        }

        let result = retrieve_attempt(
            selected,
            caddr.to_vec(),
            control.clone(),
            refresh_chan.clone(),
            None,
            None,
        )
        .await;
        if let Some(result) = result.complete(&mut skiplist) {
            successes += 1;
            retrieved.get_or_insert(result);
        } else {
            error_count += 1;
        }
    }

    if successes < RETRIEVE_CHECK_CONFIRMATION_PEERS {
        return vec![];
    }

    let Some((chunk, soc)) = retrieved else {
        return vec![];
    };
    decode_retrieved_chunk(chunk, soc, encryption_key, encrypted).into()
}

pub fn verify_chunk(caddr: &[u8], cd: &[u8]) -> (bool, bool) {
    if valid_cac(cd, caddr) {
        (true, false)
    } else {
        let soc = valid_soc(cd, caddr);
        (soc, soc)
    }
}

pub fn decrypt(chunk: &[u8], encryption_key: &[u8]) -> Vec<u8> {
    let Some(mut decrypted) = decrypt_join_chunk(chunk, encryption_key) else {
        return vec![];
    };
    let mut span_decrypted = u64::from_le_bytes(
        decrypted[..erasure_coding::SPAN_SIZE]
            .try_into()
            .expect("decrypt_join_chunk validated the span"),
    );

    if span_decrypted > CHUNK_SIZE as u64 {
        let mut carry_span = CHUNK_SIZE as u64;
        loop {
            let carried = span_decrypted.div_ceil(carry_span);
            if carried <= 64 {
                span_decrypted = carried * 64;
                break;
            }
            carry_span *= 64;
        }
    }

    let decrypted_len = erasure_coding::SPAN_SIZE + span_decrypted as usize;
    if decrypted_len > decrypted.len() {
        return vec![];
    }
    decrypted.truncate(decrypted_len);
    decrypted
}

async fn get_feed_probe_chunk(
    data_address: Vec<u8>,
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> FeedProbe<Vec<u8>> {
    let admission = RetrieveAdmission::new_with_attempt_limit(usize::MAX);
    let _close_admission = admission.close_on_drop();
    let (chan_out, chan_in) = oneshot::channel();
    if chunk_retrieve_chan
        .try_send(crate::ChunkRetrieveRequest {
            address: data_address,
            chan: crate::ChunkRetrieveReply::Channel(chan_out),
            cancel: None,
            admission: Some(admission.clone()),
            hedge_demand: None,
        })
        .is_err()
    {
        return FeedProbe::Transient;
    }

    match chan_in.await {
        Ok(payload) if !payload.is_empty() => FeedProbe::Found(payload),
        Ok(_) if admission.claimed_physical_attempts().is_some_and(|attempts| {
                attempts > 0 && admission.confirmed_empty_physical_attempts() == Some(attempts)
            }) => FeedProbe::Missing,
        Ok(_) | Err(_) => FeedProbe::Transient,
    }
}

async fn probe_feed_update_status(
    owner: &str,
    topic: &str,
    index: u64,
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> FeedProbe<Vec<u8>> {
    let address = get_feed_address(owner, topic, index);
    if address.len() != 32 {
        return FeedProbe::Missing;
    }
    get_feed_probe_chunk(address, chunk_retrieve_chan).await
}

async fn seek_feed_frontier(
    owner: String,
    topic: String,
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> Result<(Option<(u64, Vec<u8>)>, Option<u64>), ()> {
    seek_sequence_feed_frontier(|index| {
        probe_feed_update_status(&owner, &topic, index, chunk_retrieve_chan)
    })
    .await
}

pub async fn seek_latest_feed_update(
    owner: String,
    topic: String,
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> Result<Option<Vec<u8>>, ()> {
    let (latest, _) = seek_feed_frontier(owner, topic, chunk_retrieve_chan).await?;
    Ok(latest.map(|(_, payload)| payload))
}

pub async fn seek_next_feed_update_index(
    owner: String,
    topic: String,
    chunk_retrieve_chan: &ChunkRetrieveSender,
) -> Result<u64, ()> {
    seek_feed_frontier(owner, topic, chunk_retrieve_chan)
        .await?.1.ok_or(())
}
