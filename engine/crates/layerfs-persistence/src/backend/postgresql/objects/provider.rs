//! Bounded pack publication, reads and allocation over one PostgreSQL session.
use super::super::metadata::chains::Joined;
use super::super::session::{
    connection::Session,
    transaction::{Mode, Transaction},
};
use crate::{publication, storage::metadata, FirstRead, SqlWork};
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::{InodeValueRow, LocatedChains, LocatedObject, SignatureRow},
    port::*,
    StoragePolicy,
};
use std::sync::Arc;

/// Application-owned bounded physical persistence over a PostgreSQL Store.
pub struct PostgresStorage {
    pub(crate) session: Arc<Session>,
    /// The binding key the open's check read (#819 P-B: a held session's
    /// readiness check compares it again).
    pub(crate) binding: Vec<u8>,
    /// On a publication peer, the Save's hold on it (#342): dropping this
    /// handle closes the peer and frees its place. `None` on the writer.
    pub(crate) _lease: Option<super::super::session::publication::PublicationLease>,
}

/// The ids `batch` gives back, if it holds nothing else.
fn only_ids(batch: &Publication) -> Option<(u32, usize)> {
    let nothing = batch.packs.is_empty()
        && batch.objects.is_empty()
        && batch.inode_values.is_empty()
        && batch.signatures.is_empty();
    batch.release_ordinals.filter(|_| nothing)
}

impl PostgresStorage {
    /// Whether the session's open read the catalog generation, which a
    /// transaction sent as one message is fenced with (`session::alone`).
    fn generation_known(&self) -> bool {
        self.session
            .incarnation
            .load(std::sync::atomic::Ordering::SeqCst)
            != 0
    }
    // A real read transaction pins the catalog until the remote GET ends.
    // The swap's ACCESS EXCLUSIVE lock conflicts with that reader.
    fn pack_read<T>(
        &self,
        call: impl FnOnce(&Transaction<'_>) -> Result<T, PersistenceError>,
    ) -> Result<T, PersistenceError> {
        if self.session.settings.blobs.is_some() {
            self.session.run(false, call)
        } else {
            self.session.read_immutable(call)
        }
    }
    fn hybrid_groups(
        &self,
        reads: &[GroupRead],
        classified: bool,
    ) -> Result<Vec<Result<GroupReadAnswer, PersistenceError>>, PersistenceError> {
        use layerfs_storage::location::PackDomain;
        let store = self
            .session
            .settings
            .blobs
            .as_ref()
            .ok_or(PersistenceError::Malformed)?;
        let mut out = Vec::with_capacity(reads.len());
        // Keep adjacent inline reads on their existing batched path.
        for run in reads.chunk_by(|a, b| a.pack.domain == b.pack.domain) {
            if run[0].pack.domain == PackDomain::Metadata {
                if classified {
                    let mut rows = Vec::new();
                    self.read_groups_classified(run, &mut rows)?;
                    out.extend(rows)
                } else {
                    let mut rows = Vec::new();
                    self.read_groups(run, &mut rows)?;
                    out.extend(rows.into_iter().map(Ok));
                }
                continue;
            }
            self.pack_read(|tx| {
                let ids: Vec<_> = run.iter().map(|r| r.pack.pack_id).collect();
                let sql = format!(
                    "SELECT pack_id,domain,digest,length FROM {}.pack WHERE pack_id=ANY($1::bigint[])",
                    tx.schema
                );
                let mut found = std::collections::HashMap::new();
                for row in tx.typed(&sql, &[&ids], 8 * ids.len() as u64)? {
                    let row = super::super::session::rows::record_first(&row, 4)?;
                    let id = row.get::<i64>(0)?;
                    let digest: Vec<u8> = row.get(2)?;
                    let info = crate::backend::seam::pack_info(id,row.get(1)?,&digest,row.get(3)?);
                    found.insert(id,info);
                }
                for r in run {
                    let answer = match found.get(&r.pack.pack_id) {
                        None => Err(PersistenceError::Missing),
                        Some(Ok(info)) if info == &r.pack => store.group(r,classified),
                        _ => Err(PersistenceError::Malformed),
                    };
                    match answer {
                        Ok(_) => out.push(answer),
                        Err(PersistenceError::Missing | PersistenceError::Malformed) if classified => out.push(answer),
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            })?;
        }
        Ok(out)
    }
    fn has_payload(&self, reads: &[GroupRead]) -> bool {
        self.session.settings.blobs.is_some()
            && reads
                .iter()
                .any(|r| r.pack.domain == layerfs_storage::location::PackDomain::Payload)
    }
    fn locate_root_packs(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        joined: Option<Joined<'_, '_>>,
        unpacked: Option<&mut Vec<ObjectId>>,
    ) -> Result<(), PersistenceError> {
        rows.clear();
        chains.chains.clear();
        chains.directories.clear();
        let policy = self.policy()?;
        let incarnation = self
            .session
            .incarnation
            .load(std::sync::atomic::Ordering::Relaxed);
        let kept = (&self.session.chain_packs, incarnation);
        self.session.read_immutable(|tx| {
            super::super::metadata::chains::locate_chains(
                tx, &policy, kept, roots, rows, chains, joined, unpacked,
            )
        })
    }

    /// Conditional payload uploads attempted by this session and its peers.
    pub fn external_puts(&self) -> u64 {
        self.session
            .settings
            .blobs
            .as_ref()
            .map_or(0, |b| b.puts.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Number of external payload reads attempted by this session.
    pub fn external_reads(&self) -> u64 {
        self.session
            .settings
            .blobs
            .as_ref()
            .map_or(0, |b| b.reads.load(std::sync::atomic::Ordering::Relaxed))
    }
    /// Counters of this session's attempted work, read without a query.
    pub fn diagnostics(&self) -> Result<SqlWork, PersistenceError> {
        self.session.diagnostics().map_err(Into::into)
    }
    /// Ends this session's connection from any thread, for good: the call it
    /// is running fails as on a lost connection, and so does every later one.
    /// For a read session whose Workspace closes while the server is silent
    /// (layerfs-project#413); nothing is awaited from the server.
    pub fn stopper(&self) -> impl Fn() + Send + Sync + 'static {
        let stop = self.session.connector.stop.clone();
        move || stop.stop()
    }
    /// Whether this idle session can still serve a mount (#64): it was not
    /// quarantined and its connection still stands, judged locally (#768: a
    /// connection the server closed, by a restart, a terminated backend or
    /// an idle timeout, is seen with no round trip). A connection on which
    /// the server has not answered for at least the selection's
    /// `reader_idle_check_ms` ([`crate::READER_IDLE_CHECK_MS`], 30 s by
    /// default) must also answer an empty query within
    /// [`crate::READER_CHECK_TIMEOUT`] (one round trip, counted). The silence
    /// is the connection's own, counted from the server's last reply, not
    /// the time the reader spent among the idle readers: a Workspace that
    /// read nothing for long before its unmount hands back a silent
    /// connection. A path that ended it without telling the client (reset at
    /// the next packet, or dropped silently, where a read would wait for the
    /// TCP retransmission timeout) is found here, not by the mount's first
    /// read. A session that cannot serve is quarantined and never handed to
    /// a mount; its caller opens a new one. The check runs before any
    /// operation uses the session, so no operation is retried. The mount
    /// reads for itself: a reply kept for an earlier call is forgotten.
    pub fn usable(&self) -> bool {
        let Ok(mut state) = self.session.state.lock() else {
            return false;
        };
        if state.quarantined {
            return false;
        }
        let threshold = u64::from(self.session.settings.reader_idle_check_ms);
        let quiet = state.client.silent() < std::time::Duration::from_millis(threshold);
        state.client.forget_answer();
        let alive = state.client.alive()
            && (quiet || {
                state.work.round_trips += 1;
                state.client.answers(crate::READER_CHECK_TIMEOUT)
            });
        if !alive {
            state.quarantine();
        }
        alive
    }
    /// Whether this idle session (a held read session, or a held writable
    /// service's writer) can serve one more call as the Store its open
    /// checked (#819 P-B): not quarantined, its connection
    /// standing, and the Light check ([`crate::PostgresCheck::Light`]: the
    /// schema and format version, the recorded binding and the catalog id
    /// derived from it), run now in one round trip answered within
    /// [`crate::READER_CHECK_TIMEOUT`] (counted), still matching the open's
    /// binding, catalog generation (`catalog_incarnation`) and policy. A
    /// compaction swap, an upgrade, a schema dropped and initialized again,
    /// a closed or silent connection, or a late answer quarantines it and
    /// its caller opens a new session. With `first`, what the call reads
    /// first, that read goes in the same message when this connection has
    /// prepared its statement. The check alone decides, in its own time: once
    /// it passed, this waits for the read's reply as the call would have, and
    /// the call finds it answered. A session refused here takes the reply
    /// with it, so the call reads it on its new session. Nothing else of the
    /// caller's operation has been sent, so no operation is retried.
    pub fn current(&self, first: Option<&FirstRead>) -> bool {
        let Ok(mut state) = self.session.state.lock() else {
            return false;
        };
        if state.quarantined {
            return false;
        }
        let opened = self
            .session
            .incarnation
            .load(std::sync::atomic::Ordering::SeqCst);
        state.work.round_trips += 1;
        let schema = &self.session.settings.schema;
        let first = first.and_then(|first| state.first(schema, first.statement()));
        let policy = self.session.policy.get();
        let current = opened != 0
            && state.client.alive()
            && super::super::schema::serves_within(
                &mut state.client,
                (schema, &self.binding),
                self.session.settings.blobs.as_ref(),
                crate::READER_CHECK_TIMEOUT,
                first,
                |checked| checked.incarnation == opened && Some(&checked.policy) == policy,
            );
        if !current {
            state.quarantine();
        }
        current
    }
    /// Prepares the writer session's mount admission and owner release
    /// statements in one flight (#768): one round trip when the Store opens,
    /// so neither call prepares one.
    pub fn prepare_mount_writes(&self) -> Result<(), PersistenceError> {
        self.session.prepare_mount_writes().map_err(Into::into)
    }
    /// Prepares what a change of files sends on the writer session in one
    /// flight (#818 W4), so a first file call prepares none of it later.
    pub fn prepare_sdk_writes(&self) -> Result<(), PersistenceError> {
        self.session.prepare_sdk_writes().map_err(Into::into)
    }
    /// Makes this writer session reopen after a quarantine: the next call
    /// outside a held lane opens one new connection and settles what the
    /// closed one left before its own work (`session/reopen.rs`). The Store
    /// service's writer enables it; every other session stays quarantined
    /// until it is dropped. Reopens are counted in [`SqlWork::reopens`].
    pub fn enable_reopen(&self) {
        self.session.enable_reopen();
    }
    /// The server's reported version.
    pub fn server_version(&self) -> &str {
        self.session.server_version.get().map_or("", String::as_str)
    }
}

impl PackPersistence for PostgresStorage {
    /// The frozen policy the open's check read (#63), with no round trip;
    /// read in a transaction only by a session opened without one.
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        if let Some(policy) = self.session.policy.get() {
            return Ok(*policy);
        }
        self.session.run(false, |tx| metadata::policy::read(tx))
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .read_immutable(|tx| metadata::locations::read(tx, ids, out))
    }
    /// Design B (#758): the roots, their lists and their packs in one
    /// statement, then the member packs it did not return in a second, both
    /// autocommit reads of immutable rows (`metadata::chains`).
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        self.locate_root_packs(roots, rows, chains, None, None)
    }
    fn locate_chains_with_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        let joined = Joined {
            resident,
            bodies,
            read: false,
            groups: None,
        };
        self.locate_root_packs(roots, rows, chains, Some(joined), None)
    }
    fn locate_chains_with_all_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
        groups: Option<GroupTaker<'_>>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        let joined = Joined {
            resident,
            bodies,
            read: true,
            groups,
        };
        self.locate_root_packs(roots, rows, chains, Some(joined), None)
    }
    /// The same statements as `locate_chains`; a located root whose pack row
    /// is gone is listed in `unpacked` instead of refusing the call (#818 H5).
    fn locate_chains_each(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        unpacked: &mut Vec<ObjectId>,
    ) -> Result<(), PersistenceError> {
        unpacked.clear();
        self.locate_root_packs(roots, rows, chains, None, Some(unpacked))
    }
    /// Group reads (#758): every read's bytes in one statement per 2 MiB of
    /// returned bytes, through the multi-range `substring` reader
    /// (`objects::read::ranges`): a ranged read's ranges, and a whole read's
    /// body as one range, authenticated against the descriptor it named.
    /// Answers come in request order; an absent pack is `Missing`, whatever
    /// its read takes ([`GroupRead::short`]).
    fn read_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        if self.has_payload(reads) {
            for answer in self.hybrid_groups(reads, false)? {
                out.push(answer?);
            }
            return Ok(());
        }
        let mut rest = reads;
        while !rest.is_empty() {
            let mut bytes = 0;
            let take = rest
                .iter()
                .take_while(|read| {
                    bytes += match read.ranges.is_empty() {
                        true => read.pack.length,
                        false => read.ranges.iter().map(|range| range.length).sum(),
                    };
                    bytes <= layerfs_storage::policy::DEPENDENCY_PACK_CACHE_BYTES
                })
                .count()
                .max(1);
            let requests: Vec<(i64, Vec<PackRange>)> = rest[..take]
                .iter()
                .map(|read| match read.ranges.is_empty() {
                    true => (
                        read.pack.pack_id,
                        vec![PackRange {
                            offset: 0,
                            length: read.pack.length,
                        }],
                    ),
                    false => (read.pack.pack_id, read.ranges.clone()),
                })
                .collect();
            let mut bodies = Vec::new();
            self.session.read_immutable(|tx| {
                super::read::ranges_or_short(tx, &requests, |at| rest[at].short, &mut bodies)
            })?;
            for (read, mut body) in rest[..take].iter().zip(bodies) {
                out.push(match read.ranges.is_empty() {
                    true => GroupReadAnswer::Whole(PersistedPack::authenticate(
                        read.pack,
                        body.pop().ok_or(PersistenceError::Malformed)?,
                    )?),
                    false => GroupReadAnswer::Ranges(body),
                });
            }
            rest = &rest[take..];
        }
        Ok(())
    }
    fn read_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        let mut bytes: usize = 0;
        for read in reads {
            let requested = if read.ranges.is_empty() {
                Some(read.pack.length)
            } else {
                read.ranges
                    .iter()
                    .try_fold(0_usize, |sum, range| sum.checked_add(range.length))
            };
            bytes = requested
                .and_then(|length| bytes.checked_add(length))
                .filter(|bytes| *bytes <= layerfs_storage::policy::GROUP_READ_BYTES)
                .ok_or(PersistenceError::Malformed)?;
        }
        if self.has_payload(reads) {
            *out = self.hybrid_groups(reads, true)?;
            return Ok(());
        }
        let requests = reads
            .iter()
            .map(|read| {
                let ranges = if read.ranges.is_empty() {
                    vec![PackRange {
                        offset: 0,
                        length: read.pack.length,
                    }]
                } else {
                    read.ranges.clone()
                };
                (read.pack.pack_id, ranges)
            })
            .collect::<Vec<_>>();
        let bodies = self
            .session
            .read_immutable(|tx| super::read::classified_ranges(tx, &requests, reads))?;
        out.extend(reads.iter().zip(bodies).map(|(read, body)| {
            let mut body = body?;
            if read.ranges.is_empty() {
                let body = body.pop().ok_or(PersistenceError::Malformed)?;
                PersistedPack::authenticate(read.pack, body).map(GroupReadAnswer::Whole)
            } else {
                Ok(GroupReadAnswer::Ranges(body))
            }
        }));
        Ok(())
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.pack_read(|tx| crate::storage::objects::read(tx, ids, out))
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.pack_read(|tx| super::read::selection(tx, id, plan))
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.pack_read(|tx| super::read::scoped(tx, id, plan))
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .read_immutable(|tx| metadata::values::read(tx, ordinals, out))
    }
    fn inode_values_pair(
        &self,
        ordinals: [&[u32]; 2],
        out: &mut [Vec<InodeValueRow>; 2],
    ) -> Result<bool, PersistenceError> {
        use layerfs_storage::policy::{POOLED_VALUE_CACHE_BYTES, READ_OBJECT_LIMIT};
        const VALUES: usize =
            POOLED_VALUE_CACHE_BYTES / layerfs_content::inode_leaf::INODE_VALUE_BYTES;
        // One packed block per ordinal at worst: in each run, the predecessor
        // either starts at its first ordinal, or replaces that possible start.
        // The existing query caps each body at 4,000 bytes. Allow another 64
        // per row for its fields and wire framing, including malformed replies.
        const _: () =
            assert!(VALUES * (crate::storage::blocks::BODY_LIMIT + 64) < 32 * 1024 * 1024);
        let [first, last] = ordinals;
        if !self.session.paired_immutable_reads
            || self
                .session
                .incarnation
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            || first.len() != READ_OBJECT_LIMIT
            || last.is_empty()
            || last.len() > VALUES - READ_OBJECT_LIMIT
        {
            return Ok(false);
        }
        metadata::values::check_request(first)?;
        metadata::values::check_request(last)?;
        if first.last() >= last.first() {
            return Err(PersistenceError::Malformed);
        }
        out.iter_mut().for_each(Vec::clear);
        self.session.read_immutable(|tx| {
            super::super::metadata::values::inode_values_pair(tx, ordinals, out)
        })?;
        Ok(true)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .read_statement(|tx| metadata::signatures::read(tx, out))
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        // #389 stage B: `UPDATE store_policy ... WHERE id=1 RETURNING ...` is
        // atomic on its own row and generation-fenced under `lock_timeout`;
        // taking `store_lane` here serialized reservations behind publications.
        // When the caller explicitly holds the publication lane (nested write),
        // keep `Mode::Write` so a dead lane connection still refuses the write.
        let reserve = |tx: &Transaction<'_>| metadata::allocation::reserve(tx, request);
        if self.session.admission.held_by_caller().unwrap_or(false) {
            return self.session.run_as(Mode::Write, reserve);
        }
        if !self.generation_known() {
            return self.session.run_as(Mode::Admit, reserve);
        }
        metadata::allocation::reserve_by(request, |packs, ordinals| {
            super::super::metadata::allocation::allocate_alone(&self.session, packs, ordinals)
        })
    }
    /// Every ranged read is a round trip, so a pack up to the pack limit is
    /// taken whole in one statement and kept for the next demands.
    fn whole_pack_bytes(&self) -> usize {
        layerfs_storage::policy::PACK_LIMIT
    }
    /// Every read is a round trip, so the bases this handle published are
    /// fetched in the same group-read wave as provider chains (#758).
    fn batched_chain_reads(&self) -> bool {
        true
    }
    fn captured_locator_generation(&self) -> Option<u64> {
        let generation = self
            .session
            .incarnation
            .load(std::sync::atomic::Ordering::SeqCst);
        (self.session.paired_immutable_reads && generation != 0).then_some(generation)
    }
    /// Each statement is a round trip and a publication costs about seven
    /// of them whatever its size, so PostgreSQL publishes up to 16 MiB at
    /// once (owner decision, layerfs-project #61); SQLite keeps 4 MiB.
    fn publication_bytes(&self) -> u64 {
        layerfs_storage::policy::PUBLICATION_BYTES_MAX
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        Ok((1, pack.body().len() as u64))
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        publication::validate(batch, self.publication_bytes())?;
        let held = self.session.admission.held_by_caller().unwrap_or(false);
        if let (Some((first, count)), true) = (only_ids(batch), self.generation_known() && !held) {
            let first = i64::from(first);
            super::super::metadata::allocation::give_back(&self.session, first, count as i64)?;
            return Ok(Published::default());
        }
        // #389 stage D: no lane row. Pack ids were reserved, so the bodies go
        // by binary COPY with no conflict to meet; locations use schema 7's
        // `UNIQUE (object_id)` with `ON CONFLICT DO NOTHING`. Both commit
        // atomically in one `Mode::Admit` transaction.
        if let Some(store) = &self.session.settings.blobs {
            store.stage(batch, held)?;
        }
        let mode = if held { Mode::Write } else { Mode::Admit };
        self.session.run_as::<_, PersistenceError>(mode, |tx| {
            if !batch.packs.is_empty() {
                super::publish::packs(tx, &batch.packs)?;
            }
            super::publish::rows(tx, batch).map_err(Into::into)
        })
    }

    fn publish_captured(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        publication::validate(batch, self.publication_bytes())?;
        match super::publish_flight::eligible(&self.session, batch)? {
            true => {
                if let Some(store) = &self.session.settings.blobs {
                    store.stage(batch, false)?;
                }
                super::publish_flight::run(&self.session, batch).map_err(Into::into)
            }
            false => self.publish(batch),
        }
    }

    /// A thread that holds the lane publishes inside it, on this session.
    fn publication_peer(
        &self,
    ) -> Result<Option<Arc<dyn layerfs_storage::port::PackPersistence>>, PersistenceError> {
        if self.session.admission.held_by_caller()? {
            return Ok(None);
        }
        let Some(lease) = self.session.publication_lease()? else {
            return Ok(None);
        };
        Ok(Some(Arc::new(PostgresStorage {
            session: Arc::clone(lease.session()),
            binding: self.binding.clone(),
            _lease: Some(lease),
        })))
    }

    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<std::sync::mpsc::Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        publication::validate(batch, self.publication_bytes())?;
        match super::publish_flight::eligible_ordered(&self.session)? {
            true => {
                let after = if let Some(store) = &self.session.settings.blobs {
                    layerfs_storage::port::previous_committed(after)?;
                    store.stage(batch, false)?;
                    None
                } else {
                    after
                };
                super::publish_flight::run_ordered(&self.session, batch, after).map_err(Into::into)
            }
            false => {
                layerfs_storage::port::previous_committed(after)?;
                self.publish(batch)
            }
        }
    }

    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        publication::validate(batch, self.publication_bytes())?;
        match super::publish_flight::eligible(&self.session, batch)? {
            true => {
                if let Some(store) = &self.session.settings.blobs {
                    store.stage(batch, false)?;
                }
                super::publish_flight::run_tail(&self.session, batch).map_err(Into::into)
            }
            false => self.publish(batch),
        }
    }
}
