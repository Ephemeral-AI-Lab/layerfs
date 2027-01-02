//! Unchanged representation selection and lane group limits.
use super::super::{
    prepare::{deferred::Waiting, source::WaveSource},
    publish::seal::Member,
    state::State,
    SaveProfile,
};
use crate::{
    encoding::{
        delta::{
            candidates::signature,
            record::{prefix_cannot_win, HEADER_BYTES},
            select::{acquires, prepare_full, select_after_trial, SelectInput},
        },
        encode_prefix, raw_payload, EncodedRecord,
    },
    error::{StorageError, StorageResult},
    location::Source,
    pack::{assemble, layout::PackLane},
    policy::{GROUP_CANONICAL_BYTES_LIMIT, GROUP_TARGET},
    save::select::counters::LocateSite,
};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
impl State<'_> {
    /// Selects and places one new object. A `held` one waited until this Save
    /// published its base, its ring proposal (`save/deferred.rs`), which is
    /// then tried after the declared candidates as the ring's proposal would be.
    pub(crate) fn offer(
        &mut self,
        object: &FinalizedObject,
        held: Option<Waiting>,
    ) -> StorageResult<()> {
        let (base, kept) = held.unzip();
        let storage = self.storage;
        let site = storage.source.locate_site(LocateSite::Reference);
        for reference in object.references() {
            if !self.packer.holds(*reference)
                && self
                    .storage
                    .source
                    .location(*reference, i64::MAX)?
                    .is_none()
            {
                return Err(StorageError::MissingDependency {
                    object: object.id(),
                    reference: *reference,
                });
            }
        }
        drop(site);
        let mut advisory: Vec<ObjectId> = object.predecessors().ids().collect();
        let declared = advisory.len();
        advisory.extend(base);
        self.packer
            .flush_if_contains(&advisory, &mut self.next_pack, self.pack_end)?;
        // From here on a sealed record may be this one's base.
        self.check_noted(&[])?;
        let mut physical_candidates = advisory.clone();
        let mut full = match kept {
            Some(record) => Some(record),
            None => self.take_ahead(object.id())?,
        };
        let mut ring_lost = false;
        let sig = if PackLane::for_role(object.role()) == PackLane::WholeFile {
            let sig = signature(raw_payload(object.canonical(), object.role())?);
            // An unloaded ring means this Save has inserted nothing, so what it
            // would propose is no object pending here; selection loads it if
            // its fallback needs it (#352 record 034, S1-b).
            let mut proposed = match self.candidates.needs_load() || base.is_some() {
                true => None,
                false => self.candidates.propose(object.id(), &sig),
            };
            // A proposal this Save still holds would be sealed and published
            // below before selection may use it. When no PREFIX record can beat
            // the payload's FULL record, selection answers FULL whatever the
            // base, so the proposal is dropped instead of publishing one wave
            // per similar file (layerfs-project #67). The FULL record is
            // prepared once and handed to selection.
            if proposed.is_some_and(|id| self.packer.holds(id)) {
                let record = match full.take() {
                    Some(record) => record,
                    None => prepare_full(
                        object.canonical(),
                        object.role(),
                        &self.storage.capacities(),
                        &mut self.compression,
                        &mut self.profile,
                    )?,
                };
                if prefix_cannot_win(record.lane, record.record.len())
                    || self.declared_acquired(object.role(), &advisory[..declared])?
                {
                    // A declared candidate selection acquires is tried before
                    // the ring, which it then never asks (#810).
                    proposed = None;
                } else if let Some(id) = proposed {
                    // A base this Save stored FULL and still keeps is tried
                    // here, before anything is published (#810). A losing
                    // trial needs no base: FULL is stored now. A winning one
                    // holds the object until the wave's own publication has
                    // published the base.
                    match self.pending_trial(object, id, &record)? {
                        Some(false) => {
                            proposed = None;
                            ring_lost = true;
                        }
                        Some(true) if self.deferred.has_room(object) => {
                            self.deferred.hold(object, (id, record));
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                full = Some(record);
            }
            let mut needed = advisory.clone();
            needed.extend(proposed);
            physical_candidates.extend(proposed);
            self.packer.seal_pending(
                &needed,
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
            // A proposal the packer holds is answered from it, and from the
            // Store only once this Save published it (#414): locating it now
            // would find nothing.
            if let Some(id) = proposed.filter(|id| !self.packer.holds(*id)) {
                // The ring locators answer it; the ring's entries of earlier
                // Saves are located once, together, once enough proposals
                // missed to pay for it (`Fetch::ring_fill_due`).
                if storage.source.ring_needs_fill(&id) {
                    let earlier: Vec<_> = self
                        .candidates
                        .earlier_entries()
                        .into_iter()
                        .filter(|id| !self.packer.holds(*id))
                        .collect();
                    if storage.source.ring_fill_due(earlier.len()) {
                        let _site = storage.source.locate_site(LocateSite::Ring);
                        storage.source.fill_ring(&earlier)?;
                    }
                }
                let _site = storage.source.locate_site(LocateSite::Proposal);
                self.storage.source.locate(&[id])?;
            }
            Some(sig)
        } else {
            None
        };
        // A pending base is sent before selection charges its chain cost.
        // A captured wave is only sent here: a concurrent winner may carry a
        // deeper PREFIX chain than this producer's private copy, which is
        // checked before the record chosen now is sent (`note_base`). An inode
        // leaf's program copies from the stored body itself, which differs
        // from winner to winner, so it waits where a program would win
        // (`select_pooled`).
        if physical_candidates
            .iter()
            .any(|id| self.packer.location(*id).is_some())
        {
            self.flush_signatures()?;
            self.register_ready(false)?;
        }
        // Only now, after the check and every send above: a landing or a record
        // stored again may have dropped it (`Trials::forget`).
        let trial = self.take_trial(object)?;
        let capacities = self.storage.capacities();
        let site = storage.source.locate_site(LocateSite::Selection);
        let record = if object.role() == ObjectRole::InodeLeaf {
            self.select_pooled(object, &advisory)?
        } else {
            let view = WaveSource {
                fetch: &self.storage.source,
                packer: &self.packer,
                signatures: &self.signatures,
                values: &self.values,
            };
            let mut input = SelectInput {
                connection: &view,
                capacities: &capacities,
                candidates: &mut self.candidates,
                depths: &mut self.depths,
                losing: &mut self.losing,
                packs: &mut self.packs,
                pool: &mut self.pool,
                decode: &mut self.decode,
                chain: &mut self.chain,
                chain_total: &mut self.chain_total,
                signature: sig,
                full,
                counters: &mut self.delta,
                profile: &mut self.profile,
            };
            let mut chosen = select_after_trial(
                &mut input,
                object.id(),
                object.canonical(),
                object.role(),
                &advisory,
                &mut self.compression,
                ring_lost,
                trial,
            )?;
            // Rule (b) (#310): when a chunk would be stored FULL (depth 0),
            // probe the in-memory independent-chunk similarity ring for a
            // shallow base (depth <= min(MAX_SIMILARITY_DEPTH, policy)) outside
            // the publication lane. Note: pre-publication ring insertion means
            // an aborted Save or lost race can leave a hint until eviction;
            // readers remain exact because selection validates the resolved base.
            if object.role() == ObjectRole::Chunk
                && chosen.base.is_none()
                && capacities.chunk_delta_max_depth > 0
                && !prefix_cannot_win(chosen.lane, chosen.record.len())
                && self.chunk_sim_mode
                    != crate::encoding::delta::chunk_index::ChunkSimilarityMode::Off
            {
                if let Some(chunk_ring) = self.chunk_index.as_mut() {
                    let raw = raw_payload(object.canonical(), object.role())?;
                    let chunk_sig = self.chunk_sim_mode.signature(raw);
                    let proposed = if chunk_ring.is_empty() {
                        None
                    } else {
                        chunk_ring.find(object.id(), &chunk_sig).filter(|id| {
                            !self.packer.holds(*id) && !self.storage.source.held_has(id)
                        })
                    };
                    let mut sim_won = false;
                    if let Some(base_id) = proposed {
                        let depth_cap = crate::encoding::delta::chunk_index::MAX_SIMILARITY_DEPTH
                            .min(capacities.chunk_delta_max_depth);
                        let mut sim_cap = capacities;
                        sim_cap.chunk_delta_max_depth = depth_cap.saturating_sub(1);
                        let sim_view = WaveSource {
                            fetch: &self.storage.source,
                            packer: &self.packer,
                            signatures: &self.signatures,
                            values: &self.values,
                        };
                        let loc = {
                            let _site = self.storage.source.locate_site(LocateSite::Proposal);
                            sim_view.location(base_id, i64::MAX)?
                        };
                        if let Some(base_loc) = loc.filter(|l| l.role == ObjectRole::Chunk) {
                            chunk_ring.counters.trials += 1;
                            let mut sim_chain =
                                crate::encoding::delta::read::ChainCounters::default();
                            let mut resolver = crate::encoding::delta::read::Resolver::new(
                                &sim_view,
                                i64::MAX,
                                &sim_cap,
                                crate::encoding::delta::read::BodyCaches {
                                    packs: &mut self.packs,
                                    pool: &mut self.pool,
                                },
                                &mut self.groups,
                                &mut self.decode,
                                &mut sim_chain,
                            );
                            let resolved = match resolver.resolve_dependency(base_loc.object_id) {
                                Ok(pair) => Some(pair),
                                Err(StorageError::Integrity(
                                    crate::encoding::limits::PAYLOAD_DEPTH
                                    | crate::encoding::limits::PAYLOAD_CANONICAL
                                    | crate::encoding::limits::PAYLOAD_ENCODED,
                                ))
                                | Err(StorageError::ObjectMissing(_)) => {
                                    chunk_ring.counters.depth_rejected += 1;
                                    None
                                }
                                Err(err) => return Err(err),
                            };
                            if let Some((base_bytes, _)) = resolved {
                                let depth = sim_chain.max_depth as u8;
                                if depth < depth_cap {
                                    let base_raw = raw_payload(&base_bytes, ObjectRole::Chunk)?;
                                    let prefix = encode_prefix(
                                        object.canonical(),
                                        ObjectRole::Chunk,
                                        base_id,
                                        base_raw,
                                        &sim_cap,
                                        &mut self.compression,
                                        &mut self.profile,
                                    )?;
                                    self.delta.trials = self.delta.trials.saturating_add(1);
                                    let next_canonical = sim_chain
                                        .canonical_bytes
                                        .saturating_add(object.canonical_len() as u64);
                                    let next_encoded = sim_chain
                                        .encoded_bytes
                                        .saturating_add(prefix.charged_width() as u64);
                                    let fits_budget = next_canonical
                                        <= capacities.chain_canonical_limit
                                        && next_encoded <= capacities.chain_encoded_limit;
                                    let shorter = prefix.record.len() < chosen.record.len();
                                    let over_half = shorter
                                        && self.chunk_sim_mode.enforces_rebased_half_rule()
                                        && !crate::encoding::delta::select::rebased_delta_kept(
                                            prefix.record.len(),
                                            chosen.record.len(),
                                        );
                                    if !fits_budget {
                                        chunk_ring.counters.depth_rejected += 1;
                                        self.delta.work_exceeded =
                                            self.delta.work_exceeded.saturating_add(1);
                                    } else if over_half {
                                        self.delta.rebased_full =
                                            self.delta.rebased_full.saturating_add(1);
                                        self.delta.full_losses =
                                            self.delta.full_losses.saturating_add(1);
                                    } else if shorter {
                                        let saved =
                                            chosen.record.len().saturating_sub(prefix.record.len())
                                                as u64;
                                        let new_depth = depth.saturating_add(1);
                                        chunk_ring.counters.wins += 1;
                                        chunk_ring.counters.saved_bytes += saved;
                                        self.depths.record(
                                            object.id(),
                                            crate::encoding::delta::select::ChainCost {
                                                depth: new_depth,
                                                canonical: next_canonical,
                                                encoded: next_encoded,
                                            },
                                        );
                                        self.delta.note_depth(ObjectRole::Chunk, new_depth);
                                        self.delta.prefix_selected =
                                            self.delta.prefix_selected.saturating_add(1);
                                        let mut won = prefix;
                                        won.depth = new_depth;
                                        chosen = won;
                                        sim_won = true;
                                    } else {
                                        self.delta.full_losses =
                                            self.delta.full_losses.saturating_add(1);
                                    }
                                } else {
                                    chunk_ring.counters.depth_rejected += 1;
                                }
                            }
                        }
                    }
                    if !sim_won {
                        chunk_ring.insert(object.id(), chunk_sig);
                    }
                }
            }
            chosen
        };
        drop(site);
        // Every record with a base passes here (`save/publish/backstop.rs`). A base
        // of this Save's own that is not stored yet is noted, and the record
        // checked before it is sent; a leaf waited for its base above.
        let mut measured = None;
        match record.base {
            Some(base) if object.role() != ObjectRole::InodeLeaf && self.unstored(base) => {
                self.note_base(object.id(), base);
                if self.packer.holds(base) {
                    self.packer.seal_pending(
                        &[base],
                        &mut self.compression,
                        &mut self.next_pack,
                        self.pack_end,
                    )?;
                    // The index rows wait for a later publication: this object
                    // may have one by now, and it is not placed yet.
                    self.register_ready(false)?;
                }
                if record.depth == 0 {
                    return Err(StorageError::Integrity("delta chain not counted"));
                }
            }
            Some(base) => {
                self.check_base(base)?;
                measured = self.base_place(base)?;
                if record.depth == 0 {
                    return Err(StorageError::Integrity("delta chain not counted"));
                }
            }
            None => {}
        }
        let lane = record.lane;
        // Carried to the Commit's next reader without a read-back only when it
        // stands on the Store's own representations: the chain memo holds
        // them all, and this Save has no unpublished copy of the base
        // (`Storage::carrying_pages`).
        let stored = |base: ObjectId| self.pool.remembers(&base) && !self.unstored(base);
        if record.base.is_none_or(stored) {
            self.resolved.settle(object.id());
        }
        // A whole-file object stored FULL may be the next similar file's ring
        // proposal while it is still unpublished; its bytes are kept for that
        // trial (`pending_trial`).
        if lane == PackLane::WholeFile && record.base.is_none() {
            self.stored_full
                .keep(object.id(), object.canonical(), 0, false);
        }
        let mut references = object.references().to_vec();
        references.extend(record.base);
        references.sort_unstable();
        references.dedup();
        let member = Member {
            id: object.id(),
            role: object.role(),
            length: object.canonical_len(),
            references,
            base: record.base,
            measured,
            depth: record.depth,
        };
        self.append(record, member)
    }

    /// Appends one selected record to its lane's open group, sealing the
    /// group first when the record would pass its limits.
    pub(crate) fn append(&mut self, record: EncodedRecord, member: Member) -> StorageResult<()> {
        let capacities = self.storage.capacities();
        let lane = record.lane;
        let body = assemble::framed_length(std::slice::from_ref(&record.record))?;
        let body_limit = crate::encoding::lane_body_limit(lane, &capacities);
        if body > body_limit && lane != PackLane::Singleton {
            return Err(StorageError::CapacityExceeded {
                what: "owner.record_body",
                limit: body_limit as u64,
                actual: body as u64,
            });
        }
        let group = self.packer.group(lane);
        let occupied = !group.records.is_empty();
        if occupied
            && (lane == PackLane::Singleton
                || assemble::framed_group_length(
                    group.records.len() + 1,
                    group.payload + record.record.len(),
                )? > GROUP_TARGET
                || group.canonical.saturating_add(member.length)
                    > GROUP_CANONICAL_BYTES_LIMIT as usize)
        {
            self.packer.seal(
                lane,
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
        }
        self.packer.push(lane, record.record, member)?;
        if lane == PackLane::Singleton {
            self.packer.seal(
                lane,
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
        }
        Ok(())
    }

    /// Whether this Save's one trial of `object` against `base`, an object
    /// it stored FULL and has not published, would keep the PREFIX record
    /// rather than `full`; `None` when that is not decided here.
    ///
    /// The trial is the one selection would run once `base` was published: a
    /// FULL base is its own chain root at depth zero, so no re-basing applies,
    /// and the PREFIX record is kept only when it is shorter than `full`. A
    /// base whose bytes are no longer kept, a role without payload deltas, or
    /// a pair near a chain budget is not decided here: it is published first,
    /// as before. A losing trial stores FULL with no publication. A concurrent
    /// Save that publishes the same base first with a deeper chain could only
    /// have re-based that trial onto another root; FULL is then stored without
    /// it. A winning trial runs again once the base is published, against
    /// whatever representation won, under the same depth and work budgets.
    fn pending_trial(
        &mut self,
        object: &FinalizedObject,
        base: ObjectId,
        full: &EncodedRecord,
    ) -> StorageResult<Option<bool>> {
        let capacities = self.storage.capacities();
        if capacities.delta_depth_for_role(object.role()) == 0 {
            return Ok(None);
        }
        let Some(canonical) = self.stored_full.get(base) else {
            return Ok(None);
        };
        let chained = (canonical.len() + object.canonical_len() + HEADER_BYTES) as u64;
        if chained > capacities.chain_canonical_limit || chained > capacities.chain_encoded_limit {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let prefix = encode_prefix(
            object.canonical(),
            object.role(),
            base,
            raw_payload(&canonical, object.role())?,
            &capacities,
            &mut self.compression,
            &mut self.profile,
        );
        SaveProfile::charge(&mut self.profile.delta_ns, started);
        Ok(Some(prefix?.record.len() < full.record.len()))
    }

    /// True when selection of a `role` object will acquire one of its
    /// declared candidates `advisory`, all of them published before this
    /// Save, so it never asks the similarity ring.
    ///
    /// The probe is selection's own (`encoding::delta::select::acquires`) on
    /// the same view, with its outcome counts discarded: selection counts
    /// them when it probes again. A declared candidate this Save still holds
    /// is not decided here.
    fn declared_acquired(
        &mut self,
        role: ObjectRole,
        advisory: &[ObjectId],
    ) -> StorageResult<bool> {
        if advisory.is_empty() || advisory.iter().any(|id| self.packer.holds(*id)) {
            return Ok(false);
        }
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let capacities = self.storage.capacities();
        let mut counters = crate::encoding::delta::select::DeltaCounters::default();
        let mut input = SelectInput {
            connection: &view,
            capacities: &capacities,
            candidates: &mut self.candidates,
            depths: &mut self.depths,
            losing: &mut self.losing,
            packs: &mut self.packs,
            pool: &mut self.pool,
            decode: &mut self.decode,
            chain: &mut self.chain,
            chain_total: &mut self.chain_total,
            signature: None,
            full: None,
            counters: &mut counters,
            profile: &mut self.profile,
        };
        acquires(&mut input, role, advisory)
    }
}
