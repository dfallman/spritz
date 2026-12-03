//! The media library: a slot table with a per-file scan cache.
//!
//! Each shared folder occupies a *slot* for the life of the server. Slots
//! are append-only so `/m/{slot}/…` URLs handed to clients stay valid across
//! reloads. A removed or paused folder keeps its slot with `enabled = false`
//! and no files; empty roots are hidden from browsing.
//!
//! A rescan reuses what it knows about a file whose size and modification
//! time are unchanged, so only new or changed files are opened and probed.
//! A new or changed file modified less than [`SETTLE`] ago is still being
//! written: it is held back (a changed one keeps its previous entry) until
//! a later scan finds it settled.

use dlna::event::EventHub;
use dlna::{DlnaConfig, FolderNode};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// How long a new or changed file must go unmodified before it is served.
pub const SETTLE: Duration = Duration::from_secs(10);

/// A folder the caller wants shared. `dirty` forces a rescan even if cached.
#[derive(Clone, Debug)]
pub struct FolderSpec {
	pub path: PathBuf,
	pub dirty: bool,
}

/// Per-server constants baked into every `DlnaConfig`.
#[derive(Clone)]
pub struct Identity {
	pub device_uuid: String,
	pub friendly_name: String,
	pub http_port: u16,
	pub local_ip: IpAddr,
	/// The HTTP socket accepts IPv4 / IPv6 connections (from [`crate::BoundHttp`]).
	pub http_ipv4: bool,
	pub http_ipv6: bool,
	/// Client progress. One per server, shared by every snapshot so a reload keeps it.
	pub clients: dlna::clients::ClientTracker,
}

/// Everything the HTTP layer needs for one version of the library.
pub struct Snapshot {
	pub config: Arc<DlnaConfig>,
	pub media_dirs: Vec<PathBuf>,
	pub media_files: Vec<PathBuf>,
	pub enabled: Vec<bool>,
}

/// Whether a scan probes new files itself or leaves that for later
/// ([`Library::unprobed`] and [`Library::record_probe`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
	Now,
	Later,
}

#[derive(Clone, Debug)]
struct Entry {
	path: PathBuf,
	size: u64,
	date: String,
	duration: String,
	resolution: String,
	pn: String,
	has_art: bool,
	/// Sidecar subtitle file names in the media file's folder
	/// (`spritz_core::sidecar_subtitles`).
	subs: Vec<String>,
	modified: Option<SystemTime>,
	info: spritz_core::MediaInfo,
	probed: bool,
}

impl Entry {
	fn new(path: PathBuf, size: u64, modified: Option<SystemTime>, subs: Vec<String>) -> Self {
		Entry {
			date: modified.map_or_else(|| "2000-01-01".into(), spritz_core::dc_date),
			path,
			size,
			duration: String::new(),
			resolution: String::new(),
			pn: String::new(),
			has_art: false,
			subs,
			modified,
			info: spritz_core::MediaInfo::default(),
			probed: false,
		}
	}

	fn set_probe(&mut self, info: spritz_core::MediaInfo) {
		let fields = ProbeFields::of(&self.path, &info);
		self.duration = fields.duration;
		self.resolution = fields.resolution;
		self.pn = fields.pn;
		self.info = info;
		self.probed = true;
	}
}

/// The DIDL strings a probe yields, as `dlna::ProbeCache` holds them.
pub(crate) struct ProbeFields {
	pub(crate) duration: String,
	pub(crate) resolution: String,
	pub(crate) pn: String,
}

impl ProbeFields {
	pub(crate) fn of(path: &Path, info: &spritz_core::MediaInfo) -> Self {
		let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
		ProbeFields {
			duration: info
				.duration
				.map(spritz_core::format_dlna_duration)
				.unwrap_or_default(),
			resolution: info.resolution_attr().unwrap_or_default(),
			pn: spritz_core::dlna_org_pn_for(ext, info)
				.unwrap_or("")
				.to_string(),
		}
	}
}

/// One served file, as listed for an embedder's UI.
#[derive(Clone, Debug)]
pub struct FileRecord {
	pub path: PathBuf,
	/// Slot index: the `{idx}` in `/m/{idx}/…`.
	pub root: usize,
	pub root_path: PathBuf,
	pub size: u64,
	pub modified: Option<SystemTime>,
	pub audio: bool,
	pub info: spritz_core::MediaInfo,
}

#[derive(Debug)]
struct Slot {
	/// Canonical path.
	path: PathBuf,
	enabled: bool,
	/// Scanned since it was last enabled, so its entries are a valid cache.
	scanned: bool,
	entries: Vec<Entry>,
	/// When the earliest file held back by the last scan will have settled.
	settle_at: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub struct Library {
	slots: Vec<Slot>,
	/// Where each served file's entry is: (slot, entry). Rebuilt on commit.
	index: HashMap<PathBuf, (usize, usize)>,
}

/// A reload in three steps, so the slow middle one (scanning) can run
/// without holding the library: [`Library::plan`], [`Plan::scan`],
/// [`Library::commit`].
#[derive(Debug)]
pub struct Plan {
	roots: Vec<PlannedRoot>,
}

#[derive(Debug)]
struct PlannedRoot {
	/// Canonical path.
	path: PathBuf,
	needs_scan: bool,
	/// The slot's entries before this scan: the per-file cache.
	previous: Vec<Entry>,
	/// Filled by [`Plan::scan`] for roots that need it.
	fresh: Option<Scanned>,
}

#[derive(Debug)]
struct Scanned {
	entries: Vec<Entry>,
	settle_at: Option<SystemTime>,
}

/// A scan stopped because its cancel flag was set.
#[derive(Debug)]
pub struct Cancelled;

impl Plan {
	/// Scan every root that needs it. Checks `cancel` first, even when
	/// nothing needs scanning, and then before each file. `now` is the time
	/// files are judged settled against; `None` serves every file at once.
	/// `progress` gets the running count of media files the walk has found.
	pub fn scan(
		&mut self,
		cancel: &AtomicBool,
		probe: Probe,
		now: Option<SystemTime>,
		progress: &mut dyn FnMut(usize),
	) -> Result<(), Cancelled> {
		if cancel.load(Ordering::Relaxed) {
			return Err(Cancelled);
		}
		let mut found_before = 0;
		for root in self.roots.iter_mut().filter(|r| r.needs_scan) {
			let previous = std::mem::take(&mut root.previous);
			let scanned = scan(&root.path, previous, cancel, probe, now, &mut |n| {
				progress(found_before + n)
			})?;
			found_before += scanned.entries.len();
			root.fresh = Some(scanned);
		}
		Ok(())
	}
}

impl Library {
	pub fn new() -> Self {
		Self::default()
	}

	/// Reconcile the slot table with `wanted`: [`plan`](Self::plan), scan,
	/// and [`commit`](Self::commit) in one go, probing at once, serving every
	/// file at once, with no way to cancel.
	pub fn apply(&mut self, wanted: &[FolderSpec]) {
		let mut plan = self.plan(wanted);
		let never = AtomicBool::new(false);
		if plan.scan(&never, Probe::Now, None, &mut |_| {}).is_ok() {
			self.commit(plan);
		}
	}

	/// Work out what reconciling with `wanted` takes, without scanning.
	/// Unreadable paths are skipped with a warning. A wanted path nested
	/// inside another wanted path is left out (it would be indexed twice).
	/// Scan the plan without holding the library, then commit it.
	pub fn plan(&self, wanted: &[FolderSpec]) -> Plan {
		let mut canon: Vec<(PathBuf, bool)> = Vec::new();
		for spec in wanted {
			match spec.path.canonicalize() {
				Ok(p) if p.is_dir() => {
					if !canon.iter().any(|(c, _)| *c == p) {
						canon.push((p, spec.dirty));
					}
				}
				Ok(p) => tracing::warn!("{} is not a directory; skipping", p.display()),
				Err(e) => tracing::warn!("cannot share {}: {e}", spec.path.display()),
			}
		}

		let nested: Vec<bool> = canon
			.iter()
			.map(|(p, _)| {
				canon
					.iter()
					.any(|(other, _)| other != p && p.starts_with(other))
			})
			.collect();

		let mut roots = Vec::new();
		for ((path, dirty), nested) in canon.into_iter().zip(nested) {
			if nested {
				tracing::warn!("{} is inside another shared folder; paused", path.display());
				continue;
			}
			let slot = self.slots.iter().find(|s| s.path == path);
			let cached = slot.is_some_and(|s| s.enabled && s.scanned);
			let needs_scan = !cached || dirty;
			let previous = match slot {
				Some(s) if needs_scan => s.entries.clone(),
				_ => Vec::new(),
			};
			roots.push(PlannedRoot {
				path,
				needs_scan,
				previous,
				fresh: None,
			});
		}
		Plan { roots }
	}

	/// Apply a scanned plan. Roots it scanned take their fresh entries;
	/// the rest keep their cache. Slots not in the plan are disabled.
	pub fn commit(&mut self, plan: Plan) {
		for slot in &mut self.slots {
			slot.enabled = false;
		}

		for root in plan.roots {
			let idx = match self.slots.iter().position(|s| s.path == root.path) {
				Some(idx) => idx,
				None => {
					self.slots.push(Slot {
						path: root.path,
						enabled: false,
						scanned: false,
						entries: Vec::new(),
						settle_at: None,
					});
					self.slots.len() - 1
				}
			};
			let slot = &mut self.slots[idx];
			slot.enabled = true;
			if let Some(mut scanned) = root.fresh {
				keep_probes_recorded_meanwhile(&slot.entries, &mut scanned.entries);
				slot.entries = scanned.entries;
				slot.settle_at = scanned.settle_at;
				slot.scanned = true;
			}
		}

		for slot in &mut self.slots {
			if !slot.enabled {
				slot.entries.clear();
				slot.scanned = false;
				slot.settle_at = None;
			}
		}
		self.reindex();
	}

	pub fn media_dirs(&self) -> Vec<PathBuf> {
		self.slots.iter().map(|s| s.path.clone()).collect()
	}

	pub fn enabled_flags(&self) -> Vec<bool> {
		self.slots.iter().map(|s| s.enabled).collect()
	}

	pub fn enabled_count(&self) -> usize {
		self.slots.iter().filter(|s| s.enabled).count()
	}

	pub fn media_count(&self) -> usize {
		self.slots.iter().map(|s| s.entries.len()).sum()
	}

	/// When the earliest file held back as still being written will have
	/// settled, so a scan then serves it.
	pub fn settle_at(&self) -> Option<SystemTime> {
		self.slots
			.iter()
			.filter(|s| s.enabled)
			.filter_map(|s| s.settle_at)
			.min()
	}

	/// Roots with files held back as still being written.
	pub fn unsettled_roots(&self) -> Vec<PathBuf> {
		self.slots
			.iter()
			.filter(|s| s.enabled && s.settle_at.is_some())
			.map(|s| s.path.clone())
			.collect()
	}

	fn reindex(&mut self) {
		self.index = self
			.slots
			.iter()
			.enumerate()
			.filter(|(_, s)| s.enabled)
			.flat_map(|(si, s)| {
				s.entries
					.iter()
					.enumerate()
					.map(move |(ei, e)| (e.path.clone(), (si, ei)))
			})
			.collect();
	}

	/// Path, size, and modification time of every served file that is not
	/// probed yet (scanned with [`Probe::Later`]).
	pub fn unprobed(&self) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
		self.enabled_entries()
			.filter(|e| !e.probed)
			.map(|e| (e.path.clone(), e.size, e.modified))
			.collect()
	}

	/// Store a probe result for `path`, if the served file still has this
	/// size and modification time. Returns whether it was stored.
	pub fn record_probe(
		&mut self,
		path: &Path,
		size: u64,
		modified: Option<SystemTime>,
		info: spritz_core::MediaInfo,
	) -> bool {
		let entry = self
			.index
			.get(path)
			.and_then(|&(si, ei)| self.slots.get_mut(si)?.entries.get_mut(ei));
		match entry {
			Some(e) if e.size == size && e.modified == modified => {
				e.set_probe(info);
				true
			}
			_ => false,
		}
	}

	/// Every file currently served.
	pub fn served_paths(&self) -> HashSet<PathBuf> {
		self.enabled_entries().map(|e| e.path.clone()).collect()
	}

	fn enabled_entries(&self) -> impl Iterator<Item = &Entry> {
		self.slots
			.iter()
			.filter(|s| s.enabled)
			.flat_map(|s| s.entries.iter())
	}

	/// Changes whenever the set of served files, their sidecar subtitles, or
	/// the slot serving them changes, so a reload can tell whether clients
	/// need to hear about it.
	pub fn served_fingerprint(&self) -> u64 {
		use std::hash::{Hash, Hasher};
		let mut h = std::collections::hash_map::DefaultHasher::new();
		for (idx, slot) in self.slots.iter().enumerate().filter(|(_, s)| s.enabled) {
			idx.hash(&mut h);
			for e in &slot.entries {
				e.path.hash(&mut h);
				e.subs.hash(&mut h);
			}
		}
		h.finish()
	}

	/// Every file currently served, grouped by slot in scan order.
	pub fn files(&self) -> Vec<FileRecord> {
		self.slots
			.iter()
			.enumerate()
			.filter(|(_, s)| s.enabled)
			.flat_map(|(root, s)| {
				s.entries.iter().map(move |e| FileRecord {
					path: e.path.clone(),
					root,
					root_path: s.path.clone(),
					size: e.size,
					modified: e.modified,
					audio: spritz_core::is_audio(&e.path),
					info: e.info.clone(),
				})
			})
			.collect()
	}

	pub fn build_config(&self, identity: &Identity, hub: EventHub) -> DlnaConfig {
		let media_dirs = self.media_dirs();

		let mut entries: Vec<Entry> = self.enabled_entries().cloned().collect();
		entries.sort_by(|a, b| {
			let an = lower_name(&a.path);
			let bn = lower_name(&b.path);
			an.cmp(&bn).then_with(|| a.path.cmp(&b.path))
		});

		let media_files: Vec<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
		let mut folder_nodes: Vec<FolderNode> = crate::build_folder_tree(&media_dirs, &media_files);
		crate::sort_folder_tree(&mut folder_nodes, &media_files);

		let mut video_idx = Vec::new();
		let mut audio_idx = Vec::new();
		for (i, e) in entries.iter().enumerate() {
			if spritz_core::is_audio(&e.path) {
				audio_idx.push(i);
			} else {
				video_idx.push(i);
			}
		}

		DlnaConfig {
			device_uuid: identity.device_uuid.clone(),
			friendly_name: identity.friendly_name.clone(),
			http_port: identity.http_port,
			local_ip: identity.local_ip,
			media_dirs,
			media_files,
			media_sizes: entries.iter().map(|e| e.size).collect(),
			media_dates: entries.iter().map(|e| e.date.clone()).collect(),
			http_ipv4: identity.http_ipv4,
			http_ipv6: identity.http_ipv6,
			// Empty for files not probed yet; a background probe fills them in.
			probes: dlna::ProbeCache::shared(
				entries.iter().map(|e| e.duration.clone()).collect(),
				entries.iter().map(|e| e.resolution.clone()).collect(),
				entries.iter().map(|e| e.pn.clone()).collect(),
			),
			media_has_art: entries.iter().map(|e| e.has_art).collect(),
			media_subs: entries.iter().map(|e| e.subs.clone()).collect(),
			video_idx,
			audio_idx,
			folder_nodes,
			event_hub: hub,
			clients: identity.clients.clone(),
		}
	}

	pub fn snapshot(&self, identity: &Identity, hub: EventHub) -> Snapshot {
		let config = self.build_config(identity, hub);
		Snapshot {
			media_dirs: config.media_dirs.clone(),
			media_files: config.media_files.clone(),
			enabled: self.enabled_flags(),
			config: Arc::new(config),
		}
	}
}

/// A background probe may have recorded results in `current` while the
/// scan that produced `fresh` ran from an older copy; keep them for files
/// that have not changed since.
fn keep_probes_recorded_meanwhile(current: &[Entry], fresh: &mut [Entry]) {
	if fresh.iter().all(|e| e.probed) {
		return;
	}
	let probed: HashMap<&Path, &Entry> = current
		.iter()
		.filter(|e| e.probed)
		.map(|e| (e.path.as_path(), e))
		.collect();
	for e in fresh.iter_mut().filter(|e| !e.probed) {
		if let Some(old) = probed.get(e.path.as_path())
			&& old.size == e.size
			&& old.modified == e.modified
		{
			e.duration.clone_from(&old.duration);
			e.resolution.clone_from(&old.resolution);
			e.pn.clone_from(&old.pn);
			e.info = old.info.clone();
			e.probed = true;
		}
	}
}

fn lower_name(p: &Path) -> String {
	p.file_name()
		.map(|n| n.to_string_lossy().to_lowercase())
		.unwrap_or_default()
}

/// Whether a file modified at `modified` is still being written at `now`.
/// A time in the future counts as settled, or such a file would never show.
fn unsettled(modified: Option<SystemTime>, now: Option<SystemTime>) -> bool {
	match (modified, now) {
		(Some(m), Some(now)) => now.duration_since(m).is_ok_and(|age| age < SETTLE),
		_ => false,
	}
}

/// Walk `root` and build its entries, reusing `previous` for files whose
/// size and modification time are unchanged. The walk itself cannot be
/// interrupted; the per-file work checks `cancel`.
fn scan(
	root: &Path,
	previous: Vec<Entry>,
	cancel: &AtomicBool,
	probe: Probe,
	now: Option<SystemTime>,
	progress: &mut dyn FnMut(usize),
) -> Result<Scanned, Cancelled> {
	let files = match spritz_core::find_media_with_progress(root, progress) {
		Ok(f) => f,
		Err(e) => {
			tracing::warn!("could not scan {}: {e}", root.display());
			return Ok(Scanned {
				entries: Vec::new(),
				settle_at: None,
			});
		}
	};
	let subs = spritz_core::sidecar_subtitles(&files);
	// One listing per folder, so a cover added beside an unchanged file shows.
	let art = spritz_core::album_art_flags(&files);
	let mut previous: HashMap<PathBuf, Entry> =
		previous.into_iter().map(|e| (e.path.clone(), e)).collect();

	let mut entries = Vec::with_capacity(files.len());
	// Indices into `entries` of new or changed files, to describe and probe.
	let mut fresh = Vec::new();
	let mut settle_at: Option<SystemTime> = None;
	for ((path, subs), has_art) in files.into_iter().zip(subs).zip(art) {
		let has_art = has_art || spritz_core::has_embedded_art(&path);
		if cancel.load(Ordering::Relaxed) {
			return Err(Cancelled);
		}
		let (size, modified) = match std::fs::metadata(&path) {
			Ok(m) => (m.len(), m.modified().ok()),
			Err(_) => (0, None),
		};
		let old = previous.remove(&path);
		if let Some(mut e) = old.clone()
			&& e.size == size
			&& e.modified == modified
		{
			e.subs = subs;
			e.has_art = has_art;
			entries.push(e);
			continue;
		}
		// The clock moves on during a long walk: a file written after `now`
		// was read must not pass for one from the future.
		if unsettled(modified, now.map(|n| n.max(SystemTime::now()))) {
			if let Some(ready) = modified.map(|m| m + SETTLE) {
				settle_at = Some(settle_at.map_or(ready, |s| s.min(ready)));
			}
			if let Some(mut e) = old {
				e.subs = subs;
				e.has_art = has_art;
				entries.push(e);
			}
			continue;
		}
		fresh.push(entries.len());
		let mut e = Entry::new(path, size, modified, subs);
		e.has_art = has_art;
		entries.push(e);
	}

	if probe == Probe::Later || fresh.is_empty() {
		return Ok(Scanned { entries, settle_at });
	}
	let stopped = AtomicBool::new(false);
	for_each_parallel(&mut entries, |i, e| {
		if stopped.load(Ordering::Relaxed) {
			return;
		}
		if cancel.load(Ordering::Relaxed) {
			stopped.store(true, Ordering::Relaxed);
			return;
		}
		if fresh.binary_search(&i).is_ok() {
			let info = spritz_core::probe_media(&e.path);
			e.set_probe(info);
		}
	});
	if stopped.load(Ordering::Relaxed) {
		return Err(Cancelled);
	}
	Ok(Scanned { entries, settle_at })
}

/// Run `f` on every item, with its index, spread over the available cores.
pub(crate) fn for_each_parallel<T: Send>(items: &mut [T], f: impl Fn(usize, &mut T) + Sync) {
	if items.is_empty() {
		return;
	}
	let workers = std::thread::available_parallelism()
		.map(|n| n.get())
		.unwrap_or(1)
		.min(items.len());
	let chunk = items.len().div_ceil(workers);
	let f = &f;
	std::thread::scope(|scope| {
		for (n, part) in items.chunks_mut(chunk).enumerate() {
			scope.spawn(move || {
				for (i, item) in part.iter_mut().enumerate() {
					f(n * chunk + i, item);
				}
			});
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::fs;
	use std::time::Duration;

	fn spec(p: &std::path::Path) -> FolderSpec {
		FolderSpec {
			path: p.to_path_buf(),
			dirty: false,
		}
	}

	fn dirty(p: &std::path::Path) -> FolderSpec {
		FolderSpec {
			path: p.to_path_buf(),
			dirty: true,
		}
	}

	fn set_mtime(path: &Path, t: SystemTime) {
		fs::File::options()
			.write(true)
			.open(path)
			.unwrap()
			.set_modified(t)
			.unwrap();
	}

	fn minute_ago() -> SystemTime {
		SystemTime::now() - Duration::from_secs(60)
	}

	fn mtime(path: &Path) -> SystemTime {
		fs::metadata(path).unwrap().modified().unwrap()
	}

	fn scan_at(lib: &mut Library, wanted: &[FolderSpec], now: SystemTime) {
		let mut plan = lib.plan(wanted);
		plan.scan(&AtomicBool::new(false), Probe::Now, Some(now), &mut |_| {})
			.unwrap();
		lib.commit(plan);
	}

	fn marker() -> spritz_core::MediaInfo {
		spritz_core::MediaInfo {
			duration: Some(Duration::from_secs(42)),
			..Default::default()
		}
	}

	#[test]
	fn unchanged_file_is_not_reprobed() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("one.mp4"), b"x").unwrap();
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);
		let f = lib.files().remove(0);
		assert!(lib.record_probe(&f.path, f.size, f.modified, marker()));

		lib.apply(&[dirty(tmp.path())]);
		assert_eq!(lib.files()[0].info.duration, Some(Duration::from_secs(42)));
	}

	#[test]
	fn changed_size_is_reprobed() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("one.mp4");
		fs::write(&path, b"x").unwrap();
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);
		let f = lib.files().remove(0);
		assert!(lib.record_probe(&f.path, f.size, f.modified, marker()));

		fs::write(&path, b"xy").unwrap();
		set_mtime(&path, minute_ago());
		lib.apply(&[dirty(tmp.path())]);
		assert_eq!(lib.files()[0].size, 2);
		assert_eq!(lib.files()[0].info.duration, None, "probed again");
	}

	#[test]
	fn new_sidecar_is_picked_up_without_the_media_changing() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("Movie.mp4"), b"x").unwrap();
		fs::write(tmp.path().join("Movie.en.srt"), b"1").unwrap();
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);
		let f = lib.files().remove(0);
		assert!(lib.record_probe(&f.path, f.size, f.modified, marker()));

		fs::write(tmp.path().join("Movie.sv.srt"), b"1").unwrap();
		lib.apply(&[dirty(tmp.path())]);
		let config = lib.build_config(&identity(), EventHub::default());
		assert_eq!(
			config.media_subs,
			vec![vec!["Movie.en.srt".to_string(), "Movie.sv.srt".to_string()]]
		);
		assert_eq!(
			lib.files()[0].info.duration,
			Some(Duration::from_secs(42)),
			"the media file itself came from the cache"
		);
	}

	#[test]
	fn empty_root_is_not_rescanned_when_clean() {
		let tmp = tempfile::tempdir().unwrap();
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);
		fs::write(tmp.path().join("late.mp4"), b"x").unwrap();
		lib.apply(&[spec(tmp.path())]);
		assert_eq!(lib.media_count(), 0, "a clean root is not walked again");
	}

	#[test]
	fn fresh_file_is_held_back_until_settled() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("film.mkv");
		fs::write(&path, b"x").unwrap();
		let m = mtime(&path);
		let mut lib = Library::new();

		scan_at(&mut lib, &[spec(tmp.path())], m + Duration::from_secs(2));
		assert_eq!(lib.media_count(), 0);
		assert_eq!(lib.settle_at(), Some(m + SETTLE));

		scan_at(&mut lib, &[dirty(tmp.path())], m + Duration::from_secs(11));
		assert_eq!(lib.media_count(), 1);
		assert_eq!(lib.settle_at(), None);
	}

	#[test]
	fn rewritten_file_keeps_its_old_entry_until_settled() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("film.mkv");
		fs::write(&path, b"x").unwrap();
		set_mtime(&path, minute_ago());
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);

		fs::write(&path, b"xyz").unwrap();
		let m = mtime(&path);
		scan_at(&mut lib, &[dirty(tmp.path())], m + Duration::from_secs(1));
		assert_eq!(lib.files()[0].size, 1, "still the old entry");
		assert_eq!(lib.settle_at(), Some(m + SETTLE));

		scan_at(&mut lib, &[dirty(tmp.path())], m + Duration::from_secs(11));
		assert_eq!(lib.files()[0].size, 3);
	}

	#[test]
	fn a_file_written_after_the_scan_began_is_held_back() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("film.mkv");
		fs::write(&path, b"x").unwrap();
		let m = mtime(&path);
		let mut lib = Library::new();
		// The scan's clock was read before the walk reached this file.
		scan_at(&mut lib, &[spec(tmp.path())], m - Duration::from_secs(5));
		assert_eq!(lib.media_count(), 0, "still being written");
	}

	#[test]
	fn a_cover_added_beside_an_unchanged_file_shows() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("Film.mkv"), b"x").unwrap();
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);
		assert_eq!(
			lib.build_config(&identity(), EventHub::default())
				.media_has_art,
			vec![false]
		);
		fs::write(tmp.path().join("cover.jpg"), b"x").unwrap();
		lib.apply(&[dirty(tmp.path())]);
		assert_eq!(
			lib.build_config(&identity(), EventHub::default())
				.media_has_art,
			vec![true]
		);
	}

	#[test]
	fn recording_probes_for_a_large_library_is_fast() {
		let root = PathBuf::from("/library");
		let entries: Vec<Entry> = (0..20_000)
			.map(|i| {
				Entry::new(
					root.join(format!("shows/season {}/episode {i:05}.mkv", i / 100)),
					1,
					None,
					Vec::new(),
				)
			})
			.collect();
		let mut lib = Library {
			slots: vec![Slot {
				path: root,
				enabled: true,
				scanned: true,
				entries,
				settle_at: None,
			}],
			..Library::default()
		};
		lib.reindex();
		let pending = lib.unprobed();
		let start = std::time::Instant::now();
		for (path, size, modified) in pending {
			assert!(lib.record_probe(&path, size, modified, marker()));
		}
		assert!(
			start.elapsed() < Duration::from_secs(1),
			"took {:?}",
			start.elapsed()
		);
	}

	#[test]
	fn future_mtime_counts_as_settled() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("film.mkv");
		fs::write(&path, b"x").unwrap();
		set_mtime(&path, SystemTime::now() + Duration::from_secs(3600));
		let mut lib = Library::new();
		scan_at(&mut lib, &[spec(tmp.path())], SystemTime::now());
		assert_eq!(lib.media_count(), 1);
		assert_eq!(lib.settle_at(), None);
	}

	#[test]
	fn probe_later_leaves_entries_unprobed_and_record_probe_fills_them() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("one.mp4"), b"x").unwrap();
		let mut lib = Library::new();
		let mut plan = lib.plan(&[spec(tmp.path())]);
		plan.scan(&AtomicBool::new(false), Probe::Later, None, &mut |_| {})
			.unwrap();
		lib.commit(plan);

		let pending = lib.unprobed();
		assert_eq!(pending.len(), 1);
		let (path, size, modified) = pending[0].clone();
		assert!(
			!lib.record_probe(&path, size + 1, modified, marker()),
			"stale size"
		);
		assert!(lib.record_probe(&path, size, modified, marker()));
		assert!(lib.unprobed().is_empty());
		assert_eq!(lib.files()[0].info.duration, Some(Duration::from_secs(42)));
	}

	#[test]
	fn a_probe_recorded_during_a_rescan_survives_the_commit() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("one.mp4"), b"x").unwrap();
		let mut lib = Library::new();
		let mut plan = lib.plan(&[spec(tmp.path())]);
		plan.scan(&AtomicBool::new(false), Probe::Later, None, &mut |_| {})
			.unwrap();
		lib.commit(plan);

		let mut plan = lib.plan(&[dirty(tmp.path())]);
		plan.scan(&AtomicBool::new(false), Probe::Now, None, &mut |_| {})
			.unwrap();
		let (path, size, modified) = lib.unprobed().remove(0);
		assert!(lib.record_probe(&path, size, modified, marker()));
		lib.commit(plan);
		assert_eq!(lib.files()[0].info.duration, Some(Duration::from_secs(42)));
		assert!(lib.unprobed().is_empty());
	}

	#[test]
	fn scan_reports_walk_progress() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("a.mp4"), b"x").unwrap();
		fs::write(tmp.path().join("b.mp4"), b"x").unwrap();
		let lib = Library::new();
		let mut plan = lib.plan(&[spec(tmp.path())]);
		let mut seen = Vec::new();
		plan.scan(&AtomicBool::new(false), Probe::Now, None, &mut |n| {
			seen.push(n)
		})
		.unwrap();
		assert_eq!(seen, vec![1, 2]);
	}

	fn identity() -> Identity {
		Identity {
			device_uuid: "uuid".into(),
			friendly_name: "Test".into(),
			http_port: 8080,
			local_ip: "127.0.0.1".parse().unwrap(),
			http_ipv4: true,
			http_ipv6: false,
			clients: Default::default(),
		}
	}

	#[test]
	fn slots_are_append_only_and_indices_stable() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a");
		let b = tmp.path().join("b");
		fs::create_dir(&a).unwrap();
		fs::create_dir(&b).unwrap();
		fs::write(a.join("one.mp4"), b"x").unwrap();
		fs::write(b.join("two.mp4"), b"x").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&a), spec(&b)]);
		assert_eq!(lib.media_dirs().len(), 2);
		assert_eq!(lib.enabled_flags(), vec![true, true]);

		// Removing `a` keeps its slot at index 0, disabled.
		lib.apply(&[spec(&b)]);
		assert_eq!(lib.media_dirs().len(), 2);
		assert_eq!(lib.enabled_flags(), vec![false, true]);
		assert_eq!(lib.media_count(), 1);

		// Re-adding `a` reuses slot 0 rather than appending.
		lib.apply(&[spec(&b), spec(&a)]);
		assert_eq!(lib.media_dirs().len(), 2);
		assert_eq!(lib.enabled_flags(), vec![true, true]);
		assert_eq!(lib.media_count(), 2);
	}

	#[test]
	fn plan_scans_outside_the_library_and_commit_applies_it() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a");
		let b = tmp.path().join("b");
		fs::create_dir(&a).unwrap();
		fs::create_dir(&b).unwrap();
		fs::write(a.join("one.mp4"), b"x").unwrap();
		fs::write(b.join("two.mp4"), b"x").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&a)]);
		fs::write(a.join("late.mp4"), b"x").unwrap();

		let mut plan = lib.plan(&[spec(&a), spec(&b)]);
		plan.scan(&AtomicBool::new(false), Probe::Now, None, &mut |_| {})
			.unwrap();
		assert_eq!(lib.media_count(), 1, "scanning must not touch the library");

		lib.commit(plan);
		assert_eq!(lib.enabled_flags(), vec![true, true]);
		assert_eq!(
			lib.media_count(),
			2,
			"clean `a` reuses its cache; new `b` is scanned"
		);
	}

	#[test]
	fn cancelled_scan_leaves_the_library_as_it_was() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a");
		let b = tmp.path().join("b");
		fs::create_dir(&a).unwrap();
		fs::create_dir(&b).unwrap();
		fs::write(a.join("one.mp4"), b"x").unwrap();
		fs::write(b.join("two.mp4"), b"x").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&a)]);

		let mut plan = lib.plan(&[spec(&a), spec(&b)]);
		assert!(
			plan.scan(&AtomicBool::new(true), Probe::Now, None, &mut |_| {})
				.is_err()
		);
		assert_eq!(lib.enabled_flags(), vec![true]);
		assert_eq!(lib.media_count(), 1);
	}

	#[test]
	fn nested_enabled_root_is_disabled_with_parent_kept() {
		let tmp = tempfile::tempdir().unwrap();
		let parent = tmp.path().join("p");
		let child = parent.join("c");
		fs::create_dir_all(&child).unwrap();
		fs::write(child.join("x.mp4"), b"x").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&child), spec(&parent)]);
		assert_eq!(lib.enabled_flags(), vec![true]);
		assert_eq!(lib.media_dirs()[0], parent.canonicalize().unwrap());
		assert_eq!(lib.media_count(), 1);
	}

	#[test]
	fn unreadable_path_is_skipped_not_fatal() {
		let tmp = tempfile::tempdir().unwrap();
		let ok = tmp.path().join("ok");
		fs::create_dir(&ok).unwrap();
		let missing = tmp.path().join("missing");

		let mut lib = Library::new();
		lib.apply(&[spec(&missing), spec(&ok)]);
		assert_eq!(lib.enabled_count(), 1);
	}

	#[test]
	fn dirty_forces_rescan_and_clean_reuses_cache() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a");
		fs::create_dir(&a).unwrap();
		fs::write(a.join("one.mp4"), b"x").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&a)]);
		assert_eq!(lib.media_count(), 1);

		fs::write(a.join("two.mp4"), b"x").unwrap();
		lib.apply(&[spec(&a)]);
		assert_eq!(lib.media_count(), 1, "clean apply must not rescan");

		lib.apply(&[FolderSpec {
			path: a.clone(),
			dirty: true,
		}]);
		assert_eq!(lib.media_count(), 2, "dirty apply must rescan");
	}

	#[test]
	fn snapshot_has_stable_dirs_and_hidden_empty_roots() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a");
		let b = tmp.path().join("b");
		fs::create_dir(&a).unwrap();
		fs::create_dir(&b).unwrap();
		fs::write(a.join("one.mp4"), b"x").unwrap();
		fs::write(b.join("song.mp3"), b"x").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&a), spec(&b)]);
		lib.apply(&[spec(&b)]);

		let snap = lib.snapshot(&identity(), EventHub::default());
		assert_eq!(snap.media_dirs.len(), 2);
		assert_eq!(snap.enabled, vec![false, true]);
		assert_eq!(snap.config.media_files.len(), 1);
		assert_eq!(snap.config.folder_nodes.len(), 2, "one root node per slot");
		assert!(snap.config.folder_nodes[0].media_indices.is_empty());
		assert_eq!(snap.config.audio_idx, vec![0]);
		assert!(snap.config.video_idx.is_empty());
		assert_eq!(snap.config.media_sizes, vec![1]);
	}

	#[test]
	fn files_lists_enabled_slots_with_stable_roots() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a");
		let b = tmp.path().join("b");
		fs::create_dir(&a).unwrap();
		fs::create_dir_all(b.join("sub")).unwrap();
		fs::write(a.join("one.mp4"), b"x").unwrap();
		fs::write(b.join("sub/song.mp3"), b"xyz").unwrap();

		let mut lib = Library::new();
		lib.apply(&[spec(&a), spec(&b)]);
		assert_eq!(lib.files().len(), 2);

		lib.apply(&[spec(&b)]);
		let files = lib.files();
		assert_eq!(files.len(), 1);
		let f = &files[0];
		assert_eq!(f.root, 1, "slot index survives removal of slot 0");
		assert_eq!(f.root_path, b.canonicalize().unwrap());
		assert!(f.path.ends_with("sub/song.mp3"));
		assert_eq!(f.size, 3);
		assert!(f.audio);
		assert!(f.modified.is_some());
	}

	#[test]
	fn tagged_sidecars_are_served_and_change_the_fingerprint() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("Movie.mp4"), b"x").unwrap();
		fs::write(tmp.path().join("Movie.en.srt"), b"1").unwrap();
		let mut lib = Library::new();
		lib.apply(&[spec(tmp.path())]);
		let before = lib.served_fingerprint();
		let config = lib.build_config(&identity(), EventHub::default());
		assert_eq!(config.media_subs, vec![vec!["Movie.en.srt".to_string()]]);

		fs::write(tmp.path().join("Movie.sv.srt"), b"1").unwrap();
		lib.apply(&[FolderSpec {
			path: tmp.path().to_path_buf(),
			dirty: true,
		}]);
		assert_ne!(
			lib.served_fingerprint(),
			before,
			"a new sidecar must reach subscribers"
		);
	}
}
