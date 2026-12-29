//! End-to-end installs and updates against the fake Epic in `common/` (local axum server, temp folders).

mod common;

use common::*;
use grapple_download::engine::{self, Build, Control, EngineConfig, Job, Kind, Outcome, Phase, Progress};
use grapple_download::epic::{EpicClient, TokenSource};
use grapple_download::fsutil::Space;
use grapple_download::legendary::{self, EpicMeta};
use grapple_download::ratelimit::RateLimit;
use grapple_download::manifest::{ChunkInfo, ChunkPart, Guid, sha1};
use grapple_download::testkit::{Built, GameSpec, TestFile, build, chunk_file, noise, sample_files, write_manifest};
use grapple_download::Error;
use grapple_launch::epic_auth::{EpicApi, EpicAuth};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

const W: u32 = 16 * 1024;

struct World {
    _tmp: tempfile::TempDir,
    epic: FakeEpic,
    legendary: PathBuf,
    games: PathBuf,
    auth: EpicAuth,
}

async fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    let legendary = tmp.path().join("legendary");
    std::fs::create_dir_all(&legendary).unwrap();
    let auth = EpicAuth::new(EpicApi { oauth_base: "http://127.0.0.1:9".into(), ..EpicApi::default() }, fake_login(tmp.path())).unwrap();
    let games = tmp.path().join("Games");
    World { epic: FakeEpic::start().await, legendary, games, auth, _tmp: tmp }
}

fn spec(version: &str, seed: u32, files: Vec<TestFile>) -> GameSpec {
    GameSpec { app_name: "Sugar".into(), build_version: version.into(), window: W, seed, files, ..GameSpec::default() }
}

fn cfg() -> EngineConfig {
    let mut c = EngineConfig::new(reqwest::Client::new());
    c.retry_backoff = vec![Duration::from_millis(5), Duration::from_millis(10), Duration::from_millis(20)];
    // Each flush syncs every file it wrote to.
    c.flush_every = Duration::from_millis(100);
    c.connections = 4;
    c.free_space = Arc::new(|_| Ok(Space { free: 500 * 1024 * 1024 * 1024, total: 1 << 40 }));
    c.reserve = 1 << 30;
    c
}

async fn fetch_build(w: &World, app: &str) -> Build {
    let client = EpicClient::new(w.epic.base()).unwrap();
    let token = w.auth.token().await.unwrap();
    let loc = client.manifest_location(&token, "ns1", "cat1", app).await.unwrap();
    let bytes = client.manifest(&loc).await.unwrap();
    Build::new(bytes, loc.base_urls).unwrap()
}

fn job(w: &World, kind: Kind) -> Job {
    write_metadata(&w.legendary, "Sugar", "Rocket League®", Some("rocketleague"));
    let meta = legendary::read_metadata(&w.legendary, "Sugar").unwrap();
    Job { kind, install_path: w.games.join(legendary::folder_name(&meta)), meta, legendary_dir: w.legendary.clone(), register: true }
}

fn assert_installed(dir: &Path, files: &[TestFile]) {
    for f in files {
        let p = dir.join(&f.name);
        if let Some(t) = &f.symlink {
            // Windows skips links (they need extra rights there).
            if cfg!(unix) {
                assert_eq!(std::fs::read_link(&p).unwrap(), Path::new(t), "{}", f.name);
            }
        } else {
            assert_eq!(std::fs::read(&p).unwrap(), f.data, "{} differs", f.name);
        }
    }
}

fn seed_other_game(legendary: &Path) -> Value {
    let other = json!({"Other": {"app_name": "Other", "install_path": "/x/Other", "version": "7", "unknown_field": {"keep": [1, 2]}, "title": "Other"}});
    std::fs::write(legendary.join("installed.json"), serde_json::to_vec_pretty(&other).unwrap()).unwrap();
    other["Other"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_end_to_end() {
    let w = world().await;
    let mut files = sample_files(W as usize, 3);
    files.push(TestFile { name: "Binaries/link".into(), symlink: Some("Win64/Game.exe".into()), ..TestFile::default() });
    let built = build(&spec("1.0-CL-1", 1, files.clone()));
    let paths: Vec<String> = built.chunks.keys().cloned().collect();
    {
        let mut s = w.epic.state.lock().unwrap();
        // CDN 1 fails some chunks; one chunk is corrupt once.
        s.cdn1_fails.insert(paths[0].clone());
        s.cdn1_fails.insert(paths[2].clone());
        s.corrupt_once.insert(paths[1].clone());
    }
    let manifest_bytes = built.manifest_bytes.clone();
    let install_size = built.manifest.install_size();
    w.epic.add("Sugar", built);
    let other = seed_other_game(&w.legendary);

    let b = fetch_build(&w, "Sugar").await;
    assert_eq!(b.base_urls.len(), 2, "two CDNs");
    let j = job(&w, Kind::Install);
    let p = Progress::new();
    let out = engine::run(&cfg(), &j, Some(b), Control::new(), p.clone()).await.unwrap();
    assert_eq!(out, Outcome::Done { version: "1.0-CL-1".into(), install_size });
    assert_eq!(p.done.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed));

    assert_installed(&j.install_path, &files);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |n: &str| std::fs::metadata(j.install_path.join(n)).unwrap().permissions().mode();
        assert_ne!(mode("Binaries/Win64/Game.exe") & 0o111, 0, "executable flag");
        assert_eq!(mode("readme.txt") & 0o111, 0);
    }
    assert!(!j.install_path.join(".grapple-download").exists(), "state folder removed");

    // installed.json: the other game untouched, ours exactly as specified.
    let all: Value = serde_json::from_slice(&std::fs::read(w.legendary.join("installed.json")).unwrap()).unwrap();
    assert_eq!(all["Other"], other);
    let host = format!("http://{}", w.epic.addr);
    assert_eq!(
        all["Sugar"],
        json!({
            "app_name": "Sugar",
            "base_urls": [format!("{host}/c/1/Builds/Sugar/default"), format!("{host}/c/2/Builds/Sugar/default")],
            "can_run_offline": true,
            "egl_guid": "",
            "executable": "Binaries/Win64/Game.exe",
            "install_path": j.install_path.to_string_lossy(),
            "install_size": install_size,
            "install_tags": [],
            "is_dlc": false,
            "is_preloaded": false,
            "launch_parameters": "-nosplash",
            "manifest_path": null,
            "needs_verification": false,
            "platform": "Windows",
            "prereq_info": {"args": "install abc", "ids": ["EAC_Service"], "name": "", "path": "EasyAntiCheat/Setup.exe"},
            "requires_ot": false,
            "save_path": null,
            "save_timestamp": null,
            "title": "Rocket League®",
            "uninstaller": {"args": "uninstall abc", "path": "EasyAntiCheat/Setup.exe"},
            "use_signed_url": false,
            "version": "1.0-CL-1"
        })
    );
    // The manifest file, raw bytes, under legendary's name.
    assert_eq!(std::fs::read(w.legendary.join("manifests/Sugar_Windows_1.0-CL-1.manifest")).unwrap(), manifest_bytes);
    // grapple-launch reads the entry back.
    let ig = grapple_launch::legendary::InstalledGame::load(&w.legendary, "Sugar").unwrap();
    assert_eq!(ig.executable, "Binaries/Win64/Game.exe");

    let s = w.epic.state.lock().unwrap();
    assert!(!s.chunk_auth_seen, "chunks are fetched without an auth header");
    assert!(s.service_auth.iter().all(|a| a.eq_ignore_ascii_case(&format!("bearer {TOKEN}"))));
    // The failing chunks were fetched from CDN 2 after CDN 1 said 500.
    assert!(s.chunk_requests.contains(&(1, paths[0].clone())) && s.chunk_requests.contains(&(2, paths[0].clone())));
    assert_eq!(s.chunk_requests.iter().filter(|r| r.1 == paths[1]).count(), 2, "the corrupt chunk was fetched again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manifest_url_without_query_and_signed_urls() {
    let w = world().await;
    w.epic.add("Sugar", build(&spec("1", 1, sample_files(W as usize, 1))));
    w.epic.state.lock().unwrap().with_query = false;
    let b = fetch_build(&w, "Sugar").await;
    assert_eq!(b.manifest.meta.build_version, "1");
    w.epic.state.lock().unwrap().signed = true;
    let client = EpicClient::new(w.epic.base()).unwrap();
    let token = w.auth.token().await.unwrap();
    let e = client.manifest_location(&token, "ns1", "cat1", "Sugar").await.unwrap_err();
    assert!(matches!(e, Error::SignedUrl));
    assert_eq!(e.short(), "This game needs Heroic to install for now");
    // A wrong token is a signed-out error.
    let bad = grapple_launch::plan::Secret::new("nope");
    assert!(matches!(client.assets(&bad).await, Err(Error::SignedOut)));
    assert_eq!(client.assets(&token).await.unwrap()[0].app_name, "Sugar");
}

fn big_game(seed: u32, windows: usize) -> Vec<TestFile> {
    vec![TestFile::new("big.pak", noise(seed as u64, W as usize * windows)), TestFile::new("small.txt", b"hi".to_vec())]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_and_resume_from_the_journal() {
    let w = world().await;
    let files = big_game(5, 24);
    w.epic.add("Sugar", build(&spec("1", 1, files.clone())));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let mut c = cfg();
    c.connections = 2;
    c.limit = Arc::new(RateLimit::new(W as u64 * 8)); // ~8 chunks a second
    let control = Control::new();
    let p = Progress::new();
    let (c2, p2) = (control.clone(), p.clone());
    let pauser = tokio::spawn(async move {
        while p2.done.load(Ordering::Relaxed) < W as u64 * 6 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        c2.pause();
    });
    let out = engine::run(&c, &j, Some(b.clone()), control, p.clone()).await.unwrap();
    pauser.await.unwrap();
    assert_eq!(out, Outcome::Paused);
    let journal = std::fs::read_to_string(j.install_path.join(".grapple-download/journal")).unwrap();
    let journaled = journal.lines().count();
    assert!((6..25).contains(&journaled), "journal has {journaled}");
    let before = w.epic.requests().len();

    // Resume with no build given: the saved job and manifest are used.
    let out = engine::run(&cfg(), &j, None, Control::new(), Progress::new()).await.unwrap();
    assert!(matches!(out, Outcome::Done { .. }));
    assert_installed(&j.install_path, &files);
    let after = w.epic.requests().len() - before;
    assert_eq!(after, b.manifest.chunks.len() - journaled, "journaled chunks are not fetched again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_an_abort_mid_way() {
    let w = world().await;
    let files = big_game(6, 30);
    w.epic.add("Sugar", build(&spec("1", 1, files.clone())));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let mut c = cfg();
    c.limit = Arc::new(RateLimit::new(W as u64 * 20));
    let journaled = || std::fs::read_to_string(j.install_path.join(".grapple-download/journal")).unwrap_or_default().lines().count();
    // The process "dies" once something is saved: the future is dropped wherever it is.
    let first = async {
        while journaled() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        out = engine::run(&c, &j, Some(b), Control::new(), Progress::new()) => panic!("over before the abort: {out:?}"),
        _ = tokio::time::timeout(Duration::from_secs(30), first) => {}
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let journaled = journaled();
    assert!(journaled > 0, "some chunks were journaled before the abort");
    let out = engine::run(&cfg(), &j, None, Control::new(), Progress::new()).await.unwrap();
    assert!(matches!(out, Outcome::Done { .. }));
    assert_installed(&j.install_path, &files);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_cleans_up() {
    let w = world().await;
    w.epic.add("Sugar", build(&spec("1", 1, big_game(7, 20))));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let mut c = cfg();
    c.limit = Arc::new(RateLimit::new(W as u64 * 10));
    let control = Control::new();
    let c2 = control.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        c2.cancel();
    });
    let out = engine::run(&c, &j, Some(b.clone()), control, Progress::new()).await.unwrap();
    assert_eq!(out, Outcome::Cancelled);
    assert!(!j.install_path.exists(), "a cancelled new install leaves nothing");
    assert!(w.games.exists(), "the drive folder stays");

    // A cancelled install that is not running: discard removes it too.
    let control = Control::new();
    let c2 = control.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        c2.pause();
    });
    assert_eq!(engine::run(&c, &j, Some(b), control, Progress::new()).await.unwrap(), Outcome::Paused);
    assert!(j.install_path.exists());
    engine::discard_blocking(&j.install_path, Kind::Install, "Sugar", &w.legendary);
    assert!(!j.install_path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_is_not_empty_is_refused() {
    let w = world().await;
    w.epic.add("Sugar", build(&spec("1", 1, sample_files(W as usize, 1))));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    std::fs::create_dir_all(&j.install_path).unwrap();
    std::fs::write(j.install_path.join("mine.txt"), b"keep me").unwrap();
    assert!(engine::run(&cfg(), &j, Some(b), Control::new(), Progress::new()).await.is_err());
    engine::discard_blocking(&j.install_path, Kind::Install, "Sugar", &w.legendary);
    assert_eq!(std::fs::read(j.install_path.join("mine.txt")).unwrap(), b"keep me", "never deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn not_enough_space_is_refused() {
    let w = world().await;
    w.epic.add("Sugar", build(&spec("1", 1, sample_files(W as usize, 1))));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let mut c = cfg();
    // Room for the game but not the 1 GB that must stay free.
    c.free_space = Arc::new(|_| Ok(Space { free: 1 << 29, total: 1 << 40 }));
    let e = engine::run(&c, &j, Some(b), Control::new(), Progress::new()).await.unwrap_err();
    assert!(matches!(e, Error::NoSpace(_)), "{e}");
    assert!(e.to_string().starts_with("Not enough space on "));
    assert_eq!(e.short(), "Not enough space");
    assert!(w.epic.requests().is_empty(), "nothing downloaded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn speed_limit_holds() {
    let w = world().await;
    w.epic.add("Sugar", build(&spec("1", 1, big_game(9, 40))));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let rate = 320 * 1024u64;
    let mut c = cfg();
    c.limit = Arc::new(RateLimit::new(rate));
    let p = Progress::new();
    let t = Instant::now();
    engine::run(&c, &j, Some(b), Control::new(), p.clone()).await.unwrap();
    let secs = t.elapsed().as_secs_f64();
    let speed = p.network.load(Ordering::Relaxed) as f64 / secs;
    // A limit is a ceiling: a slow machine (Windows CI managed 60 KB/s) may stay well under it.
    assert!(speed <= rate as f64 * 1.2, "speed {speed:.0} B/s vs limit {rate} ({secs:.2}s)");
}

fn set_old_mtime(p: &Path) -> SystemTime {
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    std::fs::metadata(p).unwrap().modified().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_v1_to_v2() {
    let w = world().await;
    let v1 = vec![
        TestFile::new("same/a.bin", noise(1, 40_000)),
        TestFile::new("same/b.txt", b"unchanged".to_vec()),
        TestFile::new("changes.pak", noise(2, 50_000)),
        TestFile::new("goes/away.dat", noise(3, 1000)),
    ];
    let mut v2 = vec![
        v1[0].clone(),
        v1[1].clone(),
        TestFile::new("changes.pak", noise(22, 60_000)),
        TestFile::new("new/added.bin", noise(4, 30_000)).exec(),
    ];
    w.epic.add("Sugar", build(&spec("1.0", 1, v1.clone())));
    let j = job(&w, Kind::Install);
    let b1 = fetch_build(&w, "Sugar").await;
    engine::run(&cfg(), &j, Some(b1), Control::new(), Progress::new()).await.unwrap();
    let mt_a = set_old_mtime(&j.install_path.join("same/a.bin"));
    let mt_b = set_old_mtime(&j.install_path.join("same/b.txt"));

    w.epic.add("Sugar", build(&spec("2.0", 2, v2.clone())));
    let b2 = fetch_build(&w, "Sugar").await;
    let changed_chunks: usize = b2.manifest.chunks.len();
    let before = w.epic.requests().len();

    // An update that is cancelled leaves the game playable.
    let up = Job { kind: Kind::Update, ..job(&w, Kind::Update) };
    let control = Control::new();
    control.cancel();
    let out = engine::run(&cfg(), &up, Some(b2.clone()), control, Progress::new()).await.unwrap();
    assert_eq!(out, Outcome::Cancelled);
    assert!(!up.install_path.join(".grapple-download").exists());
    assert_installed(&up.install_path, &v1);

    let p = Progress::new();
    let out = engine::run(&cfg(), &up, Some(b2), Control::new(), p.clone()).await.unwrap();
    assert!(matches!(out, Outcome::Done { ref version, .. } if version == "2.0"));
    assert_installed(&up.install_path, &v2);
    assert!(!up.install_path.join("goes/away.dat").exists(), "removed file is gone");
    assert_eq!(std::fs::metadata(up.install_path.join("same/a.bin")).unwrap().modified().unwrap(), mt_a, "unchanged file not rewritten");
    assert_eq!(std::fs::metadata(up.install_path.join("same/b.txt")).unwrap().modified().unwrap(), mt_b, "unchanged file not rewritten");
    // Only the chunks of changed and new files were fetched.
    let fetched = w.epic.requests().len() - before;
    assert!(fetched < changed_chunks, "fetched {fetched} of {changed_chunks} chunks");
    let entry = legendary::installed_entry(&w.legendary, "Sugar").unwrap().unwrap();
    assert_eq!(entry["version"], "2.0");
    assert!(w.legendary.join("manifests/Sugar_Windows_1.0.manifest").exists(), "old manifest kept");
    assert!(w.legendary.join("manifests/Sugar_Windows_2.0.manifest").exists());
    v2.clear();
}

#[tokio::test]
async fn metadata_and_folder_names() {
    let w = world().await;
    write_metadata(&w.legendary, "abc", "Fall Guys", None);
    let m: EpicMeta = legendary::read_metadata(&w.legendary, "abc").unwrap();
    assert_eq!((m.title.as_str(), m.namespace.as_str(), m.catalog_item_id.as_str(), m.can_run_offline), ("Fall Guys", "ns1", "cat1", true));
    assert_eq!(legendary::folder_name(&m), "Fall Guys");
    assert!(legendary::read_metadata(&w.legendary, "../etc").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verify_repairs_a_damaged_file_once() {
    let w = world().await;
    let files = big_game(11, 12);
    w.epic.add("Sugar", build(&spec("1", 1, files.clone())));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let control = Control::new();
    let p = Progress::new();
    let (c2, p2) = (control.clone(), p.clone());
    tokio::spawn(async move {
        while p2.done.load(Ordering::Relaxed) < W as u64 * 4 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        c2.pause();
    });
    let mut c = cfg();
    c.limit = Arc::new(RateLimit::new(W as u64 * 10));
    assert_eq!(engine::run(&c, &j, Some(b), control, p).await.unwrap(), Outcome::Paused);
    // Damage bytes that the journal says are written (as a crash before the data reached the disk would).
    let big = j.install_path.join("big.pak");
    let mut data = std::fs::read(&big).unwrap();
    data[10] ^= 0xFF;
    std::fs::write(&big, &data).unwrap();
    let out = engine::run(&cfg(), &j, None, Control::new(), Progress::new()).await.unwrap();
    assert!(matches!(out, Outcome::Done { .. }));
    assert_installed(&j.install_path, &files);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_stays_damaged_fails_the_download() {
    let w = world().await;
    let mut built = build(&spec("1", 1, sample_files(W as usize, 2)));
    // The manifest promises a hash no data has.
    built.manifest.files[5].sha1 = [1; 20];
    built.manifest_bytes = grapple_download::testkit::write_manifest(&built.manifest, true, 2);
    w.epic.add("Sugar", built);
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let e = engine::run(&cfg(), &j, Some(b), Control::new(), Progress::new()).await.unwrap_err();
    assert!(matches!(e, Error::Damaged));
    assert_eq!(e.short(), "Download damaged, try again");
}

/// Version 2 of a built game where `name` gets `extra` appended, built the way Epic builds updates: the file's old
/// bytes keep their chunks, the new bytes get one new chunk. Returns the build and that chunk's download size.
fn appended(v1: &Built, version: &str, name: &str, old: &[u8], extra: &[u8]) -> (Built, u64) {
    let mut m = v1.manifest.clone();
    m.meta.build_version = version.into();
    let g = Guid([0xBEEF, 1, 2, 3]);
    let mut window = extra.to_vec();
    window.resize(W as usize, 0);
    let file = chunk_file(g, 0x5555, &window, true);
    let info = ChunkInfo { guid: g, rolling_hash: 0x5555, sha1: sha1(&window), group: 7, window_size: W, file_size: file.len() as i64 };
    let mut chunks = v1.chunks.clone();
    chunks.insert(info.path(m.chunk_dir()), file);
    let size = info.download_size();
    m.chunks.push(info);
    let f = m.files.iter_mut().find(|f| f.name == name).unwrap();
    f.parts.push(ChunkPart { guid: g, offset: 0, size: extra.len() as u32 });
    let mut data = old.to_vec();
    data.extend_from_slice(extra);
    f.sha1 = sha1(&data);
    (Built { manifest_bytes: write_manifest(&m, true, 2), manifest: m, chunks }, size)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_copies_what_the_old_build_has() {
    let w = world().await;
    let old_pak = noise(5, 200_000);
    let v1 = vec![TestFile::new("Content/big.pak", old_pak.clone()), TestFile::new("other.bin", noise(6, 30_000))];
    let built1 = build(&spec("1.0", 1, v1.clone()));
    let extra = noise(7, 5_000);
    let (built2, new_size) = appended(&built1, "2.0", "Content/big.pak", &old_pak, &extra);
    w.epic.add("Sugar", built1);
    let j = job(&w, Kind::Install);
    let b1 = fetch_build(&w, "Sugar").await;
    engine::run(&cfg(), &j, Some(b1), Control::new(), Progress::new()).await.unwrap();

    w.epic.add("Sugar", built2);
    let b2 = fetch_build(&w, "Sugar").await;
    let before = w.epic.requests().len();
    let up = job(&w, Kind::Update);
    let p = Progress::new();
    let out = engine::run(&cfg(), &up, Some(b2), Control::new(), p.clone()).await.unwrap();
    assert!(matches!(out, Outcome::Done { ref version, .. } if version == "2.0"));
    let mut want = old_pak.clone();
    want.extend_from_slice(&extra);
    assert_eq!(std::fs::read(up.install_path.join("Content/big.pak")).unwrap(), want);
    assert_eq!(w.epic.requests().len() - before, 1, "only the new chunk is downloaded");
    assert_eq!(p.total.load(Ordering::Relaxed), new_size, "the size shown is the real download");
    assert!(!up.install_path.join(".grapple-download").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_downloads_again_when_the_old_file_is_damaged() {
    let w = world().await;
    let old_pak = noise(5, 200_000);
    let v1 = vec![TestFile::new("Content/big.pak", old_pak.clone())];
    let built1 = build(&spec("1.0", 1, v1));
    let extra = noise(7, 5_000);
    let (built2, _) = appended(&built1, "2.0", "Content/big.pak", &old_pak, &extra);
    w.epic.add("Sugar", built1);
    let j = job(&w, Kind::Install);
    let b1 = fetch_build(&w, "Sugar").await;
    engine::run(&cfg(), &j, Some(b1), Control::new(), Progress::new()).await.unwrap();
    // Same size, one byte flipped: the copy brings the damage along, verifying catches it.
    let pak = j.install_path.join("Content/big.pak");
    let mut bytes = std::fs::read(&pak).unwrap();
    bytes[1234] ^= 0xFF;
    std::fs::write(&pak, bytes).unwrap();

    w.epic.add("Sugar", built2);
    let b2 = fetch_build(&w, "Sugar").await;
    let up = job(&w, Kind::Update);
    let out = engine::run(&cfg(), &up, Some(b2), Control::new(), Progress::new()).await.unwrap();
    assert!(matches!(out, Outcome::Done { .. }));
    let mut want = old_pak.clone();
    want.extend_from_slice(&extra);
    assert_eq!(std::fs::read(up.install_path.join("Content/big.pak")).unwrap(), want, "fetched whole from the CDN");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eos_overlay_installs_updates_and_is_not_a_game() {
    use grapple_download::eos_overlay::{self, APP_NAME};
    use grapple_launch::eos::MARKER;
    let w = world().await;
    let files = vec![TestFile::new(MARKER, noise(1, 30_000)), TestFile::new("EOSOverlayRenderer-Win64-Shipping.exe", noise(2, 20_000))];
    let mut s1 = spec("1.0", 1, files.clone());
    s1.app_name = APP_NAME.into();
    w.epic.add(APP_NAME, build(&s1));
    let client = EpicClient::new(w.epic.base()).unwrap();
    let token = w.auth.token().await.unwrap();
    let dir = w.games.join("eos-overlay");

    assert_eq!(eos_overlay::install(&cfg(), &client, &token, &dir, &w.legendary, Control::new()).await.unwrap(), "1.0");
    assert_eq!(eos_overlay::installed_version(&dir).as_deref(), Some("1.0"));
    assert_installed(&dir, &files);
    assert!(legendary::installed_entry(&w.legendary, APP_NAME).unwrap().is_none(), "the overlay is not added to legendary's games");

    // Same build: nothing is downloaded again.
    let before = w.epic.requests().len();
    assert_eq!(eos_overlay::install(&cfg(), &client, &token, &dir, &w.legendary, Control::new()).await.unwrap(), "1.0");
    assert_eq!(w.epic.requests().len(), before);

    // A new build replaces the whole folder.
    let files2 = vec![TestFile::new(MARKER, noise(3, 31_000))];
    let mut s2 = spec("2.0", 2, files2.clone());
    s2.app_name = APP_NAME.into();
    w.epic.add(APP_NAME, build(&s2));
    assert_eq!(eos_overlay::install(&cfg(), &client, &token, &dir, &w.legendary, Control::new()).await.unwrap(), "2.0");
    assert_installed(&dir, &files2);
    assert!(!dir.join("EOSOverlayRenderer-Win64-Shipping.exe").exists(), "files of the old build are gone");
    assert!(!w.games.join("eos-overlay.new").exists() && !w.games.join("eos-overlay.old").exists());
}

// ---------------------------------------------------------------------------------------------- what stays, what goes

async fn install(w: &World, version: &str, seed: u32, files: Vec<TestFile>) -> Job {
    w.epic.add("Sugar", build(&spec(version, seed, files)));
    let j = job(w, Kind::Install);
    let b = fetch_build(w, "Sugar").await;
    assert!(matches!(engine::run(&cfg(), &j, Some(b), Control::new(), Progress::new()).await.unwrap(), Outcome::Done { .. }));
    j
}

/// Start an install of `files` and pause it part way.
async fn half_installed(w: &World, files: Vec<TestFile>) -> Job {
    w.epic.add("Sugar", build(&spec("1", 1, files)));
    let j = job(w, Kind::Install);
    let b = fetch_build(w, "Sugar").await;
    let (control, p) = (Control::new(), Progress::new());
    let (c2, p2) = (control.clone(), p.clone());
    tokio::spawn(async move {
        while p2.done.load(Ordering::Relaxed) < W as u64 * 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        c2.pause();
    });
    let mut c = cfg();
    c.limit = Arc::new(RateLimit::new(W as u64 * 20));
    assert_eq!(engine::run(&c, &j, Some(b), control, p).await.unwrap(), Outcome::Paused);
    j
}

/// Download everything of an update, but stop before it is put in place (the game runs).
async fn update_held_at_the_end(w: &World) -> Job {
    let up = job(w, Kind::Update);
    let b = fetch_build(w, "Sugar").await;
    let mut c = cfg();
    c.in_use = Some(Arc::new(|| true));
    assert_eq!(engine::run(&c, &up, Some(b), Control::new(), Progress::new()).await.unwrap(), Outcome::Paused);
    up
}

fn edit_entry(w: &World, app: &str, f: impl FnOnce(&mut Value)) {
    let p = w.legendary.join("installed.json");
    let mut all: Value = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}));
    f(&mut all[app]);
    std::fs::write(&p, all.to_string()).unwrap();
}

/// Every file below a folder, sorted.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(d: &Path, root: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.path().is_dir() { walk(&e.path(), root, out) } else { out.push(e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")) }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_an_install_deletes_only_the_files_it_made() {
    let w = world().await;
    let mut files = big_game(7, 20);
    files.push(TestFile::new("Content/Paks/a.pak", noise(1, 5000)));
    let j = half_installed(&w, files).await;
    std::fs::write(j.install_path.join("save.dat"), b"mine").unwrap();
    std::fs::write(j.install_path.join("Content/mod.pak"), b"mine too").unwrap();
    engine::discard_blocking(&j.install_path, Kind::Install, "Sugar", &w.legendary);
    assert_eq!(tree(&j.install_path), ["Content/mod.pak", "save.dat"]);
    assert!(!j.install_path.join("Content/Paks").exists() && !j.install_path.join(".grapple-download").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_an_old_install_keeps_a_game_installed_there_since() {
    let w = world().await;
    let j = half_installed(&w, big_game(7, 20)).await;
    let before = tree(&j.install_path);
    assert!(before.contains(&"big.pak".to_string()));

    // The row of another game with the same folder name: this download is not its.
    engine::discard_blocking(&j.install_path, Kind::Install, "Other", &w.legendary);
    assert_eq!(tree(&j.install_path), before);

    // Heroic installed the game into this folder: only grapple's own folder goes.
    edit_entry(&w, "Sugar", |e| *e = json!({"app_name": "Sugar", "version": "9", "install_path": j.install_path.join("../rocketleague")}));
    engine::discard_blocking(&j.install_path, Kind::Install, "Sugar", &w.legendary);
    assert_eq!(tree(&j.install_path), ["big.pak", "small.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_list_of_games_deletes_nothing() {
    let w = world().await;
    let j = half_installed(&w, big_game(7, 20)).await;
    std::fs::write(w.legendary.join("installed.json"), b"{ half").unwrap();
    engine::discard_blocking(&j.install_path, Kind::Install, "Sugar", &w.legendary);
    assert_eq!(tree(&j.install_path), ["big.pak", "small.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_whose_job_was_lost_can_be_started_again() {
    let w = world().await;
    let files = big_game(8, 20);
    let j = half_installed(&w, files.clone()).await;
    // A power cut: the file is there, its content is not.
    std::fs::write(j.install_path.join(".grapple-download/job.json"), b"").unwrap();
    assert!(engine::resumable(&j).is_none());
    engine::discard_blocking(&j.install_path, Kind::Install, "Sugar", &w.legendary);
    assert!(j.install_path.join("big.pak").exists(), "whose files these are is not known any more, so they stay");
    let b = fetch_build(&w, "Sugar").await;
    assert!(matches!(engine::run(&cfg(), &j, Some(b), Control::new(), Progress::new()).await.unwrap(), Outcome::Done { .. }));
    assert_installed(&j.install_path, &files);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_game_whose_folder_was_deleted_can_be_installed_again() {
    let w = world().await;
    let files = big_game(8, 3);
    let j = install(&w, "1", 1, files.clone()).await;
    let b = fetch_build(&w, "Sugar").await;
    let e = engine::run(&cfg(), &j, Some(b.clone()), Control::new(), Progress::new()).await.unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "it is there: {e}");
    std::fs::remove_dir_all(&j.install_path).unwrap();
    assert!(matches!(engine::run(&cfg(), &j, Some(b), Control::new(), Progress::new()).await.unwrap(), Outcome::Done { .. }));
    assert_installed(&j.install_path, &files);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_never_brings_back_a_folder_that_is_gone() {
    let w = world().await;
    let j = install(&w, "1.0", 1, big_game(1, 3)).await;
    std::fs::remove_dir_all(&j.install_path).unwrap();
    w.epic.add("Sugar", build(&spec("2.0", 2, big_game(2, 3))));
    let b = fetch_build(&w, "Sugar").await;
    let before = w.epic.requests().len();
    let e = engine::run(&cfg(), &job(&w, Kind::Update), Some(b), Control::new(), Progress::new()).await.unwrap_err();
    assert_eq!(e.short(), "The game's folder is missing");
    assert!(!j.install_path.exists() && w.epic.requests().len() == before);
}

// ---------------------------------------------------------------------------------------------- updates

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_waits_for_the_game_and_finishes_after_a_crash_in_its_last_step() {
    let w = world().await;
    let old_pak = noise(5, 200_000);
    let v1 = vec![TestFile::new("Content/big.pak", old_pak.clone()), TestFile::new("other.bin", noise(6, 30_000))];
    install(&w, "1.0", 1, v1.clone()).await;
    let extra = noise(7, 5_000);
    let (mut b2, _) = appended(&build(&spec("1.0", 1, v1.clone())), "2.0", "Content/big.pak", &old_pak, &extra);
    // A second file that is new, so one can be in place and the other not.
    let big = b2.manifest.files.iter().find(|f| f.name == "Content/big.pak").unwrap().clone();
    b2.manifest.files.push(grapple_download::manifest::FileEntry { name: "Content/copy.pak".into(), ..big });
    b2.manifest_bytes = write_manifest(&b2.manifest, true, 2);
    w.epic.add("Sugar", b2);

    let up = update_held_at_the_end(&w).await;
    assert_installed(&up.install_path, &v1);
    assert!(!up.install_path.join("Content/copy.pak").exists(), "nothing is put in place while the game runs");

    // The last step was cut short: one file is moved, the other is not, and the old one it came from is gone.
    let state = up.install_path.join(".grapple-download");
    std::fs::rename(state.join("staging/Content/big.pak"), up.install_path.join("Content/big.pak")).unwrap();
    let before = w.epic.requests().len();
    let out = engine::run(&cfg(), &up, None, Control::new(), Progress::new()).await.unwrap();
    assert!(matches!(out, Outcome::Done { ref version, .. } if version == "2.0"));
    let want: Vec<u8> = old_pak.iter().chain(&extra).copied().collect();
    for f in ["Content/big.pak", "Content/copy.pak"] {
        assert_eq!(std::fs::read(up.install_path.join(f)).unwrap(), want, "{f}");
    }
    assert_eq!(w.epic.requests().len(), before, "nothing is downloaded twice");
    assert!(!state.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_update_is_dropped_when_the_game_changed_meanwhile() {
    let w = world().await;
    install(&w, "1.0", 1, big_game(1, 4)).await;
    w.epic.add("Sugar", build(&spec("2.0", 2, big_game(2, 4))));
    let up = update_held_at_the_end(&w).await;
    assert!(engine::resumable(&up).is_some());
    // Heroic brought it to 3.0.
    edit_entry(&w, "Sugar", |e| e["version"] = json!("3.0"));
    assert!(engine::resumable(&up).is_none());
    let v4 = big_game(4, 4);
    w.epic.add("Sugar", build(&spec("4.0", 4, v4.clone())));
    let b = fetch_build(&w, "Sugar").await;
    let out = engine::run(&cfg(), &up, Some(b), Control::new(), Progress::new()).await.unwrap();
    assert!(matches!(out, Outcome::Done { ref version, .. } if version == "4.0"));
    assert_installed(&up.install_path, &v4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_leaves_out_what_the_player_left_out() {
    let w = world().await;
    let tagged = |n: &str, seed: u64, tag: &str| TestFile { tags: vec![tag.into()], ..TestFile::new(n, noise(seed, 20_000)) };
    let files = |s: u64| vec![TestFile::new("game.bin", noise(s, 20_000)), tagged("en.pak", s + 1, "lang_en"), tagged("de.pak", s + 2, "lang_de")];
    let j = install(&w, "1.0", 1, files(10)).await;
    // Installed in Heroic without German.
    std::fs::remove_file(j.install_path.join("de.pak")).unwrap();
    edit_entry(&w, "Sugar", |e| e["install_tags"] = json!(["", "lang_en"]));
    w.epic.add("Sugar", build(&spec("2.0", 2, files(20))));
    let b = fetch_build(&w, "Sugar").await;
    engine::run(&cfg(), &job(&w, Kind::Update), Some(b), Control::new(), Progress::new()).await.unwrap();
    assert_eq!(tree(&j.install_path), ["en.pak", "game.bin"]);
    assert_installed(&j.install_path, &files(20)[..2]);
    let e = legendary::installed_entry(&w.legendary, "Sugar").unwrap().unwrap();
    assert_eq!((&e["install_tags"], &e["install_size"]), (&json!(["", "lang_en"]), &json!(40_000)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn odd_version_names_install_and_update() {
    let w = world().await;
    let j = install(&w, "1.0/beta:2..", 1, big_game(1, 4)).await;
    let names = tree(&w.legendary.join("manifests"));
    assert!(names.len() == 1 && !names[0].contains([':', '/']), "{names:?}");
    // Its file list is found again: the update removes what the new build does not have.
    let v2 = vec![TestFile::new("small.txt", b"new".to_vec())];
    w.epic.add("Sugar", build(&spec("2.0", 2, v2.clone())));
    let b = fetch_build(&w, "Sugar").await;
    engine::run(&cfg(), &job(&w, Kind::Update), Some(b), Control::new(), Progress::new()).await.unwrap();
    assert_eq!(tree(&j.install_path), ["small.txt"]);
}

/// 40 small files, and the update that makes every one of them a little longer: all but one chunk is copied.
fn many_files() -> (Vec<TestFile>, Vec<TestFile>, Built) {
    let old: Vec<TestFile> = (0..40).map(|i| TestFile::new(&format!("d/{i:03}.bin"), noise(i + 1, 6_000))).collect();
    let extra = noise(999, 50);
    let (mut b, _) = appended(&build(&spec("1.0", 1, old.clone())), "2.0", &old[0].name, &old[0].data, &extra);
    let part = b.manifest.files[0].parts.last().unwrap().clone();
    let mut new = old.clone();
    for (i, (f, m)) in new.iter_mut().zip(&mut b.manifest.files).enumerate() {
        f.data.extend_from_slice(&extra);
        m.sha1 = sha1(&f.data);
        if i > 0 {
            m.parts.push(part.clone());
        }
    }
    b.manifest_bytes = write_manifest(&b.manifest, true, 2);
    (old, new, b)
}

/// Run a job and pause it as soon as `when` says so.
async fn pause_when(job: &Job, build: Option<Build>, when: fn(&Progress) -> bool) -> (Outcome, Arc<Progress>) {
    let (control, p) = (Control::new(), Progress::new());
    let (c2, p2) = (control.clone(), p.clone());
    let watcher = std::thread::spawn(move || {
        let t = Instant::now();
        while !when(&p2) && t.elapsed() < Duration::from_secs(20) {
            std::thread::yield_now();
        }
        c2.pause();
    });
    let out = engine::run(&cfg(), job, build, control, p.clone()).await.unwrap();
    watcher.join().unwrap();
    (out, p)
}

fn marks(j: &Job, name: &str) -> Vec<usize> {
    std::fs::read_to_string(j.install_path.join(".grapple-download").join(name)).unwrap_or_default().lines().map(|l| l.parse().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copying_shows_how_far_it_is_and_a_pause_keeps_what_is_copied() {
    let w = world().await;
    let (old, new, b2) = many_files();
    install(&w, "1.0", 1, old.clone()).await;
    w.epic.add("Sugar", b2);
    let b = fetch_build(&w, "Sugar").await;
    let up = job(&w, Kind::Update);
    // On a busy computer the pause can come after the last file: then once more.
    let mut half = None;
    for _ in 0..10 {
        let (out, p) = pause_when(&up, Some(b.clone()), |p| p.copied.load(Ordering::Relaxed) > 0).await;
        assert_eq!(out, Outcome::Paused);
        let (copied, all) = (p.copied.load(Ordering::Relaxed), p.to_copy.load(Ordering::Relaxed));
        assert_eq!(all, 40 * 6_000);
        if copied < all {
            assert_eq!(p.phase(), Phase::Copying);
            half = Some(copied);
            break;
        }
        engine::discard_blocking(&up.install_path, Kind::Update, "Sugar", &w.legendary);
        assert_installed(&up.install_path, &old);
    }
    let copied = half.expect("paused while copying");
    let done = marks(&up, "copies");
    assert_eq!(done.len() as u64 * 6_000, copied, "whole files are remembered");
    // Damage the originals of the copied ones: copied again, they would have to be downloaded whole.
    for &i in &done {
        let p = up.install_path.join(&b.manifest.files[i].name);
        let mut d = std::fs::read(&p).unwrap();
        d[7] ^= 0xFF;
        std::fs::write(&p, d).unwrap();
    }
    let before = w.epic.requests().len();
    let p = Progress::new();
    engine::run(&cfg(), &up, None, Control::new(), p.clone()).await.unwrap();
    assert_installed(&up.install_path, &new);
    assert_eq!(p.copied.load(Ordering::Relaxed), 40 * 6_000);
    assert_eq!(w.epic.requests().len() - before, 1, "only the new chunk");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_while_verifying_keeps_what_is_verified() {
    let w = world().await;
    let (files, ..) = many_files();
    w.epic.add("Sugar", build(&spec("1", 1, files.clone())));
    let b = fetch_build(&w, "Sugar").await;
    let j = job(&w, Kind::Install);
    let mut stopped = false;
    for _ in 0..10 {
        let (out, _) = pause_when(&j, Some(b.clone()), |p| p.phase() == Phase::Verifying).await;
        stopped = out == Outcome::Paused;
        if stopped {
            break;
        }
        std::fs::remove_dir_all(&j.install_path).unwrap();
    }
    assert!(stopped, "it stops in the middle");
    let known = marks(&j, "verified").len();
    assert!(known < 40, "{known}");
    let before = w.epic.requests().len();
    assert!(matches!(engine::run(&cfg(), &j, None, Control::new(), Progress::new()).await.unwrap(), Outcome::Done { .. }));
    assert_installed(&j.install_path, &files);
    assert_eq!(w.epic.requests().len(), before);
}
