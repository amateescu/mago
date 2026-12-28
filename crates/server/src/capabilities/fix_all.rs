use mago_database::file::FileId;
use mago_text_edit::ApplyResult;
use mago_text_edit::Safety;
use mago_text_edit::TextEditor;

use crate::suppressions::Tool;
use crate::{CodeActionItem, CodeActionKind, Range, Server, TextReplacement};

use super::refactor_edits::{checked_action, host_file};

/// Applies every safe fix of the linter in one file, as `mago lint --fix` does. A fix that overlaps an earlier one is
/// left for the next time.
pub(super) fn fix_all(server: &Server, file_id: FileId) -> Option<CodeActionItem> {
    let file = host_file(server, file_id, 0, 0)?;
    let mut editor = TextEditor::with_safety(&file.contents, Safety::Safe);
    for found in server.file_issues(file_id).into_iter().filter(|found| !found.hidden) {
        let edits = &found.issue.edits;
        if !matches!(found.tool, Tool::Linter) || edits.len() != 1 {
            continue;
        }

        if let Some(edits) = edits.get(&file_id) {
            let _: ApplyResult = editor.apply_unique_batch(edits.clone(), None::<fn(&[u8]) -> bool>);
        }
    }

    let edits: Vec<_> = editor
        .get_edits()
        .iter()
        .map(|edit| {
            Some(TextReplacement {
                range: Range::new(edit.range.start, edit.range.end),
                new_text: String::from_utf8(edit.new_text.clone()).ok()?,
            })
        })
        .collect::<Option<_>>()?;
    if edits.is_empty() {
        return None;
    }

    checked_action(server, &file, "Fix all safe lint issues".into(), CodeActionKind::SourceFixAll, edits)
}
