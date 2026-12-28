use std::sync::Arc;

use foldhash::HashMap;
use mago_codex::identifier::method::MethodIdentifier;
use mago_codex::metadata::CodebaseMetadata;
use mago_database::DatabaseReader;
use mago_database::file::{File, FileId};
use mago_span::Span;
use mago_word::{Word, ascii_lowercase_word};

use crate::Server;
use crate::call_analysis::{ImplicitCalls, lexical_class};
use crate::capabilities::rename::phpdoc_class_at;
use crate::capabilities::type_hierarchy::{class_implementations, method_implementations, trait_users};
use crate::domain::{
    CodeLensItem, CodeLensKind, CodeLensTitle, DocumentSymbolItem, SymbolKind as DocumentSymbolKind, SymbolLocation,
};
use crate::file_analysis::FileAnalysis;
use crate::semantic_index::{SemanticIndex, SymbolKey, SymbolKind};
use crate::symbol_resolution::{
    MethodRelation, is_hidden_class_like, may_refer_to, method_name_span, overridden_declarations, overridden_methods,
    related_declarations, resolved_symbol_name, short_name,
};

pub(crate) type LensReferences = Vec<(CodeLensItem, Arc<[SymbolLocation]>)>;
pub(crate) type LensRelations = Vec<(CodeLensItem, Related)>;

#[derive(Clone, Copy)]
pub(crate) enum Related {
    ClassLike(Word),
    Method(MethodIdentifier),
}

impl Server {
    pub fn get_lens(&mut self, file_id: FileId) -> Vec<CodeLensItem> {
        let Some((file, analysis)) = self.lens_file(file_id) else { return Vec::new() };
        let mut items: Vec<_> = lenses(analysis.semantic(), file.size).map(|(item, _)| item).collect();
        items.extend(method_lenses(self.codebase(), &file, &analysis).into_iter().map(|(item, _)| item));
        items.sort_by_key(|item| item.offset);
        items
    }

    /// A lens keeps its rank among the declarations of its name while their number is unchanged; otherwise the
    /// declaration nearest its listed offset, counted from either end of the file, wins.
    pub fn locate_lens(&mut self, file_id: FileId, item: CodeLensItem) -> Option<CodeLensItem> {
        let mut declarations = match item.kind {
            CodeLensKind::Parents | CodeLensKind::Implementations => self.get_relation_lens(file_id),
            _ => self.get_lens(file_id),
        };
        declarations.retain(|lens| lens.kind == item.kind && lens.name == item.name);
        let index = if declarations.len() == item.siblings as usize && item.ordinal < item.siblings {
            item.ordinal as usize
        } else {
            let distance =
                |lens: &CodeLensItem| lens.offset.abs_diff(item.offset).min(lens.from_end.abs_diff(item.from_end));
            (0..declarations.len()).min_by_key(|index| distance(&declarations[*index]))?
        };
        Some(declarations.swap_remove(index))
    }

    pub fn get_lens_counts(&mut self, file_id: FileId) -> Vec<(CodeLensItem, usize)> {
        self.lens_references(file_id).iter().map(|(item, locations)| (item.clone(), locations.len())).collect()
    }

    /// The lenses for parents and implementations. A declaration that doesn't have any doesn't get a lens.
    pub fn get_relation_lens(&mut self, file_id: FileId) -> Vec<CodeLensItem> {
        self.lens_relations(file_id).iter().map(|(item, _)| item.clone()).collect()
    }

    pub fn resolve_lens(
        &mut self,
        file_id: FileId,
        item: CodeLensItem,
    ) -> Option<(CodeLensItem, CodeLensTitle, Arc<[SymbolLocation]>)> {
        if !matches!(item.kind, CodeLensKind::Parents | CodeLensKind::Implementations) {
            let (item, locations) = self.get_lens_references(file_id, item)?;
            return Some((item, CodeLensTitle::Count("reference"), locations));
        }
        let item = self.locate_lens(file_id, item)?;
        let (_, related) = *self.lens_relations(file_id).iter().find(|(lens, _)| *lens == item)?;
        let codebase = self.codebase();
        let (title, mut locations): (_, Vec<_>) = match related {
            Related::Method(method) if item.kind == CodeLensKind::Parents => {
                let locations = overridden_declarations(codebase, method).map(SymbolLocation::from).collect();
                (CodeLensTitle::Text(parent_title(codebase, method)?), locations)
            }
            _ => {
                let (noun, locations) = implementations(codebase, related)?;
                (CodeLensTitle::Count(noun), locations.collect())
            }
        };
        locations.sort_unstable();
        locations.dedup();
        Some((item, title, Arc::from(locations)))
    }

    fn lens_relations(&mut self, file_id: FileId) -> &[(CodeLensItem, Related)] {
        if !self.lens_relations.contains_key(&file_id) {
            let relations = self
                .lens_file(file_id)
                .map(|(file, analysis)| relation_lenses(self.codebase(), &file, &analysis))
                .unwrap_or_default();
            self.lens_relations.insert(file_id, relations);
        }

        &self.lens_relations[&file_id]
    }

    pub fn get_lens_references(
        &mut self,
        file_id: FileId,
        item: CodeLensItem,
    ) -> Option<(CodeLensItem, Arc<[SymbolLocation]>)> {
        let item = self.locate_lens(file_id, item)?;
        let (_, locations) = self.lens_references(file_id).iter().find(|(lens, _)| lens.offset == item.offset)?;
        Some((item, Arc::clone(locations)))
    }

    fn lens_references(&mut self, file_id: FileId) -> &[(CodeLensItem, Arc<[SymbolLocation]>)] {
        if !self.lens_references.contains_key(&file_id) {
            let lenses = self.find_lens_references(file_id);
            self.lens_references.insert(file_id, lenses);
        }

        &self.lens_references[&file_id]
    }

    fn find_lens_references(&mut self, file_id: FileId) -> LensReferences {
        let Some((file, analysis)) = self.lens_file(file_id) else { return Vec::new() };
        let mut slots: HashMap<(SymbolKind, &[u8]), usize> = HashMap::default();
        let mut lenses: Vec<_> = lenses(analysis.semantic(), file.size)
            .map(|(item, symbol)| {
                let next = slots.len();
                (item, *slots.entry((symbol.kind, &symbol.name)).or_insert(next))
            })
            .collect();
        let mut methods = Vec::new();
        let mut method_slots: HashMap<Span, Vec<(usize, MethodRelation)>> = HashMap::default();
        for (item, method) in method_lenses(self.codebase(), &file, &analysis) {
            let slot = slots.len() + methods.len();
            let mut declarations = Vec::new();
            for (span, relation) in related_declarations(self.codebase(), method) {
                method_slots.entry(span).or_default().push((slot, relation));
                if !matches!(relation, MethodRelation::Implementation(_)) {
                    declarations.push(span);
                }
            }
            let implicit = ImplicitCalls::of(self.database(), &declarations);
            methods.push((slot, implicit, declarations));
            lenses.push((item, slot));
        }
        methods.retain(|(_, implicit, _)| !implicit.is_empty());
        let mut locations = vec![Vec::new(); lenses.iter().map(|(_, slot)| slot + 1).max().unwrap_or(0)];
        if !lenses.is_empty() {
            let mut candidates = Vec::new();
            let mut lowered = Vec::new();
            for id in self.host_files() {
                let Some(analysis) = self.file_analysis_for(id) else { continue };
                if !method_slots.is_empty()
                    && let Some(editor) = self.editor_file(id)
                    && let Ok(source) = self.database().get(&id)
                {
                    let codebase = self.codebase();
                    for row in &editor.methods {
                        let related = row.declaration.and_then(|span| method_slots.get(&span)).into_iter().flatten();
                        for (slot, _) in
                            related.filter(|(_, relation)| relation.includes(codebase, &source.contents, row))
                        {
                            locations[*slot].push(SymbolLocation { file: id, range: row.selector_span.into() });
                        }
                    }
                    if !methods.is_empty() {
                        for (slot, implicit, declarations) in &methods {
                            locations[*slot].extend(
                                implicit
                                    .ranges(self.codebase(), &source, &analysis, Some(&editor), declarations, false)
                                    .map(|range| SymbolLocation { file: id, range }),
                            );
                        }
                    }
                }
                if slots.is_empty() {
                    continue;
                }
                let index = analysis.semantic();
                candidates.clear();
                candidates.extend(index.symbols.iter().map(|symbol| {
                    lens_kind(symbol.kind).is_some()
                        && (slots.contains_key(&(symbol.kind, &*symbol.name))
                            || (matches!(symbol.kind, SymbolKind::Function | SymbolKind::Constant)
                                && slots.contains_key(&(symbol.kind, short_name(&symbol.name)))))
                }));
                for (slot, name) in analysis
                    .doc_names
                    .iter()
                    .filter_map(|name| Some((*slots.get(&(SymbolKind::ClassLike, &*name.name))?, name)))
                {
                    if !name.shadowed || phpdoc_class_at(self, id, name.range.start).is_some() {
                        locations[slot].push(SymbolLocation { file: id, range: name.range });
                    }
                }
                if !candidates.contains(&true) {
                    continue;
                }
                let Ok(file) = self.database().get(&id) else { continue };
                for entry in
                    index.occurrences.iter().filter(|entry| !entry.declaration && candidates[entry.symbol as usize])
                {
                    let symbol = &index.symbols[entry.symbol as usize];
                    let mut name = resolved_symbol_name(self.codebase(), &file.contents, index, entry);
                    if symbol.kind != SymbolKind::Constant && name.iter().any(u8::is_ascii_uppercase) {
                        lowered.clear();
                        lowered.extend(name.iter().map(u8::to_ascii_lowercase));
                        name = &lowered;
                    }
                    if let Some(&slot) = slots.get(&(symbol.kind, name))
                        && may_refer_to(symbol.kind, &symbol.name, name)
                    {
                        locations[slot].push(SymbolLocation { file: id, range: entry.range });
                    }
                }
            }
        }

        let locations: Vec<Arc<[SymbolLocation]>> = locations
            .into_iter()
            .map(|mut found: Vec<SymbolLocation>| {
                found.sort_unstable();
                found.dedup();
                Arc::from(found)
            })
            .collect();
        lenses.sort_by_key(|(item, _)| item.offset);
        lenses.into_iter().map(|(item, slot)| (item, Arc::clone(&locations[slot]))).collect()
    }

    fn lens_file(&mut self, file_id: FileId) -> Option<(Arc<File>, Arc<FileAnalysis>)> {
        Some((self.database().get(&file_id).ok()?, self.file_analysis_for(file_id)?))
    }
}

fn relation_lenses(codebase: &CodebaseMetadata, file: &File, analysis: &FileAnalysis) -> LensRelations {
    let is_implemented =
        |related| implementations(codebase, related).is_some_and(|(_, mut locations)| locations.next().is_some());
    let mut found = Vec::new();
    for (item, symbol) in
        lenses(analysis.semantic(), file.size).filter(|(item, _)| item.kind == CodeLensKind::ClassLike)
    {
        let Some(class) = codebase.get_class_like(&symbol.name) else { continue };
        let related = Related::ClassLike(class.name);
        if class.name_span.is_some_and(|span| span.file_id == file.id && span.start.offset == item.offset)
            && is_implemented(related)
        {
            found.push((item.offset, CodeLensKind::Implementations, item.name, related));
        }
    }
    for (offset, method) in declared_methods(codebase, file, analysis) {
        let related = Related::Method(method);
        if overridden_methods(codebase, method).next().is_some() {
            found.push((offset, CodeLensKind::Parents, method_lens_name(method), related));
        }
        if is_implemented(related) {
            found.push((offset, CodeLensKind::Implementations, method_lens_name(method), related));
        }
    }
    ranked(file, found)
}

/// The noun and the locations for the code that implements, overrides or uses a declaration.
fn implementations(
    codebase: &CodebaseMetadata,
    related: Related,
) -> Option<(&'static str, Box<dyn Iterator<Item = SymbolLocation> + '_>)> {
    match related {
        Related::ClassLike(name) => {
            let class = codebase.get_class_like_by_name(name)?;
            if class.kind.is_trait() {
                Some(("usage", Box::new(trait_users(codebase, name.as_bytes()))))
            } else if class.kind.is_interface() || class.flags.is_abstract() {
                Some(("implementation", Box::new(class_implementations(codebase, name.as_bytes()))))
            } else {
                None
            }
        }
        Related::Method(method) => {
            let metadata = codebase.get_method_by_id(&method)?.method_metadata.as_ref()?;
            let noun = if metadata.is_abstract { "implementation" } else { "override" };
            // PHP doesn't check a constructor against a plain parent constructor, so it isn't an override.
            let binds = !metadata.is_constructor
                || metadata.is_abstract
                || codebase.get_class_like_by_name(method.get_class_name())?.flags.has_consistent_constructor();
            if binds { Some((noun, Box::new(method_implementations(codebase, method)))) } else { None }
        }
    }
}

/// Names the nearest declaration overridden or implemented by `method`.
fn parent_title(codebase: &CodebaseMetadata, method: MethodIdentifier) -> Option<String> {
    let is_abstract = |method: &MethodIdentifier| {
        codebase.method_is_abstract(method.get_class_name().as_bytes(), method.get_method_name().as_bytes())
    };
    let (parent, _) = overridden_methods(codebase, method).reduce(|nearest, parent| {
        let is_nearer =
            codebase.is_instance_of(parent.0.get_class_name().as_bytes(), nearest.0.get_class_name().as_bytes());
        if is_nearer { parent } else { nearest }
    })?;
    let verb = if is_abstract(&parent) && !is_abstract(&method) { "implements" } else { "overrides" };
    let class = codebase.get_class_like_by_name(parent.get_class_name())?.original_name;
    let name = codebase.get_method_by_id(&parent)?.original_name;
    Some(format!("{verb} {}::{name}", String::from_utf8_lossy(short_name(class.as_bytes()))))
}

fn method_lenses(
    codebase: &CodebaseMetadata,
    file: &File,
    analysis: &FileAnalysis,
) -> Vec<(CodeLensItem, MethodIdentifier)> {
    let methods = declared_methods(codebase, file, analysis);
    ranked(
        file,
        methods.into_iter().map(|(offset, id)| (offset, CodeLensKind::Method, method_lens_name(id), id)).collect(),
    )
}

/// All anonymous classes share one name, because the name of each one contains its position.
fn method_lens_name(method: MethodIdentifier) -> Vec<u8> {
    let class = method.get_class_name();
    let class = if is_hidden_class_like(class.as_bytes()) { b"class@anonymous" } else { class.as_bytes() };
    [class, b"::", method.get_method_name().as_bytes()].concat()
}

/// Ranks each lens among those of its kind and name, which must be in source order.
fn ranked<T>(file: &File, found: Vec<(u32, CodeLensKind, Vec<u8>, T)>) -> Vec<(CodeLensItem, T)> {
    let mut ranks: HashMap<(CodeLensKind, Vec<u8>), (u32, u32)> = HashMap::default();
    for (_, kind, name, _) in &found {
        ranks.entry((*kind, name.clone())).or_default().1 += 1;
    }
    found
        .into_iter()
        .map(|(offset, kind, name, target)| {
            let (next, siblings) = ranks.entry((kind, name.clone())).or_default();
            let ordinal = *next;
            *next += 1;
            let from_end = file.size - offset;
            (CodeLensItem { offset, from_end, kind, name, ordinal, siblings: *siblings }, target)
        })
        .collect()
}

/// The methods declared in a file, in source order.
fn declared_methods(codebase: &CodebaseMetadata, file: &File, analysis: &FileAnalysis) -> Vec<(u32, MethodIdentifier)> {
    let mut found = Vec::new();
    collect_methods(codebase, file, analysis, &analysis.document_symbols, &mut found);
    found.sort_by_key(|(offset, _)| *offset);
    found
}

fn collect_methods(
    codebase: &CodebaseMetadata,
    file: &File,
    analysis: &FileAnalysis,
    symbols: &[DocumentSymbolItem],
    found: &mut Vec<(u32, MethodIdentifier)>,
) {
    for symbol in symbols {
        collect_methods(codebase, file, analysis, &symbol.children, found);
        if !matches!(symbol.kind, DocumentSymbolKind::Method | DocumentSymbolKind::Constructor) {
            continue;
        }
        let offset = symbol.selection_range.start;
        let Some(class) = lexical_class(codebase, file, analysis, offset) else { continue };
        let Some(name) = file.contents.get(offset as usize..symbol.selection_range.end as usize) else { continue };
        let method = MethodIdentifier::new(class.name, ascii_lowercase_word(name));
        let declared = codebase.get_method_by_id(&method).and_then(method_name_span);
        if declared.is_some_and(|span| span.file_id == file.id && span.start.offset == offset) {
            found.push((offset, method));
        }
    }
}

fn lenses(index: &SemanticIndex, length: u32) -> impl Iterator<Item = (CodeLensItem, &SymbolKey)> {
    let declarations = || index.occurrences.iter().filter(|entry| entry.declaration);
    let mut ranks = vec![(0, 0); index.symbols.len()];
    for entry in declarations() {
        ranks[entry.symbol as usize].1 += 1;
    }
    declarations().filter_map(move |entry| {
        let symbol = &index.symbols[entry.symbol as usize];
        let kind = lens_kind(symbol.kind)?;
        let (ordinal, siblings) = &mut ranks[entry.symbol as usize];
        let offset = entry.selection_range.start;
        let item = CodeLensItem {
            offset,
            from_end: length - offset,
            kind,
            name: symbol.name.to_vec(),
            ordinal: *ordinal,
            siblings: *siblings,
        };
        *ordinal += 1;
        Some((item, symbol))
    })
}

fn lens_kind(kind: SymbolKind) -> Option<CodeLensKind> {
    match kind {
        SymbolKind::ClassLike => Some(CodeLensKind::ClassLike),
        SymbolKind::Function => Some(CodeLensKind::Function),
        SymbolKind::Constant => Some(CodeLensKind::Constant),
        SymbolKind::Namespace | SymbolKind::Variable => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use mago_database::file::FileType;

    use super::*;
    use crate::testing::{NO_FEATURES, scanned};

    #[test]
    fn lens_counts_match_references_for_each_lens() {
        let global = "<?php
            class Shared {} function Shared(): void {} const Shared = 1; const SHARED = 2;
            function work(): void {} const FLAG = 1; const flag = 2; function idle(): void {}
            if (true) { function twice(): void {} } else { function twice(): void {} }
            new Shared(); Shared(); echo SHARED;";
        let library = "<?php namespace Lib; class Thing {} function work(): void {} const FLAG = 4;
            work(); echo FLAG; new Thing(); echo \\FLAG;";
        let caller = "<?php namespace App; use Lib\\Thing;
            new \\Shared(); SHARED(); Shared(); echo Shared, SHARED, \\FLAG, flag; WORK(); twice(); vendored();
            /** @see \\Shared @template Thing @param Thing $x */ function documented($x) {}
            /** @var list<Thing>|\\shared */ $list = [];
            new Thing(); \\Lib\\work(); echo \\Lib\\FLAG; new shared();";
        let imports = "<?php namespace Imports; use function work as go; use const FLAG as VALUE; use Shared as Alias;
            go(); echo VALUE; new Alias();";
        let shadow = "<?php namespace Shadow; function work(): void {} const FLAG = 3;
            work(); echo FLAG; \\work(); echo \\FLAG; new Shared();";
        let vendor = "<?php function vendored(): void {} work(); vendored(); new Shared(); echo FLAG;";
        let mut server = scanned(
            &[
                ("global.php", global, FileType::Host),
                ("library.php", library, FileType::Host),
                ("caller.php", caller, FileType::Host),
                ("imports.php", imports, FileType::Host),
                ("shadow.php", shadow, FileType::Host),
                ("vendor.php", vendor, FileType::Vendored),
            ],
            NO_FEATURES,
        );
        for (name, expected) in [
            ("global.php", [6, 3, 1, 2, 4, 5, 1, 0, 1, 1].as_slice()),
            ("library.php", &[4, 2, 2]),
            ("caller.php", &[0]),
            ("imports.php", &[]),
            ("shadow.php", &[1, 1]),
            ("vendor.php", &[1]),
        ] {
            let file = server.database().get_id(name.as_bytes()).unwrap();
            let counts = server.get_lens_counts(file);
            let lenses = server.get_lens(file);
            let offsets: Vec<_> = lenses.iter().map(|item| item.offset).collect();
            assert_eq!(counts.iter().map(|(item, _)| item.offset).collect::<Vec<_>>(), offsets, "{name}");
            let references: Vec<_> = offsets.iter().map(|offset| server.get_references(file, *offset, false)).collect();
            assert_eq!(
                counts.iter().map(|(_, count)| *count).collect::<Vec<_>>(),
                references.iter().map(Vec::len).collect::<Vec<_>>(),
                "{name}"
            );

            assert_eq!(references.iter().map(Vec::len).collect::<Vec<_>>(), expected, "{name}");
            server.invalidate_artifacts(&[]);
            for (item, references) in lenses.into_iter().zip(&references) {
                let (_, locations) = server.get_lens_references(file, item).unwrap();
                assert_eq!(&*locations, references.as_slice(), "{name}");
            }
        }
    }
}
