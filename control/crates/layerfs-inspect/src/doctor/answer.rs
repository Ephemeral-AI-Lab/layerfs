//! The doctor's answers (layerfs-project#227 §3.2): the short form
//! (`{"ok":true}` when every node is `ok` or `notice`, otherwise the nested
//! path to each node that is not, each with `status`, `check`, `message`
//! and `fix`), the long form (`--detail`: every walked node with its
//! status, rollup, evidence, remedy or `no_fix_reason`, and
//! `observed_at`, `took_ms` at the root), and `--fail-on`.
//!
//! A node is keyed by its kind word and carries `id`; its children are
//! lists named by kind (`machines`, `daemons`, ..), a list only when it has
//! entries. In the long form the node's record fields follow `id`, except
//! the keys the doctor itself answers (`status`, `reason`, `blocked_by`,
//! `fix`, ..): the verdict speaks for those, not the record's state
//! companions.
//!
//! A remedy's shell line comes from the call table, which is above this
//! crate: the caller hands an [`Argv`] that derives it from a step.
use super::remedy::{Remedy, Step};
use super::verdict::{Status, Verdict};
use super::walk::{Report, Walked};
use crate::node::kind::Kind;
use crate::node::Node;
use layerfs_home::reply::outcome::shell_word;
use layerfs_protocol::sdk::SdkValue;

/// Derives a step's shell words (`["layerfs", "store", ..]`) from the call
/// table; None when the call or an argument is not in it.
pub type Argv<'a> = dyn Fn(&Step) -> Option<Vec<String>> + 'a;

/// `--fail-on`: the rollup status that makes the command exit 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FailOn {
    /// Never (the default).
    #[default]
    Never,
    /// An `error` anywhere.
    Error,
    /// A `warning` or worse.
    Warning,
    /// A `not_checked`, a `warning` or an `error`.
    NotChecked,
}

impl FailOn {
    /// Every choice, as the flag takes them.
    pub const ALL: [FailOn; 4] = [
        FailOn::Never,
        FailOn::Error,
        FailOn::Warning,
        FailOn::NotChecked,
    ];

    /// Its word.
    pub fn word(self) -> &'static str {
        match self {
            FailOn::Never => "never",
            FailOn::Error => "error",
            FailOn::Warning => "warning",
            FailOn::NotChecked => "not_checked",
        }
    }

    /// The choice whose word is `word`.
    pub fn named(word: &str) -> Option<FailOn> {
        Self::ALL.into_iter().find(|f| f.word() == word)
    }

    /// Whether a rollup of `status` makes the command exit 1.
    pub fn fails(self, status: Status) -> bool {
        match self {
            FailOn::Never => false,
            FailOn::Error => status.rank() >= Status::Error.rank(),
            FailOn::Warning => status.rank() >= Status::Warning.rank(),
            FailOn::NotChecked => status.rank() >= Status::NotChecked.rank(),
        }
    }
}

/// The short form.
pub fn short(report: &Report, argv: &Argv<'_>) -> SdkValue {
    match path(&report.root, argv) {
        Some(path) => path,
        None => SdkValue::map([("ok", SdkValue::Bool(true))]),
    }
}

/// The long form (`--detail`).
pub fn long(report: &Report, argv: &Argv<'_>) -> SdkValue {
    detail(&report.root, argv, Some(report))
}

/// The worst status of the whole report: its root's rollup, or its own
/// status when it has no children.
pub fn status(report: &Report) -> Status {
    let root = &report.root;
    (root.rollup.as_ref()).map_or(root.verdict.status, |rollup| rollup.status())
}

/// A node as a progress event names it: its key, `id`, `status`, and
/// `check`, `message`, `blocked_by`, `reason` when it has them.
pub(crate) fn entry(node: &Node, verdict: &Verdict) -> SdkValue {
    let mut fields = head(node);
    fields.push(field("status", SdkValue::text(verdict.status.word())));
    if let Some(check) = verdict.check {
        fields.push(field("check", SdkValue::text(check)));
    }
    if let Some(message) = &verdict.message {
        fields.push(field("message", SdkValue::text(message)));
    }
    fields.extend(unchecked(verdict));
    SdkValue::Map(fields)
}

/// The keys the doctor answers itself; a record field of the same name is
/// left out of the long form.
const OWN: &[&str] = &[
    "id",
    "status",
    "rollup",
    "observed_at",
    "took_ms",
    "check",
    "message",
    "evidence",
    "remedy",
    "no_fix_reason",
    "blocked_by",
    "reason",
    "fix",
    "more",
];

/// The short form's path to every node under `walked` (itself included)
/// that is not `ok` or `notice`; None when there is none.
fn path(walked: &Walked, argv: &Argv<'_>) -> Option<SdkValue> {
    let verdict = &walked.verdict;
    let shown = !matches!(verdict.status, Status::Ok | Status::Notice);
    let lists = lists(walked, |child| path(child, argv));
    if !shown && lists.is_empty() && walked.not_listed.is_empty() {
        return None;
    }
    let mut fields = head(&walked.node);
    if shown {
        fields.push(field("status", SdkValue::text(verdict.status.word())));
        if let Some(check) = verdict.check {
            fields.push(field("check", SdkValue::text(check)));
        }
        if let Some(message) = &verdict.message {
            fields.push(field("message", SdkValue::text(message)));
        }
        if let Some(fix) = (verdict.remedy.as_ref()).and_then(|remedy| fix(remedy, argv)) {
            fields.push(field("fix", SdkValue::Text(fix)));
        }
        fields.extend(unchecked(verdict));
    }
    fields.extend(unlisted(walked));
    fields.extend(lists);
    Some(SdkValue::Map(fields))
}

/// One walked node in the long form, with `observed_at` and `took_ms`
/// when it is the report's root.
fn detail(walked: &Walked, argv: &Argv<'_>, root: Option<&Report>) -> SdkValue {
    let (node, verdict) = (&walked.node, &walked.verdict);
    // the node's own key is answered by `head`, except the home's
    let key = (node.id.kind != Kind::Home).then(|| node.id.kind.word());
    let mut fields = head(node);
    fields.extend(
        (node.fields.iter())
            .filter(|(name, _)| Some(name.as_str()) != key && !OWN.contains(&name.as_str()))
            .cloned(),
    );
    fields.push(field("status", SdkValue::text(verdict.status.word())));
    if let Some(rollup) = &walked.rollup {
        let counted = [
            Status::Ok,
            Status::Notice,
            Status::Warning,
            Status::Error,
            Status::NotChecked,
        ];
        let mut counts = vec![field("status", SdkValue::text(rollup.status().word()))];
        for status in counted {
            let count = rollup.count(status);
            if count > 0 {
                counts.push(field(status.word(), SdkValue::Int(i64::from(count))));
            }
        }
        fields.push(field("rollup", SdkValue::Map(counts)));
    }
    if let Some(report) = root {
        let at = layerfs_home::reply::time::iso(report.observed_at_ms);
        let took = i64::try_from(report.took_ms).unwrap_or(i64::MAX);
        fields.push(field("observed_at", SdkValue::Text(at)));
        fields.push(field("took_ms", SdkValue::Int(took)));
    }
    fields.extend(finding(verdict, argv));
    fields.extend(unlisted(walked));
    fields.extend(lists(walked, |child| Some(detail(child, argv, None))));
    SdkValue::Map(fields)
}

fn unlisted(walked: &Walked) -> impl Iterator<Item = (String, SdkValue)> + '_ {
    walked
        .not_listed
        .iter()
        .map(|kind| field(&format!("{}_not_listed", kind.list()), SdkValue::Bool(true)))
}

/// A verdict's own fields in the long form (§3.2): `check`, `message` and
/// `evidence` on a node that is not `ok`; `remedy` (or null) on an `error`
/// or `warning`, with `no_fix_reason` when it is null; `blocked_by` or
/// `reason` on a `not_checked`.
fn finding(verdict: &Verdict, argv: &Argv<'_>) -> Vec<(String, SdkValue)> {
    let mut fields = Vec::new();
    let status = verdict.status;
    let found = matches!(status, Status::Notice | Status::Warning | Status::Error);
    if let Some(check) = verdict.check.filter(|_| status != Status::Ok) {
        fields.push(field("check", SdkValue::text(check)));
    }
    if let Some(message) = verdict.message.as_ref().filter(|_| status != Status::Ok) {
        fields.push(field("message", SdkValue::text(message)));
    }
    if found || (status == Status::NotChecked && verdict.evidence != SdkValue::Null) {
        fields.push(field("evidence", verdict.evidence.clone()));
    }
    let fixable = matches!(status, Status::Warning | Status::Error);
    match &verdict.remedy {
        Some(remedy) if status != Status::Ok => {
            fields.push(field("remedy", remedy_sdk(remedy, argv)))
        }
        _ if fixable => {
            fields.push(field("remedy", SdkValue::Null));
            let reason = SdkValue::opt_text(verdict.no_fix_reason.as_deref());
            fields.push(field("no_fix_reason", reason));
        }
        _ => {}
    }
    fields.extend(unchecked(verdict));
    fields
}

/// `blocked_by` on a blocked node, else `reason` on a `not_checked` one.
fn unchecked(verdict: &Verdict) -> Vec<(String, SdkValue)> {
    if verdict.status != Status::NotChecked {
        return Vec::new();
    }
    match (&verdict.blocked_by, verdict.reason) {
        (Some(blocked), _) => vec![field("blocked_by", blocked.to_sdk())],
        (None, reason) => {
            let word = reason.map(|reason| reason.word());
            vec![field("reason", SdkValue::opt_text(word))]
        }
    }
}

/// `{ id, steps: [{ call, args, argv, safety }], safety, impact, proven_by }`.
fn remedy_sdk(remedy: &Remedy, argv: &Argv<'_>) -> SdkValue {
    let step = |step: &Step| {
        let words = argv(step).map_or(SdkValue::Null, |words| {
            SdkValue::List(words.into_iter().map(SdkValue::Text).collect())
        });
        SdkValue::map([
            ("call", SdkValue::text(step.call)),
            ("args", step.args.clone()),
            ("argv", words),
            ("safety", SdkValue::text(step.safety.word())),
        ])
    };
    SdkValue::map([
        ("id", SdkValue::text(remedy.id)),
        (
            "steps",
            SdkValue::List(remedy.steps.iter().map(step).collect()),
        ),
        ("safety", SdkValue::text(remedy.safety().word())),
        ("impact", SdkValue::text(&remedy.impact)),
        ("proven_by", SdkValue::text(remedy.proven_by)),
    ])
}

/// The remedy as one shell line: each step's words shell-quoted, the steps
/// joined with ` && `; None when a step has no words in the call table.
fn fix(remedy: &Remedy, argv: &Argv<'_>) -> Option<String> {
    let line = |step: &Step| {
        let words = argv(step)?;
        let quoted: Vec<String> = words.iter().map(|word| shell_word(word)).collect();
        Some(quoted.join(" "))
    };
    let lines = (remedy.steps.iter())
        .map(line)
        .collect::<Option<Vec<_>>>()?;
    (!lines.is_empty()).then(|| lines.join(" && "))
}

/// The child lists of `walked`, by kind in §1.1 order, each entry as `each`
/// makes it; a list only when it has an entry.
fn lists(walked: &Walked, each: impl Fn(&Walked) -> Option<SdkValue>) -> Vec<(String, SdkValue)> {
    let mut lists = Vec::new();
    for kind in Kind::ALL {
        let entries: Vec<SdkValue> = (walked.children.iter())
            .filter(|child| child.node.id.kind == kind)
            .filter_map(&each)
            .collect();
        if !entries.is_empty() {
            lists.push(field(kind.list(), SdkValue::List(entries)));
        }
    }
    lists
}

/// A node's key and `id`; the home, which has no name, only `id`.
fn head(node: &Node) -> Vec<(String, SdkValue)> {
    let id = field("id", SdkValue::Text(node.id.to_string()));
    match node.id.kind {
        Kind::Home => vec![id],
        _ => vec![node.id.key(), id],
    }
}

fn field(key: &str, value: SdkValue) -> (String, SdkValue) {
    (key.to_owned(), value)
}
