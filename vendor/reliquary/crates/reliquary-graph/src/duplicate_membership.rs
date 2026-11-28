//! Derived component membership for active undirected duplicate links.
use super::*;

#[derive(Default)]
pub(super) struct DuplicateMembership {
    roots: BTreeMap<Id, Id>,
    groups: BTreeMap<Id, BTreeSet<Id>>,
}

impl DuplicateMembership {
    pub(super) fn root(&self, id: Id) -> Id {
        self.roots.get(&id).copied().unwrap_or(id)
    }

    pub(super) fn link(&mut self, source: Id, target: Id) {
        let mut larger = self.root(source);
        let mut smaller = self.root(target);
        if larger == smaller {
            return;
        }
        let size = |root| self.groups.get(&root).map_or(1, BTreeSet::len);
        if (size(larger), std::cmp::Reverse(larger)) < (size(smaller), std::cmp::Reverse(smaller)) {
            std::mem::swap(&mut larger, &mut smaller);
        }
        let moved = self
            .groups
            .remove(&smaller)
            .unwrap_or_else(|| [smaller].into());
        let target = self.groups.entry(larger).or_insert_with(|| [larger].into());
        for member in moved {
            self.roots.insert(member, larger);
            target.insert(member);
        }
    }

    /// Actual removals are rare. Rebuild the affected membership only if
    /// the old endpoints are no longer connected by another active path.
    pub(super) fn unlink<I: Iterator<Item = Id>>(
        &mut self,
        source: Id,
        target: Id,
        neighbors: impl Fn(Id) -> I,
    ) {
        let root = self.root(source);
        debug_assert_eq!(root, self.root(target));
        let mut left = BTreeSet::from([source]);
        let mut pending = vec![source];
        while let Some(member) = pending.pop() {
            for other in neighbors(member) {
                if other == target {
                    return;
                }
                if left.insert(other) {
                    pending.push(other);
                }
            }
        }
        let group = self
            .groups
            .remove(&root)
            .expect("an active edge belongs to a group");
        let right = group.difference(&left).copied().collect();
        for id in group {
            self.roots.remove(&id);
        }
        for side in [left, right] {
            if side.len() < 2 {
                continue;
            }
            let root = *side.first().expect("nonempty duplicate group");
            for &id in &side {
                if id != root {
                    self.roots.insert(id, root);
                }
            }
            self.groups.insert(root, side);
        }
    }
}

pub(super) fn duplicate_endpoints(key: Key) -> (Id, Id) {
    match (key.source, key.target) {
        (NodeRef::Memory(a), NodeRef::Memory(b)) => (a, b),
        _ => unreachable!("validated duplicate links join Memories"),
    }
}

pub(super) fn duplicate_neighbor(key: Key, member: Id) -> Id {
    let (a, b) = duplicate_endpoints(key);
    if a == member { b } else { a }
}
