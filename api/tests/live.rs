use api::library::{FolderSpec, Identity, Library, Probe, SETTLE};
use api::live::{LiveLibrary, ReloadOutcome};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tower::ServiceExt;

fn spec(p: &Path) -> FolderSpec {
	FolderSpec {
		path: p.to_path_buf(),
		dirty: false,
	}
}

fn dirty(p: &Path) -> FolderSpec {
	FolderSpec {
		path: p.to_path_buf(),
		dirty: true,
	}
}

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

/// Write a file that has already settled (modified a minute ago).
fn put(path: &Path, bytes: &[u8]) {
	fs::write(path, bytes).unwrap();
	fs::File::options()
		.write(true)
		.open(path)
		.unwrap()
		.set_modified(SystemTime::now() - Duration::from_secs(60))
		.unwrap();
}

fn live(folders: &[FolderSpec]) -> Arc<LiveLibrary> {
	let mut library = Library::new();
	library.apply(folders);
	LiveLibrary::new(
		library,
		folders.to_vec(),
		identity(),
		tokio::runtime::Handle::current(),
	)
}

fn app(live: &LiveLibrary) -> Router {
	Router::new().fallback_service(live.service())
}

async fn get(live: &LiveLibrary, uri: &str) -> (StatusCode, Vec<u8>) {
	let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
	let res = app(live).oneshot(req).await.unwrap();
	let status = res.status();
	let body = res.into_body().collect().await.unwrap().to_bytes();
	(status, body.to_vec())
}

async fn reload(live: &Arc<LiveLibrary>, folders: &[FolderSpec]) -> ReloadOutcome {
	let live = Arc::clone(live);
	let folders = folders.to_vec();
	tokio::task::spawn_blocking(move || live.reload(&folders))
		.await
		.unwrap()
		.unwrap_or_else(|_| panic!("reload cancelled"))
}

async fn wait_for(what: &str, limit: Duration, mut ok: impl FnMut() -> bool) {
	let start = Instant::now();
	while !ok() {
		assert!(start.elapsed() < limit, "timed out waiting for {what}");
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
}

/// A mono 8 kHz 8-bit WAV of `seconds`, which the prober reads a duration from.
fn wav(seconds: u32) -> Vec<u8> {
	let data = 8000 * seconds;
	let mut v = Vec::new();
	v.extend(b"RIFF");
	v.extend((36 + data).to_le_bytes());
	v.extend(b"WAVEfmt ");
	v.extend(16u32.to_le_bytes());
	v.extend(1u16.to_le_bytes()); // PCM
	v.extend(1u16.to_le_bytes()); // mono
	v.extend(8000u32.to_le_bytes()); // sample rate
	v.extend(8000u32.to_le_bytes()); // byte rate
	v.extend(1u16.to_le_bytes()); // block align
	v.extend(8u16.to_le_bytes()); // bits per sample
	v.extend(b"data");
	v.extend(data.to_le_bytes());
	v.extend(std::iter::repeat_n(128u8, data as usize));
	v
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_adds_files_without_dropping_an_active_stream() {
	let tmp = tempfile::tempdir().unwrap();
	let a = tmp.path().join("a");
	let b = tmp.path().join("b");
	fs::create_dir(&a).unwrap();
	fs::create_dir(&b).unwrap();
	let big = vec![7u8; 4 * 1024 * 1024];
	put(&a.join("movie.mp4"), &big);
	put(&b.join("song.mp3"), b"abc");
	let live = live(&[spec(&a)]);

	let req = Request::builder()
		.uri("/m/0/movie.mp4")
		.body(Body::empty())
		.unwrap();
	let res = app(&live).oneshot(req).await.unwrap();
	assert_eq!(res.status(), StatusCode::OK);
	assert!(res.headers().contains_key("transfermode.dlna.org"));
	let mut body = res.into_body();
	let mut read = 0;
	while read < 64 * 1024 {
		let frame = body.frame().await.unwrap().unwrap();
		read += frame.data_ref().map_or(0, |d| d.len());
	}

	let outcome = reload(&live, &[spec(&a), spec(&b)]).await;
	assert_eq!(outcome.media_count, 2);
	assert_eq!(outcome.folder_count, 2);

	let rest = body.collect().await.unwrap().to_bytes();
	assert_eq!(read + rest.len(), big.len(), "the open stream completes");

	let (_, m3u) = get(&live, "/spritz").await;
	let m3u = String::from_utf8(m3u).unwrap();
	assert!(m3u.contains("/m/0/movie.mp4"), "{m3u}");
	assert!(m3u.contains("/m/1/song.mp3"), "{m3u}");
	assert_eq!(get(&live, "/m/1/song.mp3").await.1, b"abc");
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_folder_keeps_its_slot_and_returns_404() {
	let tmp = tempfile::tempdir().unwrap();
	let a = tmp.path().join("a");
	let b = tmp.path().join("b");
	fs::create_dir(&a).unwrap();
	fs::create_dir(&b).unwrap();
	put(&a.join("one.mp4"), b"1");
	put(&b.join("two.mp4"), b"2");
	let live = live(&[spec(&a), spec(&b)]);
	assert_eq!(get(&live, "/m/0/one.mp4").await.0, StatusCode::OK);

	reload(&live, &[spec(&b)]).await;
	assert_eq!(get(&live, "/m/0/one.mp4").await.0, StatusCode::NOT_FOUND);
	assert_eq!(get(&live, "/m/1/two.mp4").await.1, b"2", "slot 1 unchanged");
	let (_, m3u) = get(&live, "/spritz").await;
	assert!(!String::from_utf8(m3u).unwrap().contains("one.mp4"));
}

#[tokio::test(flavor = "multi_thread")]
async fn art_of_a_paused_folder_returns_404() {
	let tmp = tempfile::tempdir().unwrap();
	let a = tmp.path().join("a");
	let b = tmp.path().join("b");
	fs::create_dir(&a).unwrap();
	fs::create_dir(&b).unwrap();
	put(&a.join("one.mp4"), b"1");
	put(&a.join("one.jpg"), b"cover");
	put(&b.join("two.mp4"), b"2");
	let live = live(&[spec(&a), spec(&b)]);
	assert_eq!(get(&live, "/art/0/one.mp4").await.1, b"cover");

	reload(&live, &[spec(&b)]).await;
	assert_eq!(get(&live, "/art/0/one.mp4").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_notifies_only_when_files_change() {
	let tmp = tempfile::tempdir().unwrap();
	let a = tmp.path().join("a");
	let b = tmp.path().join("b");
	fs::create_dir(&a).unwrap();
	fs::create_dir(&b).unwrap();
	put(&a.join("one.mp4"), b"1");
	put(&b.join("two.mp4"), b"2");
	let live = live(&[spec(&a)]);
	assert_eq!(live.hub().system_update_id(), 1);

	let outcome = reload(&live, &[spec(&a), spec(&b)]).await;
	assert!(outcome.changed);
	assert_eq!(live.hub().system_update_id(), 2);

	let outcome = reload(&live, &[spec(&a), dirty(&b)]).await;
	assert!(!outcome.changed);
	assert_eq!(live.hub().system_update_id(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn outcome_counts_added_and_removed() {
	let tmp = tempfile::tempdir().unwrap();
	put(&tmp.path().join("old.mp4"), b"1");
	let live = live(&[spec(tmp.path())]);

	put(&tmp.path().join("new1.mp4"), b"1");
	put(&tmp.path().join("new2.mp4"), b"1");
	fs::remove_file(tmp.path().join("old.mp4")).unwrap();
	let outcome = reload(&live, &[dirty(tmp.path())]).await;
	assert_eq!((outcome.added, outcome.removed), (2, 1));
	assert_eq!(outcome.media_count, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_root_reloads_as_empty_and_comes_back_at_its_slot() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("share");
	fs::create_dir(&root).unwrap();
	put(&root.join("one.mp4"), b"1");
	let live = live(&[spec(&root)]);

	fs::remove_dir_all(&root).unwrap();
	let outcome = reload(&live, &[dirty(&root)]).await;
	assert_eq!(outcome.media_count, 0);
	assert_eq!(get(&live, "/m/0/one.mp4").await.0, StatusCode::NOT_FOUND);

	fs::create_dir(&root).unwrap();
	put(&root.join("one.mp4"), b"1");
	reload(&live, &[dirty(&root)]).await;
	assert_eq!(get(&live, "/m/0/one.mp4").await.1, b"1");
}

#[tokio::test(flavor = "multi_thread")]
async fn held_back_file_appears_after_it_settles() {
	let tmp = tempfile::tempdir().unwrap();
	let live = live(&[spec(tmp.path())]);
	let seen: Arc<Mutex<Vec<ReloadOutcome>>> = Arc::default();
	let hook = Arc::clone(&seen);
	live.set_on_reload(move |o| hook.lock().unwrap().push(o.clone()));

	fs::write(tmp.path().join("fresh.mkv"), b"x").unwrap();
	let outcome = reload(&live, &[dirty(tmp.path())]).await;
	assert_eq!(outcome.media_count, 0, "still being written");

	wait_for(
		"the settle follow-up",
		SETTLE + Duration::from_secs(3),
		|| live.counts().0 == 1,
	)
	.await;
	assert!(
		seen.lock()
			.unwrap()
			.iter()
			.any(|o| o.changed && o.added == 1)
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_probe_survives_a_concurrent_reload() {
	let tmp = tempfile::tempdir().unwrap();
	let clip = wav(1);
	for i in 0..50 {
		put(&tmp.path().join(format!("clip{i:02}.wav")), &clip);
	}
	let folders = [spec(tmp.path())];
	let mut library = Library::new();
	let mut plan = library.plan(&folders);
	plan.scan(&AtomicBool::new(false), Probe::Later, None, &mut |_| {})
		.unwrap();
	library.commit(plan);
	let live = LiveLibrary::new(
		library,
		folders.to_vec(),
		identity(),
		tokio::runtime::Handle::current(),
	);

	live.spawn_background_probe();
	put(&tmp.path().join("clip50.wav"), &clip);
	live.reload_roots(&[tmp.path().to_path_buf()]).unwrap();

	wait_for("every file probed", Duration::from_secs(10), || {
		live.files().iter().all(|f| f.info.duration.is_some())
	})
	.await;
	assert_eq!(live.files().len(), 51);
	wait_for("the live probe cache", Duration::from_secs(5), || {
		let config = live.config();
		let probes = config.probes.read().unwrap();
		probes.durations.len() == 51 && probes.durations.iter().all(|d| !d.is_empty())
	})
	.await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reload_hook_may_start_another_reload() {
	use std::sync::atomic::{AtomicBool, Ordering};
	let tmp = tempfile::tempdir().unwrap();
	put(&tmp.path().join("one.mp4"), b"1");
	let folders = [spec(tmp.path())];
	let live = live(&folders);
	let me = Arc::downgrade(&live);
	let first = AtomicBool::new(true);
	live.set_on_reload(move |_| {
		if first.swap(false, Ordering::SeqCst)
			&& let Some(live) = me.upgrade()
		{
			live.reload_roots(&[]).unwrap();
		}
	});

	let (done, finished) = std::sync::mpsc::channel();
	let reloader = Arc::clone(&live);
	// A plain thread, so a deadlock fails the test instead of hanging the runtime.
	std::thread::spawn(move || {
		let _ = reloader.reload(&folders);
		let _ = done.send(());
	});
	assert!(
		finished.recv_timeout(Duration::from_secs(5)).is_ok(),
		"a reload from the hook deadlocked"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_makes_reloads_fail_fast_and_keeps_the_library() {
	let tmp = tempfile::tempdir().unwrap();
	put(&tmp.path().join("one.mp4"), b"1");
	let folders = [spec(tmp.path())];
	let live = live(&folders);
	live.cancel();
	put(&tmp.path().join("two.mp4"), b"2");
	assert!(live.reload(&[dirty(tmp.path())]).is_err());
	assert_eq!(live.counts().0, 1, "the previous library stays live");
	assert_eq!(get(&live, "/m/0/one.mp4").await.1, b"1");
}
