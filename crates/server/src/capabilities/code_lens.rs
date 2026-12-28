use std::sync::Arc;

use foldhash::HashMap;
use mago_codex::identifier::method::MethodIdentifier;
use mago_codex::metadata::CodebaseMetadata;
use mago_database::DatabaseReader;
use mago_database::file::{File, FileId};
use mago_span::Span;
use mago_word::ascii_lowercase_word;

use crate::Server;
use crate::call_analysis::{ImplicitCalls, lexical_class};
use crate::capabilities::rename::phpdoc_class_at;
use crate::domain::{CodeLensItem, CodeLensKind, DocumentSymbolItem, SymbolKind as DocumentSymbolKind, SymbolLocation};
use crate::file_analysis::FileAnalysis;
use crate::semantic_index::{SemanticIndex, SymbolKey, SymbolKind};
use crate::symbol_resolution::{
    MethodRelation, is_hidden_class_like, may_refer_to, method_name_span, related_declarations, resolved_symbol_name,
    short_name,
};

pub(crate) type LensReferences = Vec<(CodeLensItem, Arc<[SymbolLocation]>)>;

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
        let mut declarations = self.get_lens(file_id);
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

/// The methods declared in a file, in source order. All anonymous classes share one name, because the name of
/// each one contains its position.
fn method_lenses(
    codebase: &CodebaseMetadata,
    file: &File,
    analysis: &FileAnalysis,
) -> Vec<(CodeLensItem, MethodIdentifier)> {
    let mut found = Vec::new();
    collect_methods(codebase, file, analysis, &analysis.document_symbols, &mut found);
    found.sort_by_key(|(offset, _)| *offset);

    let mut ranks: HashMap<Vec<u8>, (u32, u32)> = HashMap::default();
    let named: Vec<_> = found
        .into_iter()
        .map(|(offset, method)| {
            let class = method.get_class_name();
            let class = if is_hidden_class_like(class.as_bytes()) { b"class@anonymous" } else { class.as_bytes() };
            let name = [class, b"::", method.get_method_name().as_bytes()].concat();
            ranks.entry(name.clone()).or_default().1 += 1;
            (offset, name, method)
        })
        .collect();
    named
        .into_iter()
        .map(|(offset, name, method)| {
            let (next, siblings) = ranks.entry(name.clone()).or_default();
            let ordinal = *next;
            *next += 1;
            let from_end = file.size - offset;
            let kind = CodeLensKind::Method;
            (CodeLensItem { offset, from_end, kind, name, ordinal, siblings: *siblings }, method)
        })
        .collect()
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
