//! The numbered lines of the changes applied to the private Workspace.
use super::mutation::Mutation;
use crate::filesystem::tree::positional::REPLY_BUDGET;
use layerfs_content::compare::{as_text, text::diff_lines, LineOp, MAXIMUM_TEXT_BYTES};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_protocol::sdk::SdkValue;

#[derive(Default)]
pub(super) struct Preview {
    rows: Vec<SdkValue>,
    spent: usize,
    omitted: bool,
}

impl Preview {
    /// A preview can be omitted without refusing a successfully applied edit.
    pub fn text(&self, mutation: &Mutation<'_>, path: &str) -> Option<String> {
        if self.omitted {
            return None;
        }
        let file = mutation.resolve(path).ok()?;
        if file.kind != InodeKind::RegularFile || file.logical_len > MAXIMUM_TEXT_BYTES {
            return None;
        }
        let bytes = mutation
            .read(file.serial, 0, file.logical_len as u32)
            .ok()?;
        if bytes.len() as u64 != file.logical_len {
            return None;
        }
        as_text(&bytes).map(str::to_owned)
    }

    pub fn record(&mut self, path: &str, index: usize, before: Option<&str>, after: Option<&str>) {
        let (Some(before), Some(after)) = (before, after) else {
            self.omitted = true;
            return;
        };
        if self.omitted || before == after {
            return;
        }
        let before: Vec<_> = before.split_inclusive('\n').collect();
        let after: Vec<_> = after.split_inclusive('\n').collect();
        let (mut old, mut new) = (1, 1);
        for line in diff_lines(&before, &after) {
            let (op, n) = match line.op {
                LineOp::Same => {
                    old += 1;
                    new += 1;
                    continue;
                }
                LineOp::Removed => {
                    old += 1;
                    ("-", old - 1)
                }
                LineOp::Added => {
                    new += 1;
                    ("+", new - 1)
                }
            };
            self.spent += path.len() + line.text.len() + 160;
            if self.spent > REPLY_BUDGET {
                self.omitted = true;
                break;
            }
            self.rows.push(SdkValue::map([
                ("path", SdkValue::text(path)),
                ("edit", SdkValue::Int(index as i64 + 1)),
                ("op", SdkValue::text(op)),
                ("line", SdkValue::Int(n)),
                (
                    "text",
                    SdkValue::text(line.text.strip_suffix('\n').unwrap_or(&line.text)),
                ),
            ]));
        }
    }

    pub fn into_fields(self, fields: &mut Vec<(String, SdkValue)>) {
        fields.push(("changedLines".to_owned(), SdkValue::List(self.rows)));
        fields.push((
            "changedLinesOmitted".to_owned(),
            SdkValue::Bool(self.omitted),
        ));
    }
}
