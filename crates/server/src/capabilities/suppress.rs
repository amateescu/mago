use foldhash::HashMap;
use mago_allocator::LocalArena;
use mago_collector::pragma::Pragma;
use mago_database::file::{File, FileId};
use mago_span::HasSpan;
use mago_syntax::cst::*;

use crate::diagnostics::primary_annotation;
use crate::suppressions::Tool;
use crate::{CodeActionItem, CodeActionKind, Range, Server, TextReplacement};

use super::code_action::{FileIssue, diagnostic_data, overlaps};
use super::refactor_edits::{find_child, host_file, indentation, newline, parse};

/// The codes of issues that no pragma suppresses: syntax errors, and reports about pragmas themselves.
const UNSUPPRESSIBLE: &[&str] = &["parse", "syntax", "semantics", "unfulfilled-expect", "unused-pragma"];

/// The names of the pragma category of each tool. The first one is written.
const CATEGORIES: [&[&str]; 3] = [&["analysis", "analyzer", "analyser"], &["lint", "linter"], &["guard"]];

/// Offers a `@mago-expect` comment for each code reported at the selection.
pub(super) fn suppress_issues(
    server: &Server,
    file_id: FileId,
    issues: &[FileIssue<'_>],
    start: u32,
    end: u32,
) -> Option<Vec<CodeActionItem>> {
    let selected: Vec<_> =
        issues.iter().filter(|found| !found.hidden && overlaps(found.issue, file_id, start, end)).collect();
    if selected.is_empty() {
        return None;
    }

    let file = host_file(server, file_id, start, end)?;
    let arena = LocalArena::new();
    let program = parse(server, &arena, &file)?;
    // A pragma also matches the issues that are hidden by a baseline or the configuration.
    let targets: Vec<_> = issues.iter().filter_map(|found| Target::of(&file, found)).collect();
    let mut suppressed = Vec::new();
    let mut actions = Vec::new();
    for found in selected {
        let Some(target) = Target::of(&file, found) else { continue };
        if suppressed.contains(&target) {
            continue;
        }

        if let Some(mut action) = suppress(server, &file, program, &target, &targets) {
            action.diagnostic = diagnostic_data(found.issue);
            actions.push(action);
        }
        suppressed.push(target);
    }

    Some(actions)
}

/// What one pragma suppresses: the issues of a tool with one code that start on one line.
#[derive(PartialEq, Eq)]
struct Target<'issue> {
    category: &'static str,
    code: &'issue str,
    line: u32,
}

impl<'issue> Target<'issue> {
    fn of(file: &File, found: &FileIssue<'issue>) -> Option<Self> {
        let code = found.issue.code.as_deref().filter(|code| !UNSUPPRESSIBLE.contains(code))?;
        let primary = primary_annotation(found.issue).filter(|_| found.suppressible)?;
        let category = match found.tool {
            Tool::Analyzer => CATEGORIES[0],
            Tool::Linter => CATEGORIES[1],
            Tool::Guard => CATEGORIES[2],
        }[0];

        Some(Self { category, code, line: file.line_number(primary.span.start.offset) })
    }
}

fn suppress(
    server: &Server,
    file: &File,
    program: &Program<'_>,
    target: &Target<'_>,
    targets: &[Target<'_>],
) -> Option<CodeActionItem> {
    let source = std::str::from_utf8(&file.contents).ok()?;
    let offset = comment_line(file, program, target.line)?;
    let line = &source[offset as usize..];
    let code_offset = offset + (line.len() - line.trim_start_matches([' ', '\t']).len()) as u32;
    let first = file.line_number(offset);
    let issues_in = |lines: std::ops::RangeInclusive<u32>| {
        let same = |other: &&Target<'_>| other.category == target.category && other.code == target.code;
        targets.iter().filter(same).filter(|other| lines.contains(&other.line)).count()
    };
    // The comment also applies to the lines between it and the issue.
    let covered = issues_in(first..=target.line);
    // Above a declaration, a code without a count covers every issue in the declaration, also later ones.
    let is_declaration = declares_at(Node::Program(program), code_offset);
    let count = if covered == 1 && !is_declaration { String::new() } else { format!("({covered})") };
    let code = format!("{}{count}", target.code);
    let pragma = format!("@mago-expect {}:{code}", target.category);

    let existing = if is_declaration { pragma_above(file, program, code_offset) } else { None };
    let edit = match existing {
        Some(existing) => existing.add(source, target.category, &code, &pragma),
        None => {
            let comment = format!("{}// {pragma}{}", indentation(source, code_offset as usize), newline(source));
            TextReplacement { range: Range::new(offset, offset), new_text: comment }
        }
    };

    let at = edit.range.start as usize;
    let changed = format!("{}{}{}", &source[..at], edit.new_text, &source[at..]);
    let changed = File::ephemeral(file.name.clone(), changed.into_bytes().into());
    let arena = LocalArena::new();
    // Outside PHP tags, the comment would be text of the page.
    let pragma_start = edit.range.start + edit.new_text.find(target.code)? as u32;
    let is_comment = |trivia: &Trivia<'_>| {
        trivia.kind.is_comment() && trivia.start_offset() < pragma_start && pragma_start < trivia.end_offset()
    };
    if !parse(server, &arena, &changed)?.trivia.iter().any(is_comment) {
        return None;
    }

    Some(CodeActionItem {
        title: format!("Suppress with {pragma}"),
        kind: CodeActionKind::QuickFix,
        edits: HashMap::from_iter([(file.id, vec![edit])]),
        diagnostic: None,
        preferred: false,
    })
}

/// The start of the closest line, at or above the given one, that doesn't begin inside a string or a comment.
fn comment_line(file: &File, program: &Program<'_>, line: u32) -> Option<u32> {
    let mut offset = file.get_line_start_offset(line)?;
    while let Some(start) = enclosing_text(program, offset) {
        offset = file.get_line_start_offset(file.line_number(start))?;
    }

    Some(offset)
}

/// The start of the string or the comment around the offset.
fn enclosing_text(program: &Program<'_>, offset: u32) -> Option<u32> {
    fn string_around(node: Node<'_, '_>, offset: u32) -> Option<u32> {
        if !(node.start_offset() < offset && offset < node.end_offset()) {
            return None;
        }

        match node {
            Node::LiteralString(_) | Node::CompositeString(_) => Some(node.start_offset()),
            _ => find_child(node, |child| string_around(child, offset)),
        }
    }

    let around = |trivia: &&Trivia<'_>| {
        trivia.kind.is_comment() && trivia.start_offset() < offset && offset < trivia.end_offset()
    };

    string_around(Node::Program(program), offset)
        .or_else(|| program.trivia.iter().find(around).map(HasSpan::start_offset))
}

/// The last pragma in a comment, and the comment.
struct ExistingPragma {
    comment: Range,
    /// Where the pragma starts.
    start: u32,
    /// Where another code can be added. Only for `@mago-expect`.
    codes_end: Option<u32>,
    /// The first name of the category.
    category: &'static str,
}

impl ExistingPragma {
    /// Adds a pragma without moving the existing one away from its declaration. A pragma applies to a whole
    /// declaration only when nothing but whitespace is between its comment and the declaration.
    fn add(&self, source: &str, category: &str, code: &str, pragma: &str) -> TextReplacement {
        let insert = |offset: usize, new_text: String| TextReplacement {
            range: Range::new(offset as u32, offset as u32),
            new_text,
        };
        let line_of = |offset: usize| source[..offset].rfind(['\n', '\r']).map_or(0, |end| end + 1);
        let comment = self.comment.start as usize;
        let pragma_line = line_of(self.start as usize);
        let newline = newline(source);
        if pragma_line > comment {
            let prefix = &source[pragma_line..self.start as usize];
            return insert(pragma_line, format!("{prefix}{pragma}{newline}"));
        }

        if let Some(end) = self.codes_end.filter(|_| self.category == category) {
            return insert(end as usize, format!(",{code}"));
        }

        insert(line_of(comment), format!("{}// {pragma}{newline}", indentation(source, comment)))
    }
}

/// The last pragma in the comment directly above the declaration at the offset.
fn pragma_above(file: &File, program: &Program<'_>, declaration: u32) -> Option<ExistingPragma> {
    let comment =
        program.trivia.iter().rfind(|trivia| trivia.kind.is_comment() && trivia.end_offset() <= declaration)?;
    if !file.contents[comment.end_offset() as usize..declaration as usize].trim_ascii().is_empty() {
        return None;
    }

    let arena = LocalArena::new();
    let (category, last) = CATEGORIES
        .iter()
        .filter_map(|names| {
            Some((names[0], *Pragma::extract(&arena, file, std::slice::from_ref(comment), names).last()?))
        })
        .max_by_key(|(_, pragma)| pragma.code_span.end.offset)?;
    Some(ExistingPragma {
        comment: comment.span().into(),
        start: last.span.start.offset,
        codes_end: last.kind.is_expect().then_some(last.code_span.end.offset),
        category,
    })
}

/// Whether a declaration or a class member starts at the offset.
fn declares_at(node: Node<'_, '_>, offset: u32) -> bool {
    if !(node.start_offset() <= offset && offset < node.end_offset()) {
        return false;
    }

    let declares = match node {
        Node::Statement(statement) => statement.is_declaration(),
        Node::ClassLikeMember(_) => true,
        _ => false,
    };
    declares && node.start_offset() == offset
        || find_child(node, |child| declares_at(child, offset).then_some(())).is_some()
}
