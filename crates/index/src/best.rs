//! The best answers of a query first ([`crate::Query::best`]), for a
//! client that shows a few while its user types: without it, a limit
//! keeps the first ones in the index's order, which on a home folder are
//! mostly caches'.
//!
//! An answer ranks by where the terms are in its name
//! ([`Matcher::place`], one place after another added up), then the last
//! modified first. Only the name and the time are judged, never what a
//! file is (AGENTS.md, rule 5): a client leaves out the folders it does
//! not want by their names ([`crate::Query::leave_out`]).

use std::cmp::Reverse;
use std::path::Path;

use skwird_crawl::Time;

use crate::index::Query;
use crate::matching::Matcher;

/// How an answer ranks, the least first. One whose times the index does
/// not hold comes after those whose it holds.
pub type Rank = (u8, Reverse<Option<Time>>);

/// The names a query leaves out.
pub struct LeftOut {
    names: Vec<Matcher>,
}

impl LeftOut {
    /// What `query` leaves out, or why a glob of it does not compile.
    pub fn new(query: &Query) -> Result<LeftOut, String> {
        let names = query.leave_out.iter();
        Ok(LeftOut {
            names: names.map(Matcher::new).collect::<Result<_, _>>()?,
        })
    }

    /// Whether the query leaves nothing out.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Whether a name, its mask given, is left out.
    pub fn name<'a>(&self, mask: u64, name: impl Fn() -> &'a [u8]) -> bool {
        self.names
            .iter()
            .any(|m| m.could(mask) && m.matches(name()))
    }

    /// Whether a name of `rel`, a path below the folder asked, is left out.
    pub fn path(&self, rel: &Path) -> bool {
        rel.components().any(|part| {
            let name = crate::log::path_bytes(Path::new(part.as_os_str()));
            self.names.iter().any(|m| m.matches(&name))
        })
    }
}

/// A query's terms, as they find names and rank them.
pub struct Ranker {
    terms: Vec<Matcher>,
}

impl Ranker {
    /// The terms of `query`, or why one's glob does not compile.
    pub fn new(query: &Query) -> Result<Ranker, String> {
        let terms = query.name.iter().chain(&query.also);
        Ok(Ranker {
            terms: terms.map(Matcher::new).collect::<Result<_, _>>()?,
        })
    }

    /// Whether the query asks anything of names.
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Whether a name, its mask given, holds every term.
    pub fn matches<'a>(&self, mask: u64, name: impl FnOnce() -> &'a [u8]) -> bool {
        self.terms.iter().all(|t| t.could(mask)) && {
            let name = name();
            self.terms.iter().all(|t| t.matches(name))
        }
    }

    /// Where the terms are in this name, which holds every one.
    pub fn place(&self, name: &[u8]) -> u8 {
        self.terms
            .iter()
            .fold(0, |sum, t| sum.saturating_add(t.place(name)))
    }

    /// How an entry of this name, which holds every term, ranks.
    pub fn rank(&self, name: &[u8], mtime: Option<Time>) -> Rank {
        (self.place(name), Reverse(mtime))
    }
}
