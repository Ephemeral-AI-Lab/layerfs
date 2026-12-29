//! Seeded filesystem cases and an independent recovery oracle.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
enum EntryShape {
    File(Vec<u8>),
    Link(PathBuf),
    Dir(Vec<u8>),
}

impl EntryShape {
    fn plant(&self, path: &Path) {
        match self {
            Self::File(bytes) => std::fs::write(path, bytes).unwrap(),
            Self::Link(target) => std::os::unix::fs::symlink(target, path).unwrap(),
            Self::Dir(inner) => {
                std::fs::create_dir(path).unwrap();
                std::fs::write(path.join("inner"), inner).unwrap();
            }
        }
    }

    fn assert_at(&self, path: &Path, context: &str) {
        let meta = std::fs::symlink_metadata(path)
            .unwrap_or_else(|e| panic!("{context}: missing {}: {e}", path.display()));
        let ft = meta.file_type();
        match self {
            Self::File(bytes) => {
                assert!(
                    ft.is_file(),
                    "{context}: {} not regular file",
                    path.display()
                );
                assert_eq!(
                    &std::fs::read(path).unwrap(),
                    bytes,
                    "{context}: {} bytes differ",
                    path.display()
                );
            }
            Self::Link(target) => {
                assert!(ft.is_symlink(), "{context}: {} not symlink", path.display());
                assert_eq!(
                    std::fs::read_link(path).unwrap(),
                    *target,
                    "{context}: {} link target differs",
                    path.display()
                );
            }
            Self::Dir(inner) => {
                assert!(
                    ft.is_dir(),
                    "{context}: {} not real directory",
                    path.display()
                );
                assert_eq!(
                    &std::fs::read(path.join("inner")).unwrap(),
                    inner,
                    "{context}: {} inner file differs",
                    path.display()
                );
            }
        }
    }

    fn is_real_dir(&self) -> bool {
        matches!(self, Self::Dir(_))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchClass {
    OwnRegular,
    OwnNonRegular,
    KeepAlways,
    Legacy,
    TmpRegular,
    TmpNonRegular,
}

struct PlantedItem {
    class: ScratchClass,
    shape: EntryShape,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MarkerKind {
    Absent = 0,
    Write1 = 1,
    Write2Report = 2,
    LegacyPhase = 3,
    LiveOwner = 4,
    Malformed = 5,
    FutureGeneration = 6,
    NonRegular = 7,
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }

    fn hex32(&mut self) -> String {
        let mut out = format!("{:016x}{:016x}", self.next_u64(), self.next_u64());
        out.replace_range(0..2, "ab");
        out
    }
}

fn live_this_pid(pid: Option<u32>, _: Option<u64>, _: Option<u128>, _: Option<u64>) -> bool {
    pid == Some(std::process::id())
}

const SYNTH_DEAD: u64 = 123_457;
const SYNTH_LOGICAL: u64 = 23_456;
const SYNTH_REUSABLE: u64 = 8_192;
const SYNTH_SHRINK: u64 = 65_536;
const SYNTH_PEAK: u64 = 4_096;
const SYNTH_TOTAL: u64 = 987_654;

#[derive(Debug)]
enum ExpectedOutcome {
    Integrity(&'static str),
    Exists(&'static str),
    BusyOp {
        phase: String,
        op: String,
    },
    Ok {
        path: CompactPath,
        gen_before: u64,
        gen_after: u64,
        replay_report: bool,
        has_synth_report: bool,
    },
}

#[derive(Debug)]
struct ModelExpectation {
    outcome: ExpectedOutcome,
    survivors: BTreeMap<PathBuf, EntryShape>,
    marker_after: Option<EntryShape>,
    store_gen_after: u64,
    dead_located_after: bool,
    clean_rows: bool,
}

struct RandomCase {
    seed_num: u64,
    trial: usize,
    path: PathBuf,
    seed_before: u64,
    store_gen_before: u64,
    dead_located_before: bool,
    kept_before: i64,
    intents_before: i64,
    live: ObjectId,
    live_bytes: Vec<u8>,
    dead: ObjectId,
    stack: layerfs_history::LayerStackRecord,
    victim: PathBuf,
    req_op: [u8; 16],
    marker_kind: MarkerKind,
    marker_gen: i64,
    marker_op_hex: String,
    marker_phase: String,
    has_report: bool,
    marker_before: EntryShape,
    planted: BTreeMap<PathBuf, PlantedItem>,
}

impl RandomCase {
    fn context(&self) -> String {
        format!(
            "seed={} trial={} marker={:?} store_gen_before={} marker_gen={} planted={}",
            self.seed_num,
            self.trial,
            self.marker_kind,
            self.store_gen_before,
            self.marker_gen,
            self.planted.len()
        )
    }

    fn marker_at(&self) -> Option<EntryShape> {
        if self.marker_kind == MarkerKind::Absent {
            None
        } else {
            Some(self.marker_before.clone())
        }
    }

    fn model(&self) -> ModelExpectation {
        let keep_set = |adopt_clear: bool| -> BTreeMap<PathBuf, EntryShape> {
            let mut out = BTreeMap::new();
            for (path, item) in &self.planted {
                let survives = match item.class {
                    ScratchClass::KeepAlways | ScratchClass::OwnNonRegular => true,
                    ScratchClass::OwnRegular | ScratchClass::TmpRegular => !adopt_clear,
                    ScratchClass::Legacy | ScratchClass::TmpNonRegular => {
                        !adopt_clear || item.shape.is_real_dir()
                    }
                };
                if survives {
                    out.insert(path.clone(), item.shape.clone());
                }
            }
            out
        };
        let has_class = |class: ScratchClass| self.planted.values().any(|i| i.class == class);
        let legacy_real_dir = self
            .planted
            .values()
            .any(|i| i.class == ScratchClass::Legacy && i.shape.is_real_dir());

        let refusal = |outcome: ExpectedOutcome| ModelExpectation {
            outcome,
            survivors: keep_set(false),
            marker_after: self.marker_at(),
            store_gen_after: self.store_gen_before,
            dead_located_after: self.dead_located_before,
            clean_rows: false,
        };

        match self.marker_kind {
            MarkerKind::Malformed => {
                return refusal(ExpectedOutcome::Integrity("unreadable compaction record"));
            }
            MarkerKind::FutureGeneration => {
                return refusal(ExpectedOutcome::Integrity("compaction record generation"));
            }
            MarkerKind::NonRegular => {
                return refusal(ExpectedOutcome::Integrity(
                    "compaction record is not a regular file",
                ));
            }
            MarkerKind::LiveOwner => {
                let phase = if self.marker_phase == "compact" {
                    "mark".to_owned()
                } else {
                    self.marker_phase.clone()
                };
                return refusal(ExpectedOutcome::BusyOp {
                    phase,
                    op: self.marker_op_hex.clone(),
                });
            }
            MarkerKind::Absent if has_class(ScratchClass::Legacy) => {
                return refusal(ExpectedOutcome::Exists("unrecorded compaction artifact"));
            }
            _ => {}
        }
        if has_class(ScratchClass::TmpNonRegular) {
            return refusal(ExpectedOutcome::Integrity(
                "compaction temporary record is not a regular file",
            ));
        }
        if has_class(ScratchClass::OwnNonRegular) {
            return refusal(ExpectedOutcome::Integrity(
                "compaction scratch is not a regular file",
            ));
        }
        if legacy_real_dir {
            return ModelExpectation {
                survivors: keep_set(true),
                ..refusal(ExpectedOutcome::Integrity(
                    "recorded compaction artifact could not be removed",
                ))
            };
        }
        let generation = (self.marker_kind != MarkerKind::Absent).then_some(self.marker_gen);
        self.clean_decision_after_clear(generation, self.has_report)
    }

    fn clean_decision_after_clear(
        &self,
        marker_gen: Option<i64>,
        has_report: bool,
    ) -> ModelExpectation {
        let replay =
            marker_gen.is_some_and(|g| self.store_gen_before as i64 == g + 1) && has_report;
        if replay {
            return ModelExpectation {
                outcome: ExpectedOutcome::Ok {
                    path: CompactPath::Rebuild,
                    gen_before: self.marker_gen as u64,
                    gen_after: self.store_gen_before,
                    replay_report: true,
                    has_synth_report: true,
                },
                survivors: self.survivors_after_full_clear(),
                marker_after: None,
                store_gen_after: self.store_gen_before,
                dead_located_after: self.dead_located_before,
                clean_rows: true,
            };
        }
        let fresh = self.store_gen_before == self.seed_before;
        let outcome = if fresh {
            ExpectedOutcome::Ok {
                path: CompactPath::Rebuild,
                gen_before: self.store_gen_before,
                gen_after: self.store_gen_before + 1,
                replay_report: false,
                has_synth_report: has_report,
            }
        } else {
            ExpectedOutcome::Ok {
                path: CompactPath::None,
                gen_before: self.store_gen_before,
                gen_after: self.store_gen_before,
                replay_report: false,
                has_synth_report: has_report,
            }
        };
        ModelExpectation {
            outcome,
            survivors: self.survivors_after_full_clear(),
            marker_after: None,
            store_gen_after: if fresh {
                self.store_gen_before + 1
            } else {
                self.store_gen_before
            },
            dead_located_after: if fresh {
                false
            } else {
                self.dead_located_before
            },
            clean_rows: true,
        }
    }

    fn survivors_after_full_clear(&self) -> BTreeMap<PathBuf, EntryShape> {
        self.planted
            .iter()
            .filter(|(_, item)| item.class == ScratchClass::KeepAlways)
            .map(|(path, item)| (path.clone(), item.shape.clone()))
            .collect()
    }
}

fn assert_planted_state(
    case: &RandomCase,
    expected_survivors: &BTreeMap<PathBuf, EntryShape>,
    ctx: &str,
) {
    for path in case.planted.keys() {
        if let Some(shape) = expected_survivors.get(path) {
            shape.assert_at(path, ctx);
        } else {
            assert!(
                std::fs::symlink_metadata(path).is_err(),
                "{ctx}: {} unexpectedly still present",
                path.display()
            );
        }
    }
    for path in expected_survivors.keys() {
        assert!(
            case.planted.contains_key(path),
            "{ctx}: model survivor not in planted set"
        );
    }
    let actual_rebuild: BTreeSet<PathBuf> =
        artifacts::rebuild_entries(&case.path).into_iter().collect();
    let expected_rebuild: BTreeSet<PathBuf> = expected_survivors
        .keys()
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".lfs-rebuild-")
        })
        .cloned()
        .collect();
    assert_eq!(
        actual_rebuild, expected_rebuild,
        "{ctx}: exact .lfs-rebuild surviving set differs"
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrawPolicy {
    Mixed,
    CleanOnly,
    NoLegacy,
}

fn random_own_or_malformed_name(
    rng: &mut SplitMix64,
    store: &Path,
    scope: &str,
    own_pool: &[(String, String)],
    own: bool,
) -> PathBuf {
    let stem = |cat: &str, op: &str, nonce: &str, ext: &str, side: &str| {
        store.with_file_name(format!(".lfs-rebuild-{cat}-{op}-{nonce}.{ext}{side}"))
    };
    if own {
        let (op, nonce) = &own_pool[rng.below(own_pool.len())];
        let ext = if rng.chance(50) { "db" } else { "visited" };
        let side = ["", "", "-journal", "-wal", "-shm", "-mj0001", "-mj"][rng.below(7)];
        return stem(scope, op, nonce, ext, side);
    }
    let op = rng.hex32();
    let nonce = rng.hex32();
    match rng.below(9) {
        0 => stem(scope, &op.to_uppercase(), &nonce, "db", ""),
        1 => stem(scope, "abcd", &nonce, "db", ""),
        2 => stem(scope, &format!("{op}a"), &nonce, "db", ""),
        3 => stem(scope, &op, &nonce[..16], "visited", ""),
        4 => stem(scope, &op, &nonce, "tmp", ""),
        5 => with_suffix(&stem(scope, &op, &nonce, "db", ""), ".bak"),
        6 => stem(scope, &op, &nonce, "db", "-wal2"),
        7 => stem(scope, &op, &nonce, "DB", ""),
        _ => store.with_file_name(format!(".lfs-rebuild-{scope}-{op}")),
    }
}

#[test]
fn randomized_scratch_and_marker_states_match_the_custody_model() {
    let seed_num = std::env::var("LAYERFS_TEST_SEED")
        .ok()
        .and_then(|text| {
            let text = text.trim();
            text.parse::<u64>()
                .ok()
                .or_else(|| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok())
        })
        .unwrap_or(0x0004_716a_2026_1229);
    eprintln!("randomized_scratch_and_marker_states_match_the_custody_model seed={seed_num}");
    let mut rng = SplitMix64(seed_num);
    // A complete cycle of markers plus both temporary-record refusals
    // and the pre-advanced, clean Store. Turn "all" preserves the original
    // sequence of 32 trials and its seeded random stream.
    let exhaustive = crate::support::pg::fault_proxy::turn::turn().is_none();
    let trials: Vec<usize> = if exhaustive {
        (0..32).collect()
    } else {
        (0..=8).chain([16, 24]).collect()
    };
    eprintln!("compaction trials {trials:?} (LAYERFS_TEST_TURN=all runs all 32)");
    let mut counts = [0usize; 8];
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    let mut phase2_count = 0usize;
    let mut saw_fresh_rebuild = false;
    let mut saw_replay = false;
    let mut saw_none = false;

    for trial in trials {
        let marker_kind = match trial % 8 {
            0 => MarkerKind::Absent,
            1 => MarkerKind::Write1,
            2 => MarkerKind::Write2Report,
            3 => MarkerKind::LegacyPhase,
            4 => MarkerKind::LiveOwner,
            5 => MarkerKind::Malformed,
            6 => MarkerKind::FutureGeneration,
            _ => MarkerKind::NonRegular,
        };
        // A few fixed-shape archetypes mixed with random draws guarantee every
        // terminal outcome and both `.compact-op.tmp` refusals on every seed.
        let policy = match trial {
            0 | 2 | 24 => DrawPolicy::CleanOnly,
            8 | 16 => DrawPolicy::NoLegacy,
            _ => DrawPolicy::Mixed,
        };
        let mut seed = seed_fixture();
        let seed_before = seed.before;
        let live = seed.live;
        let live_bytes = seed.live_bytes.clone();
        let dead = seed.dead;
        let stack = seed.stack.clone();
        let pre_advanced = matches!(trial, 2 | 24) || (trial != 0 && rng.chance(40));
        if pre_advanced {
            let pre = seed
                .handles
                .take()
                .unwrap()
                .compact(&request(0xd0))
                .unwrap();
            assert_eq!(pre.path, CompactPath::Rebuild, "pre-advance rebuilds");
        } else {
            drop(seed.handles.take().unwrap());
        }
        let (store_gen_before, dead_located_before, kept_before, intents_before) = {
            let h = reopen(&seed.path);
            let values = (
                generation(&h),
                located(&h, dead),
                table_rows(&seed.path, "kept_node"),
                table_rows(&seed.path, "gc_intent"),
            );
            drop(h);
            values
        };
        assert_eq!(
            store_gen_before,
            if pre_advanced {
                seed_before + 1
            } else {
                seed_before
            }
        );
        assert_eq!(dead_located_before, !pre_advanced);

        let path = seed.path.clone();
        let scope = artifacts::scope(&seed.path, catalog_id().as_slice());
        let first = if scope.starts_with('0') { '1' } else { '0' };
        let other_scope = format!("{first}{}", &scope[1..]);
        let victim = seed.path.with_file_name("planted-victim-target");
        std::fs::write(&victim, b"victim-target-sentinel").unwrap();

        let own_pool: Vec<(String, String)> = (0..3).map(|_| (rng.hex32(), rng.hex32())).collect();
        let mut planted: BTreeMap<PathBuf, PlantedItem> = BTreeMap::new();
        if trial == 8 {
            let name = with_suffix(&path, ".compact-op.tmp");
            let shape = EntryShape::Link(victim.clone());
            shape.plant(&name);
            planted.insert(
                name,
                PlantedItem {
                    class: ScratchClass::TmpNonRegular,
                    shape,
                },
            );
        } else if trial == 16 {
            let name = with_suffix(&path, ".compact-op.tmp");
            let shape = EntryShape::Dir(b"forced-tmp-dir-inner".to_vec());
            shape.plant(&name);
            planted.insert(
                name,
                PlantedItem {
                    class: ScratchClass::TmpNonRegular,
                    shape,
                },
            );
        }
        let draws = 5 + rng.below(10);
        for draw in 0..draws {
            let mut tag = rng.below(100);
            if policy == DrawPolicy::NoLegacy && (66..76).contains(&tag) {
                tag = 10;
            }
            let shape_bytes = format!("planted-{trial}-{draw}-payload").into_bytes();
            let inner_bytes = format!("inner-{trial}-{draw}").into_bytes();
            let (name, class, shape) = if policy == DrawPolicy::CleanOnly {
                match tag {
                    0..=49 => (
                        random_own_or_malformed_name(&mut rng, &path, &scope, &own_pool, true),
                        ScratchClass::OwnRegular,
                        EntryShape::File(shape_bytes),
                    ),
                    50..=59 => (
                        with_suffix(&path, ".compact-op.tmp"),
                        ScratchClass::TmpRegular,
                        EntryShape::File(shape_bytes),
                    ),
                    60..=79 => {
                        let op = own_pool[rng.below(own_pool.len())].0.clone();
                        let nonce = own_pool[rng.below(own_pool.len())].1.clone();
                        let name = path.with_file_name(format!(
                            ".lfs-rebuild-{other_scope}-{op}-{nonce}.db-wal"
                        ));
                        (
                            name,
                            ScratchClass::KeepAlways,
                            EntryShape::File(shape_bytes),
                        )
                    }
                    _ => (
                        random_own_or_malformed_name(&mut rng, &path, &scope, &own_pool, false),
                        ScratchClass::KeepAlways,
                        EntryShape::File(shape_bytes),
                    ),
                }
            } else if tag < 30 {
                (
                    random_own_or_malformed_name(&mut rng, &path, &scope, &own_pool, true),
                    ScratchClass::OwnRegular,
                    EntryShape::File(shape_bytes),
                )
            } else if tag < 36 {
                let name = random_own_or_malformed_name(&mut rng, &path, &scope, &own_pool, true);
                let shape = if rng.chance(60) {
                    EntryShape::Link(victim.clone())
                } else {
                    EntryShape::Dir(inner_bytes)
                };
                (name, ScratchClass::OwnNonRegular, shape)
            } else if tag < 52 {
                let op = own_pool[rng.below(own_pool.len())].0.clone();
                let nonce = own_pool[rng.below(own_pool.len())].1.clone();
                let ext = if rng.chance(50) { "db" } else { "visited" };
                let side = ["", "-wal", "-shm", "-mj0001"][rng.below(4)];
                let name = path.with_file_name(format!(
                    ".lfs-rebuild-{other_scope}-{op}-{nonce}.{ext}{side}"
                ));
                let shape = match rng.below(3) {
                    0 => EntryShape::Link(victim.clone()),
                    1 => EntryShape::Dir(inner_bytes),
                    _ => EntryShape::File(shape_bytes),
                };
                (name, ScratchClass::KeepAlways, shape)
            } else if tag < 66 {
                let name = random_own_or_malformed_name(&mut rng, &path, &scope, &own_pool, false);
                let shape = match rng.below(3) {
                    0 => EntryShape::Link(victim.clone()),
                    1 => EntryShape::Dir(inner_bytes),
                    _ => EntryShape::File(shape_bytes),
                };
                (name, ScratchClass::KeepAlways, shape)
            } else if tag < 76 {
                let suffixes = [
                    ".compact",
                    ".compact-journal",
                    ".compact-wal",
                    ".compact-shm",
                    ".compact-visited",
                    ".compact-visited-journal",
                    ".compact-mj0001",
                    ".compact-mjxyz",
                ];
                let name = with_suffix(&path, suffixes[rng.below(suffixes.len())]);
                let shape = match rng.below(4) {
                    0 => EntryShape::Link(victim.clone()),
                    1 => EntryShape::Dir(inner_bytes),
                    _ => EntryShape::File(shape_bytes),
                };
                (name, ScratchClass::Legacy, shape)
            } else if tag < 89 {
                let name = with_suffix(&path, ".compact-op.tmp");
                (
                    name,
                    ScratchClass::TmpRegular,
                    EntryShape::File(shape_bytes),
                )
            } else {
                let name = with_suffix(&path, ".compact-op.tmp");
                let shape = if rng.chance(50) {
                    EntryShape::Link(victim.clone())
                } else {
                    EntryShape::Dir(inner_bytes)
                };
                (name, ScratchClass::TmpNonRegular, shape)
            };
            if planted.contains_key(&name) {
                continue;
            }
            shape.plant(&name);
            planted.insert(name, PlantedItem { class, shape });
        }

        counts[marker_kind as usize] += 1;
        let mut marker_op = [0u8; 16];
        marker_op[..8].copy_from_slice(&rng.next_u64().to_le_bytes());
        marker_op[8..].copy_from_slice(&rng.next_u64().to_le_bytes());
        let marker_op_hex = artifacts::hex(&marker_op);
        let mut req_op = [0u8; 16];
        req_op[..8].copy_from_slice(&rng.next_u64().to_le_bytes());
        req_op[8..].copy_from_slice(&rng.next_u64().to_le_bytes());
        assert_ne!(req_op, marker_op);

        let (marker_gen, marker_phase, has_report, marker_before): (i64, String, bool, EntryShape) =
            match marker_kind {
                MarkerKind::Absent => (
                    store_gen_before as i64,
                    String::new(),
                    false,
                    EntryShape::File(Vec::new()),
                ),
                MarkerKind::Write1 | MarkerKind::Write2Report | MarkerKind::LegacyPhase => {
                    let back = if trial == 2 { 1 } else { rng.below(2) as i64 };
                    let mgen = store_gen_before as i64 - back;
                    let mphase = if marker_kind == MarkerKind::LegacyPhase {
                        let phases = ["admission", "mark", "build", "verify", "install", "cleanup"];
                        phases[rng.below(phases.len())].to_owned()
                    } else {
                        "compact".to_owned()
                    };
                    let mut text = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        &mphase,
                        catalog_id().as_slice(),
                        None,
                    );
                    let mut synth = false;
                    if marker_kind == MarkerKind::Write2Report {
                        text = artifacts::append_installed(
                            &text,
                            SYNTH_DEAD,
                            SYNTH_LOGICAL,
                            SYNTH_REUSABLE,
                            SYNTH_SHRINK,
                            SYNTH_PEAK,
                            SYNTH_TOTAL,
                        );
                        synth = true;
                    }
                    if rng.chance(30) {
                        text = artifacts::without_line(&text, "returned");
                    } else if rng.chance(50) {
                        text = text.replace("returned=0\n", "returned=1\n");
                    }
                    if rng.chance(30) {
                        text = artifacts::without_line(&text, "owner_pid_namespace");
                    }
                    let shape = EntryShape::File(text.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &text).unwrap();
                    (mgen, mphase, synth, shape)
                }
                MarkerKind::LiveOwner => {
                    let mgen = store_gen_before as i64;
                    let mphase = ["compact", "verify", "admission"][rng.below(3)].to_owned();
                    let text = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        &mphase,
                        catalog_id().as_slice(),
                        Some(std::process::id()),
                    );
                    let shape = EntryShape::File(text.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &text).unwrap();
                    (mgen, mphase, false, shape)
                }
                MarkerKind::Malformed => {
                    let mgen = store_gen_before as i64;
                    let good = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        "mark",
                        catalog_id().as_slice(),
                        None,
                    );
                    let bad = match rng.below(3) {
                        0 => "garbage line without separator\n".to_owned(),
                        1 => good.replace("version=1", "version=7"),
                        _ => artifacts::without_line(&good, "op_id"),
                    };
                    let shape = EntryShape::File(bad.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &bad).unwrap();
                    (mgen, "mark".to_owned(), false, shape)
                }
                MarkerKind::FutureGeneration => {
                    let mgen = store_gen_before as i64 + 1 + rng.below(3) as i64;
                    let text = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        "compact",
                        catalog_id().as_slice(),
                        None,
                    );
                    let shape = EntryShape::File(text.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &text).unwrap();
                    (mgen, "compact".to_owned(), false, shape)
                }
                MarkerKind::NonRegular => {
                    let mgen = store_gen_before as i64;
                    let shape = if rng.chance(50) {
                        EntryShape::Link(victim.clone())
                    } else {
                        EntryShape::Dir(b"marker-dir-inner-sentinel".to_vec())
                    };
                    shape.plant(&artifacts::op_path(&path));
                    (mgen, "compact".to_owned(), false, shape)
                }
            };

        let case = RandomCase {
            seed_num,
            trial,
            path: path.clone(),
            seed_before,
            store_gen_before,
            dead_located_before,
            kept_before,
            intents_before,
            live,
            live_bytes,
            dead,
            stack,
            victim,
            req_op,
            marker_kind,
            marker_gen,
            marker_op_hex,
            marker_phase,
            has_report,
            marker_before,
            planted,
        };
        let model = case.model();
        let result = reopen(&case.path).compact(&CompactRequest {
            op_id: case.req_op,
            owner_live: if marker_kind == MarkerKind::LiveOwner {
                Some(live_this_pid)
            } else {
                Some(never_live)
            },
            ..CompactRequest::default()
        });
        let ctx = case.context();
        let refused = result.is_err();
        let expected_outcome = &model.outcome;
        match (&result, expected_outcome) {
            (Err(HistoryError::Integrity(got)), ExpectedOutcome::Integrity(want)) => {
                assert_eq!(got, want, "{ctx}: Integrity reason");
            }
            (Err(HistoryError::Exists(got)), ExpectedOutcome::Exists(want)) => {
                assert_eq!(got, want, "{ctx}: Exists reason");
            }
            (Err(HistoryError::BusyOp(state)), ExpectedOutcome::BusyOp { phase, op }) => {
                assert_eq!(
                    state.kind,
                    layerfs_history::GcIntentKind::Compaction,
                    "{ctx}"
                );
                assert_eq!(
                    state.phase.as_deref(),
                    Some(phase.as_str()),
                    "{ctx}: BusyOp phase"
                );
                assert_eq!(&state.op, op, "{ctx}: BusyOp op");
            }
            (
                Ok(receipt),
                ExpectedOutcome::Ok {
                    path,
                    gen_before,
                    gen_after,
                    replay_report,
                    has_synth_report,
                },
            ) => {
                assert_eq!(receipt.path, *path, "{ctx}: path");
                assert_eq!(receipt.generation_before, *gen_before, "{ctx}: gen_before");
                assert_eq!(receipt.generation_after, *gen_after, "{ctx}: gen_after");
                assert!(
                    receipt.residue.artifacts.is_empty(),
                    "{ctx}: residue {:?}",
                    receipt.residue
                );
                assert_eq!(receipt.residue.bytes, 0, "{ctx}: residue bytes");
                if *replay_report {
                    assert_eq!(receipt.dead_bytes_bound, SYNTH_DEAD, "{ctx}: replayed dead");
                    assert_eq!(
                        receipt.logical_discarded, SYNTH_LOGICAL,
                        "{ctx}: replayed logical"
                    );
                    assert_eq!(
                        receipt.backend_reusable, SYNTH_REUSABLE,
                        "{ctx}: replayed reusable"
                    );
                    assert_eq!(
                        receipt.physical_shrink, SYNTH_SHRINK,
                        "{ctx}: replayed shrink"
                    );
                    assert_eq!(receipt.peak_temp_bytes, SYNTH_PEAK, "{ctx}: replayed peak");
                } else if *has_synth_report {
                    assert_ne!(
                        receipt.dead_bytes_bound, SYNTH_DEAD,
                        "{ctx}: synthetic report must never replay unless Store is marker_gen+1"
                    );
                }
                if *replay_report {
                    saw_replay = true;
                } else if *path == CompactPath::Rebuild {
                    saw_fresh_rebuild = true;
                } else if *path == CompactPath::None {
                    saw_none = true;
                }
            }
            _ => {
                panic!("{ctx}: unexpected compact result {result:?} vs model {expected_outcome:?}")
            }
        }
        if refused {
            err_count += 1;
        } else {
            ok_count += 1;
        }

        assert_planted_state(&case, &model.survivors, &ctx);
        let marker_path = artifacts::op_path(&case.path);
        match &model.marker_after {
            Some(shape) => shape.assert_at(&marker_path, &format!("{ctx}: marker")),
            None => assert!(
                std::fs::symlink_metadata(&marker_path).is_err(),
                "{ctx}: marker should be absent"
            ),
        }
        assert_eq!(
            std::fs::read(&case.victim).unwrap(),
            b"victim-target-sentinel",
            "{ctx}: victim target touched"
        );

        {
            let h = reopen(&case.path);
            assert_eq!(
                generation(&h),
                model.store_gen_after,
                "{ctx}: Store generation"
            );
            assert!(
                case.store_gen_before.abs_diff(model.store_gen_after) <= 1,
                "{ctx}: generation moved by more than 1"
            );
            assert_eq!(
                object_bytes(&h, case.live).as_slice(),
                case.live_bytes.as_slice(),
                "{ctx}: live bytes"
            );
            assert_eq!(
                located(&h, case.dead),
                model.dead_located_after,
                "{ctx}: dead located"
            );
            assert_eq!(
                h.history
                    .layer_stack(case.stack.id)
                    .unwrap()
                    .unwrap()
                    .head_layer,
                case.stack.head_layer,
                "{ctx}: LayerStack head changed"
            );
            let kept_after = table_rows(&case.path, "kept_node");
            let intents_after = table_rows(&case.path, "gc_intent");
            if model.clean_rows {
                assert_eq!(kept_after, 0, "{ctx}: kept_node not cleared");
                assert_eq!(intents_after, 0, "{ctx}: gc_intent not cleared");
            } else {
                assert_eq!(kept_after, case.kept_before, "{ctx}: kept_node changed");
                assert_eq!(
                    intents_after, case.intents_before,
                    "{ctx}: gc_intent changed"
                );
            }
        }

        if refused && (!exhaustive || trial % 2 == 1 || rng.chance(25)) {
            phase2_count += 1;
            // Reverse direction: remove only the blocking hazards (keep every
            // KeepAlways foreign/malformed entry and own regular scratch), then
            // verify the next compaction succeeds and cleans owned scratch.
            if let Ok(meta) = std::fs::symlink_metadata(&marker_path) {
                if meta.file_type().is_dir() {
                    std::fs::remove_dir_all(&marker_path).unwrap();
                } else {
                    std::fs::remove_file(&marker_path).unwrap();
                }
            }
            for (p, item) in &case.planted {
                if matches!(
                    item.class,
                    ScratchClass::KeepAlways | ScratchClass::OwnRegular | ScratchClass::TmpRegular
                ) {
                    continue;
                }
                if std::fs::symlink_metadata(p).is_ok() {
                    if item.shape.is_real_dir() {
                        std::fs::remove_dir_all(p).unwrap();
                    } else {
                        std::fs::remove_file(p).unwrap();
                    }
                }
            }
            let recovered = reopen(&case.path)
                .compact(&CompactRequest {
                    op_id: case.req_op,
                    owner_live: Some(never_live),
                    ..CompactRequest::default()
                })
                .unwrap_or_else(|e| panic!("{ctx}: phase-2 recovery compact failed: {e:?}"));
            assert!(
                recovered.residue.artifacts.is_empty(),
                "{ctx}: phase-2 residue"
            );
            let expected_gen = if case.store_gen_before == case.seed_before {
                assert_eq!(recovered.path, CompactPath::Rebuild, "{ctx}: phase-2 path");
                case.store_gen_before + 1
            } else {
                assert_eq!(recovered.path, CompactPath::None, "{ctx}: phase-2 path");
                case.store_gen_before
            };
            assert!(
                expected_gen - case.store_gen_before <= 1,
                "{ctx}: phase-2 bump > 1"
            );
            let expected_keep: BTreeMap<PathBuf, EntryShape> = case
                .planted
                .iter()
                .filter(|(_, item)| item.class == ScratchClass::KeepAlways)
                .map(|(p, item)| (p.clone(), item.shape.clone()))
                .collect();
            assert_planted_state(&case, &expected_keep, &format!("{ctx}: phase-2"));
            assert!(
                std::fs::symlink_metadata(&marker_path).is_err(),
                "{ctx}: phase-2 marker absent"
            );
            assert_eq!(
                std::fs::read(&case.victim).unwrap(),
                b"victim-target-sentinel"
            );
            let h = reopen(&case.path);
            assert_eq!(generation(&h), expected_gen, "{ctx}: phase-2 generation");
            assert_eq!(
                object_bytes(&h, case.live).as_slice(),
                case.live_bytes.as_slice()
            );
            assert!(!located(&h, case.dead), "{ctx}: phase-2 dead collected");
            assert_eq!(table_rows(&case.path, "kept_node"), 0);
            assert_eq!(table_rows(&case.path, "gc_intent"), 0);
        }
    }
    if exhaustive {
        assert_eq!(counts, [4; 8], "every marker kind exercised equally");
        assert!(err_count >= 16 && phase2_count >= 8);
    } else {
        assert_eq!(counts, [4, 1, 1, 1, 1, 1, 1, 1]);
        // Four invalid or busy markers and two forced temporary records.
        assert!(err_count >= 6);
        assert_eq!(phase2_count, err_count, "recover from every refusal");
    }
    assert!(
        saw_fresh_rebuild && saw_replay && saw_none,
        "Rebuild, Replay and None paths all exercised"
    );
    assert!(ok_count >= 3, "at least three successful compactions");
    eprintln!(
        "randomized summary seed={seed_num} ok={ok_count} err={err_count} phase2={phase2_count}"
    );
}
