//! An index: its folders' tree and its names, and the queries on them
//! (`docs/DESIGN.md`, decision 7). Queries are data: names matched as
//! skwir matches them, kinds, ranges of size and of modification time,
//! all under one folder, whose subtree is one range of the index.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use skwird_crawl::{Attrs, FileId, Kind, Time};

use crate::best::{LeftOut, Rank, Ranker};
use crate::block::{FolderId, NameId};
use crate::chunk::{View, ZONE, kind_code};
use crate::matching::NameQuery;
use crate::names::Names;
use crate::packed::RUN;
use crate::packed::from_signed;
use crate::tidy::Held;
use crate::tree::ChunkId;
use crate::tree::Tree;
use crate::update::Proof;

/// What an asker may see of a folder's entries (DESIGN 4): seen, hidden
/// from them, or not known (an ACL not evaluated), never answered then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sight {
    Seen,
    Hidden,
    Unknown,
}

impl Sight {
    /// Both: hidden if either is, unknown if either is not known.
    #[must_use]
    pub fn and(self, other: Sight) -> Sight {
        match (self, other) {
            (Sight::Hidden, _) | (_, Sight::Hidden) => Sight::Hidden,
            (Sight::Unknown, _) | (_, Sight::Unknown) => Sight::Unknown,
            _ => Sight::Seen,
        }
    }
}

/// What an asker may see of each folder's entries, given a memo of its
/// own for the thread that asks.
pub type SightOf<'a> = &'a (dyn Fn(FolderId, &mut HashMap<FolderId, Sight>) -> Sight + Sync);

/// What to look for below a folder. Every part given must hold.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub name: Option<NameQuery>,
    /// More terms the name must match, `name` aside.
    pub also: Vec<NameQuery>,
    /// Names left out: an entry that has one, and everything below a
    /// folder that has one. The folder asked, and those above it, are not
    /// judged: who asks below a folder means to.
    pub leave_out: Vec<NameQuery>,
    pub kinds: Option<Vec<Kind>>,
    /// Sizes, in bytes. An entry whose attributes the index does not hold
    /// (a mount point) matches no size.
    pub size: Option<RangeInclusive<u64>>,
    /// Modification times. As for sizes, an entry without attributes
    /// matches none.
    pub mtime: Option<RangeInclusive<Time>>,
    /// At most this many answers, in the index's order, or the best.
    pub limit: Option<usize>,
    /// The best answers, the best first ([`crate::best`]).
    pub best: bool,
    /// A link answers whatever `size` and `mtime` say (the protocol's
    /// `links: unfiltered`): a client judges it by what it opens.
    pub unfiltered_links: bool,
}

/// An entry that answers a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Its path below the index's root.
    pub path: PathBuf,
    pub kind: Kind,
    pub id: FileId,
    /// Its folder's identity.
    pub folder: FileId,
    pub attrs: Option<Attrs>,
}

/// The index of one root.
#[derive(Clone, Debug)]
pub struct Index {
    tree: Tree,
    names: Names,
    proof: Proof,
    /// When it was last crawled whole: its attributes are as of then.
    crawled_at: Time,
    /// The subtrees live, by path below the root, each since when
    /// ([`crate::keeper::Live`]): shared by snapshots.
    live: Arc<[(PathBuf, Time)]>,
    /// The access ACLs of its folders that have one, by identity, as the
    /// system service reads them ([`skwird_crawl::ACL`]): shared by
    /// snapshots, so that answering reads none.
    acls: Arc<HashMap<FileId, skwird_crawl::acl::Acl>>,
}

/// A name's bytes as a path's component.
#[cfg(unix)]
pub fn component(name: &[u8]) -> &Path {
    use std::os::unix::ffi::OsStrExt;
    Path::new(std::ffi::OsStr::from_bytes(name))
}

/// A name's bytes as a path's component: on Windows, its WTF-8, as the
/// crawl gives names ([`skwird_crawl::wtf8`]).
#[cfg(windows)]
pub fn component(name: &[u8]) -> PathBuf {
    skwird_crawl::wtf8::path(name)
}

/// A name's bytes as a path's component: elsewhere, its UTF-8.
#[cfg(not(any(unix, windows)))]
pub fn component(name: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(name).into_owned())
}

impl Index {
    /// An index of `tree` and `names`, proven as of no time at all until
    /// told ([`Index::set_proof`]).
    pub fn new(tree: Tree, names: Names) -> Index {
        Index {
            tree,
            names,
            proof: Proof::AsOf(Time::default()),
            crawled_at: Time::default(),
            live: Arc::from([]),
            acls: Arc::default(),
        }
    }

    pub fn proof(&self) -> Proof {
        self.proof
    }

    pub fn set_proof(&mut self, proof: Proof) {
        self.proof = proof;
    }

    pub fn crawled_at(&self) -> Time {
        self.crawled_at
    }

    pub fn set_crawled_at(&mut self, at: Time) {
        self.crawled_at = at;
    }

    /// The access ACLs of its folders, by identity.
    pub fn set_acls(&mut self, acls: Arc<HashMap<FileId, skwird_crawl::acl::Acl>>) {
        self.acls = acls;
    }

    /// The access ACL of the folder of identity `id`, if it has one and it
    /// was read.
    pub fn acl_of(&self, id: FileId) -> Option<&skwird_crawl::acl::Acl> {
        self.acls.get(&id)
    }

    /// The subtrees live, each since when.
    pub fn set_live(&mut self, live: Vec<(PathBuf, Time)>) {
        self.live = Arc::from(live);
    }

    /// Since when every change at or below `rel` is heard, if it is within
    /// a live subtree: the earliest of those holding it.
    pub fn live_since(&self, rel: &Path) -> Option<Time> {
        self.live
            .iter()
            .filter(|(scope, _)| rel.starts_with(scope))
            .map(|&(_, since)| since)
            .min()
    }

    /// The tree and the names, each to be changed.
    pub fn parts_mut(&mut self) -> (&mut Tree, &mut Names) {
        (&mut self.tree, &mut self.names)
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    pub fn tree_mut(&mut self) -> &mut Tree {
        &mut self.tree
    }

    pub fn names(&self) -> &Names {
        &self.names
    }

    pub fn names_mut(&mut self) -> &mut Names {
        &mut self.names
    }

    /// The root's folder: the first block's.
    pub fn root(&self) -> Option<FolderId> {
        self.tree.chunks().next().map(|(_, c)| c.view().folder(0))
    }

    /// The folder at `rel` below the root, by its names: none if it is
    /// not in the index, or is not a folder.
    pub fn folder_at(&self, rel: &Path) -> Option<FolderId> {
        let mut folder = self.root()?;
        for part in rel.components() {
            let name = crate::log::path_bytes(Path::new(part.as_os_str()));
            let name = &*name;
            let loc = self.tree.loc(folder)?;
            // The columns it reads alone opened: it runs for each event.
            let chunk = self.tree.chunk(loc.chunk);
            let entries = chunk.entries_of(loc.block as usize);
            // Entries are in the order of their names' bytes.
            let (mut lo, mut hi) = (entries.start, entries.end);
            while lo < hi {
                let mid = usize::midpoint(lo, hi);
                if self.names.get(chunk.item_name(mid)) < name {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo == entries.end || self.names.get(chunk.item_name(lo)) != name {
                return None;
            }
            folder = chunk.item_child(lo)?;
        }
        Some(folder)
    }

    /// A folder's path below the root.
    pub fn path_of(&self, folder: FolderId) -> PathBuf {
        let mut names: Vec<NameId> = Vec::new();
        let mut at = Some(folder);
        while let Some(f) = at {
            let Some(loc) = self.tree.loc(f) else { break };
            let view = self.tree.chunk(loc.chunk).view();
            let parent = view.parent(loc.block as usize);
            if parent.is_some() {
                names.push(view.name(loc.block as usize));
            }
            at = parent;
        }
        names
            .iter()
            .rev()
            .map(|&n| component(self.names.get(n)))
            .collect()
    }

    /// Which names `holds` holds for, a bit each, scored on threads of
    /// their own.
    fn matching(&self, holds: &(dyn Fn(NameId) -> bool + Sync)) -> Vec<u64> {
        let count = self.names.len();
        let words = count.div_ceil(64);
        let threads = std::thread::available_parallelism()
            .map_or(4, std::num::NonZero::get)
            .clamp(1, 8);
        let per = words.div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            let parts: Vec<_> = (0..words)
                .step_by(per)
                .map(|from| {
                    scope.spawn(move || {
                        let to = (from + per).min(words);
                        let mut bits = vec![0u64; to - from];
                        for w in from..to {
                            for b in 0..64 {
                                let id = w * 64 + b;
                                if id >= count {
                                    break;
                                }
                                if holds(id as NameId) {
                                    bits[w - from] |= 1 << b;
                                }
                            }
                        }
                        bits
                    })
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|p| p.join().expect("a scoring thread does not panic"))
                .collect()
        })
    }

    /// Where `ranker`'s terms are in each name `matched` says holds them, on
    /// threads of their own: once a name, however many entries have it.
    fn places(&self, matched: &[u64], ranker: &Ranker) -> Places {
        let mut of = vec![u8::MAX; matched.len() * 64];
        let threads = std::thread::available_parallelism()
            .map_or(4, std::num::NonZero::get)
            .clamp(1, 8);
        let per = matched.len().div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            for (g, (words, places)) in matched.chunks(per).zip(of.chunks_mut(per * 64)).enumerate()
            {
                scope.spawn(move || {
                    for (w, &word) in words.iter().enumerate() {
                        let mut left = word;
                        while left != 0 {
                            let b = left.trailing_zeros() as usize;
                            left &= left - 1;
                            let id = (g * per + w) * 64 + b;
                            places[w * 64 + b] = ranker.place(self.names.get(id as NameId));
                        }
                    }
                });
            }
        });
        Places {
            least: of.iter().copied().min().unwrap_or(0),
            of,
        }
    }

    /// The entries below `root` that answer `query`, in the index's
    /// order, or why the query cannot run (a glob that does not compile).
    /// The names are scored once; the subtree's ranges are then scanned
    /// on threads of their own, a run of 64 entries at a time, passing
    /// over every zone whose sizes, times or kinds cannot answer.
    pub fn query(&self, root: FolderId, query: &Query) -> Result<Vec<Hit>, String> {
        self.query_seen(root, query, None).map(|(hits, _)| hits)
    }

    /// [`Index::query`] for an asker (DESIGN 4): an entry answers only if
    /// `sight` says its folder's entries are seen. An entry that would
    /// answer, in a folder whose sight is not known, is withheld, and its
    /// folder given back: not covered for this answer. Asked the best, one
    /// that could not be among them is not looked at, nor its folder.
    pub fn query_seen(
        &self,
        root: FolderId,
        query: &Query,
        sight: Option<SightOf<'_>>,
    ) -> Result<(Vec<Hit>, Vec<FolderId>), String> {
        let ranker = Ranker::new(query)?;
        let leave_out = LeftOut::new(query)?;
        let names = (!ranker.is_empty()).then(|| {
            self.matching(&|id| ranker.matches(self.names.mask(id), || self.names.get(id)))
        });
        let places = query.best.then(|| match &names {
            Some(matched) => self.places(matched, &ranker),
            None => Places::default(),
        });
        let filter = Filter {
            names: names.as_deref(),
            left_out: (!leave_out.is_empty()).then_some(&leave_out),
            root,
            places: places.as_ref(),
            kinds: query.kinds.as_ref().map_or(0b1111, |ks| {
                ks.iter().fold(0, |m, &k| m | 1 << kind_code(k))
            }),
            times: query
                .mtime
                .as_ref()
                .map(|r| from_signed(r.start().sec)..=from_signed(r.end().sec)),
            query,
            sight,
        };
        let limit = query.limit.unwrap_or(usize::MAX);
        let ranges = self.tree.ranges(root);
        let threads = std::thread::available_parallelism()
            .map_or(4, std::num::NonZero::get)
            .clamp(1, 8)
            .min(ranges.len().max(1));
        let per = ranges.len().div_ceil(threads).max(1);
        let parts: Vec<Found> = std::thread::scope(|scope| {
            let filter = &filter;
            let handles: Vec<_> = ranges
                .chunks(per)
                .enumerate()
                .map(|(g, group)| {
                    scope.spawn(move || {
                        let mut found = Found::default();
                        for (n, (chunk, blocks)) in group.iter().enumerate() {
                            if found.hits.len() >= limit {
                                break;
                            }
                            found.range = g * per + n;
                            self.scan(*chunk, blocks.clone(), filter, limit, &mut found);
                        }
                        found
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("a scanning thread does not panic"))
                .collect()
        });
        let mut hits = Vec::new();
        let mut best = Vec::new();
        let mut unknown = std::collections::BTreeSet::new();
        for part in parts {
            hits.extend(part.hits);
            best.extend(part.best);
            unknown.extend(part.unknown);
        }
        hits.truncate(limit);
        // Each thread kept its best: the best of them all are among those.
        best.sort_unstable();
        best.truncate(limit);
        let mut paths = HashMap::new();
        hits.extend(best.into_iter().map(|(_, range, j)| {
            let view = self.tree.chunk(ranges[range].0).view();
            self.hit(&view, j, &mut paths)
        }));
        Ok((hits, unknown.into_iter().collect()))
    }

    /// Scan the entries of `blocks` in `chunk`, adding those that answer.
    fn scan(
        &self,
        chunk: ChunkId,
        blocks: Range<usize>,
        filter: &Filter<'_>,
        limit: usize,
        found: &mut Found,
    ) {
        let view = self.tree.chunk(chunk).view();
        let items = view.entries(blocks.start).start..view.entries(blocks.end - 1).end;
        let names_col = view.item_names();
        let kinds_col = view.item_kinds();
        let mut names = [0u64; RUN];
        let mut kinds = [0u64; RUN];
        let mut i = items.start;
        // The end of the last folder left out: its entries are passed over.
        let mut past = 0;
        while i < items.end {
            let zone = i / ZONE;
            let zone_end = ((zone + 1) * ZONE).min(items.end);
            let (largest, tmin, tmax, present) = view.zone(zone);
            // Links answered whatever their size and times
            // (`unfiltered_links`): a zone holding one is read, whatever
            // its sizes and times say.
            let links_kept = filter.query.unfiltered_links
                && present & filter.kinds & (1 << crate::chunk::kind_code(Kind::Link)) != 0;
            let passed = present & filter.kinds == 0
                || !links_kept
                    && (filter
                        .query
                        .size
                        .as_ref()
                        .is_some_and(|r| largest < *r.start())
                        || filter
                            .times
                            .as_ref()
                            .is_some_and(|r| tmax < *r.start() || tmin > *r.end()));
            if passed
                || filter
                    .places
                    .is_some_and(|p| found.beats(p.least, tmax, limit))
            {
                i = zone_end;
                continue;
            }
            // A zone's first entry begins a run: zones are runs' multiples.
            while i < zone_end {
                if i < past {
                    i = past;
                    continue;
                }
                let run = i / RUN;
                let first = run * RUN;
                let end = (first + RUN).min(zone_end);
                if filter.names.is_some() {
                    names_col.decode_run(run, &mut names);
                }
                if filter.kinds != 0b1111 {
                    kinds_col.decode_run(run, &mut kinds);
                }
                for j in i..end {
                    if j < past {
                        continue;
                    }
                    if let Some(bits) = filter.names {
                        let n = names[j - first] as usize;
                        if bits[n / 64] & (1 << (n % 64)) == 0 {
                            continue;
                        }
                    }
                    if filter.kinds != 0b1111 && (1 << (kinds[j - first] & 3)) & filter.kinds == 0 {
                        continue;
                    }
                    if filter.attrs_answer(&view, j) {
                        if found.hits.len() >= limit {
                            return;
                        }
                        past = self.answer(&view, j, filter, limit, found);
                    }
                }
                i = end;
            }
        }
    }

    /// Add entry `j`, which holds what `filter` asks, unless it is left out,
    /// not seen, or not among the best where those are asked. Gives back
    /// the end of its folder's entries if that is left out whole, to pass
    /// over them; otherwise 0.
    fn answer(
        &self,
        view: &View<'_>,
        j: usize,
        filter: &Filter<'_>,
        limit: usize,
        found: &mut Found,
    ) -> usize {
        // Ranked first: most are not among the best, and
        // what is above each is not looked at.
        let name = view.item_name(j);
        let mut rank = None;
        if let Some(places) = filter.places {
            let place = places.of.get(name as usize).copied().unwrap_or(0);
            if found.beats(place, u64::MAX, limit) {
                return 0;
            }
            let r = (place, Reverse(view.item_mtime(j)));
            if !found.keeps(r, j, limit) {
                return 0;
            }
            rank = Some(r);
        }
        let block = view.block_of(j);
        let folder = view.folder(block);
        if let Some(leave_out) = filter.left_out {
            if self.below_left_out(leave_out, filter.root, folder, &mut found.below) {
                return view.entries(block).end;
            }
            if leave_out.name(self.names.mask(name), || self.names.get(name)) {
                return 0;
            }
        }
        match found.sight(filter, folder) {
            Sight::Seen => {
                if let Some(rank) = rank {
                    found.keep(rank, j, limit);
                } else {
                    let hit = self.hit(view, j, &mut found.paths);
                    found.hits.push(hit);
                }
            }
            Sight::Hidden => {}
            Sight::Unknown => {
                found.unknown.insert(folder);
            }
        }
        0
    }

    /// Whether `folder`, or one above it below `root`, has a name left out.
    /// What is found is kept in `memo`.
    fn below_left_out(
        &self,
        leave_out: &LeftOut,
        root: FolderId,
        folder: FolderId,
        memo: &mut HashMap<FolderId, bool>,
    ) -> bool {
        let named = |id| leave_out.name(self.names.mask(id), || self.names.get(id));
        let mut passed = Vec::new();
        let mut at = folder;
        let out = loop {
            if at == root {
                break false;
            }
            if let Some(&known) = memo.get(&at) {
                break known;
            }
            passed.push(at);
            let Some(loc) = self.tree.loc(at) else {
                break false;
            };
            let view = self.tree.chunk(loc.chunk).view();
            let Some(parent) = view.parent(loc.block as usize) else {
                break false;
            };
            if named(view.name(loc.block as usize)) {
                break true;
            }
            at = parent;
        };
        memo.extend(passed.into_iter().map(|f| (f, out)));
        out
    }

    fn hit(&self, view: &View<'_>, j: usize, paths: &mut HashMap<FolderId, PathBuf>) -> Hit {
        let b = view.block_of(j);
        let folder = view.folder(b);
        let path = paths
            .entry(folder)
            .or_insert_with(|| self.path_of(folder))
            .join(component(self.names.get(view.item_name(j))));
        let item = view.item(j);
        let folder_id = view.facts(b).map(|f| f.id).unwrap_or_default();
        // A folder's device is its own block's: a btrfs subvolume's top
        // has a device of its own.
        let dev = item
            .child
            .and_then(|c| self.facts_of(c))
            .map_or(folder_id.dev, |f| f.id.dev);
        Hit {
            path,
            kind: item.kind,
            id: FileId { dev, ino: item.ino },
            folder: folder_id,
            attrs: item.attrs,
        }
    }

    /// What the index knows of a folder's entries, read from its block
    /// alone.
    pub fn state_of(&self, folder: FolderId) -> Option<crate::block::State> {
        let loc = self.tree.loc(folder)?;
        Some(self.tree.chunk(loc.chunk).view().state(loc.block as usize))
    }

    /// The folder holding `folder`: none for the root.
    pub fn parent_of(&self, folder: FolderId) -> Option<FolderId> {
        let loc = self.tree.loc(folder)?;
        self.tree.chunk(loc.chunk).view().parent(loc.block as usize)
    }

    /// The folders below `root`, itself included, whose mode says they
    /// have an access ACL ([`skwird_crawl::ACL`]): read from their blocks,
    /// no entry read.
    pub fn acl_folders_below(&self, root: FolderId) -> Vec<FolderId> {
        let mut out = Vec::new();
        for (chunk, blocks) in self.tree.ranges(root) {
            let view = self.tree.chunk(chunk).view();
            for b in blocks {
                if view
                    .facts(b)
                    .is_some_and(|f| f.mode & skwird_crawl::ACL != 0)
                {
                    out.push(view.folder(b));
                }
            }
        }
        out
    }

    /// The folders read below `folder`, itself among them: the watches its
    /// subtree takes. A folder not covered is not read, so not watched.
    pub fn folders_below(&self, folder: FolderId) -> u64 {
        let mut count = 0;
        let mut next = vec![folder];
        while let Some(f) = next.pop() {
            if matches!(self.state_of(f), Some(crate::block::State::NotCovered(_))) {
                continue;
            }
            count += 1;
            next.extend(self.subfolders(f));
        }
        count
    }

    /// The folders `folder` holds, from its block alone.
    pub fn subfolders(&self, folder: FolderId) -> Vec<FolderId> {
        let Some(loc) = self.tree.loc(folder) else {
            return Vec::new();
        };
        let view = self.tree.chunk(loc.chunk).view();
        view.entries(loc.block as usize)
            .filter_map(|j| view.item_child(j))
            .collect()
    }

    /// A folder's facts, read from its block alone.
    pub fn facts_of(&self, folder: FolderId) -> Option<crate::block::Facts> {
        let loc = self.tree.loc(folder)?;
        self.tree.chunk(loc.chunk).facts(loc.block as usize)
    }

    /// Let go of every name that no entry and no folder holds any more:
    /// each is kept empty, its number kept, so that no chunk changes. A
    /// purge does this, so that a private folder's names are not kept in
    /// the names' files; the next save writes again those that held one.
    pub fn blank_dead_names(&mut self) {
        let held = Held::by(self);
        self.names.blank(|id| held.holds(id));
    }

    /// What the index holds, and its bytes.
    pub fn sizes(&self) -> Sizes {
        let mut s = Sizes {
            names: self.names.len() as u64,
            names_bytes: self.names.bytes_len(),
            ..Sizes::default()
        };
        for (_, chunk) in self.tree.chunks() {
            s.chunks += 1;
            s.folders += chunk.len() as u64;
            s.entries += chunk.entries() as u64;
            s.chunk_bytes += chunk.bytes().len() as u64;
        }
        s
    }
}

/// An index's counts and bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sizes {
    pub chunks: u64,
    pub folders: u64,
    pub entries: u64,
    pub names: u64,
    pub chunk_bytes: u64,
    pub names_bytes: u64,
}

/// Where a query's terms are in each name that holds them, by its number
/// ([`Ranker::place`]): none where it asks nothing of names.
#[derive(Default)]
struct Places {
    of: Vec<u8>,
    /// The least of them, the best a name has.
    least: u8,
}

/// A query's parts, compiled for a scan.
struct Filter<'a> {
    /// Which names answer, a bit each.
    names: Option<&'a [u64]>,
    /// The names left out, if any is.
    left_out: Option<&'a LeftOut>,
    /// The folder asked.
    root: FolderId,
    /// Each name's place, where the best are asked.
    places: Option<&'a Places>,
    /// Which kinds answer, a bit each.
    kinds: u64,
    /// The modification times' seconds that answer, as zones keep them.
    times: Option<RangeInclusive<u64>>,
    query: &'a Query,
    /// What the asker may see, if answers are for an asker.
    sight: Option<SightOf<'a>>,
}

/// What one scanning thread found: its hits, its folders' paths, what the
/// asker may see of each folder, and the folders whose sight is not known
/// that held an entry that would answer.
#[derive(Default)]
struct Found {
    hits: Vec<Hit>,
    /// The best so far, the worst of them on top: each its rank, the
    /// range it is in among the query's, and its place in that chunk. No
    /// path is made for one that another takes the place of.
    best: BinaryHeap<(Rank, usize, usize)>,
    /// The range being scanned, among the query's.
    range: usize,
    /// The folders met, and whether each is below a name left out.
    below: HashMap<FolderId, bool>,
    paths: HashMap<FolderId, PathBuf>,
    seen: HashMap<FolderId, Sight>,
    /// The last folder asked of, and its sight: entries come a folder at
    /// a time.
    last: Option<(FolderId, Sight)>,
    unknown: std::collections::BTreeSet<FolderId>,
}

impl Found {
    /// Whether the `limit` best so far all come before any entry placed at
    /// `place`, modified in second `mtime` at the latest, as zones keep it.
    fn beats(&self, place: u8, mtime: u64, limit: usize) -> bool {
        self.best.len() >= limit
            && self.best.peek().is_some_and(|((worst, at), ..)| {
                place > *worst
                    || place == *worst && at.0.is_some_and(|t| mtime < from_signed(t.sec))
            })
    }

    /// Whether entry `j` of the range being scanned is among the `limit`
    /// best so far.
    fn keeps(&self, rank: Rank, j: usize, limit: usize) -> bool {
        self.best.len() < limit
            || self
                .best
                .peek()
                .is_some_and(|worst| (rank, self.range, j) < *worst)
    }

    /// Keep entry `j` of the range being scanned among the `limit` best, in
    /// the worst one's place if there are as many ([`Found::keeps`]).
    fn keep(&mut self, rank: Rank, j: usize, limit: usize) {
        if self.best.len() >= limit {
            self.best.pop();
        }
        self.best.push((rank, self.range, j));
    }

    fn sight(&mut self, filter: &Filter<'_>, folder: FolderId) -> Sight {
        let Some(sight) = filter.sight else {
            return Sight::Seen;
        };
        if let Some((f, s)) = self.last
            && f == folder
        {
            return s;
        }
        let s = sight(folder, &mut self.seen);
        self.last = Some((folder, s));
        s
    }
}

impl Filter<'_> {
    /// Whether entry `j`'s size and time answer: any entry where neither is
    /// asked; none whose attributes the index does not hold where one is.
    fn attrs_answer(&self, view: &View<'_>, j: usize) -> bool {
        let q = self.query;
        if q.size.is_none() && q.mtime.is_none() {
            return true;
        }
        if q.unfiltered_links && view.item(j).kind == Kind::Link {
            return true;
        }
        let Some(attrs) = view.item(j).attrs else {
            return false;
        };
        q.size.as_ref().is_none_or(|r| r.contains(&attrs.size))
            && q.mtime.as_ref().is_none_or(|r| r.contains(&attrs.mtime))
    }
}
