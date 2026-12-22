//! The packages that `zan new --mathlib` fetches before the resolver asks
//! for them.
//!
//! The resolver reads the `lakefile.lean` of Mathlib with the probe, so
//! it waits for the toolchain install and then for the probe. The network
//! has nothing to do then. The manifest of the Mathlib commit names the
//! commits of its packages, and these need no Lean to fetch. So when the
//! resolver reads the lakefile of the first Git package, zan starts to
//! fetch that commit and the commits of its manifest, and makes the pack
//! of each one in the Git store, as [`zan_git::Repo::make_pack`] does.
//!
//! The resolver still reads the lakefiles and decides. The prefetch only
//! adds objects and packs to the store, so the result is the same with
//! or without it. A later fetch or checkout of the same repository waits
//! for the lock that the prefetch holds, and then finds the work done. A
//! failed prefetch is ignored: the resolver then fetches as before.
//!
//! The URLs in the manifest are input from a remote, so they get the
//! rules of a dependency URL, and zan uses only `https`. git asks for no
//! password ([`zan_git::Git::unattended`]). At most [`PARALLEL`] fetches
//! run at the same time. [`Prefetch::stop`] kills the git that runs, and
//! `zan new` calls it before it returns, also after an error such as a
//! failed install.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, Scope};
use std::time::Duration;

use zan_git::{Git, GitStore, Origin, RemoteUrl, Rev, Scheme};
use zan_store::Store;

/// Starts the prefetch of a Git package, with its URL and its commit.
/// `None` means no prefetch.
pub(crate) type Start<'a> = Option<&'a dyn Fn(&str, &str)>;

/// How many repositories zan fetches at the same time.
const PARALLEL: usize = 8;

/// The most packages that zan takes from one manifest. The manifest of
/// Mathlib has 8.
const MAX_PACKAGES: usize = 64;

/// The time between two tries to take the lock of a repository that the
/// resolver or another zan holds.
const LOCK_PAUSE: Duration = Duration::from_millis(50);

/// One repository to fetch.
#[derive(Debug)]
struct Job {
    remote: RemoteUrl,
    rev: Rev,
    /// Also fetch the commits of the manifest at `rev`.
    manifest: bool,
}

/// The jobs that wait, and the number of threads that run them.
#[derive(Debug, Default)]
struct Queue {
    jobs: VecDeque<Job>,
    workers: usize,
}

/// The prefetch of one `zan new`. See the module docs.
#[derive(Debug)]
pub(crate) struct Prefetch<'a> {
    store: &'a Store,
    stop: Arc<AtomicBool>,
    /// The Git store with the unattended git. `None` if git is missing.
    repos: OnceLock<Option<GitStore>>,
    /// The repositories and commits that zan took, by normalized URL.
    seen: Mutex<HashSet<(String, String)>>,
    /// Whether a manifest was read. zan reads only the first one.
    manifest_read: AtomicBool,
    queue: Mutex<Queue>,
}

impl<'a> Prefetch<'a> {
    /// A prefetch into the Git store of `store`. It starts nothing.
    pub(crate) fn new(store: &'a Store) -> Self {
        Prefetch {
            store,
            stop: Arc::new(AtomicBool::new(false)),
            repos: OnceLock::new(),
            seen: Mutex::new(HashSet::new()),
            manifest_read: AtomicBool::new(false),
            queue: Mutex::new(Queue::default()),
        }
    }

    /// Fetch the commit `commit` of `url` and make its pack. For the first
    /// call, also fetch the commits that the manifest at `commit` names.
    /// The work runs on threads of `scope`, so this does not wait.
    pub(crate) fn start<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        url: &str,
        commit: &str,
    ) {
        let manifest = !self.manifest_read.swap(true, Ordering::Relaxed);
        self.push(scope, url, commit, manifest);
    }

    /// Kill the git that runs and start no more. The threads end soon
    /// after, so the end of the scope does not wait for a fetch.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        lock(&self.queue).jobs.clear();
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Add a job, and start a thread for it if fewer than [`PARALLEL`]
    /// run.
    fn push<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        url: &str,
        commit: &str,
        manifest: bool,
    ) {
        if self.stopped() {
            return;
        }
        let Ok(remote) = RemoteUrl::parse(url, Origin::Dependency) else {
            return;
        };
        let Ok(rev) = Rev::parse(commit) else {
            return;
        };
        if remote.scheme() != Scheme::Https {
            return;
        }
        let key = (remote.normalized().to_owned(), rev.to_string());
        if !lock(&self.seen).insert(key) {
            return;
        }
        let mut queue = lock(&self.queue);
        queue.jobs.push_back(Job {
            remote,
            rev,
            manifest,
        });
        if queue.workers < PARALLEL {
            queue.workers += 1;
            scope.spawn(move || self.work(scope));
        }
    }

    /// Run jobs until none waits.
    fn work<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        loop {
            let job = {
                let mut queue = lock(&self.queue);
                match queue.jobs.pop_front() {
                    Some(job) if !self.stopped() => job,
                    _ => {
                        queue.workers -= 1;
                        return;
                    }
                }
            };
            self.run(scope, &job);
        }
    }

    fn run<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, job: &Job) {
        let Some(repos) = self.repos() else {
            return;
        };
        let Ok(repo) = repos.open(&job.remote) else {
            return;
        };
        if job.manifest {
            let read = self.retry(|| {
                repo.read_file(&job.rev, zan_manifest::DEFAULT_MANIFEST_FILE, &job.remote)
            });
            if let Some(Some(bytes)) = read
                && let Ok(manifest) = zan_manifest::parse(&bytes)
            {
                for entry in manifest.packages.iter().take(MAX_PACKAGES) {
                    if let zan_manifest::Source::Git { url, rev, .. } = &entry.source {
                        self.push(scope, url, rev, false);
                    }
                }
            }
        }
        let _ = self.retry(|| repo.make_pack(&job.rev, &job.remote));
    }

    /// Run `f` again while another holds the lock of the repository, until
    /// it ends or zan stops. Gives `None` for an error.
    fn retry<T>(&self, mut f: impl FnMut() -> Result<T, zan_git::Error>) -> Option<T> {
        loop {
            match f() {
                Ok(value) => return Some(value),
                Err(zan_git::Error::Lock(zan_fs::LockError::WouldBlock { .. }))
                    if !self.stopped() =>
                {
                    thread::sleep(LOCK_PAUSE);
                }
                Err(_) => return None,
            }
        }
    }

    /// The Git store for the prefetch. Its lock does not wait, so that
    /// [`Prefetch::stop`] is not stuck behind a lock.
    fn repos(&self) -> Option<&GitStore> {
        self.repos
            .get_or_init(|| {
                let git = Git::find("git").ok()?.unattended(Arc::clone(&self.stop));
                Some(GitStore::new(self.store, git).with_lock_timeout(Some(Duration::ZERO)))
            })
            .as_ref()
    }
}

/// Lock `mutex`. A thread that panicked leaves valid data here.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
