//! The library as it is served: one router per version of the library,
//! swapped atomically on reload.
//!
//! Requests are dispatched through [`SwapService`], which clones the
//! *current* inner router per request. An in-flight request keeps its clone
//! (and its `Arc<DlnaConfig>`) until it finishes, so a reload never touches
//! a stream that is already being served.

use crate::library::{
	Cancelled, FileRecord, FolderSpec, Identity, Library, Probe, ProbeFields, Snapshot,
	for_each_parallel,
};
use crate::{AppState, access_log, generate_m3u, serve_art, serve_media};
use arc_swap::ArcSwap;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Router, middleware};
use dlna::DlnaConfig;
use dlna::event::EventHub;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};
use tower::{Service, ServiceExt};
use tower_http::set_header::SetResponseHeaderLayer;

/// What a reload changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadOutcome {
	/// The served files or their sidecar subtitles changed, so clients were told.
	pub changed: bool,
	pub added: usize,
	pub removed: usize,
	pub media_count: usize,
	pub folder_count: usize,
}

type Hook = Arc<dyn Fn(&ReloadOutcome) + Send + Sync>;

pub struct LiveLibrary {
	/// Held to plan, to commit and swap, and to record a probe; never while
	/// scanning, so reads such as `files` answer during a rescan.
	library: Mutex<Library>,
	/// The folders of the last reload, so a reload of some roots can reuse them.
	folders: Mutex<Vec<FolderSpec>>,
	/// One reload at a time, so a plan is committed against the library it
	/// was made from.
	reloading: Mutex<()>,
	/// Set by `cancel`; every scan after that stops early.
	cancel: AtomicBool,
	router: Arc<ArcSwap<Router>>,
	/// The config the current router serves. Swapped with the router, under
	/// the library lock.
	config: ArcSwap<DlnaConfig>,
	identity: Identity,
	hub: EventHub,
	runtime: tokio::runtime::Handle,
	on_reload: Mutex<Option<Hook>>,
	/// When the pending settle follow-up fires, if one is pending.
	next_settle: Mutex<Option<SystemTime>>,
	me: Weak<LiveLibrary>,
}

impl LiveLibrary {
	/// Serve `library`, which was built from `folders`. Background work
	/// (NOTIFYs, settle follow-ups) runs on `runtime`.
	pub fn new(
		library: Library,
		folders: Vec<FolderSpec>,
		identity: Identity,
		runtime: tokio::runtime::Handle,
	) -> Arc<Self> {
		let hub = EventHub::default();
		let snapshot = library.snapshot(&identity, hub.clone());
		let config = ArcSwap::new(Arc::clone(&snapshot.config));
		let router = Arc::new(ArcSwap::from_pointee(build_inner_router(snapshot)));
		let settle = pending_settle(&library);
		let live = Arc::new_cyclic(|me| LiveLibrary {
			library: Mutex::new(library),
			folders: Mutex::new(clean(&folders)),
			reloading: Mutex::new(()),
			cancel: AtomicBool::new(false),
			router,
			config,
			identity,
			hub,
			runtime,
			on_reload: Mutex::new(None),
			next_settle: Mutex::new(None),
			me: me.clone(),
		});
		if let Some((at, roots)) = settle {
			live.schedule_settle(at, roots);
		}
		live
	}

	/// The service that answers with the current library, for
	/// `Router::fallback_service`.
	pub fn service(&self) -> SwapService {
		SwapService(Arc::clone(&self.router))
	}

	/// The config the current library is served with.
	pub fn config(&self) -> Arc<DlnaConfig> {
		self.config.load_full()
	}

	pub fn hub(&self) -> &EventHub {
		&self.hub
	}

	pub fn identity(&self) -> &Identity {
		&self.identity
	}

	/// Call `f` after every reload that completes, including the ones this
	/// library starts itself when held-back files settle.
	pub fn set_on_reload(&self, f: impl Fn(&ReloadOutcome) + Send + Sync + 'static) {
		*lock(&self.on_reload) = Some(Arc::new(f));
	}

	/// Rescan `folders` and swap in the new library. Blocks while scanning;
	/// in-flight requests are unaffected. When the served files change,
	/// `SystemUpdateID` goes up and subscribers get a NOTIFY, after the swap.
	/// After [`cancel`](Self::cancel) it returns `Cancelled` and the previous
	/// library stays live.
	///
	/// The hook set with [`set_on_reload`](Self::set_on_reload) runs after
	/// the reload has finished, so it may start another one.
	pub fn reload(&self, folders: &[FolderSpec]) -> Result<ReloadOutcome, Cancelled> {
		let one_at_a_time = lock(&self.reloading);
		let outcome = self.reload_locked(folders)?;
		drop(one_at_a_time);
		self.after_reload(&outcome);
		Ok(outcome)
	}

	/// Reload the folders of the last reload, rescanning `roots`. Reads them
	/// once no other reload runs, so it never brings back a folder a newer
	/// reload removed.
	pub fn reload_roots(&self, roots: &[PathBuf]) -> Result<ReloadOutcome, Cancelled> {
		let one_at_a_time = lock(&self.reloading);
		let folders: Vec<FolderSpec> = lock(&self.folders)
			.iter()
			.map(|f| FolderSpec {
				path: f.path.clone(),
				dirty: roots.contains(&f.path)
					|| f.path.canonicalize().is_ok_and(|c| roots.contains(&c)),
			})
			.collect();
		let outcome = self.reload_locked(&folders)?;
		drop(one_at_a_time);
		self.after_reload(&outcome);
		Ok(outcome)
	}

	fn after_reload(&self, outcome: &ReloadOutcome) {
		let hook = lock(&self.on_reload).clone();
		if let Some(hook) = hook {
			hook(outcome);
		}
	}

	/// A reload, with `reloading` held by the caller.
	fn reload_locked(&self, folders: &[FolderSpec]) -> Result<ReloadOutcome, Cancelled> {
		*lock(&self.folders) = clean(folders);
		let mut plan = lock(&self.library).plan(folders);
		plan.scan(
			&self.cancel,
			Probe::Now,
			Some(SystemTime::now()),
			&mut |_| {},
		)?;

		let (outcome, settle) = {
			let mut library = lock(&self.library);
			let fingerprint = library.served_fingerprint();
			let before = library.served_paths();
			library.commit(plan);
			let after = library.served_paths();
			let outcome = ReloadOutcome {
				changed: library.served_fingerprint() != fingerprint,
				added: after.difference(&before).count(),
				removed: before.difference(&after).count(),
				media_count: library.media_count(),
				folder_count: library.enabled_count(),
			};
			self.swap(library.snapshot(&self.identity, self.hub.clone()));
			(outcome, pending_settle(&library))
		};

		// Only on a real change: some TVs jump back to the root on every update.
		if outcome.changed {
			self.runtime.spawn(self.hub.content_changed());
		}
		if let Some((at, roots)) = settle {
			self.schedule_settle(at, roots);
		}
		Ok(outcome)
	}

	/// Stop any scan in progress and make later reloads return `Cancelled`.
	pub fn cancel(&self) {
		self.cancel.store(true, Ordering::SeqCst);
	}

	/// The files in the live library.
	pub fn files(&self) -> Vec<FileRecord> {
		lock(&self.library).files()
	}

	/// Media files and folders served.
	pub fn counts(&self) -> (usize, usize) {
		let library = lock(&self.library);
		(library.media_count(), library.enabled_count())
	}

	/// Probe, on worker threads, every served file a scan left unprobed
	/// ([`Probe::Later`]), filling in the live library as results come.
	pub fn spawn_background_probe(&self) {
		let pending = lock(&self.library).unprobed();
		if pending.is_empty() {
			return;
		}
		let me = self.me.clone();
		let _ = std::thread::Builder::new()
			.name("spritz-probe".into())
			.spawn(move || {
				let index = Mutex::new(ProbeIndex::default());
				let mut pending = pending;
				for_each_parallel(&mut pending, |_, (path, size, modified)| {
					let Some(live) = me.upgrade() else {
						return;
					};
					if live.cancel.load(Ordering::Relaxed) {
						return;
					}
					let info = spritz_core::probe_media(path);
					live.store_probe(path, *size, *modified, info, &index);
				});
			});
	}

	/// Record a probe in the library and, if it took, in the live config's
	/// cache. Both under the library lock, which a reload also holds from
	/// commit through the swap: a result lands either in the entries the new
	/// config is built from or in the new config's cache.
	fn store_probe(
		&self,
		path: &Path,
		size: u64,
		modified: Option<SystemTime>,
		info: spritz_core::MediaInfo,
		index: &Mutex<ProbeIndex>,
	) {
		let fields = ProbeFields::of(path, &info);
		let mut library = lock(&self.library);
		if !library.record_probe(path, size, modified, info) {
			return;
		}
		let config = self.config.load_full();
		let Some(i) = lock(index).position(&config, path) else {
			return;
		};
		let mut probes = config
			.probes
			.write()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if let Some(slot) = probes.durations.get_mut(i) {
			*slot = fields.duration;
		}
		if let Some(slot) = probes.resolutions.get_mut(i) {
			*slot = fields.resolution;
		}
		if let Some(slot) = probes.pns.get_mut(i) {
			*slot = fields.pn;
		}
		drop(probes);
		drop(library);
	}

	fn swap(&self, snapshot: Snapshot) {
		self.config.store(Arc::clone(&snapshot.config));
		self.router.store(Arc::new(build_inner_router(snapshot)));
	}

	/// Reload `roots` once the files held back in them have settled. A
	/// follow-up already due no later than `at` covers this one.
	fn schedule_settle(&self, at: SystemTime, roots: Vec<PathBuf>) {
		{
			let mut next = lock(&self.next_settle);
			if next.is_some_and(|t| t <= at) {
				return;
			}
			*next = Some(at);
		}
		// A little past the moment, so the scan's clock is surely there.
		let delay = at
			.duration_since(SystemTime::now())
			.unwrap_or_default()
			.saturating_add(Duration::from_millis(100));
		let me = self.me.clone();
		self.runtime.spawn(async move {
			tokio::time::sleep(delay).await;
			let Some(live) = me.upgrade() else {
				return;
			};
			{
				let mut next = lock(&live.next_settle);
				if *next != Some(at) {
					return;
				}
				*next = None;
			}
			let _ = tokio::task::spawn_blocking(move || live.reload_roots(&roots)).await;
		});
	}
}

/// When the files a library holds back will have settled, and where they are.
fn pending_settle(library: &Library) -> Option<(SystemTime, Vec<PathBuf>)> {
	library
		.settle_at()
		.map(|at| (at, library.unsettled_roots()))
}

fn clean(folders: &[FolderSpec]) -> Vec<FolderSpec> {
	folders
		.iter()
		.map(|f| FolderSpec {
			path: f.path.clone(),
			dirty: false,
		})
		.collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Positions of paths in one config's `media_files`, rebuilt when the config changes.
#[derive(Default)]
struct ProbeIndex {
	config: Option<Arc<DlnaConfig>>,
	positions: HashMap<PathBuf, usize>,
}

impl ProbeIndex {
	fn position(&mut self, config: &Arc<DlnaConfig>, path: &Path) -> Option<usize> {
		if !self.config.as_ref().is_some_and(|c| Arc::ptr_eq(c, config)) {
			self.positions = config
				.media_files
				.iter()
				.enumerate()
				.map(|(i, p)| (p.clone(), i))
				.collect();
			self.config = Some(Arc::clone(config));
		}
		self.positions.get(path).copied()
	}
}

/// Media handler state: the files plus which slots are enabled.
#[derive(Clone)]
struct MediaState {
	app: Arc<AppState>,
	enabled: Arc<Vec<bool>>,
}

/// The `{idx}` of `{prefix}{idx}/…`, read from the raw path. The handlers
/// parse the tail themselves (it may be non-UTF-8 once decoded).
fn slot_of(prefix: &str, path: &str) -> Option<usize> {
	path.strip_prefix(prefix)?.split('/').next()?.parse().ok()
}

fn slot_enabled(st: &MediaState, prefix: &str, req: &Request<Body>) -> bool {
	slot_of(prefix, req.uri().path())
		.and_then(|idx| st.enabled.get(idx).copied())
		.unwrap_or(false)
}

async fn serve_media_guarded(State(st): State<MediaState>, req: Request<Body>) -> Response {
	if !slot_enabled(&st, "/m/", &req) {
		return StatusCode::NOT_FOUND.into_response();
	}
	serve_media(State(Arc::clone(&st.app)), req).await
}

async fn serve_art_guarded(State(st): State<MediaState>, req: Request<Body>) -> Response {
	if !slot_enabled(&st, "/art/", &req) {
		return StatusCode::NOT_FOUND.into_response();
	}
	serve_art(State(Arc::clone(&st.app)), req).await
}

/// The routes that depend on the library: media, art, the M3U, and DLNA.
fn build_inner_router(snapshot: Snapshot) -> Router {
	let app_state = Arc::new(AppState {
		media_dirs: snapshot.media_dirs,
		media_files: snapshot.media_files,
	});
	let media_state = MediaState {
		app: Arc::clone(&app_state),
		enabled: Arc::new(snapshot.enabled),
	};

	// Strict clients (Infuse) refuse a stream missing these headers.
	let dlna_layer = tower::ServiceBuilder::new()
		.layer(SetResponseHeaderLayer::if_not_present(
			header::HeaderName::from_static("transfermode.dlna.org"),
			HeaderValue::from_static("Streaming"),
		))
		.layer(SetResponseHeaderLayer::if_not_present(
			header::HeaderName::from_static("contentfeatures.dlna.org"),
			HeaderValue::from_static(dlna::DLNA_CONTENT_FEATURES),
		));

	let media_routes: Router = Router::new()
		.route(
			"/m/{idx}/{*path}",
			get(serve_media_guarded).head(serve_media_guarded),
		)
		.layer(dlna_layer)
		.with_state(media_state.clone());

	let art_routes: Router = Router::new()
		.route(
			"/art/{idx}/{*path}",
			get(serve_art_guarded).head(serve_art_guarded),
		)
		.with_state(media_state);

	let misc_routes: Router = Router::new()
		.route("/spritz", get(generate_m3u))
		.route("/health", get(|| async { "ok" }))
		.with_state(app_state);

	Router::new()
		.merge(misc_routes)
		.merge(media_routes)
		.merge(art_routes)
		.merge(dlna::router(snapshot.config))
		.layer(middleware::from_fn(access_log))
}

/// Dispatches each request to the current inner router.
#[derive(Clone)]
pub struct SwapService(Arc<ArcSwap<Router>>);

impl Service<Request<Body>> for SwapService {
	type Response = Response;
	type Error = Infallible;
	type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

	fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, req: Request<Body>) -> Self::Future {
		let current = self.0.load_full();
		Box::pin(async move { (*current).clone().oneshot(req).await })
	}
}
