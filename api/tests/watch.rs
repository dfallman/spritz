use api::library::{FolderSpec, Identity, Library};
use api::live::{LiveLibrary, ReloadOutcome};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

fn identity() -> Identity {
	Identity {
		device_uuid: "uuid:test".into(),
		friendly_name: "Test".into(),
		http_port: 8080,
		local_ip: "127.0.0.1".parse().unwrap(),
		http_ipv4: true,
		http_ipv6: false,
		clients: Default::default(),
	}
}

fn age(path: &Path) {
	fs::File::options()
		.write(true)
		.open(path)
		.unwrap()
		.set_modified(SystemTime::now() - Duration::from_secs(60))
		.unwrap();
}

struct Watched {
	root: PathBuf,
	live: Arc<LiveLibrary>,
	guard: api::watch::WatchGuard,
	reloads: Arc<Mutex<Vec<ReloadOutcome>>>,
	_tmp: tempfile::TempDir,
}

async fn watched() -> Watched {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("share");
	fs::create_dir(&root).unwrap();
	let root = root.canonicalize().unwrap();
	let folders = vec![FolderSpec {
		path: root.clone(),
		dirty: false,
	}];
	let mut library = Library::new();
	library.apply(&folders);
	let live = LiveLibrary::new(
		library,
		folders,
		identity(),
		tokio::runtime::Handle::current(),
	);
	let reloads: Arc<Mutex<Vec<ReloadOutcome>>> = Arc::default();
	let seen = Arc::clone(&reloads);
	live.set_on_reload(move |o| seen.lock().unwrap().push(o.clone()));
	let guard = api::watch::spawn(Arc::clone(&live), vec![root.clone()]);
	// Let the native watcher start before the test writes anything.
	tokio::time::sleep(Duration::from_millis(500)).await;
	Watched {
		root,
		live,
		guard,
		reloads,
		_tmp: tmp,
	}
}

async fn wait_for(what: &str, limit: Duration, mut ok: impl FnMut() -> bool) {
	let start = Instant::now();
	while !ok() {
		assert!(start.elapsed() < limit, "timed out waiting for {what}");
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_settled_file_appears_within_the_quiet_period() {
	let w = watched().await;
	let path = w.root.join("a.mp4");
	fs::write(&path, b"x").unwrap();
	age(&path);
	wait_for("a.mp4", Duration::from_secs(10), || w.live.counts().0 == 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_download_triggers_nothing_until_renamed() {
	use std::io::Write;
	let w = watched().await;
	let part = w.root.join("b.mkv.part");
	let mut f = fs::File::create(&part).unwrap();
	for _ in 0..25 {
		f.write_all(&[0u8; 4096]).unwrap();
		f.flush().unwrap();
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
	drop(f);
	tokio::time::sleep(api::watch::QUIET + Duration::from_secs(1)).await;
	assert!(
		w.reloads.lock().unwrap().is_empty(),
		"no reload for a .part file"
	);
	assert_eq!(w.live.counts().0, 0);

	age(&part);
	fs::rename(&part, w.root.join("b.mkv")).unwrap();
	wait_for("b.mkv", Duration::from_secs(10), || w.live.counts().0 == 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_survives_root_removal() {
	let w = watched().await;
	let path = w.root.join("a.mp4");
	fs::write(&path, b"x").unwrap();
	age(&path);
	wait_for("a.mp4", Duration::from_secs(10), || w.live.counts().0 == 1).await;

	fs::remove_dir_all(&w.root).unwrap();
	wait_for("an empty library", Duration::from_secs(10), || {
		w.live.counts().0 == 0
	})
	.await;
	assert!(w.guard.is_running());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_root_that_comes_back_is_watched_again() {
	let w = watched().await;
	fs::remove_dir_all(&w.root).unwrap();
	tokio::time::sleep(api::watch::QUIET + Duration::from_secs(1)).await;

	fs::create_dir(&w.root).unwrap();
	let path = w.root.join("back.mp4");
	fs::write(&path, b"x").unwrap();
	age(&path);
	wait_for("back.mp4", Duration::from_secs(15), || {
		w.live.counts().0 == 1
	})
	.await;
}
