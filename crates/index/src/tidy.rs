//! An index's names kept few (`docs/DESIGN.md`, decision 8, "The names
//! are kept few"). A name is given a number again whenever an entry new
//! to its folder has it, and none is let go of when its last entry goes:
//! so a save merges the files of the names given since, and once those
//! outweigh the first file's, it numbers again the names entries hold and
//! writes them alone.

use std::hash::{BuildHasher, RandomState};

use crate::block::NameId;
use crate::index::Index;
use crate::names::Names;

/// Fewer names given than this are only merged: numbering again writes
/// every chunk.
const FEW: usize = 1024;

/// What a save does to the names before it writes what is new.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tidy {
    /// The names from this segment on, written as one, each keeping its
    /// number.
    Merge(usize),
    /// The names entries hold, each once, numbered again: every chunk is
    /// written with them.
    Renumber,
}

/// What `index`'s names ask for, if anything.
pub(crate) fn due(index: &Index) -> Option<Tidy> {
    let names = index.names();
    if names.put_off() {
        return None;
    }
    let first = names.segments().first().map_or(0, |s| s.len());
    let given = names.len() - first;
    let entries: usize = index.tree().chunks().map(|(_, c)| c.entries()).sum();
    // Worth it by the names let go of, half the first file's at least, and
    // paid by them: its cost is the entries', each written again.
    if given >= FEW && given > first / 2 && given > entries / 4 {
        return Some(Tidy::Renumber);
    }
    names.to_merge().map(Tidy::Merge)
}

/// Names held, a bit each, by number.
pub(crate) struct Held(Vec<u64>);

impl Held {
    /// The names `index`'s entries and folders hold, and the root's.
    pub(crate) fn by(index: &Index) -> Held {
        let mut held = Held(vec![0; index.names().len().div_ceil(64)]);
        held.hold(0);
        for (_, chunk) in index.tree().chunks() {
            chunk.each_name(|id| held.hold(id));
        }
        held
    }

    fn hold(&mut self, id: NameId) {
        self.0[id as usize / 64] |= 1 << (id % 64);
    }

    pub(crate) fn holds(&self, id: NameId) -> bool {
        self.0[id as usize / 64] & (1 << (id % 64)) != 0
    }

    fn count(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }
}

/// The names held, each once, under new numbers in the order of the old.
pub(crate) struct Renumbered {
    /// The old number of each new one.
    pub(crate) kept: Vec<NameId>,
    /// The new number of each old one: the root's for one not held.
    to: Vec<NameId>,
}

impl Renumbered {
    #[allow(clippy::cast_possible_truncation)] // fewer than the old numbers
    pub(crate) fn of(names: &Names, held: &Held) -> Renumbered {
        let mut to: Vec<NameId> = vec![0; names.len()];
        let mut kept: Vec<NameId> = vec![0];
        // Where each name kept is, by its hash, then the next place free:
        // its new number alone, its bytes being the names'. 0, the root's
        // empty name, is a place free.
        let mut places: Vec<NameId> = vec![0; (held.count() * 2).next_power_of_two()];
        let last = places.len() - 1;
        let hasher = RandomState::new();
        for old in 1..names.len() as NameId {
            if !held.holds(old) {
                continue;
            }
            let name = names.get(old);
            if name.is_empty() {
                continue;
            }
            let mut at = hasher.hash_one(name) as usize & last;
            to[old as usize] = loop {
                match places[at] {
                    0 => {
                        let new = kept.len() as NameId;
                        kept.push(old);
                        places[at] = new;
                        break new;
                    }
                    new if names.get(kept[new as usize]) == name => break new,
                    _ => at = (at + 1) & last,
                }
            };
        }
        Renumbered { kept, to }
    }

    /// The new number of the name numbered `old`.
    pub(crate) fn new_of(&self, old: NameId) -> NameId {
        self.to[old as usize]
    }
}
