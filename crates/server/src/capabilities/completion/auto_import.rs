use mago_database::file::File;
use mago_syntax::token::{Token, TokenKind};

use crate::capabilities::refactor_edits::{indentation, newline};
use crate::domain::CompletionEntry;
use crate::lookup;
use crate::semantic_index::{ImportBinding, SemanticIndex, SymbolKind};
use crate::{Range, Server, TextReplacement};

/// Replaces the full name of a class with its short name and a new `use` statement, where the short name is free.
/// A class without a namespace keeps its full name, unless the file already imports such a class.
pub(super) fn apply(
    server: &Server,
    file: &File,
    tokens: &[Token<'_>],
    index: &SemanticIndex,
    scope_offset: u32,
    items: &mut [CompletionEntry],
) {
    if items.iter().all(|item| item.import.is_none()) {
        return;
    }
    let Ok(source) = std::str::from_utf8(&file.contents) else { return };
    let imports: Vec<_> = index
        .imports
        .iter()
        .filter(|binding| binding.kind == SymbolKind::ClassLike && binding.namespace_range.contains(scope_offset))
        .collect();
    let imports_global_classes = imports.iter().any(|binding| !binding.target.contains(&b'\\'));
    let statements = statements(tokens, &imports);

    for item in items {
        let (Some(class), Some(replace)) = (item.import, item.replace) else { continue };
        let name = class.as_bytes();
        let separator = memchr::memrchr(b'\\', name);
        let is_imported = imports.iter().any(|binding| binding.target.eq_ignore_ascii_case(name));
        if is_imported || (separator.is_none() && !imports_global_classes) {
            continue;
        }
        let short = &name[separator.map_or(0, |separator| separator + 1)..];
        if !is_free(server, source, tokens, index, &imports, scope_offset, replace, short) {
            continue;
        }
        let edit = insertion(source, tokens, &statements, scope_offset, name);
        if let Some(edit) = edit.filter(|edit| edit.range.end <= replace.start) {
            item.insert = None;
            item.additional_edits.push(edit);
        }
    }
}

/// Whether the namespace doesn't use the short name for another class. A name that is written on its own and doesn't
/// belong to a class yet stays allowed, because the new import gives it one.
fn is_free(
    server: &Server,
    source: &str,
    tokens: &[Token<'_>],
    index: &SemanticIndex,
    imports: &[&ImportBinding],
    scope_offset: u32,
    replace: Range,
    short: &[u8],
) -> bool {
    if imports.iter().any(|binding| binding.alias.eq_ignore_ascii_case(short)) {
        return false;
    }
    let namespace = namespace_token(tokens, scope_offset);
    let same_scope = |offset: u32| namespace_token(tokens, offset) == namespace;
    let first_part = |name: &[u8]| name.split(|byte| *byte == b'\\').next().unwrap_or_default().len();
    let source = source.as_bytes();
    for occurrence in &index.occurrences {
        if occurrence.imported || occurrence.range.touches(replace.start) {
            continue;
        }
        let written = &source[occurrence.range.start as usize..occurrence.range.end as usize];
        // A class import also resolves the first part of a function or constant name such as `Thing\run`.
        let uses_imports = match index.symbols[occurrence.symbol as usize].kind {
            SymbolKind::ClassLike => true,
            SymbolKind::Function | SymbolKind::Constant => written.contains(&b'\\'),
            SymbolKind::Namespace | SymbolKind::Variable => false,
        };
        if !uses_imports {
            continue;
        }
        if !written[..first_part(written)].eq_ignore_ascii_case(short) || !same_scope(occurrence.range.start) {
            continue;
        }
        let class = &index.symbols[occurrence.symbol as usize].name;
        if occurrence.declaration || written.len() != short.len() || server.codebase().get_class_like(class).is_some() {
            return false;
        }
    }

    // The semantic index leaves out the names in docblocks.
    let mut in_docblock = false;
    for token in tokens.iter().filter(|token| token.kind == TokenKind::DocBlockComment) {
        let names = token
            .value
            .split(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'\\' | b'$') || *byte >= 0x80));
        for name in names {
            if !name[..first_part(name)].eq_ignore_ascii_case(short) || !same_scope(token.start.offset) {
                continue;
            }
            if name.len() != short.len() {
                return false;
            }
            in_docblock = true;
        }
    }

    !in_docblock || !namespace_has_class(server, tokens, scope_offset, short)
}

fn namespace_has_class(server: &Server, tokens: &[Token<'_>], scope_offset: u32, short: &[u8]) -> bool {
    let namespace = namespace_token(tokens, scope_offset)
        .and_then(|index| tokens[index + 1..].iter().find(|token| !lookup::is_trivia(token.kind)))
        .filter(|token| matches!(token.kind, TokenKind::Identifier | TokenKind::QualifiedIdentifier));
    match namespace {
        Some(namespace) => {
            server.codebase().get_class_like(&[namespace.value, b"\\".as_slice(), short].concat()).is_some()
        }
        None => server.codebase().get_class_like(short).is_some(),
    }
}

fn namespace_token(tokens: &[Token<'_>], scope_offset: u32) -> Option<usize> {
    tokens[..tokens.partition_point(|token| token.start.offset <= scope_offset)]
        .iter()
        .enumerate()
        .rposition(|(index, token)| token.kind == TokenKind::Namespace && declares_namespace(tokens, index))
}

/// The keyword is also a valid name for a member, and starts a relative name such as `namespace\Thing`.
fn declares_namespace(tokens: &[Token<'_>], index: usize) -> bool {
    let is_member = lookup::previous(tokens, index).is_some_and(|previous| {
        matches!(
            tokens[previous].kind,
            TokenKind::MinusGreaterThan | TokenKind::QuestionMinusGreaterThan | TokenKind::ColonColon
        )
    });
    let next = tokens[index + 1..].iter().find(|token| !lookup::is_trivia(token.kind));
    !is_member
        && next.is_some_and(|next| {
            matches!(next.kind, TokenKind::Identifier | TokenKind::QualifiedIdentifier | TokenKind::LeftBrace)
        })
}

/// A `use` statement that imports classes.
struct Statement<'a> {
    range: Range,
    target: &'a [u8],
}

fn statements<'a>(tokens: &[Token<'_>], imports: &[&'a ImportBinding]) -> Vec<Statement<'a>> {
    let mut statements: Vec<Statement<'a>> = Vec::new();
    for binding in imports {
        let target = tokens.partition_point(|token| token.start.offset < binding.target_range.start);
        let Some(start) = tokens[..target].iter().rposition(|token| token.kind == TokenKind::Use) else { continue };
        let Some(end) = tokens[target..].iter().find(|token| token.kind == TokenKind::Semicolon) else { continue };
        let range = Range::new(tokens[start].start.offset, lookup::token_end(end));
        if statements.last().is_none_or(|last| last.range != range) {
            statements.push(Statement { range, target: &binding.target });
        }
    }
    statements
}

/// Sorted imports stay sorted. Otherwise the new import is the last one.
fn insertion(
    source: &str,
    tokens: &[Token<'_>],
    statements: &[Statement<'_>],
    scope_offset: u32,
    name: &[u8],
) -> Option<TextReplacement> {
    let line = newline(source);
    let statement = format!("use {};", std::str::from_utf8(name).ok()?);
    let at = |offset: u32, new_text: String| TextReplacement { range: Range::new(offset, offset), new_text };

    if let Some(last) = statements.last() {
        let key = |name: &[u8]| name.to_ascii_lowercase();
        let is_sorted = statements.is_sorted_by_key(|statement| key(statement.target));
        let next = statements.iter().find(|statement| is_sorted && key(statement.target) > key(name));
        let indent = indentation(source, last.range.start as usize);
        return Some(match next {
            Some(next) => at(next.range.start, format!("{statement}{line}{indent}")),
            None => at(end_with_comment(tokens, last.range.end), format!("{line}{indent}{statement}")),
        });
    }

    if let Some(namespace) = namespace_token(tokens, scope_offset) {
        let body = tokens[namespace..]
            .iter()
            .find(|token| matches!(token.kind, TokenKind::Semicolon | TokenKind::LeftBrace))?;
        let separator = if body.kind == TokenKind::LeftBrace { format!("{line}    ") } else { format!("{line}{line}") };
        return Some(at(end_with_comment(tokens, lookup::token_end(body)), format!("{separator}{statement}")));
    }

    Some(at(end_of_header(tokens)?, format!("{line}{line}{statement}")))
}

/// The end of the opening tag, the `declare` statements and the docblock of the file. A docblock that is followed by
/// an empty line belongs to the file.
fn end_of_header(tokens: &[Token<'_>]) -> Option<u32> {
    let open = tokens.iter().position(|token| token.kind != TokenKind::InlineShebang)?;
    if tokens[open].kind != TokenKind::OpenTag {
        return None;
    }
    let mut end = lookup::token_end(&tokens[open]);
    let mut index = open + 1;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Whitespace => {}
            TokenKind::DocBlockComment
                if tokens.get(index + 1).is_some_and(|next| {
                    next.kind == TokenKind::Whitespace && memchr::memchr_iter(b'\n', next.value).count() > 1
                }) =>
            {
                end = lookup::token_end(token);
            }
            TokenKind::Declare => {
                index += tokens[index..].iter().position(|token| token.kind == TokenKind::Semicolon)?;
                end = lookup::token_end(&tokens[index]);
            }
            _ => break,
        }
        index += 1;
    }
    Some(end)
}

/// Moves the offset behind a comment on the same line.
fn end_with_comment(tokens: &[Token<'_>], offset: u32) -> u32 {
    let next = tokens.partition_point(|token| token.start.offset < offset);
    let mut end = offset;
    for token in &tokens[next..] {
        if token.kind.is_comment() {
            end = lookup::token_end(token);
        } else if token.kind != TokenKind::Whitespace || token.value.contains(&b'\n') {
            break;
        }
    }
    end
}
