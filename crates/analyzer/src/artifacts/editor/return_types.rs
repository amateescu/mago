//! Inferred return types of functions, shared within one file snapshot.

use std::borrow::Cow;

use foldhash::HashMap;
use foldhash::fast::RandomState;
use indexmap::IndexSet;
use mago_codex::ttype::TType;
use mago_codex::ttype::atomic::TAtomic;
use mago_codex::ttype::atomic::object::TObject;
use mago_codex::ttype::atomic::object::named::TNamedObject;
use mago_codex::ttype::get_mixed_keyed_array;
use mago_codex::ttype::union::TUnion;

/// The most nested types kept in one return type.
const MAX_NODES: usize = 32;

#[derive(Debug, Clone, Default)]
pub struct ReturnTypes {
    entries: Box<[Entry]>,
    types: Box<[TUnion]>,
}

#[derive(Debug, Clone)]
struct Entry {
    span: (u32, u32),
    type_index: u32,
}

impl ReturnTypes {
    pub(super) fn collect(recorded: &[((u32, u32), TUnion)]) -> Self {
        let current: HashMap<_, _> = recorded.iter().map(|(span, union)| (*span, union)).collect();
        let mut types: IndexSet<TUnion, RandomState> = IndexSet::default();
        let mut entries: Vec<_> = current
            .into_iter()
            .map(|(span, union)| {
                let union = shorten(union);
                let type_index = match types.get_index_of(union.as_ref()) {
                    Some(index) => index,
                    None => types.insert_full(union.into_owned()).0,
                };
                Entry { span, type_index: type_index as u32 }
            })
            .collect();
        entries.sort_unstable_by_key(|entry| entry.span);
        Self { entries: entries.into_boxed_slice(), types: types.into_iter().collect() }
    }

    /// The return type of the function with exactly this span.
    #[must_use]
    pub fn of(&self, span: (u32, u32)) -> Option<&TUnion> {
        let index = self.entries.binary_search_by_key(&span, |entry| entry.span).ok()?;
        Some(&self.types[self.entries[index].type_index as usize])
    }
}

/// Drops the array contents and the type parameters of a large type. A test data provider can return thousands
/// of values.
fn shorten(union: &TUnion) -> Cow<'_, TUnion> {
    if union.get_all_child_nodes().len() <= MAX_NODES {
        return Cow::Borrowed(union);
    }

    let mut types: Vec<TAtomic> = Vec::new();
    for atomic in union.types.iter() {
        let atomic = match atomic {
            TAtomic::Array(_) => get_mixed_keyed_array().get_single().clone(),
            TAtomic::Object(TObject::Named(object)) if object.type_parameters.is_some() => {
                TAtomic::Object(TObject::Named(TNamedObject { type_parameters: None, ..object.clone() }))
            }
            _ => atomic.clone(),
        };
        if !types.contains(&atomic) {
            types.push(atomic);
        }
    }

    Cow::Owned(TUnion::from_vec(types))
}

#[cfg(test)]
mod tests {
    use mago_codex::ttype::atomic::array::TArray;
    use mago_codex::ttype::atomic::array::list::TList;
    use mago_codex::ttype::{get_int, get_literal_int, get_never, get_void};

    use mago_word::word;

    use super::*;

    fn list(length: usize) -> TUnion {
        let mut list = TList::new(std::sync::Arc::new(get_never()));
        list.known_elements = Some(std::sync::Arc::new(
            (0..length).map(|index| (index, (false, get_literal_int(index as i64)))).collect(),
        ));
        TUnion::from_vec(vec![TAtomic::Null, TAtomic::Array(TArray::List(list))])
    }

    #[test]
    fn return_types_use_the_last_entry_and_shorten_large_types() {
        let object = |parameters| {
            TAtomic::Object(TObject::Named(TNamedObject::new_with_type_parameters(word("Generator"), parameters)))
        };
        let generator = TUnion::from_atomic(object(Some(vec![get_int(), list(1000)])));
        let recorded = [
            ((1, 5), get_void()),
            ((9, 12), list(3)),
            ((1, 5), get_int()),
            ((20, 30), list(1000)),
            ((40, 50), generator),
        ];
        let types = ReturnTypes::collect(&recorded);
        assert_eq!(types.of((1, 5)), Some(&get_int()));
        assert_eq!(types.of((9, 12)), Some(&list(3)));
        let plain = get_mixed_keyed_array().get_single().clone();
        assert_eq!(types.of((20, 30)), Some(&TUnion::from_vec(vec![TAtomic::Null, plain])));
        assert_eq!(types.of((40, 50)), Some(&TUnion::from_atomic(object(None))));
        assert_eq!(types.of((1, 6)), None);
    }
}
