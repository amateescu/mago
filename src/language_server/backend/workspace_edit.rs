use std::collections::HashMap;

use tower_lsp_server::gen_lsp_types::{
    AnnotatedTextEdit, ChangeAnnotation, DocumentChange, Edit, OptionalVersionedTextDocumentIdentifier,
    TextDocumentEdit, TextDocumentIdentifier, WorkspaceEdit,
};

use crate::language_server::capabilities::rename::Rename;

use super::Backend;

const POSSIBLE_USE: &str = "possible-use";

impl Backend {
    pub(super) fn workspace_edit(&self, mut edit: WorkspaceEdit) -> WorkspaceEdit {
        if !self.client_preferences().versioned_edits || edit.document_changes.is_some() {
            return edit;
        }

        let _ = self.with_registry(|registry| {
            let Some(changes) = edit.changes.take() else { return };
            let mut documents: Vec<TextDocumentEdit> = changes
                .into_iter()
                .map(|(uri, edits)| TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        version: registry.document_version(&uri),
                        text_document_identifier: TextDocumentIdentifier { uri },
                    },
                    edits: edits.into_iter().map(Edit::TextEdit).collect(),
                })
                .collect();

            documents.sort_unstable_by(|left, right| {
                left.text_document
                    .text_document_identifier
                    .uri
                    .as_str()
                    .cmp(right.text_document.text_document_identifier.uri.as_str())
            });

            edit.document_changes = Some(documents.into_iter().map(DocumentChange::TextDocumentEdit).collect());
        });

        edit
    }

    /// Adds the edits that the user has to confirm to the documents of the rename.
    pub(super) fn rename_edit(&self, rename: Rename) -> WorkspaceEdit {
        let Rename { mut edit, possible } = rename;
        if possible.is_empty() {
            return self.workspace_edit(edit);
        }
        let changes = edit.changes.get_or_insert_default();
        for uri in possible.keys() {
            changes.entry(uri.clone()).or_default();
        }
        let mut edit = self.workspace_edit(edit);
        for change in edit.document_changes.iter_mut().flatten() {
            let DocumentChange::TextDocumentEdit(document) = change else { continue };
            let Some(edits) = possible.get(&document.text_document.text_document_identifier.uri) else { continue };
            document.edits.extend(edits.iter().map(|edit| {
                Edit::AnnotatedTextEdit(AnnotatedTextEdit {
                    annotation_id: POSSIBLE_USE.to_owned(),
                    text_edit: edit.clone(),
                })
            }));
        }
        edit.change_annotations = Some(HashMap::from_iter([(
            POSSIBLE_USE.to_owned(),
            ChangeAnnotation {
                label: "Possible uses".to_owned(),
                needs_confirmation: Some(true),
                description: Some("Mago can't tell whether these belong to the renamed member.".to_owned()),
            },
        )]));
        edit
    }
}
