use std::sync::Arc;

use foldhash::fast::RandomState;
use indexmap::IndexMap;
use mago_word::Word;
use mago_word::WordMap;
use mago_word::WordSet;
use rayon::prelude::*;

use crate::identifier::method::MethodIdentifier;
use crate::metadata::CodebaseMetadata;
use crate::metadata::class_like::ClassLikeMetadata;

/// Sharing smaller maps saves next to nothing.
const MIN_SHARED_METHODS: usize = 8;

/// A map of the members of a class-like, which can share the entries of its parent.
///
/// A test class inherits hundreds of methods and declares a few. Without sharing, each such class needs
/// a full copy of the map of its parent.
#[derive(Clone, Debug)]
pub struct InheritedMap<V> {
    /// All of these keys are in the map. An entry in `own` replaces the one with the same key here.
    shared: Option<Arc<WordMap<V>>>,
    own: WordMap<V>,
}

impl<V> InheritedMap<V> {
    #[inline]
    #[must_use]
    pub fn get(&self, name: &Word) -> Option<&V> {
        self.own.get(name).or_else(|| self.shared.as_ref()?.get(name))
    }

    #[inline]
    #[must_use]
    pub fn contains_key(&self, name: &Word) -> bool {
        self.get(name).is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match &self.shared {
            Some(shared) => shared.len() + self.own.keys().filter(|name| !shared.contains_key(*name)).count(),
            None => self.own.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.own.is_empty() && self.shared.as_ref().is_none_or(|shared| shared.is_empty())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Word, &V)> {
        let shared = self.shared.iter().flat_map(|shared| shared.iter());
        self.own.iter().chain(shared.filter(|(name, _)| !self.own.contains_key(*name)))
    }

    pub fn keys(&self) -> impl Iterator<Item = &Word> {
        self.iter().map(|(name, _)| name)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    pub fn clear(&mut self) {
        self.shared = None;
        self.own.clear();
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.own.shrink_to_fit();
    }

    pub(crate) fn is_sharing(&self) -> bool {
        self.shared.is_some()
    }
}

impl<V: Clone> InheritedMap<V> {
    /// The whole map for changes. Copies the shared entries into it first.
    pub fn to_mut(&mut self) -> &mut WordMap<V> {
        if let Some(shared) = self.shared.take() {
            let own = std::mem::replace(&mut self.own, Arc::unwrap_or_clone(shared));
            self.own.extend(own);
        }

        &mut self.own
    }

    pub fn insert(&mut self, name: Word, value: V) -> Option<V> {
        self.to_mut().insert(name, value)
    }

    pub fn remove(&mut self, name: &Word) -> Option<V> {
        self.to_mut().remove(name)
    }

    /// Makes room for `length` entries in all.
    pub(crate) fn reserve_total(&mut self, length: usize) {
        let own = self.to_mut();
        own.reserve(length.saturating_sub(own.len()));
    }

    /// Moves all entries to where the children of the class-like can share them.
    pub(crate) fn share(&mut self) -> Arc<WordMap<V>> {
        if !self.own.is_empty() || self.shared.is_none() {
            let mut entries = std::mem::take(self.to_mut());
            entries.shrink_to_fit();
            self.shared = Some(Arc::new(entries));
        }

        Arc::clone(self.shared.get_or_insert_default())
    }
}

impl<V: Clone + PartialEq> InheritedMap<V> {
    /// Shares the entries that are the same in the parent, and keeps the others. Does nothing if this map
    /// lacks one of the parent's keys.
    pub(crate) fn share_with(&mut self, parent: &Arc<WordMap<V>>) {
        let own = self.to_mut();
        if own.len() < parent.len() || !parent.keys().all(|name| own.contains_key(name)) {
            return;
        }

        self.own = own
            .iter()
            .filter(|(name, value)| parent.get(*name) != Some(*value))
            .map(|(name, value)| (*name, value.clone()))
            .collect();
        self.own.shrink_to_fit();
        self.shared = Some(Arc::clone(parent));
    }
}

impl<V> Default for InheritedMap<V> {
    fn default() -> Self {
        Self { shared: None, own: WordMap::default() }
    }
}

impl<V: PartialEq> PartialEq for InheritedMap<V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(name, value)| other.get(name) == Some(value))
    }
}

impl<V: Eq> Eq for InheritedMap<V> {}

/// The method maps shared by the children of a class.
struct SharedMethods {
    appearing: Arc<WordMap<MethodIdentifier>>,
    inheritable: Arc<WordMap<MethodIdentifier>>,
    overridden: Arc<WordMap<Arc<IndexMap<Word, MethodIdentifier, RandomState>>>>,
}

impl ClassLikeMetadata {
    fn can_share_methods(&self) -> bool {
        self.flags.is_populated()
            && !self.inheritable_method_ids.is_sharing()
            && self.direct_parent_class.is_some()
            && self.appearing_method_ids.len() >= MIN_SHARED_METHODS
    }

    fn share_methods(&mut self) -> SharedMethods {
        let methods = SharedMethods {
            appearing: self.appearing_method_ids.share(),
            inheritable: self.inheritable_method_ids.share(),
            overridden: self.overridden_method_ids.share(),
        };
        self.declaring_method_ids.share_with(&methods.inheritable);
        methods
    }

    fn share_methods_with(&mut self, parent: &SharedMethods) {
        self.appearing_method_ids.share_with(&parent.appearing);
        // A class doesn't get the private methods of its parent's traits, so only the inheritable ones match.
        self.declaring_method_ids.share_with(&parent.inheritable);
        self.inheritable_method_ids.share_with(&parent.inheritable);
        self.overridden_method_ids.share_with(&parent.overridden);
    }
}

impl CodebaseMetadata {
    /// Shares the method maps of parent classes with their children, to save memory. Call it after population,
    /// which gives each class full maps. Classes with shared maps stay as they are.
    pub fn share_inherited_methods(&mut self) {
        let parents: WordSet = self
            .class_likes
            .values()
            .filter(|class| class.can_share_methods())
            .filter_map(|class| class.direct_parent_class)
            .collect();
        let shared: WordMap<SharedMethods> = parents
            .into_iter()
            .filter_map(|parent| Some((parent, self.class_likes.get_mut(&parent)?.share_methods())))
            .collect();
        let children: Vec<_> = self
            .class_likes
            .values_mut()
            .filter(|class| class.can_share_methods())
            .filter_map(|class| Some((shared.get(&class.direct_parent_class?)?, class)))
            .collect();
        children.into_par_iter().for_each(|(parent, class)| class.share_methods_with(parent));
    }
}

#[cfg(feature = "serde")]
impl<V: serde::Serialize> serde::Serialize for InheritedMap<V> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (name, value) in self.iter() {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

#[cfg(feature = "serde")]
impl<'de, V: serde::Deserialize<'de>> serde::Deserialize<'de> for InheritedMap<V> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Self { shared: None, own: WordMap::deserialize(deserializer)? })
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use foldhash::HashSet;
    use mago_allocator::LocalArena;
    use mago_database::file::File;
    use mago_names::resolver::NameResolver;
    use mago_php_version::PHPVersion;
    use mago_syntax::parser::parse_file;
    use mago_word::word;

    use super::*;
    use crate::populator::populate_codebase;
    use crate::reference::SymbolReferences;
    use crate::scanner::scan_program;

    fn map(entries: &[(&str, i32)]) -> InheritedMap<i32> {
        let mut map = InheritedMap::default();
        for (name, value) in entries {
            map.insert(word(name), *value);
        }
        map
    }

    #[test]
    fn sharing_keeps_the_entries() {
        let mut parent = map(&[("a", 1), ("b", 2), ("c", 3)]);
        let child = map(&[("a", 1), ("b", 20), ("c", 3), ("d", 4)]);
        let shared = parent.share();
        assert_eq!(parent, map(&[("a", 1), ("b", 2), ("c", 3)]));

        let mut sharing = child.clone();
        sharing.share_with(&shared);
        assert!(sharing.is_sharing());
        assert_eq!(sharing.own.len(), 2);
        assert_eq!(sharing, child);
        assert_eq!(sharing.len(), 4);
        assert_eq!(sharing.get(&word("a")), Some(&1));
        assert_eq!(sharing.get(&word("b")), Some(&20));
        assert_eq!(sharing.get(&word("e")), None);
        let mut values: Vec<_> = sharing.values().copied().collect();
        values.sort_unstable();
        assert_eq!(values, [1, 3, 4, 20]);

        let grandchild = sharing.share();
        assert_eq!(grandchild.len(), 4);
        assert_eq!(sharing, child);
    }

    #[test]
    fn changes_leave_the_shared_entries_of_other_maps_alone() {
        let mut parent = map(&[("a", 1), ("b", 2)]);
        let shared = parent.share();
        let mut child = map(&[("a", 1), ("b", 2)]);
        child.share_with(&shared);
        assert_eq!(child.remove(&word("a")), Some(1));
        assert_eq!(child.insert(word("b"), 3), Some(2));
        assert_eq!(child, map(&[("b", 3)]));
        assert_eq!(parent, map(&[("a", 1), ("b", 2)]));

        child.clear();
        assert!(child.is_empty());
    }

    #[test]
    fn maps_without_one_of_the_keys_do_not_share() {
        let mut parent = map(&[("a", 1), ("b", 2)]);
        let shared = parent.share();
        for entries in [&[("a", 1)] as &[_], &[("a", 1), ("c", 3), ("d", 4)]] {
            let mut child = map(entries);
            child.share_with(&shared);
            assert!(!child.is_sharing());
            assert_eq!(child, map(entries));
        }
    }

    #[test]
    fn classes_keep_their_methods_when_they_share_them() {
        let source = b"<?php
trait Helpers { private function secret() {} public function helper() {} }
interface Runs { public function run(); }
abstract class Base implements Runs {
    use Helpers;
    public function a() {} public function b() {} public function c() {} public function d() {}
    public function e() {} public function f() {} public function g() {} public function h() {}
}
class Middle extends Base { public function run() {} public function a() {} }
class Leaf extends Middle { public function b() {} public function own() {} }
class Other extends Base { public function run() {} }
";
        let file = File::ephemeral(Cow::Borrowed(b"shared.php"), Cow::Borrowed(source));
        let arena = LocalArena::new();
        let program = parse_file(&arena, &file);
        let names = NameResolver::new(&arena).resolve(program);
        let mut codebase = scan_program(&arena, &file, program, &names, PHPVersion::LATEST);
        populate_codebase(&mut codebase, &mut SymbolReferences::new(), WordSet::default(), HashSet::default());

        let expected = codebase.class_likes.clone();
        codebase.share_inherited_methods();
        assert_eq!(codebase.class_likes, expected);

        for name in ["middle", "leaf", "other"] {
            let class = &codebase.class_likes[&word(name)];
            assert!(class.declaring_method_ids.is_sharing(), "{name}");
            assert!(class.appearing_method_ids.is_sharing(), "{name}");
            assert!(class.inheritable_method_ids.is_sharing(), "{name}");
            assert!(class.overridden_method_ids.is_sharing(), "{name}");
        }
        let leaf = &codebase.class_likes[&word("leaf")];
        assert_eq!(leaf.inheritable_method_ids.own.len(), 2);
        assert!(!leaf.declaring_method_ids.contains_key(&word("secret")));
        assert!(codebase.class_likes[&word("base")].declaring_method_ids.contains_key(&word("secret")));

        codebase.share_inherited_methods();
        assert_eq!(codebase.class_likes, expected);
    }
}
