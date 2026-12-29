use mago_syntax::token::Token;

use crate::domain::{CompletionEntry, CompletionInsert, CompletionKind};

use super::context::{Context, NameIntent};
use super::snippets;

const STATEMENT: &[&str] = &[
    "break", "catch", "continue", "declare", "default", "echo", "else", "elseif", "finally", "foreach", "global",
    "return", "switch", "unset", "while",
];
const EXPRESSION: &[&str] = &["clone", "empty", "instanceof", "isset", "match", "throw", "yield"];

/// The keywords that start with the typed name, from its second letter on.
pub(super) fn complete(tokens: &[Token<'_>], offset: u32, context: Context<'_>) -> Vec<CompletionEntry> {
    let Context::Bare { prefix, intent: NameIntent::Expression } = context else { return Vec::new() };
    if prefix.len() < 2 {
        return Vec::new();
    }
    let statement = if snippets::starts_statement(tokens, offset) { STATEMENT } else { &[] };

    statement
        .iter()
        .chain(EXPRESSION)
        .filter(|keyword| {
            keyword.as_bytes().get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        })
        .map(|keyword| CompletionEntry {
            insert: Some(CompletionInsert::Text((*keyword).to_owned())),
            filter_text: Some((*keyword).to_owned()),
            ..CompletionEntry::new((*keyword).to_owned(), CompletionKind::Keyword)
        })
        .collect()
}
