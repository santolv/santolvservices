//! One room per open document: its Yrs document, its members and their broadcast channel.
//! Updates are integrated in memory under the room's lock, in arrival order, then handed to the
//! room's single writer, which stores them in batches (group commit). An update is acknowledged
//! and broadcast only after its batch is committed. Yrs updates commute and are idempotent, so a
//! snapshot taken from memory always contains every stored update up to its sequence; independent
//! documents never wait for each other and each open document uses at most one database
//! connection for its writes.

use super::{persistence, protocol};
use crate::{
    App,
    error::{Error, Result},
};
use axum::http::StatusCode;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};
use uuid::Uuid;
use yrs::{ClientID, Doc, ReadTxn, StateVector, Transact, Update, updates::decoder::Decode};

/// Largest document a room keeps (snapshot plus log), in bytes.
pub const MAX_DOCUMENT: usize = 64 * 1024 * 1024;
/// Encoded bytes all open rooms of this process may hold together.
pub const MAX_TOTAL: usize = 1024 * 1024 * 1024;
/// Compact the log into a snapshot after this many updates or bytes.
const COMPACT_UPDATES: u32 = 500;
const COMPACT_BYTES: usize = 4 * 1024 * 1024;
/// Orphan updates (missing dependencies) tolerated per connection before that connection —
/// never the room — is closed. See `transport` for enforcement.
pub const MAX_PENDING_PER_CONNECTION: u32 = 256;
pub const MAX_PENDING_PER_CONNECTION_BYTES: usize = 16 * 1024 * 1024;
/// Estimated in-memory bytes charged per integrated clock (block overhead) on top of payloads.
const BLOCK_ESTIMATE: usize = 48;
/// Members per document and messages queued per member before a slow member is dropped.
pub const MAX_MEMBERS: usize = 500;
pub const BROADCAST_CAPACITY: usize = 1024;
/// Updates waiting to be stored per room; a full queue answers `busy` (the client retries).
const QUEUE: usize = 1024;
/// Updates taken per writer round; they are stored in statements of at most `BATCH_BYTES`.
const BATCH: usize = 64;
const BATCH_BYTES: usize = protocol::MAX_FRAME;

/// An update integrated in memory and waiting for its batch to be committed.
struct Job {
    op: Uuid,
    user: Uuid,
    connection: Uuid,
    payload: Vec<u8>,
    /// The block-estimate portion of this job's reservation (released by compaction).
    block_estimate: usize,
    done: oneshot::Sender<Result<(i64, bool)>>,
}

/// A frame for every member except its sender (`from`; nil when several members sent it, then
/// each of them also gets its own updates back, which Yrs ignores).
#[derive(Clone)]
pub struct Broadcast {
    pub from: Uuid,
    /// Shared by every member (reference-counted, never copied per member).
    pub frame: axum::body::Bytes,
}

struct State {
    doc: Doc,
    seq: i64,
    /// Payload-accounted size (snapshot plus log payloads): the document-size limit's basis.
    size: usize,
    /// Bytes currently reserved for this room in the process-wide total (payloads plus block
    /// estimates); released in bulk on drop and recomputed on compaction.
    charged: usize,
    since_compaction: u32,
    bytes_since_compaction: usize,
    estimate_since_compaction: usize,
}

pub struct Room {
    pub node: Uuid,
    state: tokio::sync::Mutex<State>,
    pub channel: broadcast::Sender<Broadcast>,
    queue: mpsc::Sender<Job>,
    members: AtomicUsize,
    /// The colour of each person in the room (an index into `COLORS`) and their connections.
    people: Mutex<HashMap<Uuid, (usize, usize)>>,
    /// Set when memory and storage may have diverged; members must reconnect.
    pub poisoned: AtomicBool,
    /// Per-node generation of this room, validated by its writer and by `join` fencing.
    generation: u64,
    /// Signalled by `poison` to stop the writer, which drains and fails queued jobs.
    stop: Arc<Notify>,
    /// Connection id of the first editor in this room (the autosave leader), if any.
    leader_conn: Mutex<Option<Uuid>>,
    /// Serializes compactions of this room.
    compact_lock: tokio::sync::Mutex<()>,
}

/// The colour index least used by the people present (the first of them on a tie).
fn free_color(taken: impl Iterator<Item = usize>) -> usize {
    let mut used = [0usize; COLORS.len()];
    for slot in taken {
        used[slot % COLORS.len()] += 1;
    }
    (0..COLORS.len())
        .min_by_key(|slot| (used[*slot], *slot))
        .unwrap_or(0)
}

/// The colours that tell the people in a document apart (their carets, selections and avatars):
/// legible under white text in light and dark themes.
pub const COLORS: [&str; 12] = [
    "#1a73e8", "#d93025", "#188038", "#e37400", "#9334e6", "#00897b", "#d81b60", "#5e35b1",
    "#795548", "#3949ab", "#c2185b", "#689f38",
];

/// Atomically reserve `charge` bytes of the process-wide total; false when they do not fit.
fn reserve_total(charge: usize) -> bool {
    let total = &registry().bytes;
    let mut current = total.load(Ordering::Acquire);
    loop {
        let Some(next) = current.checked_add(charge) else {
            return false;
        };
        if next > MAX_TOTAL {
            return false;
        }
        match total.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

/// Give back a reservation made by [`reserve_total`] that was never charged to a room.
fn release_total(charge: usize) {
    registry().bytes.fetch_sub(charge, Ordering::AcqRel);
}

/// Block-overhead estimate for an update: payload bytes are charged as-is, plus an estimate
/// per distinct clock the update inserts (deleted and GC blocks included).
fn charge_for(update: &Update, payload_len: usize) -> (usize, usize) {
    let clocks: u64 = update
        .insertions(true)
        .iter()
        .flat_map(|(_, ranges)| ranges.iter())
        .map(|range| u64::from(range.end.saturating_sub(range.start)))
        .sum();
    let estimate =
        usize::try_from(clocks.saturating_mul(BLOCK_ESTIMATE as u64)).unwrap_or(usize::MAX);
    (payload_len.saturating_add(estimate), estimate)
}

/// Whether the update cannot yet integrate against `server`: some inserted range starts past
/// what the server (plus earlier ranges of this same update) has seen, or it deletes clocks
/// beyond that. Cross-checks the update's lower-bound state vector as well.
fn missing_dependencies(update: &Update, server: &StateVector) -> bool {
    let mut available: HashMap<ClientID, u32> = HashMap::new();
    for (client, ranges) in update.insertions(true).iter() {
        let seen = available
            .entry(*client)
            .or_insert_with(|| server.get(client));
        for range in ranges.iter() {
            if range.start > *seen {
                return true;
            }
            *seen = (*seen).max(range.end);
        }
    }
    for (client, lower) in update.state_vector_lower().iter() {
        let seen = available
            .get(client)
            .copied()
            .unwrap_or_else(|| server.get(client));
        if seen < *lower {
            return true;
        }
    }
    for (client, ranges) in update.delete_set().iter() {
        let seen = available
            .get(client)
            .copied()
            .unwrap_or_else(|| server.get(client));
        for range in ranges.iter() {
            if range.end > seen {
                return true;
            }
        }
    }
    false
}

impl Drop for Room {
    fn drop(&mut self) {
        let charged = self.state.get_mut().charged;
        if charged > 0 {
            registry().bytes.fetch_sub(charged, Ordering::AcqRel);
        }
    }
}

impl Room {
    async fn open(app: &App, node: Uuid, generation: u64) -> Result<(Self, mpsc::Receiver<Job>)> {
        let stored = persistence::load(app, node).await?;
        let doc = Doc::new();
        let mut size = 0usize;
        let mut charged = 0usize;
        let mut estimates = 0usize;
        let mut applied = 0u32;
        let mut applied_bytes = 0usize;
        let mut seq = stored.snapshot_seq;
        let mut quarantined: Vec<i64> = Vec::new();
        // Apply one stored payload; a corrupt row is quarantined by seq (skipped and logged)
        // instead of making the whole document unreadable forever.
        let apply_payload = |doc: &Doc, payload: &[u8]| -> Option<(usize, usize)> {
            let update = Update::decode_v1(payload).ok()?;
            let charge = charge_for(&update, payload.len());
            let mut txn = doc.transact_mut();
            txn.apply_update(update).ok()?;
            if txn.has_missing_updates() {
                return None;
            }
            Some(charge)
        };
        let mut snapshot_ok = true;
        if let Some(snapshot) = &stored.snapshot {
            // Validate the snapshot on a scratch document first: a corrupt one is quarantined
            // and the log behind it replayed from the start.
            let scratch = Doc::new();
            if apply_payload(&scratch, snapshot).is_some()
                && apply_payload(&doc, snapshot).is_some()
            {
                size += snapshot.len();
                charged += snapshot.len();
            } else {
                snapshot_ok = false;
                quarantined.push(stored.snapshot_seq);
                tracing::warn!(node=%node, seq=stored.snapshot_seq, "collaboration snapshot quarantined; replaying full log");
            }
        }
        if snapshot_ok {
            for (row_seq, payload) in &stored.updates {
                match apply_payload(&doc, payload) {
                    Some((charge, estimate)) => {
                        if charged + charge > MAX_TOTAL {
                            return Err(busy());
                        }
                        size += payload.len();
                        charged += charge;
                        estimates += estimate;
                        applied += 1;
                        applied_bytes += payload.len();
                        seq = *row_seq;
                    }
                    None => quarantined.push(*row_seq),
                }
            }
            if let Some((last, _)) = stored.updates.last() {
                seq = *last;
            }
        } else {
            let doc = &doc;
            for (row_seq, payload) in persistence::load_updates_from(app, node, 0).await? {
                match apply_payload(doc, &payload) {
                    Some((charge, estimate)) => {
                        if charged + charge > MAX_TOTAL {
                            return Err(busy());
                        }
                        size += payload.len();
                        charged += charge;
                        estimates += estimate;
                        applied += 1;
                        applied_bytes += payload.len();
                        seq = row_seq;
                    }
                    None => quarantined.push(row_seq),
                }
            }
        }
        if !quarantined.is_empty() {
            tracing::error!(node=%node, seqs=?quarantined, "collaboration rows quarantined on load");
        }
        if !reserve_total(charged) {
            return Err(busy());
        }
        let (channel, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (queue, jobs) = mpsc::channel(QUEUE);
        let room = Self {
            node,
            state: tokio::sync::Mutex::new(State {
                doc,
                seq,
                size,
                charged,
                since_compaction: applied,
                bytes_since_compaction: applied_bytes,
                estimate_since_compaction: estimates,
            }),
            channel,
            queue,
            members: AtomicUsize::new(0),
            people: Mutex::default(),
            poisoned: AtomicBool::new(false),
            generation,
            stop: Arc::new(Notify::new()),
            leader_conn: Mutex::default(),
            compact_lock: tokio::sync::Mutex::new(()),
        };
        Ok((room, jobs))
    }

    /// The colour of `user` in this room while one of their connections is in it: the first one
    /// no one else present has (they repeat only beyond `COLORS.len()` people). Every connection
    /// that takes it gives it back with [`Self::release_color`].
    pub fn take_color(&self, user: Uuid) -> &'static str {
        let mut people = self.people.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((slot, connections)) = people.get_mut(&user) {
            *connections += 1;
            return COLORS[*slot];
        }
        let slot = free_color(people.values().map(|(slot, _)| *slot));
        people.insert(user, (slot, 1));
        COLORS[slot]
    }

    pub fn release_color(&self, user: Uuid) {
        let mut people = self.people.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, connections)) = people.get_mut(&user) {
            *connections -= 1;
            if *connections == 0 {
                people.remove(&user);
            }
        }
    }

    /// Claim autosave leadership for `connection` if nobody holds it; returns whether this
    /// connection is the room's leader (the first editor present).
    pub fn claim_leader(&self, connection: Uuid) -> bool {
        let mut leader = self.leader_conn.lock().unwrap_or_else(|e| e.into_inner());
        if leader.is_none() {
            *leader = Some(connection);
        }
        *leader == Some(connection)
    }

    pub fn leader_connection(&self) -> Option<Uuid> {
        *self.leader_conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn release_leader(&self, connection: Uuid) {
        let mut leader = self.leader_conn.lock().unwrap_or_else(|e| e.into_inner());
        if *leader == Some(connection) {
            *leader = None;
        }
    }

    /// The update a client with this state vector is missing (all of it for an empty vector).
    pub async fn diff(&self, state_vector: &[u8]) -> Result<Vec<u8>> {
        let vector = if state_vector.is_empty() {
            StateVector::default()
        } else {
            StateVector::decode_v1(state_vector).map_err(|_| Error::bad("invalid_state_vector"))?
        };
        let state = self.state.lock().await;
        Ok(state.doc.transact().encode_diff_v1(&vector))
    }

    /// Integrate an authorized update and wait until it is stored. Returns its sequence and
    /// whether it was a retry of an operation already stored (then it is not broadcast again).
    /// A `seed` (the document's initial state, built from the Drive file by the first client) is
    /// applied only while the document is still empty, so two clients opening a new document at
    /// once never both insert its content: the second gets `already_seeded` and syncs instead.
    pub async fn apply(
        &self,
        user: Uuid,
        connection: Uuid,
        op: Uuid,
        payload: &[u8],
        seed: bool,
    ) -> Result<(i64, bool)> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(reset());
        }
        let update = Update::decode_v1(payload).map_err(|_| Error::bad("invalid_update"))?;
        let (charge, block_estimate) = charge_for(&update, payload.len());
        if seed {
            // A seed is validated whole on a scratch document before it may touch the room:
            // rejected when dependencies are missing or nothing was actually seeded.
            if update.is_empty() {
                return Err(Error(StatusCode::CONFLICT, "invalid_seed"));
            }
            let scratch = Doc::new();
            let outcome = {
                let mut txn = scratch.transact_mut();
                let fresh = Update::decode_v1(payload).map_err(|_| Error::bad("invalid_update"))?;
                match txn.apply_update(fresh) {
                    Ok(()) if !txn.has_missing_updates() => Some(!txn.state_vector().is_empty()),
                    _ => None,
                }
            };
            match outcome {
                None => {
                    return Err(Error(StatusCode::CONFLICT, "missing_dependencies"));
                }
                Some(false) => {
                    return Err(Error(StatusCode::CONFLICT, "invalid_seed"));
                }
                Some(true) => {}
            }
        }
        let stored = {
            let mut state = self.state.lock().await;
            if self.poisoned.load(Ordering::Acquire) {
                return Err(reset());
            }
            if seed && !state.doc.transact().state_vector().is_empty() {
                return Err(Error(StatusCode::CONFLICT, "already_seeded"));
            }
            if state.size + payload.len() > MAX_DOCUMENT {
                return Err(Error(StatusCode::PAYLOAD_TOO_LARGE, "document_too_large"));
            }
            // Pre-validate dependencies against the current state vector: an orphan is a
            // retryable rejection, integrated nowhere and stored nowhere (never a poison).
            let server = state.doc.transact().state_vector();
            if missing_dependencies(&update, &server) {
                return Err(Error(StatusCode::CONFLICT, "missing_dependencies"));
            }
            // Atomically reserve the process-wide total (payload plus block estimate) before
            // integrating; every rejection below gives the reservation back.
            if !reserve_total(charge) {
                return Err(busy());
            }
            // Reserve the queue slot next: a busy room rejects before it touches memory.
            let slot = match self.queue.try_reserve() {
                Ok(slot) => slot,
                Err(_) => {
                    release_total(charge);
                    return Err(Error(StatusCode::SERVICE_UNAVAILABLE, "busy"));
                }
            };
            let applied = {
                let mut txn = state.doc.transact_mut();
                txn.apply_update(update)
            };
            if applied.is_err() {
                release_total(charge);
                return Err(Error::bad("invalid_update"));
            }
            if state.doc.transact().has_missing_updates() {
                // A dependency shape the pre-check cannot see (cross-client origin): the
                // update integrated as pending, so memory and storage would diverge if any
                // successor were later stored. That internal divergence poisons the room;
                // the orphan itself is still neither stored nor broadcast.
                release_total(charge);
                self.poison();
                return Err(reset());
            }
            if seed && state.doc.transact().state_vector().is_empty() {
                release_total(charge);
                return Err(Error(StatusCode::CONFLICT, "invalid_seed"));
            }
            state.size += payload.len();
            state.charged += charge;
            let (done, stored) = oneshot::channel();
            slot.send(Job {
                op,
                user,
                connection,
                payload: payload.to_vec(),
                block_estimate,
                done,
            });
            stored
        };
        stored.await.unwrap_or_else(|_| Err(reset()))
    }

    /// Fold the stored log into a snapshot. The snapshot is encoded under the lock but written
    /// without it, so editors are not blocked by the database while it is stored.
    async fn compact(&self, app: &App) {
        // One compaction at a time per room (writer-triggered and drop-triggered alike).
        let _serial = self.compact_lock.lock().await;
        let (seq, count, bytes, estimate, snapshot) = {
            let state = self.state.lock().await;
            // A reset room's memory may hold what storage does not: never fold it into a snapshot.
            if state.since_compaction == 0 || self.poisoned.load(Ordering::Acquire) {
                return;
            }
            let snapshot = state
                .doc
                .transact()
                .encode_state_as_update_v1(&StateVector::default());
            (
                state.seq,
                state.since_compaction,
                state.bytes_since_compaction,
                state.estimate_since_compaction,
                snapshot,
            )
        };
        // Revalidate generation, poisoning and the stored sequence just before persisting:
        // anything that moved on (a newer writer batch, a poison, a successor room's epoch)
        // abandons this compaction instead of folding a stale snapshot over newer state.
        {
            let state = self.state.lock().await;
            if self.poisoned.load(Ordering::Acquire)
                || state.seq != seq
                || !epoch_current(self.node, self.generation)
            {
                return;
            }
        }
        match persistence::compact(app, self.node, seq, &snapshot).await {
            Ok(()) => {
                let mut state = self.state.lock().await;
                state.since_compaction = state.since_compaction.saturating_sub(count);
                state.bytes_since_compaction = state.bytes_since_compaction.saturating_sub(bytes);
                state.estimate_since_compaction =
                    state.estimate_since_compaction.saturating_sub(estimate);
                // The reservation now covers the snapshot plus whatever remains uncompacted.
                let desired =
                    snapshot.len() + state.bytes_since_compaction + state.estimate_since_compaction;
                let total = &registry().bytes;
                if desired >= state.charged {
                    total.fetch_add(desired - state.charged, Ordering::AcqRel);
                } else {
                    total.fetch_sub(state.charged - desired, Ordering::AcqRel);
                }
                state.charged = desired;
                state.size = snapshot.len() + state.bytes_since_compaction;
            }
            // The log is intact; compaction is retried later.
            Err(error) => {
                tracing::warn!(node = %self.node, ?error, "collaboration compaction failed")
            }
        }
    }

    /// Mark memory/storage divergence: unregister the room, stop its writer (which drains
    /// the queue failing pending jobs) and fence successors until that writer has finished.
    /// The broadcast channel itself closes when the last member holding this room drops it;
    /// members also notice the flag on their recheck tick.
    fn poison(&self) {
        if self.poisoned.swap(true, Ordering::Release) {
            return;
        }
        let mut rooms = registry().rooms.lock().unwrap_or_else(|e| e.into_inner());
        if rooms
            .get(&self.node)
            .is_some_and(|open| std::ptr::eq(Arc::as_ptr(open), self))
        {
            rooms.remove(&self.node);
        }
        drop(rooms);
        self.stop.notify_one();
        self.stop.notify_waiters();
    }

    /// The text of a root text type, for tests and diagnostics.
    pub async fn text(&self, name: &str) -> String {
        use yrs::GetString;
        let state = self.state.lock().await;
        let text = state.doc.get_or_insert_text(name);
        text.get_string(&state.doc.transact())
    }
}

/// Store a batch. Every job's payload is already in memory, so storage must end up with all of
/// it: an exact retry is skipped, but different content under a known operation id (a client
/// reusing someone else's id, or a retry already folded into a snapshot) is stored again under a
/// new server-chosen id, so memory, the log and what members receive never diverge.
async fn store(app: &App, node: Uuid, jobs: &mut [Job]) -> Result<Vec<persistence::Appended>> {
    let mut stored = Vec::with_capacity(jobs.len());
    for range in byte_chunks(jobs.iter().map(|job| job.payload.len())) {
        stored.extend(store_chunk(app, node, &mut jobs[range]).await?);
    }
    Ok(stored)
}

/// Consecutive ranges whose payloads add up to at most `BATCH_BYTES` (one larger payload gets a
/// range of its own), so one statement never carries more than a frame's worth of data.
fn byte_chunks(sizes: impl Iterator<Item = usize>) -> Vec<std::ops::Range<usize>> {
    let mut chunks = Vec::new();
    let (mut start, mut bytes, mut end) = (0, 0, 0);
    for (i, size) in sizes.enumerate() {
        if i > start && bytes + size > BATCH_BYTES {
            chunks.push(start..i);
            (start, bytes) = (i, 0);
        }
        bytes += size;
        end = i + 1;
    }
    if end > start {
        chunks.push(start..end);
    }
    chunks
}

async fn store_chunk(
    app: &App,
    node: Uuid,
    jobs: &mut [Job],
) -> Result<Vec<persistence::Appended>> {
    let pending = |index: &[usize], jobs: &[Job]| -> Vec<(Uuid, Uuid, usize)> {
        index
            .iter()
            .map(|&i| (jobs[i].op, jobs[i].user, i))
            .collect()
    };
    let batch: Vec<persistence::Pending> = jobs
        .iter()
        .map(|job| persistence::Pending {
            op: job.op,
            user: job.user,
            payload: &job.payload,
        })
        .collect();
    let mut stored = persistence::append_batch(app, node, &batch).await?;
    drop(batch);
    let reused: Vec<usize> = (0..jobs.len()).filter(|&i| !stored[i].same).collect();
    if !reused.is_empty() {
        tracing::warn!(%node, count = reused.len(), "collaboration operation id reused with different content");
        for &i in &reused {
            jobs[i].op = Uuid::new_v4();
        }
        let rows = pending(&reused, jobs);
        let batch: Vec<persistence::Pending> = rows
            .iter()
            .map(|&(op, user, i)| persistence::Pending {
                op,
                user,
                payload: &jobs[i].payload,
            })
            .collect();
        let again = persistence::append_batch(app, node, &batch).await?;
        for (&i, appended) in reused.iter().zip(again) {
            stored[i] = appended;
        }
    }
    Ok(stored)
}

/// The room's single writer: stores queued updates in batches, then acknowledges them.
/// Signals `done`/`finished` on every exit path so a successor room can be fenced until this
/// writer is gone.
async fn write(
    app: App,
    node: Uuid,
    room: Weak<Room>,
    mut queue: mpsc::Receiver<Job>,
    generation: u64,
    done: Arc<Notify>,
    finished: Arc<AtomicBool>,
) {
    write_inner(app, node, &room, &mut queue, generation).await;
    finished.store(true, Ordering::Release);
    done.notify_one();
    done.notify_waiters();
}

async fn write_inner(
    app: App,
    node: Uuid,
    room: &Weak<Room>,
    queue: &mut mpsc::Receiver<Job>,
    generation: u64,
) {
    let mut jobs = Vec::with_capacity(BATCH);
    loop {
        // Hold the room only briefly: keeping it alive across the receive would keep the
        // queue sender alive too, and this writer would never see the room empty out.
        let (stop, poisoned) = match room.upgrade() {
            Some(room) => (room.stop.clone(), room.poisoned.load(Ordering::Acquire)),
            None => return,
        };
        if poisoned || !epoch_current(node, generation) {
            while let Ok(job) = queue.try_recv() {
                let _ = job.done.send(Err(reset()));
            }
            return;
        }
        // Ends when the room is dropped (its sender with it) or when poison stops the writer.
        let received = tokio::select! {
            biased;
            _ = stop.notified() => {
                while let Ok(job) = queue.try_recv() {
                    let _ = job.done.send(Err(reset()));
                }
                return;
            }
            received = queue.recv_many(&mut jobs, BATCH) => received,
        };
        if received == 0 {
            return;
        }
        let Some(room) = room.upgrade() else {
            return;
        };
        {
            let result = store(&app, node, &mut jobs).await;
            let stored = match result {
                Ok(stored) => stored,
                Err(error) => {
                    // Memory now holds updates storage may not: members reload from storage.
                    tracing::error!(%node, ?error, "collaboration log write failed");
                    room.poison();
                    queue.close();
                    for job in jobs.drain(..) {
                        let _ = job.done.send(Err(reset()));
                    }
                    while let Some(job) = queue.recv().await {
                        let _ = job.done.send(Err(reset()));
                    }
                    return;
                }
            };
            let due = {
                let mut state = room.state.lock().await;
                for (appended, job) in stored.iter().zip(&jobs) {
                    if !appended.duplicate {
                        state.seq = state.seq.max(appended.seq);
                        state.since_compaction += 1;
                        state.bytes_since_compaction += job.payload.len();
                        state.estimate_since_compaction += job.block_estimate;
                    }
                }
                state.since_compaction >= COMPACT_UPDATES
                    || state.bytes_since_compaction >= COMPACT_BYTES
            };
            // One frame per committed batch (exact retries are not sent again), then the acks.
            let fresh: Vec<&Job> = jobs
                .iter()
                .zip(&stored)
                .filter(|(_, appended)| !appended.duplicate)
                .map(|(job, _)| job)
                .collect();
            for group in broadcast_groups(&fresh) {
                match yrs::merge_updates_v1(group.iter().map(|job| &job.payload)) {
                    Ok(merged) => {
                        let ops: Vec<Uuid> = group.iter().map(|job| job.op).collect();
                        let first = group[0].connection;
                        let from = if group.iter().all(|job| job.connection == first) {
                            first
                        } else {
                            Uuid::nil()
                        };
                        let _ = room.channel.send(Broadcast {
                            from,
                            frame: protocol::updates(&ops, &merged).into(),
                        });
                    }
                    // Every update was already integrated, so this cannot happen; members that missed
                    // it would resynchronise on reconnection, so the room is reset to be safe.
                    Err(error) => {
                        tracing::error!(%node, ?error, "collaboration batch merge failed");
                        room.poison();
                    }
                }
            }
            for (job, appended) in jobs.drain(..).zip(stored) {
                let _ = job.done.send(Ok((appended.seq, appended.duplicate)));
            }
            if due {
                room.compact(&app).await;
            }
        }
    }
}

/// Split a batch into consecutive groups whose payloads fit in one client frame.
fn broadcast_groups<'a>(jobs: &[&'a Job]) -> Vec<Vec<&'a Job>> {
    let mut groups: Vec<Vec<&Job>> = Vec::new();
    let mut bytes = 0;
    for &job in jobs {
        let size = 16 + job.payload.len();
        match groups.last_mut() {
            Some(group) if bytes + size <= protocol::MAX_FRAME => group.push(job),
            _ => {
                groups.push(vec![job]);
                bytes = 0;
            }
        }
        bytes += size;
    }
    groups
}

fn busy() -> Error {
    Error(StatusCode::SERVICE_UNAVAILABLE, "server_busy")
}

fn reset() -> Error {
    Error(StatusCode::SERVICE_UNAVAILABLE, "room_reset")
}

/// The last room generation registered for a node and its writer's completion signal.
#[derive(Clone)]
struct Epoch {
    generation: u64,
    done: Arc<Notify>,
    finished: Arc<AtomicBool>,
}

/// Open rooms and connection counts for this process.
pub struct Registry {
    rooms: Mutex<HashMap<Uuid, Arc<Room>>>,
    users: Mutex<HashMap<Uuid, usize>>,
    pub connections: AtomicUsize,
    /// Encoded bytes held by all open rooms (bounded by `MAX_TOTAL`).
    pub bytes: AtomicUsize,
    /// Recent connection attempts per account: (tokens, last refill).
    attempts: Mutex<HashMap<Uuid, (f64, std::time::Instant)>>,
    /// Latest generation per node (fencing: a successor room is opened only after the
    /// previous generation's writer has signalled completion).
    epochs: Mutex<HashMap<Uuid, Epoch>>,
}

pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Registry {
        rooms: Mutex::new(HashMap::new()),
        users: Mutex::new(HashMap::new()),
        connections: AtomicUsize::new(0),
        bytes: AtomicUsize::new(0),
        attempts: Mutex::new(HashMap::new()),
        epochs: Mutex::new(HashMap::new()),
    })
}

fn epoch_current(node: Uuid, generation: u64) -> bool {
    registry()
        .epochs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&node)
        .is_some_and(|epoch| epoch.generation == generation)
}

fn epoch_generation(node: Uuid) -> u64 {
    registry()
        .epochs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&node)
        .map_or(0, |epoch| epoch.generation)
}

/// Wait until the previous generation's writer for `node` has finished (or none ran).
async fn wait_writer_finished(node: Uuid) {
    loop {
        let epoch = registry()
            .epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .cloned();
        match epoch {
            None => return,
            Some(epoch) if epoch.finished.load(Ordering::Acquire) => return,
            Some(epoch) => epoch.done.notified().await,
        }
    }
}

/// A member's place in a room; leaving (drop) compacts and closes the room when it empties.
pub struct Membership {
    pub room: Arc<Room>,
    user: Uuid,
    app: App,
}

/// Connections allowed per account and in total, and members per room.
pub const MAX_USER_CONNECTIONS: usize = 16;
pub const MAX_CONNECTIONS: usize = 2_000;

/// Connection attempts per account: a burst of `ATTEMPT_BURST`, then `ATTEMPT_RATE` per second.
/// Each attempt costs several queries and a full document diff, so reconnection loops are bounded.
const ATTEMPT_RATE: f64 = 1.0;
const ATTEMPT_BURST: f64 = 30.0;

/// Count a connection attempt; false when the account is reconnecting too often.
pub fn attempt(user: Uuid) -> bool {
    let now = std::time::Instant::now();
    let mut attempts = registry()
        .attempts
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Forget accounts whose bucket is full again, so the map stays small.
    if attempts.len() > 10_000 {
        attempts.retain(|_, (tokens, last)| {
            *tokens + now.duration_since(*last).as_secs_f64() * ATTEMPT_RATE < ATTEMPT_BURST
        });
    }
    let (tokens, last) = attempts.entry(user).or_insert((ATTEMPT_BURST, now));
    *tokens = (*tokens + now.duration_since(*last).as_secs_f64() * ATTEMPT_RATE).min(ATTEMPT_BURST);
    *last = now;
    if *tokens >= 1.0 {
        *tokens -= 1.0;
        true
    } else {
        false
    }
}

pub async fn join(app: &App, node: Uuid, user: Uuid) -> Result<Membership> {
    let registry = registry();
    {
        let mut users = registry.users.lock().unwrap_or_else(|e| e.into_inner());
        let count = users.entry(user).or_insert(0);
        if *count >= MAX_USER_CONNECTIONS
            || registry.connections.load(Ordering::Acquire) >= MAX_CONNECTIONS
        {
            return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_connections"));
        }
        *count += 1;
        registry.connections.fetch_add(1, Ordering::AcqRel);
    }
    // A room is shared only while it is registered: a member that raced with the last one leaving
    // (which unregisters it) retries, so two rooms never hold the same document.
    loop {
        let existing = registry
            .rooms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .cloned();
        let room = match existing {
            Some(room) if !room.poisoned.load(Ordering::Acquire) => room,
            _ => {
                // Fencing: never open a successor room while the previous generation's
                // writer may still store its queued batch.
                wait_writer_finished(node).await;
                let done = Arc::new(Notify::new());
                let finished = Arc::new(AtomicBool::new(false));
                let generation = epoch_generation(node) + 1;
                match Room::open(app, node, generation).await {
                    Ok((opened, jobs)) => {
                        let mut rooms = registry.rooms.lock().unwrap_or_else(|e| e.into_inner());
                        // Another member may have opened it meanwhile: keep the first.
                        match rooms.get(&node) {
                            Some(first) if !first.poisoned.load(Ordering::Acquire) => {
                                finished.store(true, Ordering::Release);
                                done.notify_one();
                                first.clone()
                            }
                            _ => {
                                if rooms.get(&node).is_some() {
                                    rooms.remove(&node);
                                }
                                let room = Arc::new(opened);
                                rooms.insert(node, room.clone());
                                drop(rooms);
                                registry
                                    .epochs
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(
                                        node,
                                        Epoch {
                                            generation,
                                            done: done.clone(),
                                            finished: finished.clone(),
                                        },
                                    );
                                tokio::spawn(write(
                                    app.clone(),
                                    node,
                                    Arc::downgrade(&room),
                                    jobs,
                                    generation,
                                    done,
                                    finished,
                                ));
                                room
                            }
                        }
                    }
                    Err(error) => {
                        release_user(user);
                        return Err(error);
                    }
                }
            }
        };
        if room.members.fetch_add(1, Ordering::AcqRel) >= MAX_MEMBERS {
            room.members.fetch_sub(1, Ordering::AcqRel);
            release_user(user);
            return Err(Error(StatusCode::TOO_MANY_REQUESTS, "room_full"));
        }
        let registered = registry
            .rooms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .is_some_and(|open| Arc::ptr_eq(open, &room));
        if registered && !room.poisoned.load(Ordering::Acquire) {
            return Ok(Membership {
                room,
                user,
                app: app.clone(),
            });
        }
        room.members.fetch_sub(1, Ordering::AcqRel);
    }
}

fn release_user(user: Uuid) {
    let registry = registry();
    let mut users = registry.users.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(count) = users.get_mut(&user) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            users.remove(&user);
        }
    }
    registry.connections.fetch_sub(1, Ordering::AcqRel);
}

impl Drop for Membership {
    fn drop(&mut self) {
        release_user(self.user);
        if self.room.members.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let room = self.room.clone();
        let app = self.app.clone();
        tokio::spawn(async move {
            if room.members.load(Ordering::Acquire) != 0 {
                return;
            }
            room.compact(&app).await;
            let mut rooms = registry().rooms.lock().unwrap_or_else(|e| e.into_inner());
            if room.members.load(Ordering::Acquire) == 0
                && rooms
                    .get(&room.node)
                    .is_some_and(|open| Arc::ptr_eq(open, &room))
            {
                rooms.remove(&room.node);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{COLORS, free_color};

    #[test]
    fn each_person_gets_a_colour_no_one_present_has() {
        assert_eq!(free_color([].into_iter()), 0);
        assert_eq!(free_color([0, 1].into_iter()), 2);
        assert_eq!(free_color([1].into_iter()), 0);
        // Beyond the palette, the least repeated colour.
        let all: Vec<usize> = (0..COLORS.len()).chain([0]).collect();
        assert_eq!(free_color(all.into_iter()), 1);
    }
}
