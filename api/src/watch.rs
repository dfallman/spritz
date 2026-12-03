//! Watching shared folders, for `--watch`: filesystem events, debounced,
//! become reloads of the roots they happened in.
//!
//! A reload waits until no relevant event has come for [`QUIET`], or at
//! most [`CEILING`] after the first one, so a folder written to all the
//! time (a download in progress) still gets reloaded. Reloads never
//! overlap: events that arrive during one wait for the next.

use crate::live::LiveLibrary;
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the folders must be quiet before a reload.
pub const QUIET: Duration = Duration::from_secs(3);
/// The longest a reload waits after the first change, however busy the folders.
pub const CEILING: Duration = Duration::from_secs(30);
/// How often a root is checked when it cannot be watched natively.
pub const POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Which roots changed, and when a reload of them is due.
#[derive(Debug)]
pub struct Debounce {
	quiet: Duration,
	ceiling: Duration,
	dirty: BTreeSet<PathBuf>,
	first: Option<Instant>,
	last: Option<Instant>,
}

impl Debounce {
	pub fn new(quiet: Duration, ceiling: Duration) -> Self {
		Debounce {
			quiet,
			ceiling,
			dirty: BTreeSet::new(),
			first: None,
			last: None,
		}
	}

	/// A relevant change under `root` at `now`.
	pub fn note(&mut self, root: PathBuf, now: Instant) {
		self.dirty.insert(root);
		self.first.get_or_insert(now);
		self.last = Some(now);
	}

	/// When the pending reload is due, if one is pending.
	pub fn deadline(&self) -> Option<Instant> {
		let (first, last) = (self.first?, self.last?);
		Some((last + self.quiet).min(first + self.ceiling))
	}

	/// The dirty roots, sorted, if their reload is due at `now`; this starts a
	/// new round.
	pub fn take_due(&mut self, now: Instant) -> Option<Vec<PathBuf>> {
		if self.deadline()? > now {
			return None;
		}
		self.first = None;
		self.last = None;
		Some(std::mem::take(&mut self.dirty).into_iter().collect())
	}
}

/// Whether an event at `path` can change what is served. Removals and
/// renames always can (the old name may have been media); reads never do.
/// Otherwise only media, sidecar subtitles, cover images, and folders
/// count, so a download written as `film.mkv.part` triggers nothing until
/// it is renamed.
pub fn counts(path: &Path, kind: &EventKind) -> bool {
	use notify::event::ModifyKind;
	match kind {
		EventKind::Access(_) => false,
		EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
		_ => match path.extension().and_then(|e| e.to_str()) {
			None => true,
			Some(ext) => {
				let ext = ext.to_ascii_lowercase();
				spritz_core::is_indexed_media(&ext)
					|| spritz_core::SUBTITLE_EXTENSIONS.contains(&ext.as_str())
					|| matches!(ext.as_str(), "jpg" | "jpeg" | "png")
			}
		},
	}
}

/// The root `path` is in, if any.
pub fn root_of(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
	roots.iter().find(|r| path.starts_with(r)).cloned()
}

/// The root an event makes dirty, if any. An event on a root itself only
/// matters when the root went away (FSEvents, for one, replays a root's own
/// recent creation when watching starts).
pub fn dirty_root(path: &Path, kind: &EventKind, roots: &[PathBuf]) -> Option<PathBuf> {
	use notify::event::ModifyKind;
	let root = root_of(path, roots)?;
	if path == root {
		return matches!(
			kind,
			EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
		)
		.then_some(root);
	}
	counts(path, kind).then_some(root)
}

/// How often a root that went away is looked for again.
const REARM_INTERVAL: Duration = Duration::from_secs(2);

type Tx = tokio::sync::mpsc::UnboundedSender<notify::Event>;

/// The task that watches the roots and turns their events into reloads.
/// Dropping it stops watching.
pub struct WatchGuard {
	task: tokio::task::JoinHandle<()>,
}

impl WatchGuard {
	/// The task is still handling events.
	pub fn is_running(&self) -> bool {
		!self.task.is_finished()
	}
}

impl Drop for WatchGuard {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Watch `roots` (canonical paths) and reload `live` as they change. Must be
/// called inside a Tokio runtime. A root that cannot be watched natively is
/// polled every [`POLL_INTERVAL`] instead, with a warning. A root that goes
/// away (deleted, unmounted) is watched again once it is back.
pub fn spawn(live: Arc<LiveLibrary>, roots: Vec<PathBuf>) -> WatchGuard {
	let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<notify::Event>();
	let mut watchers = HashMap::new();
	for root in &roots {
		if let Some(w) = arm(root, &tx) {
			watchers.insert(root.clone(), w);
		}
	}
	let task = tokio::spawn(run(live, roots, watchers, tx, rx));
	WatchGuard { task }
}

/// Watch `root` natively, or poll it if that fails.
fn arm(root: &Path, tx: &Tx) -> Option<Box<dyn Watcher + Send>> {
	match watch_natively(root, tx.clone()) {
		Ok(w) => Some(w),
		Err(e) => {
			println!(
				"Can't watch {} for changes ({e}); checking it every {} s instead. On Linux, raising fs.inotify.max_user_watches usually fixes this.",
				root.display(),
				POLL_INTERVAL.as_secs()
			);
			poll(root, tx.clone())
				.map_err(|e| tracing::warn!("cannot poll {}: {e}", root.display()))
				.ok()
		}
	}
}

fn handler(tx: Tx) -> impl FnMut(notify::Result<notify::Event>) + Send + 'static {
	move |event| match event {
		Ok(event) => {
			let _ = tx.send(event);
		}
		Err(e) => tracing::debug!("watch: {e}"),
	}
}

fn watch_natively(root: &Path, tx: Tx) -> notify::Result<Box<dyn Watcher + Send>> {
	let mut watcher = notify::recommended_watcher(handler(tx))?;
	watcher.watch(root, RecursiveMode::Recursive)?;
	Ok(Box::new(watcher))
}

fn poll(root: &Path, tx: Tx) -> notify::Result<Box<dyn Watcher + Send>> {
	let config = notify::Config::default().with_poll_interval(POLL_INTERVAL);
	let mut watcher = notify::PollWatcher::new(handler(tx), config)?;
	watcher.watch(root, RecursiveMode::Recursive)?;
	Ok(Box::new(watcher))
}

/// The root itself was removed or renamed: its watch is gone (inotify
/// drops it) until the root is back.
fn root_went_away(path: &Path, kind: &EventKind, roots: &[PathBuf]) -> Option<PathBuf> {
	use notify::event::ModifyKind;
	let gone = matches!(
		kind,
		EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
	);
	(gone && !path.is_dir())
		.then(|| roots.iter().find(|r| r.as_path() == path).cloned())
		.flatten()
}

async fn run(
	live: Arc<LiveLibrary>,
	roots: Vec<PathBuf>,
	mut watchers: HashMap<PathBuf, Box<dyn Watcher + Send>>,
	tx: Tx,
	mut rx: tokio::sync::mpsc::UnboundedReceiver<notify::Event>,
) {
	let mut debounce = Debounce::new(QUIET, CEILING);
	let mut lost: BTreeSet<PathBuf> = BTreeSet::new();
	loop {
		let wait = match (debounce.deadline(), lost.is_empty()) {
			(Some(at), true) => tokio::time::sleep_until(at.into()),
			(Some(at), false) => {
				tokio::time::sleep_until(at.min(Instant::now() + REARM_INTERVAL).into())
			}
			(None, false) => tokio::time::sleep(REARM_INTERVAL),
			(None, true) => tokio::time::sleep(Duration::from_secs(3600)),
		};
		tokio::select! {
			event = rx.recv() => {
				let Some(event) = event else { return };
				let now = Instant::now();
				if event.need_rescan() {
					for root in &roots {
						debounce.note(root.clone(), now);
					}
				}
				for path in &event.paths {
					if let Some(root) = dirty_root(path, &event.kind, &roots) {
						debounce.note(root, now);
					}
					if let Some(root) = root_went_away(path, &event.kind, &roots) {
						watchers.remove(&root);
						lost.insert(root);
					}
				}
			}
			() = wait => {}
		}
		let back: Vec<PathBuf> = lost.iter().filter(|r| r.is_dir()).cloned().collect();
		for root in back {
			if let Some(w) = arm(&root, &tx) {
				watchers.insert(root.clone(), w);
				lost.remove(&root);
				debounce.note(root, Instant::now());
			}
		}
		if let Some(due) = debounce.take_due(Instant::now()) {
			let live = Arc::clone(&live);
			// Awaited here, so reloads never overlap; events queue meanwhile.
			let _ = tokio::task::spawn_blocking(move || live.reload_roots(&due)).await;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use notify::EventKind;
	use notify::event::{AccessKind, CreateKind, DataChange, ModifyKind, RenameMode};
	use std::time::{Duration, Instant};

	fn root() -> PathBuf {
		PathBuf::from("/share")
	}

	#[test]
	fn quiet_period_fires_after_three_quiet_seconds() {
		let t0 = Instant::now();
		let mut d = Debounce::new(QUIET, CEILING);
		assert_eq!(d.deadline(), None);
		d.note(root(), t0);
		assert_eq!(d.deadline(), Some(t0 + QUIET));
		assert_eq!(d.take_due(t0 + Duration::from_millis(2900)), None);
		assert_eq!(d.take_due(t0 + QUIET), Some(vec![root()]));
	}

	#[test]
	fn ceiling_fires_under_a_steady_stream() {
		let t0 = Instant::now();
		let mut d = Debounce::new(QUIET, CEILING);
		let mut fired = None;
		for s in 0..=40 {
			let now = t0 + Duration::from_secs(s);
			d.note(root(), now);
			if d.take_due(now).is_some() {
				fired = Some(s);
				break;
			}
		}
		assert_eq!(fired, Some(30));
	}

	#[test]
	fn notes_after_a_take_start_a_new_round() {
		let t0 = Instant::now();
		let mut d = Debounce::new(QUIET, CEILING);
		d.note(root(), t0);
		d.note(PathBuf::from("/other"), t0);
		assert_eq!(
			d.take_due(t0 + QUIET),
			Some(vec![PathBuf::from("/other"), root()]),
			"every dirty root, sorted, once"
		);
		assert_eq!(d.deadline(), None);
		let t1 = t0 + Duration::from_secs(60);
		d.note(root(), t1);
		assert_eq!(d.deadline(), Some(t1 + QUIET));
	}

	#[test]
	fn counts_media_sidecars_and_renames_not_partials() {
		let create = EventKind::Create(CreateKind::File);
		let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
		let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
		let access = EventKind::Access(AccessKind::Any);
		assert!(counts(Path::new("/s/film.mkv"), &create));
		assert!(counts(Path::new("/s/FILM.MKV"), &write));
		assert!(!counts(Path::new("/s/film.mkv.part"), &write));
		assert!(counts(Path::new("/s/film.mkv.part"), &rename));
		assert!(counts(Path::new("/s/film.en.srt"), &create));
		assert!(counts(Path::new("/s/cover.jpg"), &create));
		assert!(!counts(Path::new("/s/notes.txt"), &create));
		assert!(!counts(Path::new("/s/film.mkv"), &access));
		assert!(counts(Path::new("/s/Season 2"), &create));
		assert!(counts(
			Path::new("/s/gone.txt"),
			&EventKind::Remove(notify::event::RemoveKind::Any)
		));
	}

	#[test]
	fn an_event_on_a_root_itself_counts_only_if_it_went_away() {
		let roots = vec![PathBuf::from("/a")];
		let create = EventKind::Create(CreateKind::Folder);
		let remove = EventKind::Remove(notify::event::RemoveKind::Folder);
		let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
		assert_eq!(dirty_root(Path::new("/a"), &create, &roots), None);
		assert_eq!(
			dirty_root(Path::new("/a"), &remove, &roots),
			Some(PathBuf::from("/a"))
		);
		assert_eq!(
			dirty_root(Path::new("/a"), &rename, &roots),
			Some(PathBuf::from("/a"))
		);
		assert_eq!(
			dirty_root(Path::new("/a/Season 2"), &create, &roots),
			Some(PathBuf::from("/a"))
		);
		assert_eq!(dirty_root(Path::new("/a/x.txt"), &create, &roots), None);
	}

	#[test]
	fn only_the_removal_of_a_root_itself_loses_its_watch() {
		let roots = vec![PathBuf::from("/no/such/root")];
		let remove = EventKind::Remove(notify::event::RemoveKind::Folder);
		let create = EventKind::Create(CreateKind::Folder);
		assert_eq!(
			root_went_away(Path::new("/no/such/root"), &remove, &roots),
			Some(PathBuf::from("/no/such/root"))
		);
		assert_eq!(
			root_went_away(Path::new("/no/such/root"), &create, &roots),
			None
		);
		assert_eq!(
			root_went_away(Path::new("/no/such/root/sub"), &remove, &roots),
			None
		);
	}

	#[test]
	fn root_of_finds_the_enclosing_root() {
		let roots = vec![PathBuf::from("/a"), PathBuf::from("/b")];
		assert_eq!(
			root_of(Path::new("/b/x/film.mkv"), &roots),
			Some(PathBuf::from("/b"))
		);
		assert_eq!(root_of(Path::new("/c/film.mkv"), &roots), None);
		assert_eq!(root_of(Path::new("/ab/film.mkv"), &roots), None);
	}
}
