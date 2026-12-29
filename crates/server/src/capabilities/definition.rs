use mago_analyzer::artifacts::editor::{MemberKind, MemberReference};
use mago_database::DatabaseReader;
use mago_database::file::FileId;

use crate::Server;
use crate::capabilities::member_rename::documented_members;
use crate::domain::Range;
use crate::domain::SymbolLocation;
use crate::semantic_index::SymbolKind;
use crate::symbol_resolution::{
    constant_name_span, declared_member_at, keyword_class_at, members_at, methods_at, resolved_symbol_name, same_name,
};

impl Server {
    /// The name of a magic property in the `@property` tag that declares it.
    fn property_tag(&self, member: &MemberReference) -> Option<SymbolLocation> {
        if !member.magic || member.kind != MemberKind::Property {
            return None;
        }
        let class = self.codebase().get_class_like_by_name(member.lookup_class?)?;
        let declaring = self.codebase().get_class_like_by_name(*class.magic_property_ids.get(&member.name)?)?;
        let file = self.database().get(&declaring.span.file_id).ok()?;
        let before = file.contents.get(..declaring.name_span?.start.offset as usize)?;
        let start = memchr::memmem::rfind(before, b"/**")?;
        let docblock = &before[start..];
        let name = member.name.as_bytes();
        let position = memchr::memmem::find_iter(docblock, name).find(|position| {
            let line = docblock[..*position].rsplit(|byte| *byte == b'\n').next().unwrap_or_default();
            let next = docblock.get(position + name.len());
            memchr::memmem::find(line, b"@property").is_some()
                && next.is_none_or(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_' || *byte >= 0x80))
        })?;
        let start = (start + position) as u32;
        Some(SymbolLocation { file: file.id, range: Range::new(start, start + name.len() as u32) })
    }

    /// The declarations in the classes that use a trait, for a property that the trait doesn't declare.
    fn properties_of_trait_users(&self, member: &MemberReference) -> Vec<SymbolLocation> {
        let codebase = self.codebase();
        let lookup = member.lookup_class.filter(|_| member.kind == MemberKind::Property);
        let Some(class) = lookup.and_then(|class| codebase.get_class_like_by_name(class)) else { return Vec::new() };
        if !class.kind.is_trait() {
            return Vec::new();
        }
        codebase
            .class_likes
            .values()
            .filter(|user| user.used_traits.contains(&class.name))
            .filter_map(|user| codebase.get_declaring_property(user.name.as_bytes(), member.name.as_bytes())?.name_span)
            .map(SymbolLocation::from)
            .collect()
    }

    pub fn get_definitions(&mut self, file_id: FileId, offset: u32) -> Vec<SymbolLocation> {
        if let Some(span) = declared_member_at(self, file_id, offset) {
            return vec![SymbolLocation::from(span)];
        }
        if let Some(editor) = self.editor_file(file_id) {
            let mut locations: Vec<_> = methods_at(&editor, offset)
                .iter()
                .filter_map(|method| method.declaration)
                .map(SymbolLocation::from)
                .collect();
            locations.extend(members_at(&editor, offset).iter().filter_map(|member| {
                member.declaration.map(SymbolLocation::from).or_else(|| self.property_tag(member))
            }));
            if locations.is_empty() {
                locations.extend(
                    members_at(&editor, offset).iter().flat_map(|member| self.properties_of_trait_users(member)),
                );
            }
            locations.sort_unstable();
            locations.dedup();
            if !locations.is_empty() {
                return locations;
            }
        }
        let Some(analysis) = self.file_analysis_for(file_id) else { return Vec::new() };
        let index = analysis.semantic();
        let Some(occurrence) = index.at_offset(offset) else {
            let member = self.database().get(&file_id).ok().and_then(|file| {
                documented_members(self.codebase(), &file.contents, &analysis)
                    .find(|(range, _)| range.contains(offset))
                    .map(|(_, declaration)| declaration)
            });
            if let Some(declaration) = member {
                return vec![SymbolLocation::from(declaration)];
            }
            let keyword = self.database().get(&file_id).ok().and_then(|file| {
                let tokens = self.lex(&file);
                keyword_class_at(self.codebase(), &file, &analysis, &tokens, offset).map(|(class, _)| class.name)
            });
            let class = keyword
                .or_else(|| crate::capabilities::rename::phpdoc_class_at(self, file_id, offset).map(|(name, _)| name))
                .and_then(|name| self.codebase().get_class_like(name.as_bytes()))
                .map(|meta| meta.name_span.unwrap_or(meta.span));
            let spans = match class {
                Some(span) => vec![span],
                None => crate::capabilities::rename::named_argument_declarations(self, file_id, offset),
            };
            let mut locations: Vec<_> = spans.into_iter().map(SymbolLocation::from).collect();
            locations.dedup();
            return locations;
        };
        let symbol = &index.symbols[occurrence.symbol as usize];
        if symbol.kind == SymbolKind::Variable {
            return index
                .occurrences
                .iter()
                .filter(|entry| entry.symbol == occurrence.symbol && entry.declaration)
                .map(|entry| SymbolLocation { file: file_id, range: entry.range })
                .collect();
        }
        let Ok(file) = self.database().get(&file_id) else { return Vec::new() };
        let name = resolved_symbol_name(self.codebase(), &file.contents, index, occurrence);
        let span = match symbol.kind {
            SymbolKind::ClassLike => {
                self.codebase().get_class_like(name).map(|meta| meta.name_span.unwrap_or(meta.span))
            }
            SymbolKind::Function => self.codebase().get_function(name).map(|meta| meta.name_span.unwrap_or(meta.span)),
            SymbolKind::Constant => {
                self.codebase().get_constant(name).map(|meta| constant_name_span(self.database(), meta))
            }
            _ => None,
        };
        let Some(span) = span else { return Vec::new() };
        let target = self.file_analysis_for(span.file_id);
        let range = target
            .as_ref()
            .and_then(|target| {
                target.semantic().occurrences.iter().find(|entry| {
                    let candidate = &target.semantic().symbols[entry.symbol as usize];
                    entry.declaration && candidate.kind == symbol.kind && same_name(symbol.kind, &candidate.name, name)
                })
            })
            .map_or(Range::from(span), |entry| entry.selection_range);
        vec![SymbolLocation { file: span.file_id, range }]
    }
}
