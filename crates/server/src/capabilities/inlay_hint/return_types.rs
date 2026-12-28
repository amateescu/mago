use foldhash::HashMap;
use mago_analyzer::artifacts::editor::EditorFileData;
use mago_codex::identifier::method::MethodIdentifier;
use mago_codex::metadata::CodebaseMetadata;
use mago_codex::metadata::function_like::FunctionLikeMetadata;
use mago_codex::ttype::TType;
use mago_codex::ttype::atomic::TAtomic;
use mago_codex::ttype::atomic::callable::TCallable;
use mago_codex::ttype::atomic::object::TObject;
use mago_codex::ttype::atomic::scalar::TScalar;
use mago_codex::ttype::display::NameDisplay;
use mago_codex::ttype::union::TUnion;
use mago_database::file::File;
use mago_span::{Position, Span};
use mago_syntax::token::{Token, TokenKind};

use crate::call_analysis::lexical_class;
use crate::domain::{HintKind, InlayHintItem};
use crate::file_analysis::FileAnalysis;
use crate::semantic_index::ScopeKind;
use crate::symbol_resolution::{declared_functions, is_hidden_class_like};
use crate::{Range, Server};

impl Server {
    /// The return types of the functions in `requested` that don't declare one. The type in the docblock is
    /// used first, then the type of the returned values.
    pub(super) fn return_type_hints(
        &self,
        file: &File,
        analysis: &FileAnalysis,
        editor: Option<&EditorFileData>,
        tokens: &[Token<'_>],
        pairs: &[u32],
        requested: Range,
        out: &mut Vec<InlayHintItem>,
    ) {
        let codebase = self.codebase();
        let named: HashMap<Range, &FunctionLikeMetadata> = declared_functions(codebase, file.id)
            .filter_map(|key| codebase.get_function_like(&key))
            .map(|function| (Range::from(function.span), function))
            .collect();
        for scope in &analysis.semantic().scopes {
            if scope.range.end <= requested.start || scope.range.start >= requested.end {
                continue;
            }
            let anonymous = match scope.kind {
                ScopeKind::Closure | ScopeKind::ArrowFunction => true,
                ScopeKind::Function | ScopeKind::Method => false,
                _ => continue,
            };
            let Some(offset) = return_type_offset(tokens, pairs, scope.range) else { continue };
            if offset < requested.start || offset >= requested.end {
                continue;
            }
            let span = Span::new(file.id, Position::new(scope.range.start), Position::new(scope.range.end));
            let function = if anonymous {
                codebase.get_closure_at(file, span)
            } else {
                named.get(&scope.range).copied().or_else(|| anonymous_class_method(codebase, file, analysis, span))
            };
            let Some(function) = function else { continue };
            if matches!(function.name.as_bytes(), b"__construct" | b"__destruct") {
                continue;
            }
            let inferred = || editor?.return_types.of((scope.range.start, scope.range.end)).filter(|ty| !ty.is_mixed());
            let Some(ty) = function.return_type_metadata.as_ref().map(|ty| &ty.type_union).or_else(inferred) else {
                continue;
            };
            let names = NameDisplay::for_types(codebase, std::iter::once(ty));
            let label = short_type(&names, ty);
            let tooltip = is_shortened(&names, ty).then(|| names.union(ty));
            out.push(InlayHintItem { offset, label: format!(": {label}"), kind: HintKind::Type, tooltip });
        }
    }
}

/// Where a return type can be written: after the parameters, or after the `use` clause of a closure. Returns
/// `None` when there is a return type already.
fn return_type_offset(tokens: &[Token<'_>], pairs: &[u32], function: Range) -> Option<u32> {
    let mut index = tokens.partition_point(|token| token.start.offset < function.start);
    while !matches!(tokens.get(index)?.kind, TokenKind::Function | TokenKind::Fn) {
        index = if tokens[index].kind == TokenKind::HashLeftBracket { closing(pairs, index)? + 1 } else { index + 1 };
    }
    while tokens.get(index)?.kind != TokenKind::LeftParenthesis {
        index += 1;
    }
    let mut close = closing(pairs, index)?;
    if tokens.get(close + 1)?.kind == TokenKind::Use {
        close = closing(pairs, close + 2)?;
    }
    let end = Range::from(&tokens[close]).end;
    (tokens.get(close + 1)?.kind != TokenKind::Colon && end <= function.end).then_some(end)
}

fn closing(pairs: &[u32], open: usize) -> Option<usize> {
    pairs.get(open).filter(|close| **close != u32::MAX).map(|close| *close as usize).filter(|close| *close > open)
}

/// The methods of anonymous classes aren't part of the file signature.
fn anonymous_class_method<'a>(
    codebase: &'a CodebaseMetadata,
    file: &File,
    analysis: &FileAnalysis,
    span: Span,
) -> Option<&'a FunctionLikeMetadata> {
    let class = lexical_class(codebase, file, analysis, span.start.offset)?;
    let methods = class.methods.iter().map(|name| MethodIdentifier::new(class.name, *name));
    methods.filter_map(|method| codebase.get_method_by_id(&method)).find(|method| method.span == span)
}

/// The type as it would be written in a native declaration, without literal values, array shapes and type
/// parameters. A type without a native form keeps its docblock form.
fn short_type(names: &NameDisplay<'_>, ty: &TUnion) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut add = |part: String| {
        if !parts.contains(&part) {
            parts.push(part);
        }
    };
    let mut nullable = false;
    for atomic in ty.types.iter() {
        if atomic.is_null() {
            nullable = true;
            continue;
        }
        if let TAtomic::Conditional(conditional) = atomic {
            for branch in [&conditional.then, &conditional.otherwise] {
                nullable |= branch.has_null();
                branch
                    .types
                    .iter()
                    .filter(|atomic| !atomic.is_null())
                    .for_each(|atomic| add(short_atomic(names, atomic)));
            }
            continue;
        }
        // `false` is a native type in a union.
        let is_false = ty.types.len() > 1 && matches!(atomic, TAtomic::Scalar(scalar) if scalar.is_false());
        add(if is_false { "false".to_owned() } else { short_atomic(names, atomic) });
    }
    match parts.as_slice() {
        [] => "null".to_owned(),
        [part] if nullable && !part.contains(['|', '&']) && part != "mixed" => format!("?{part}"),
        _ => {
            if nullable {
                parts.push("null".to_owned());
            }
            parts.join("|")
        }
    }
}

/// Whether the short form leaves out details, such as the type of array values.
fn is_shortened(names: &NameDisplay<'_>, ty: &TUnion) -> bool {
    ty.types.iter().filter(|atomic| !atomic.is_null()).any(|atomic| {
        let full = names.union(&TUnion::from_atomic(atomic.clone()));
        !matches!(full.as_str(), "false" | "array<array-key, mixed>")
            && !matches!(atomic, TAtomic::Object(TObject::Named(named))
                if named.is_static || named.is_this || is_hidden_class_like(named.name.as_bytes()))
            && !matches!(atomic, TAtomic::Reference(_))
            && (matches!(atomic, TAtomic::Conditional(_)) || short_atomic(names, atomic) != full)
    })
}

fn short_atomic(names: &NameDisplay<'_>, atomic: &TAtomic) -> String {
    let name = match atomic {
        TAtomic::Scalar(TScalar::Bool(_)) => "bool",
        TAtomic::Scalar(TScalar::Integer(_)) => "int",
        TAtomic::Scalar(TScalar::Float(_)) => "float",
        TAtomic::Scalar(TScalar::String(_) | TScalar::ClassLikeString(_)) => "string",
        TAtomic::Scalar(TScalar::ArrayKey) => "int|string",
        TAtomic::Array(_) => "array",
        TAtomic::Iterable(_) => "iterable",
        TAtomic::Mixed(_) => "mixed",
        TAtomic::Callable(TCallable::Signature(signature)) if signature.is_closure() => "Closure",
        TAtomic::Callable(TCallable::Alias(function)) if function.is_closure() => "Closure",
        TAtomic::Callable(_) => "callable",
        TAtomic::Object(object) if !atomic.has_intersection_types() => match object {
            TObject::Named(named) if named.is_static || named.is_this => "static",
            TObject::Named(named) if is_hidden_class_like(named.name.as_bytes()) => "object",
            TObject::Named(named) => return names.class_name(named.name),
            TObject::Enum(case) => return names.class_name(case.name),
            _ => "object",
        },
        // A constant or an enum case named in a docblock, such as `Suit::Hearts`.
        TAtomic::Reference(_) => {
            let name = names.union(&TUnion::from_atomic(atomic.clone()));
            return match name.strip_prefix("unknown-ref(").and_then(|name| name.strip_suffix(')')) {
                Some(name) => name.to_owned(),
                None => name,
            };
        }
        _ => return names.union(&TUnion::from_atomic(atomic.clone())),
    };
    name.to_owned()
}
