use foldhash::HashSet;
use mago_analyzer::artifacts::editor::EditorFileData;
use mago_analyzer::artifacts::editor::MemberReference;
use mago_analyzer::artifacts::editor::MethodReference;
use mago_codex::identifier::function_like::FunctionLikeIdentifier;
use mago_codex::identifier::method::MethodIdentifier;
use mago_codex::metadata::CodebaseMetadata;
use mago_codex::metadata::class_like::ClassLikeMetadata;
use mago_codex::metadata::constant::ConstantMetadata;
use mago_codex::metadata::function_like::FunctionLikeMetadata;
use mago_codex::metadata::parameter::FunctionLikeParameterMetadata;
use mago_database::DatabaseReader;
use mago_database::file::File;
use mago_database::file::FileId;
use mago_span::Position;
use mago_span::Span;
use mago_syntax::token::Token;
use mago_syntax::token::TokenKind;
use mago_word::Word;

use crate::Range;
use crate::Server;
use crate::call_analysis::binds_this;
use crate::call_analysis::lexical_class;
use crate::capabilities::type_hierarchy::descendants;
use crate::file_analysis::FileAnalysis;
use crate::lookup::is_trivia;
use crate::semantic_index::BindingKind;
use crate::semantic_index::Occurrence;
use crate::semantic_index::ScopeKind;
use crate::semantic_index::SemanticIndex;
use crate::semantic_index::SymbolKind;

#[must_use]
pub fn resolved_symbol_name<'a>(
    codebase: &CodebaseMetadata,
    source: &'a [u8],
    index: &'a SemanticIndex,
    occurrence: &Occurrence,
) -> &'a [u8] {
    let symbol = &index.symbols[occurrence.symbol as usize];
    if occurrence.declaration
        || occurrence.imported
        || !matches!(symbol.kind, SymbolKind::Function | SymbolKind::Constant)
    {
        return &symbol.name;
    }
    let Some(raw) = source.get(occurrence.range.start as usize..occurrence.range.end as usize) else {
        return &symbol.name;
    };
    if raw.contains(&b'\\') {
        return &symbol.name;
    }
    let exists = |name: &[u8]| match symbol.kind {
        SymbolKind::Function => codebase.get_function(name).is_some(),
        SymbolKind::Constant => codebase.get_constant(name).is_some(),
        _ => false,
    };
    if !exists(&symbol.name) && exists(raw) { raw } else { &symbol.name }
}

/// Synthetic or reserved class-likes users cannot name; `key` is a lowercase class key.
#[inline]
#[must_use]
pub(crate) fn is_hidden_class_like(key: &[u8]) -> bool {
    match key.first() {
        Some(b'{') => true,
        Some(b'_') => key.starts_with(b"__internal_do_not_use__"),
        _ => false,
    }
}

pub(crate) fn same_name(kind: SymbolKind, left: &[u8], right: &[u8]) -> bool {
    if kind == SymbolKind::Constant { left == right } else { left.eq_ignore_ascii_case(right) }
}

pub(crate) fn may_refer_to(kind: SymbolKind, candidate: &[u8], name: &[u8]) -> bool {
    same_name(kind, candidate, name)
        || (matches!(kind, SymbolKind::Function | SymbolKind::Constant)
            && !name.contains(&b'\\')
            && same_name(kind, short_name(candidate), name))
}

pub(crate) fn short_name(name: &[u8]) -> &[u8] {
    name.rsplit(|byte| *byte == b'\\').next().unwrap_or_default()
}

/// The name of a global constant: the identifier of its `const` item, or the
/// string contents of the `define()` call that declares it.
pub(crate) fn constant_name_span(database: &impl DatabaseReader, constant: &ConstantMetadata) -> Span {
    let span = constant.span;
    let Some(source) = database
        .get_ref(&span.file_id)
        .ok()
        .and_then(|file| file.contents.get(span.start.offset as usize..span.end.offset as usize))
    else {
        return span;
    };
    if is_define_call(source) {
        let Some(open) = memchr::memchr2(b'\'', b'"', source) else { return span };
        let Some(length) = memchr::memchr(source[open], &source[open + 1..]) else { return span };
        return span.subspan(open as u32 + 1, (open + 1 + length) as u32);
    }
    let name = short_name(constant.name.as_bytes());
    if source.starts_with(name) { span.subspan(0, name.len() as u32) } else { span }
}

pub(crate) fn is_define_call(source: &[u8]) -> bool {
    source.strip_prefix(b"define").is_some_and(|rest| rest.trim_ascii_start().starts_with(b"("))
}

/// Where the source names a method. The built-in methods of an enum span the whole enum instead.
pub(crate) fn method_name_span(method: &FunctionLikeMetadata) -> Option<Span> {
    method.name_span.filter(|span| *span != method.span)
}

pub(crate) fn declared_member_at(server: &mut Server, file: FileId, offset: u32) -> Option<Span> {
    let contains = |span: &Span| span.file_id == file && span.start.offset <= offset && offset < span.end.offset;
    let class = server.class_at(file, offset)?.name;
    let codebase = server.codebase();
    let class = codebase.get_class_like_by_name(class)?;
    let methods = class.methods.iter().filter_map(|name| codebase.get_method(class.name.as_bytes(), name.as_bytes()));
    let constants = class.constants.values().map(|constant| Span {
        end: Position::new(constant.span.start.offset + constant.name.as_bytes().len() as u32),
        ..constant.span
    });
    methods
        .filter_map(method_name_span)
        .chain(class.properties.values().filter_map(|property| property.name_span))
        .chain(constants)
        .chain(class.enum_cases.values().map(|case| case.name_span))
        .find(contains)
}

pub(crate) fn declared_method_at(server: &mut Server, file: FileId, offset: u32) -> Option<MethodIdentifier> {
    let class = server.class_at(file, offset)?.name;
    let codebase = server.codebase();
    codebase.get_class_like_by_name(class)?.methods.iter().map(|name| MethodIdentifier::new(class, *name)).find(|id| {
        codebase
            .get_method_by_id(id)
            .and_then(method_name_span)
            .is_some_and(|span| span.file_id == file && span.start.offset <= offset && offset < span.end.offset)
    })
}

/// How a call to a declaration is related to a method.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MethodRelation {
    /// The declaration is the method itself.
    Declared,
    /// The method overrides or implements the declaration, so a call to the declaration can run the method.
    Overridden,
    /// The declaration implements the abstract method of this class, or declares it again.
    Implementation(Word),
}

impl MethodRelation {
    /// Whether the call is a reference of the method. `source` is the file with the call.
    pub(crate) fn includes(self, codebase: &CodebaseMetadata, source: &[u8], call: &MethodReference) -> bool {
        match self {
            Self::Declared => true,
            Self::Overridden => !names_its_class(source, call),
            // An implementation can be inherited from a class that doesn't implement the interface.
            Self::Implementation(class) => {
                codebase.is_instance_of(call.receiver_class.as_bytes(), class.as_bytes())
                    || codebase.is_instance_of(call.method.get_class_name().as_bytes(), class.as_bytes())
            }
        }
    }
}

/// Whether the call runs the method of one class, such as `parent::run()` or `Base::run()`, and never an override.
fn names_its_class(source: &[u8], call: &MethodReference) -> bool {
    let (start, end) = call.receiver_span;
    let Some(receiver) = source.get(start as usize..end as usize) else { return false };
    call.static_access
        && !receiver.eq_ignore_ascii_case(b"static")
        && receiver.iter().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'\\' | 0x80..))
}

/// The declarations whose calls can be references of `method`.
pub(crate) fn related_declarations(
    codebase: &CodebaseMetadata,
    method: MethodIdentifier,
) -> Vec<(Span, MethodRelation)> {
    let class = method.get_class_name();
    let declared = codebase.get_method_by_id(&method);
    let mut related: Vec<_> =
        declared.and_then(method_name_span).into_iter().map(|span| (span, MethodRelation::Declared)).collect();
    related.extend(overridden_declarations(codebase, method).map(|span| (span, MethodRelation::Overridden)));
    let is_abstract = declared
        .and_then(|method| method.method_metadata.as_ref())
        .is_some_and(|method| method.is_abstract && !method.is_constructor);
    if is_abstract {
        let mut seen: HashSet<_> = related.iter().map(|(span, _)| *span).collect();
        related.extend(
            descendants(codebase, class.as_bytes())
                .filter_map(|child| {
                    let method = MethodIdentifier::new(child.name, method.get_method_name());
                    codebase.get_declaring_method_by_id(&method).and_then(method_name_span)
                })
                .filter(|span| seen.insert(*span))
                .map(|span| (span, MethodRelation::Implementation(class))),
        );
    }
    related
}

/// The parent and interface declarations overridden or implemented by `method`.
pub(crate) fn overridden_declarations(
    codebase: &CodebaseMetadata,
    method: MethodIdentifier,
) -> impl Iterator<Item = Span> + '_ {
    overridden_methods(codebase, method).map(|(_, span)| span)
}

pub(crate) fn overridden_methods(
    codebase: &CodebaseMetadata,
    method: MethodIdentifier,
) -> impl Iterator<Item = (MethodIdentifier, Span)> + '_ {
    codebase
        .get_class_like_by_name(method.get_class_name())
        .and_then(|class| class.overridden_method_ids.get(&method.get_method_name()))
        .into_iter()
        .flat_map(|parents| parents.values())
        .filter_map(|parent| Some((*parent, codebase.get_method_by_id(parent).and_then(method_name_span)?)))
}

pub(crate) fn methods_at(data: &EditorFileData, offset: u32) -> &[MethodReference] {
    rows_at(&data.methods, offset, |row| row.selector_span)
}

pub(crate) fn members_at(data: &EditorFileData, offset: u32) -> &[MemberReference] {
    rows_at(&data.members, offset, |row| row.selector_span)
}

fn rows_at<T>(rows: &[T], offset: u32, span: impl Fn(&T) -> (u32, u32)) -> &[T] {
    let rows = &rows[..rows.partition_point(|row| span(row).0 <= offset)];
    match rows.last().map(&span) {
        Some((start, end)) if offset < end => &rows[rows.partition_point(|row| span(row).0 < start)..],
        _ => &[],
    }
}

pub(crate) fn parameter_at<'a>(
    codebase: &'a CodebaseMetadata,
    file: &File,
    index: &SemanticIndex,
    offset: u32,
) -> Option<(&'a FunctionLikeParameterMetadata, Span)> {
    let occurrence = index.at_offset(offset)?;
    let symbol = &index.symbols[occurrence.symbol as usize];
    if !matches!(symbol.binding, Some(BindingKind::Parameter | BindingKind::PromotedProperty)) {
        return None;
    }
    let scope = index.scopes.get(symbol.scope? as usize)?;
    let function = match scope.kind {
        ScopeKind::Closure | ScopeKind::ArrowFunction => codebase
            .get_closure_at(file, Span::new(file.id, Position::new(scope.range.start), Position::new(scope.range.end))),
        ScopeKind::Function | ScopeKind::Method => named_function(codebase, file, scope.range).or_else(|| {
            if scope.kind != ScopeKind::Method {
                return None;
            }
            // Anonymous classes have no named file-signature node.
            codebase
                .function_likes
                .values()
                .find(|method| {
                    method.kind.is_method() && method.span.file_id == file.id && Range::from(method.span) == scope.range
                })
                .map(Box::as_ref)
        }),
        _ => None,
    }?;
    let parameter = function.parameters.iter().find(|parameter| {
        let span = parameter.name_span;
        span.file_id == file.id
            && (!occurrence.declaration || Range::from(span) == occurrence.range)
            && parameter.name.0.as_bytes().strip_prefix(b"$") == Some(symbol.name.as_ref())
    })?;
    Some((parameter, function.span))
}

fn named_function<'a>(codebase: &'a CodebaseMetadata, file: &File, scope: Range) -> Option<&'a FunctionLikeMetadata> {
    declared_functions(codebase, file.id)
        .filter_map(|key| codebase.get_function_like(&key))
        .find(|function| function.span.file_id == file.id && Range::from(function.span) == scope)
}

/// The named functions and methods that a file declares.
pub(crate) fn declared_functions(
    codebase: &CodebaseMetadata,
    file: FileId,
) -> impl Iterator<Item = FunctionLikeIdentifier> + '_ {
    codebase.file_signatures.get(&file).into_iter().flat_map(|signature| &signature.ast_nodes).flat_map(|node| {
        let function = node.is_function.then_some(FunctionLikeIdentifier::Function(node.name));
        let methods = node.children.iter().filter(|child| child.is_function);
        function.into_iter().chain(methods.map(move |child| FunctionLikeIdentifier::Method(node.name, child.name)))
    })
}

pub(crate) fn keyword_class_at<'a>(
    codebase: &'a CodebaseMetadata,
    file: &File,
    analysis: &FileAnalysis,
    tokens: &[Token<'_>],
    offset: u32,
) -> Option<(&'a ClassLikeMetadata, Range)> {
    let index = tokens.partition_point(|token| token.start.offset <= offset).checked_sub(1)?;
    let token = &tokens[index];
    let range = Range::from(token);
    if !range.contains(offset) {
        return None;
    }

    let next = tokens[index + 1..].iter().find(|token| !is_trivia(token.kind)).map(|token| token.kind);
    let previous = crate::lookup::previous(tokens, index).map(|index| tokens[index].kind);
    let class = match token.kind {
        TokenKind::Self_ => lexical_class(codebase, file, analysis, offset)?,
        TokenKind::Variable if token.value == b"$this" && binds_this(analysis, offset) => {
            lexical_class(codebase, file, analysis, offset)?
        }
        TokenKind::Parent => {
            codebase.get_class_like(lexical_class(codebase, file, analysis, offset)?.direct_parent_class?.as_bytes())?
        }
        TokenKind::Static
            if next == Some(TokenKind::ColonColon)
                || matches!(
                    previous,
                    Some(TokenKind::New | TokenKind::Instanceof | TokenKind::Colon | TokenKind::Pipe)
                ) && !matches!(next, Some(TokenKind::Function | TokenKind::Fn | TokenKind::Variable)) =>
        {
            lexical_class(codebase, file, analysis, offset)?
        }
        _ => return None,
    };

    Some((class, range))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_class_likes_are_synthetic_or_reserved() {
        assert!(is_hidden_class_like(b"{anonymous-class:a.php:1:1}"));
        assert!(is_hidden_class_like(b"__internal_do_not_use__x"));
        assert!(is_hidden_class_like(b"__internal_do_not_use__stringbackedenum"));
        assert!(!is_hidden_class_like(b"__php_incomplete_class"));
        assert!(!is_hidden_class_like(b"backedenum"));
        assert!(!is_hidden_class_like(b""));
    }
}
