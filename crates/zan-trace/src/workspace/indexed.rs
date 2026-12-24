//! The trace index in one run of [`super::trace_workspace_with`]: which
//! module takes its result from the index, and what goes to the new
//! index.
//!
//! A module takes its result from the index only if all of these are the
//! same as in the run that kept it: the key of the index, the fact of its
//! source, what the module is (its library, its problem, the path of its
//! source and which imports are in the workspace), what its importers see
//! of each import, and each fact that its result needs. Else zan computes
//! it while it records the facts.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use zan_hash::Hash;
use zan_imports::Name;

use super::{Context, Done, Export, Glob, LibId, Node, Report, evaluate};
use crate::answer::{self, Place};
use crate::codec::{self, In, Out};
use crate::index::{Builder, Index, IndexConfig, IndexStats, NewEntry, Racy};
use crate::probe::{Fact, Recording, Run, Seen};

/// The texts of [`Export::Pending`].
const PENDING: [&str; 3] = ["builds", "may build", "unpacks an archive"];

/// The trace index of one run.
#[derive(Debug)]
pub(super) struct Session<'c> {
    config: &'c IndexConfig,
    key: [u8; 32],
    start: SystemTime,
    racy: Racy,
    old: Option<Index>,
    new: Builder,
    /// For each node: the bytes of its name and of what it is.
    names: Vec<Vec<u8>>,
    idents: Vec<Vec<u8>>,
    /// For each node that is done, the digest of what its importers see,
    /// if zan can write it.
    public: Vec<Option<u128>>,
    /// The nodes that this run decided, and those that came from the old
    /// index.
    decided: Vec<bool>,
    reused: Vec<bool>,
    /// The globs whose directories zan listed in this run.
    listed: HashSet<(usize, usize, usize)>,
    changed: bool,
    computed: usize,
    stored: usize,
    /// Where the answer of this run goes, if zan may keep one.
    answer: Option<Place>,
    /// Whether each module and each module list came from the old index
    /// or went to the new one: then zan may keep the answer.
    complete: bool,
    /// The facts of the answer: in the old index, and new ones.
    kept_old: Vec<usize>,
    kept_new: Vec<Fact>,
    /// The facts of the parent directories are taken once per run.
    _run: Run,
    /// The time of the evaluation of the computed modules, and of their
    /// entries for the new index.
    evaluate: Duration,
    keep: Duration,
    prof: [Duration; 6],
    n_facts: usize,
}

impl<'c> Session<'c> {
    /// Start a run with the index of `config` and its key. The answer of
    /// the run goes to `answer`. `None` if the directory of the index is
    /// not there.
    pub(super) fn open(
        config: &'c IndexConfig,
        key: [u8; 32],
        answer: Option<Place>,
        stats: &mut IndexStats,
    ) -> Option<Session<'c>> {
        let start = SystemTime::now();
        let racy = config
            .path
            .parent()
            .and_then(|dir| Racy::new(start, config.settle, dir));
        let Some(racy) = racy else {
            stats
                .notes
                .push("the directory of the trace index is not there".to_owned());
            return None;
        };
        let old = match Index::load(&config.path, &key, start) {
            Ok(index) => {
                stats.loaded = true;
                stats.notes.push(format!("read {} bytes", index.size()));
                Some(index)
            }
            Err(why) => {
                stats
                    .notes
                    .push(format!("the trace index is not used: {why}"));
                None
            }
        };
        let new = old.as_ref().map_or_else(Builder::default, Builder::on);
        Some(Session {
            config,
            key,
            start,
            racy,
            old,
            new,
            names: Vec::new(),
            idents: Vec::new(),
            public: Vec::new(),
            decided: Vec::new(),
            reused: Vec::new(),
            listed: HashSet::new(),
            changed: false,
            computed: 0,
            stored: 0,
            answer,
            complete: true,
            kept_old: Vec::new(),
            kept_new: Vec::new(),
            _run: Run::start(),
            evaluate: Duration::ZERO,
            keep: Duration::ZERO,
            prof: [Duration::ZERO; 6],
            n_facts: 0,
        })
    }

    /// The index of the last run, if zan could read it.
    pub(super) fn old(&self) -> Option<&Index> {
        self.old.as_ref()
    }

    /// The modules of a glob: from the index if no directory changed, or
    /// else from the directories.
    pub(super) fn modules(
        &mut self,
        id: (usize, usize, usize),
        glob: &Glob,
        src_dir: &Path,
        out: &mut Vec<Name>,
    ) {
        if let Some(old) = self.old.as_mut()
            && let Some(facts) = old.listing(id).map(|l| l.facts.clone())
        {
            old.verify(&facts);
            if old.all_same(&facts)
                && let Some(l) = old.listing(id)
                && let Some(names) = read_names(old.at(&l.names))
            {
                out.extend(names);
                self.kept_old.extend(facts);
                return;
            }
        }
        let rec = Recording::start();
        let mut names = Vec::new();
        glob.modules(src_dir, &mut names);
        let (facts, spoiled) = rec.take();
        drop(rec);
        self.listed.insert(id);
        self.changed = true;
        if !spoiled && self.keeps(&facts) {
            let mut bytes = Out::default();
            bytes.len(names.len());
            for name in &names {
                bytes.name(name);
            }
            self.new.listing(id, &bytes.0, &facts);
            self.kept_new.extend(facts);
        } else {
            self.complete = false;
        }
        out.extend(names);
    }

    /// Get ready for the evaluation of `nodes`: look at the facts of their
    /// entries, with many threads. The value says, for each node, whether
    /// it will likely come from the index, so that zan reads nothing for
    /// it ahead.
    pub(super) fn prepare(&mut self, nodes: &[Node]) -> Vec<bool> {
        self.names = nodes.iter().map(|n| name_bytes(&n.name)).collect();
        self.idents = nodes.iter().map(ident).collect();
        self.public = vec![None; nodes.len()];
        self.decided = vec![false; nodes.len()];
        self.reused = vec![false; nodes.len()];
        if self.answer.is_some() {
            // The sources decide the graph, so they are facts of the
            // answer, even those of modules that are not computed.
            for f in nodes.iter().filter_map(|n| n.source_fact.as_ref()) {
                self.complete &= self.racy.keeps(&f.seen);
                self.kept_new.push(f.clone());
            }
        }
        let mut likely = vec![false; nodes.len()];
        let Some(old) = self.old.as_mut() else {
            return likely;
        };
        let mut ids = Vec::new();
        let mut maybe = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            if let Some(e) = old.entry(&self.names[i])
                && same_source(old, e.source, node)
                && old.at(&e.ident) == self.idents[i]
            {
                ids.extend_from_slice(&e.facts);
                maybe.push(i);
            }
        }
        old.verify(&ids);
        for i in maybe {
            likely[i] = old
                .entry(&self.names[i])
                .is_some_and(|e| old.all_same(&e.facts));
        }
        likely
    }

    /// The result of the node `id`: from the index if it can be, or else
    /// computed while zan records its facts.
    pub(super) fn step(&mut self, cx: &Context<'_>, id: usize, done: &[Option<Done>]) -> Done {
        let node = &cx.nodes[id];
        self.decided[id] = true;
        let imports = import_digest(node, &self.public);
        if let Some(d) = self.reuse(id, node, imports) {
            return d;
        }
        self.computed += 1;
        let rec = Recording::start();
        let begin = Instant::now();
        let result = evaluate(cx, id, done);
        let evaluated = Instant::now();
        self.evaluate += evaluated.duration_since(begin);
        let (facts, spoiled) = rec.take();
        drop(rec);
        self.n_facts += facts.len();
        let t1 = Instant::now();
        self.prof[0] += t1.duration_since(evaluated);
        let encoded = encode_done(&node.name, &result);
        let public = encoded.as_ref().map(|(b, n)| codec::digest(&b[..*n]));
        self.public[id] = public;
        let t2 = Instant::now();
        self.prof[1] += t2.duration_since(t1);
        let had = self
            .old
            .as_ref()
            .is_some_and(|o| o.entry(&self.names[id]).is_some());
        let source_kept = node
            .source_fact
            .as_ref()
            .is_none_or(|f| self.racy.keeps(&f.seen));
        let ok = !spoiled && source_kept && self.keeps(&facts);
        let t3 = Instant::now();
        self.prof[2] += t3.duration_since(t2);
        let stored = match (&encoded, imports, public) {
            (Some((bytes, _)), Some(imports), Some(public)) if ok => {
                let header = header_bytes(node);
                let t4 = Instant::now();
                self.prof[3] += t4.duration_since(t3);
                let r = self.new.entry(&NewEntry {
                    name: &self.names[id],
                    source: node.source_fact.as_ref(),
                    header: &header,
                    ident: &self.idents[id],
                    imports,
                    public,
                    facts: &facts,
                    done: bytes,
                });
                self.prof[4] += t4.elapsed();
                r
            }
            _ => false,
        };
        let t5 = Instant::now();
        self.stored += usize::from(stored);
        self.changed |= stored || had;
        if stored {
            self.kept_new.extend(facts);
        } else {
            self.complete = false;
        }
        self.prof[5] += t5.elapsed();
        self.keep += evaluated.elapsed();
        result
    }

    /// The result of the node from the index, if all it needs is the same.
    fn reuse(&mut self, id: usize, node: &Node, imports: Option<u128>) -> Option<Done> {
        let old = self.old.as_ref()?;
        let e = old.entry(&self.names[id])?;
        let same = imports == Some(e.imports)
            && old.at(&e.ident) == self.idents[id]
            && same_source(old, e.source, node)
            && old.all_same(&e.facts);
        if !same {
            return None;
        }
        let done = decode_done(old.at(&e.done))?;
        self.public[id] = Some(e.public);
        self.reused[id] = true;
        self.kept_old.extend_from_slice(&e.facts);
        Some(done)
    }

    /// Whether the index may keep all these facts.
    fn keeps(&self, facts: &[Fact]) -> bool {
        facts.iter().all(|f| self.racy.keeps(&f.seen))
    }

    /// End the run: write the new index if it changed, and keep the
    /// answer of the run (`reports`), if zan may write.
    pub(super) fn finish(mut self, stats: &mut IndexStats, reports: &[Report]) {
        stats.reused = self.reused.iter().filter(|&&r| r).count();
        stats.computed = self.computed;
        stats.stored = self.stored;
        stats.notes.push(format!(
            "computed modules: evaluate {:.1?}, entries {:.1?}",
            self.evaluate, self.keep
        ));
        let [take, encode, keeps, header, entry, extend] = self.prof;
        let [path_ok, ids, append] = self.new.prof;
        stats.notes.push(format!(
            "profile: take {take:.1?}, encode {encode:.1?}, keeps {keeps:.1?}, header {header:.1?}, entry {entry:.1?} (paths {path_ok:.1?}, ids {ids:.1?}, append {append:.1?}), extend {extend:.1?}; facts {}, distinct {}",
            self.n_facts,
            self.new.distinct()
        ));
        if !self.config.write {
            if self.changed {
                stats
                    .notes
                    .push("the trace index is not written (frozen)".to_owned());
            }
            return;
        }
        let new = self.changed.then(|| self.new_index());
        self.kept_old.sort_unstable();
        self.kept_old.dedup();
        let facts = self.answer_facts(stats);
        let (path, key, start) = (&self.config.path, &self.key, self.start);
        let answer = |place: &Place, facts: &[&Fact]| {
            let begin = Instant::now();
            answer::write(place, start, facts.iter().copied(), reports)
                .map(|size| (size, begin.elapsed()))
        };
        // The two files are written at the same time: the answer on a
        // new thread, the index on this one.
        let (wrote, kept) = std::thread::scope(|scope| {
            let job = facts.as_ref().map(|(place, f)| {
                let thread =
                    std::thread::Builder::new().spawn_scoped(scope, move || answer(place, f));
                (place, f, thread)
            });
            let wrote = new.map(|new| new.write(path, key, start));
            let kept = job.map(|(place, f, thread)| match thread {
                Ok(t) => t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)),
                Err(_) => answer(place, f),
            });
            (wrote, kept)
        });
        match wrote {
            Some(Ok(size)) => {
                stats.written = true;
                stats.notes.push(format!("wrote {size} bytes"));
            }
            Some(Err(why)) => stats
                .notes
                .push(format!("the trace index is not written: {why}")),
            None => {}
        }
        match kept {
            Some(Ok((size, took))) => stats
                .notes
                .push(format!("kept the answer: {size} bytes, in {took:.1?}")),
            Some(Err(why)) => stats.notes.push(format!("no answer is kept: {why}")),
            None => {}
        }
    }

    /// The new index, with the entries of the old one that stay.
    fn new_index(&mut self) -> Builder {
        if let Some(old) = self.old.as_mut() {
            // The entries that this run did not replace stay: those of
            // the modules that came from the index, and of the modules
            // that this run did not see, if their source is the same.
            let decided: HashSet<&[u8]> = self
                .names
                .iter()
                .zip(&self.decided)
                .filter(|(_, d)| **d)
                .map(|(n, _)| n.as_slice())
                .collect();
            let reused: HashSet<&[u8]> = self
                .names
                .iter()
                .zip(&self.reused)
                .filter(|(_, r)| **r)
                .map(|(n, _)| n.as_slice())
                .collect();
            let unseen: Vec<usize> = old
                .entries()
                .filter(|(name, _)| !decided.contains(name))
                .filter_map(|(_, e)| e.source)
                .collect();
            old.verify(&unseen);
            for (name, e) in old.entries() {
                let keep = if decided.contains(name) {
                    reused.contains(name)
                } else {
                    e.source.is_none_or(|i| old.all_same(&[i]))
                };
                if keep {
                    self.new.copy(old, name, e);
                }
            }
            for (id, l) in old.listings() {
                if !self.listed.contains(&id) {
                    self.new.copy_listing(old, id, l);
                }
            }
        }
        std::mem::take(&mut self.new)
    }

    /// The facts of the answer of the run, if zan may keep one: each
    /// module and each module list came from the old index or went to the
    /// new one.
    fn answer_facts(&self, stats: &mut IndexStats) -> Option<(&Place, Vec<&Fact>)> {
        let place = self.answer.as_ref()?;
        if !self.complete {
            stats
                .notes
                .push("no answer is kept: a fact is too new or cannot be kept".to_owned());
            return None;
        }
        let old = self.old.as_ref();
        let facts: Vec<&Fact> = self
            .kept_old
            .iter()
            .filter_map(|&i| old.map(|o| o.fact(i)))
            .chain(&self.kept_new)
            .collect();
        // The old facts are the same now, and the new ones went to the
        // index; the rule holds for each of them all the same.
        if !facts.iter().all(|f| self.racy.keeps(&f.seen)) {
            stats
                .notes
                .push("no answer is kept: a fact cannot be kept".to_owned());
            return None;
        }
        Some((place, facts))
    }
}

/// What the index knows of the source of a module at `path`: its fact and
/// the bytes of its header.
pub(super) fn header<'a>(index: &'a Index, name: &Name, path: &Path) -> Option<(Seen, &'a [u8])> {
    let e = index.entry(&name_bytes(name))?;
    let fact = index.fact(e.source?);
    (fact.path == path).then(|| (fact.seen, index.at(&e.header)))
}

/// Whether the source fact of an entry is the fact of the node now.
fn same_source(old: &Index, source: Option<usize>, node: &Node) -> bool {
    source.map(|i| old.fact(i)) == node.source_fact.as_ref()
}

fn name_bytes(name: &Name) -> Vec<u8> {
    let mut out = Out::default();
    out.name(name);
    out.0
}

fn read_names(bytes: &[u8]) -> Option<Vec<Name>> {
    let mut r = In::new(bytes);
    let names = (0..r.len()?)
        .map(|_| r.name())
        .collect::<Option<Vec<_>>>()?;
    r.is_done().then_some(names)
}

/// What a module is, apart from its facts and its imports.
fn ident(node: &Node) -> Vec<u8> {
    let mut out = Out::default();
    match node.owner {
        None => out.u8(0),
        Some((p, LibId::Lib(l))) => {
            out.u8(1);
            out.len(p);
            out.len(l);
        }
        Some((p, LibId::Exe(e))) => {
            out.u8(2);
            out.len(p);
            out.len(e);
        }
    }
    match &node.problem {
        None => out.u8(0),
        Some(why) => {
            out.u8(1);
            out.unknown(why);
        }
    }
    out.str(&node.source_path);
    out.len(node.imports.len());
    for imp in &node.imports {
        out.bool(imp.is_some());
    }
    out.0
}

/// The digest of what the importers see of each import of the node, or
/// `None` if an import has no digest.
fn import_digest(node: &Node, public: &[Option<u128>]) -> Option<u128> {
    let mut out = Out::default();
    for imp in &node.imports {
        match imp {
            None => out.u8(0),
            Some(i) => {
                out.u8(1);
                out.u128(public[*i]?);
            }
        }
    }
    Some(codec::digest(&out.0))
}

fn header_bytes(node: &Node) -> Vec<u8> {
    let mut out = Out::default();
    match &node.header_error {
        Some(why) => out.header(&Err(why.clone())),
        None => out.header(&Ok(node.header.clone())),
    }
    out.0
}

/// The bytes of a result, and the length of the part that the importers
/// see. `None` if zan cannot write it.
fn encode_done(name: &Name, d: &Done) -> Option<(Vec<u8>, usize)> {
    let Done {
        class,
        action,
        export,
        native,
        note,
    } = d;
    let mut out = Out::default();
    let hashes = |out: &mut Out, hashes: &[Hash; 9], recorded: bool| {
        out.u8(0);
        for h in hashes {
            out.u64(h.0);
        }
        out.bool(recorded);
    };
    match export {
        Export::Ready(e) => {
            let (h, recorded) = e.hashes(name)?;
            hashes(&mut out, &h, recorded);
        }
        Export::Indexed(h, recorded) => hashes(&mut out, h, *recorded),
        Export::Pending(how) => {
            out.u8(1);
            out.str(how);
        }
        Export::Unknown(why) => {
            out.u8(2);
            out.str(why);
        }
    }
    out.bool(*native);
    match note {
        None => out.u8(0),
        Some(n) => {
            out.u8(1);
            out.str(n);
        }
    }
    let public = out.0.len();
    out.class(class);
    out.action(action).then_some((out.0, public))
}

fn decode_done(bytes: &[u8]) -> Option<Done> {
    let mut r = In::new(bytes);
    let export = match r.u8()? {
        0 => Export::Indexed(r.hashes()?, r.bool()?),
        1 => {
            let how = r.str()?;
            Export::Pending(PENDING.into_iter().find(|p| *p == how)?)
        }
        2 => Export::Unknown(r.string()?),
        _ => return None,
    };
    let native = r.bool()?;
    let note = match r.u8()? {
        0 => None,
        1 => Some(r.string()?),
        _ => return None,
    };
    let class = r.class()?;
    let action = r.action()?;
    r.is_done().then_some(Done {
        class,
        action,
        export,
        native,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{Action, Restore, Shown};
    use crate::import::ExportInfo;
    use crate::module::Unknown;
    use crate::workspace::{Class, Difference};

    #[test]
    fn each_pending_text_can_be_read() {
        let actions = [
            Action::Builds(String::new()),
            Action::MayBuild(Vec::new()),
            Action::Restores(Restore::Archive("/a.ltar".into(), Shown::Unpacked)),
        ];
        for a in actions {
            let Export::Pending(how) = Export::of(&a) else {
                panic!("{a:?} is not pending");
            };
            assert!(PENDING.contains(&how), "{how}");
        }
    }

    #[test]
    fn a_result_comes_back_the_same() {
        let name = Name::parse("A.B");
        let info = ExportInfo::from_hashes(&name, [Hash(3); 9], true);
        let done = Done {
            class: Class::Differs(Difference {
                path: vec!["deps".to_owned()],
                ours: "1".to_owned(),
                disk: "2".to_owned(),
            }),
            action: Action::Builds("its trace differs".to_owned()),
            export: Export::Ready(Box::new(info)),
            native: true,
            note: Some("n".to_owned()),
        };
        let (bytes, public) = encode_done(&name, &done).unwrap_or_else(|| panic!("no bytes"));
        let back = decode_done(&bytes).unwrap_or_else(|| panic!("not read"));
        assert!(matches!(back.export, Export::Indexed(h, true) if h == [Hash(3); 9]));
        assert_eq!(format!("{:?}", back.class), format!("{:?}", done.class));
        assert_eq!(format!("{:?}", back.action), format!("{:?}", done.action));
        assert_eq!((back.native, back.note.as_deref()), (true, Some("n")));
        let (again, public_again) = encode_done(&name, &back).unwrap_or_else(|| panic!("no bytes"));
        assert_eq!((again, public_again), (bytes.clone(), public));
        let unknown = Done::unknown(Unknown::Cycle("A".to_owned()), false);
        let (bytes, _) = encode_done(&name, &unknown).unwrap_or_else(|| panic!("no bytes"));
        assert!(decode_done(&bytes).is_some());
        assert!(decode_done(&bytes[..bytes.len() - 1]).is_none());
    }
}
