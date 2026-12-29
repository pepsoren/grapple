//! Grapple's own games in the queue: made-up builds published to a folder, served on 127.0.0.1, installed and updated
//! through the service. No Epic, no Steam, nothing outside this computer.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use grapple_download::fsutil::Space;
use grapple_download::*;
use grapple_games::catalogue::CatalogueGame;
use grapple_games::engine::{Engine, Hosts};
use grapple_games::list::this_system;
use grapple_games::publish::{self, Cut, Sign};
use grapple_games::installed;
use grapple_launch::epic_auth::{EpicApi, EpicAuth};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MB: usize = 1 << 20;
const ID: &str = "grapple:ours";
const OTHER: &str = "grapple:other";
const GAMES: &str = "~/Games";

// ---------------------------------------------------------------------------------------------- server

/// Serves a folder.
#[derive(Default)]
struct Web {
    dir: Mutex<PathBuf>,
    lists: AtomicUsize,
    /// Pack bytes sent.
    sent: AtomicU64,
    /// Never answer.
    hang: AtomicBool,
    /// Packs are gone.
    no_packs: AtomicBool,
    /// Packs cannot be had just now.
    busy: AtomicBool,
}

async fn serve(State(w): State<Arc<Web>>, UrlPath(name): UrlPath<String>, h: HeaderMap) -> Response {
    if w.hang.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
    if name.ends_with(".json") && !name.ends_with(".files.json") {
        w.lists.fetch_add(1, Ordering::SeqCst);
    }
    if name.ends_with(".pack") && w.no_packs.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if name.ends_with(".pack") && w.busy.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let path = w.dir.lock().unwrap().join(&name);
    let Ok(b) = std::fs::read(path) else { return StatusCode::NOT_FOUND.into_response() };
    let Some((from, to)) = h.get(header::RANGE).and_then(|r| r.to_str().ok()?.strip_prefix("bytes=")?.split_once('-')).map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap())) else {
        return b.into_response();
    };
    let total = b.len();
    // In small parts, so a stop in the middle is one.
    let parts: Vec<Bytes> = b[from..=to].chunks(16 * 1024).map(Bytes::copy_from_slice).collect();
    let stream = futures_util::stream::unfold((parts.into_iter(), w), |(mut parts, w)| async move {
        let p = parts.next()?;
        w.sent.fetch_add(p.len() as u64, Ordering::SeqCst);
        Some((Ok::<_, std::io::Error>(p), (parts, w)))
    });
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_RANGE, format!("bytes {from}-{to}/{total}"))
        .body(Body::from_stream(stream))
        .unwrap()
}

// ---------------------------------------------------------------------------------------------- host

#[derive(Default)]
struct TestHost {
    notified: Mutex<Vec<String>>,
    installed: Mutex<Vec<String>>,
    changed: AtomicUsize,
    playing: AtomicBool,
}

impl Host for TestHost {
    fn emit(&self, _: &DlSnapshot) {}
    fn game(&self, _: &str) -> Option<GameInfo> {
        None
    }
    fn games_changed(&self) {
        self.changed.fetch_add(1, Ordering::SeqCst);
    }
    fn notify_ready(&self, name: &str) {
        self.notified.lock().unwrap().push(name.into());
    }
    fn installed(&self, id: &str) {
        self.installed.lock().unwrap().push(id.into());
    }
    fn steam_game_running(&self) -> bool {
        false
    }
    fn game_running(&self, _: &str) -> bool {
        self.playing.load(Ordering::SeqCst)
    }
    fn steam_open_url(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn restart_steam(&self) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn protons(&self) -> Vec<ProtonChoice> {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------------------------- world

struct World {
    tmp: tempfile::TempDir,
    web: Arc<Web>,
    games: Vec<CatalogueGame>,
    free: Arc<AtomicU64>,
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

impl World {
    /// The web server runs on the calling runtime.
    async fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let web = Arc::new(Web { dir: Mutex::new(tmp.path().join("out")), ..Web::default() });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        let app = Router::new().route("/{name}", axum::routing::get(serve)).with_state(web.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let public = publish::keygen(&tmp.path().join("key")).unwrap();
        let game = |slug: &'static str, name: &'static str| CatalogueGame {
            slug,
            name,
            folder: name,
            list_url: leak(format!("http://{at}/{slug}.json")),
            keys: Box::leak(Box::new([leak(public.clone())])),
        };
        World { games: vec![game("ours", "Ours"), game("other", "Other")], tmp, web, free: Arc::new(AtomicU64::new(100 << 30)) }
    }

    fn publish(&self, slug: &str, build: &str, seq: u64, data: &[u8]) {
        self.publish_for(&this_system(), slug, build, seq, data);
    }

    fn publish_for(&self, system: &str, slug: &str, build: &str, seq: u64, data: &[u8]) {
        let src = self.tmp.path().join("src").join(format!("{slug}-{build}"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("run"), format!("#!/bin/sh\n# {build}\n")).unwrap();
        std::fs::write(src.join("data.pck"), data).unwrap();
        let out = self.tmp.path().join("out");
        publish::cut(&Cut { game: slug, build, system, dir: &src, start: "run", level: 1 }, &out).unwrap();
        let key = publish::read_key(&self.tmp.path().join("key")).unwrap();
        publish::sign(&Sign { game: slug, name: slug, build, seq, news: "", published: "2026-12-29T00:00:00Z" }, &key, &out).unwrap();
    }

    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    fn dir(&self, folder: &str) -> PathBuf {
        self.home().join("Games").join(folder)
    }

    fn build(&self) -> Option<String> {
        installed::current(&self.dir("Ours")).map(|c| c.build)
    }

    /// A service on this world's files (call it again: grapple was restarted).
    fn service(&self, tweak: impl FnOnce(&mut Config)) -> (Downloads, Arc<TestHost>) {
        let home = self.home();
        let heroic = home.join(".config/heroic");
        std::fs::create_dir_all(&heroic).unwrap();
        let auth = EpicAuth::new(EpicApi { oauth_base: "http://127.0.0.1:9".into(), ..EpicApi::default() }, home.join("none.json")).unwrap();
        let mut c = Config::new(home.join("grapple/downloads.db"), heroic.join("legendary"), heroic, None, home, Arc::new(auth)).unwrap();
        assert!(c.games.is_empty(), "nothing is offered before it is published");
        let free = self.free.clone();
        c.engine.free_space = Arc::new(move |_| Ok(Space { free: free.load(Ordering::SeqCst), total: 1 << 40 }));
        c.first_update_check = Duration::from_secs(3600);
        c.emit_every = Duration::from_millis(50);
        c.games = self.games.clone();
        c.games_engine = Engine::new(Hosts::Loopback).unwrap();
        c.games_engine.retry_backoff = vec![Duration::from_millis(10)];
        c.games_first_check = Duration::from_secs(3600);
        tweak(&mut c);
        let host = Arc::new(TestHost::default());
        let dl = Downloads::new(c, host.clone()).unwrap();
        dl.start();
        (dl, host)
    }

    fn sent(&self) -> u64 {
        self.web.sent.swap(0, Ordering::SeqCst)
    }

    fn lists(&self) -> usize {
        self.web.lists.swap(0, Ordering::SeqCst)
    }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn speed(dl: &Downloads, bytes: u64) {
    let mut s = dl.settings_get();
    s.speed_limit_bytes = bytes;
    dl.settings_set(s).unwrap();
}

fn done(dl: &Downloads, id: &str) -> bool {
    dl.snapshot().done.iter().any(|i| i.game == id)
}

fn waiting(dl: &Downloads, id: &str) -> Option<DlItem> {
    let s = dl.snapshot();
    s.queued.into_iter().chain(s.updates).find(|i| i.game == id)
}

fn loading(dl: &Downloads, id: &str) -> bool {
    dl.snapshot().active.is_some_and(|a| a.game == id && a.state == DlState::Downloading && a.bytes_done > 0)
}

async fn installed_world(data: &[u8]) -> (World, Downloads, Arc<TestHost>) {
    let w = World::new().await;
    w.publish("ours", "0.1.1", 1, data);
    let (dl, host) = w.service(|_| {});
    dl.install_start(ID, GAMES).await.unwrap();
    until("the first install", || done(&dl, ID)).await;
    w.sent();
    w.lists();
    (w, dl, host)
}

// ---------------------------------------------------------------------------------------------- install

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installs_through_the_queue_and_uninstalls() {
    let w = World::new().await;
    let data = noise(1, 2 * MB);
    w.publish("ours", "0.1.1", 1, &data);
    let (dl, host) = w.service(|_| {});
    let plan = dl.install_plan(ID).await.unwrap();
    assert_eq!((plan.store, plan.protons.is_none()), (DlStore::Grapple, true));
    assert!(plan.size_bytes.unwrap() > 2 * MB as u64);
    assert!(plan.targets[0].is_default && plan.targets[0].enough && plan.targets[0].path == GAMES);
    assert!(dl.grapple_games().iter().all(|g| g.installed.is_none()));

    dl.install_start(ID, GAMES).await.unwrap();
    assert!(dl.install_start(ID, GAMES).await.is_err(), "not twice");
    until("install", || done(&dl, ID)).await;
    let d = dl.snapshot().done.remove(0);
    assert_eq!((d.name.as_str(), d.store, d.kind), ("Ours", DlStore::Grapple, DlKind::Install), "named by the catalogue");
    until("the app hears of it", || !host.installed.lock().unwrap().is_empty()).await;
    assert_eq!(*host.notified.lock().unwrap(), ["Ours"]);
    assert_eq!(host.changed.load(Ordering::SeqCst), 1);
    assert_eq!(dl.install_start(ID, GAMES).await.unwrap_err().to_string(), "already installed");

    // Known again after a restart.
    let (dl, host) = w.service(|_| {});
    let g = dl.grapple_games().remove(0);
    let (dir, cur) = g.installed.unwrap();
    assert_eq!((g.id.as_str(), dir.clone(), cur.build.as_str()), (ID, w.dir("Ours"), "0.1.1"));
    assert_eq!(std::fs::read(cur.build_dir(&dir).join("data.pck")).unwrap(), data);

    // Uninstalling leaves what is not grapple's.
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    dl.uninstall(ID).await.unwrap();
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    assert_eq!(host.changed.load(Ordering::SeqCst), 1);
    assert!(dl.grapple_games()[0].installed.is_none() && dl.uninstall(ID).await.is_err());
    // And that folder is not taken over now.
    assert!(dl.install_start(ID, GAMES).await.unwrap_err().to_string().contains("already used"));
    std::fs::remove_file(dir.join("notes.txt")).unwrap();
    dl.install_start(ID, GAMES).await.unwrap();
    until("installed again", || done(&dl, ID)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_at_a_time_with_pause_resume_and_stop() {
    let w = World::new().await;
    w.publish("ours", "0.1.1", 1, &noise(1, 3 * MB));
    w.publish("other", "1", 1, &noise(2, 3 * MB));
    let (dl, _) = w.service(|_| {});
    speed(&dl, MB as u64);
    dl.install_start(ID, GAMES).await.unwrap();
    dl.install_start(OTHER, GAMES).await.unwrap();
    until("the first runs", || loading(&dl, ID)).await;
    let o = waiting(&dl, OTHER).unwrap();
    assert!(o.state == DlState::Queued && o.can_pause && o.can_reorder && o.can_cancel);

    dl.pause(ID).await.unwrap();
    until("the second runs", || loading(&dl, OTHER)).await;
    let p = waiting(&dl, ID).unwrap();
    assert!(p.state == DlState::Paused && p.bytes_done > 0 && p.bytes_total.is_some());

    // Stopped while paused, and while running: nothing stays on disk.
    dl.cancel(ID).await.unwrap();
    assert!(waiting(&dl, ID).is_none() && !w.dir("Ours").exists());
    dl.cancel(OTHER).await.unwrap();
    until("the second is gone", || dl.snapshot().active.is_none() && waiting(&dl, OTHER).is_none()).await;
    assert!(!w.dir("Other").exists());

    // All paused, then on again.
    dl.install_start(ID, GAMES).await.unwrap();
    until("runs again", || loading(&dl, ID)).await;
    dl.pause_all(true).await.unwrap();
    until("nothing runs", || dl.snapshot().active.is_none()).await;
    speed(&dl, 0);
    dl.pause_all(false).await.unwrap();
    until("done", || done(&dl, ID)).await;
}

#[test]
fn goes_on_after_a_restart_with_what_is_there() {
    let rt = || tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let web = rt();
    let w = web.block_on(World::new());
    let data = noise(1, 6 * MB);
    w.publish("ours", "0.1.1", 1, &data);
    // The first grapple is killed in the middle.
    let first = rt();
    first.block_on(async {
        let (dl, _) = w.service(|_| {});
        speed(&dl, 3 * MB as u64);
        dl.install_start(ID, GAMES).await.unwrap();
        until("a part", || dl.snapshot().active.is_some_and(|a| a.bytes_done > 2 * MB as u64)).await;
    });
    first.shutdown_timeout(Duration::from_secs(5));
    assert_eq!(w.build(), None);
    w.sent();
    rt().block_on(async {
        let (dl, _) = w.service(|_| {});
        speed(&dl, 0);
        until("done", || done(&dl, ID)).await;
        assert_eq!(w.build().as_deref(), Some("0.1.1"));
        assert!(w.sent() < 4 * MB as u64 + 200_000, "only the rest");
        assert_eq!(std::fs::read(w.dir("Ours").join("builds/0.1.1/data.pck")).unwrap(), data);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_disk_is_said_before_anything_is_downloaded() {
    let w = World::new().await;
    w.publish("ours", "0.1.1", 1, &noise(1, MB));
    let (dl, _) = w.service(|_| {});
    w.free.store(100 << 20, Ordering::SeqCst);
    assert!(!dl.install_plan(ID).await.unwrap().targets[0].enough);
    dl.install_start(ID, GAMES).await.unwrap();
    until("the error", || waiting(&dl, ID).is_some_and(|i| i.state == DlState::Error)).await;
    assert_eq!(waiting(&dl, ID).unwrap().error.as_deref(), Some("Not enough space"));
    assert_eq!(w.sent(), 0);
    w.free.store(100 << 30, Ordering::SeqCst);
    dl.resume(ID).await.unwrap();
    until("done", || done(&dl, ID)).await;
}

// ---------------------------------------------------------------------------------------------- updates

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_newer_build_is_one_look_and_nothing_else() {
    let (w, dl, host) = installed_world(&noise(1, MB)).await;
    let changed = host.changed.load(Ordering::SeqCst);
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::UpToDate);
    assert_eq!(w.lists(), 1);
    // The same build signed again is no update either.
    w.publish("ours", "0.1.1", 2, &noise(1, MB));
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::UpToDate);
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!((w.lists(), w.sent()), (2, 0));
    assert!(waiting(&dl, ID).is_none() && dl.snapshot().active.is_none());
    assert_eq!(host.changed.load(Ordering::SeqCst), changed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn updates_by_itself_after_the_start_or_waits_when_asked_to() {
    let (w, dl, host) = installed_world(&noise(1, MB)).await;
    let mut s = dl.settings_get();
    s.auto_update = false;
    dl.settings_set(s.clone()).unwrap();
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::Available);
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start, "not automatic: the old one starts");
    assert_eq!(w.build().as_deref(), Some("0.1.1"));
    dl.update_now(ID).await.unwrap();
    until("updated", || w.build().as_deref() == Some("0.1.2")).await;
    until("listed", || done(&dl, ID)).await;
    assert_eq!(host.notified.lock().unwrap().len(), 1, "an update is not announced");
    assert_eq!(host.installed.lock().unwrap().len(), 1);

    s.auto_update = true;
    dl.settings_set(s).unwrap();
    w.publish("ours", "0.1.3", 3, &noise(3, MB));
    let (_dl, _) = w.service(|c| {
        c.games_first_check = Duration::from_millis(50);
        c.games_check_every = Duration::from_millis(300);
    });
    until("the check after the start", || w.build().as_deref() == Some("0.1.3")).await;
    w.publish("ours", "0.1.4", 4, &noise(4, MB));
    until("the regular check", || w.build().as_deref() == Some("0.1.4")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn play_waits_for_the_update_even_when_downloads_are_paused_or_a_game_runs() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    dl.pause_all(true).await.unwrap();
    dl.set_playing(true, false).await;
    w.publish("other", "1", 1, &noise(9, MB));
    dl.install_start(OTHER, GAMES).await.unwrap();
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(w.build().as_deref(), Some("0.1.2"), "updated before it starts");
    assert!(waiting(&dl, OTHER).is_some_and(|i| i.state == DlState::Queued), "the others still wait");
    assert!(dl.snapshot().paused_all);

    // It also goes before a download that runs, which then goes on.
    dl.set_playing(false, false).await;
    speed(&dl, MB as u64 / 2);
    dl.pause_all(false).await.unwrap();
    until("the other runs", || loading(&dl, OTHER)).await;
    w.publish("ours", "0.1.3", 3, &noise(2, MB));
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(w.build().as_deref(), Some("0.1.3"));
    speed(&dl, 0);
    until("the other is done", || done(&dl, OTHER)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_the_update_calls_the_start_off() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    speed(&dl, MB as u64);
    w.publish("ours", "0.1.2", 2, &noise(2, 4 * MB));
    for stop in ["pause", "cancel"] {
        let d = dl.clone();
        let start = tokio::spawn(async move { d.before_start(ID).await });
        until("it downloads", || loading(&dl, ID)).await;
        if stop == "pause" { dl.pause(ID).await.unwrap() } else { dl.cancel(ID).await.unwrap() }
        assert_eq!(start.await.unwrap(), BeforeStart::Stopped, "{stop}");
        assert_eq!(w.build().as_deref(), Some("0.1.1"));
    }
    assert!(!w.dir("Ours").join("staging").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trouble_with_the_update_never_keeps_a_game_from_starting() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    // The new build cannot be downloaded.
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    w.web.no_packs.store(true, Ordering::SeqCst);
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(waiting(&dl, ID).unwrap().state, DlState::Error);
    assert_eq!(w.build().as_deref(), Some("0.1.1"));

    // The server does not answer.
    let (dl, _) = w.service(|c| c.games_check_limit = Duration::from_millis(300));
    w.web.hang.store(true, Ordering::SeqCst);
    let t = Instant::now();
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert!((300..1500).contains(&t.elapsed().as_millis()), "{:?}", t.elapsed());

    // There is no server at all.
    let (dl, _) = w.service(|c| c.games.iter_mut().for_each(|g| g.list_url = "http://127.0.0.1:9/ours.json"));
    let t = Instant::now();
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    // Windows tries a closed port again for about two seconds; the limit on the check is three.
    let soon = Duration::from_secs(if cfg!(windows) { 4 } else { 1 });
    assert!(t.elapsed() < soon, "{:?}", t.elapsed());
    assert!(dl.check_update(ID).await.is_err());

    // Back again: the same press updates it.
    w.web.hang.store(false, Ordering::SeqCst);
    w.web.no_packs.store(false, Ordering::SeqCst);
    let (dl, _) = w.service(|_| {});
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(w.build().as_deref(), Some("0.1.2"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_published_in_the_middle_of_a_download_is_the_one_installed() {
    let w = World::new().await;
    let old = noise(1, 4 * MB);
    w.publish("ours", "0.1.1", 1, &old);
    let (dl, _) = w.service(|_| {});
    speed(&dl, 2 * MB as u64);
    dl.install_start(ID, GAMES).await.unwrap();
    until("a part", || dl.snapshot().active.is_some_and(|a| a.bytes_done > MB as u64)).await;
    let mut new = old.clone();
    new.extend(noise(2, 200_000));
    w.publish("ours", "0.1.2", 2, &new);
    std::fs::remove_file(w.tmp.path().join("out").join(format!("ours-0.1.1-{}.pack", this_system()))).unwrap();
    // The answers that already run would go on; a pause ends them.
    dl.pause(ID).await.unwrap();
    until("paused", || waiting(&dl, ID).is_some_and(|i| i.state == DlState::Paused)).await;
    speed(&dl, 0);
    w.sent();
    dl.resume(ID).await.unwrap();
    until("done", || done(&dl, ID)).await;
    assert_eq!(w.build().as_deref(), Some("0.1.2"));
    assert!(w.sent() < 3 * MB as u64 + 600_000, "the pieces that were here count");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_builds_go_once_the_new_one_works_but_never_during_a_download() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    let old = w.dir("Ours").join("builds/0.1.1");
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    dl.check_update(ID).await.unwrap();
    until("updated", || w.build().as_deref() == Some("0.1.2")).await;
    until("listed", || done(&dl, ID)).await;
    assert!(old.exists());
    speed(&dl, MB as u64);
    w.publish("ours", "0.1.3", 3, &noise(3, 3 * MB));
    dl.check_update(ID).await.unwrap();
    until("the next one runs", || loading(&dl, ID)).await;
    dl.clean_old_builds(ID).await;
    assert!(old.exists(), "not now");
    assert!(dl.uninstall(ID).await.is_err());
    speed(&dl, 0);
    until("updated again", || w.build().as_deref() == Some("0.1.3") && dl.snapshot().active.is_none()).await;
    dl.clean_old_builds(ID).await;
    let left: Vec<_> = std::fs::read_dir(w.dir("Ours").join("builds")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, ["0.1.3"]);
}

/// A file of the game was deleted: Play brings it back, though the build is the newest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_install_is_repaired_before_the_start() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    let find = |d: &Path| installed::current(d).map(|c| c.build_dir(d).join("data.pck")).unwrap();
    std::fs::remove_file(find(&w.dir("Ours"))).unwrap();
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(std::fs::read(find(&w.dir("Ours"))).unwrap(), noise(1, MB));
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::UpToDate);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_that_is_not_for_this_system_is_no_update() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    // An update for this system fails first and leaves a row.
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    w.web.no_packs.store(true, Ordering::SeqCst);
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::Failed);
    w.publish_for("somewhere-else", "ours", "0.1.3", 3, &noise(3, MB));
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::UpToDate);
    assert!(waiting(&dl, ID).is_none() && !w.dir("Ours").join("staging").exists());
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!((w.build().as_deref(), waiting(&dl, ID)), (Some("0.1.1"), None));
    assert_eq!(std::fs::read(w.dir("Ours").join("builds/0.1.1/data.pck")).unwrap(), noise(1, MB), "the game stays");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_build_is_not_offered_again_but_the_next_one_is() {
    let (w, dl, _) = installed_world(&noise(1, MB)).await;
    let mut s = dl.settings_get();
    s.auto_update = false;
    dl.settings_set(s).unwrap();
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::Available);
    dl.cancel(ID).await.unwrap();
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert!(waiting(&dl, ID).is_none());
    w.publish("ours", "0.1.3", 3, &noise(3, MB));
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert!(waiting(&dl, ID).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_that_cannot_connect_waits_and_the_game_starts() {
    let (w, _, _) = installed_world(&noise(1, MB)).await;
    let (dl, _) = w.service(|c| c.retry_waits = vec![Duration::from_millis(300)]);
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    w.web.busy.store(true, Ordering::SeqCst);
    assert_eq!(dl.before_start(ID).await, BeforeStart::Start);
    assert_eq!(w.build().as_deref(), Some("0.1.1"));
    assert_eq!(waiting(&dl, ID).unwrap().state, DlState::Queued);
    w.web.busy.store(false, Ordering::SeqCst);
    until("updated by itself", || w.build().as_deref() == Some("0.1.2")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_never_brings_a_game_back_whose_folder_is_gone() {
    let (w, dl, host) = installed_world(&noise(1, MB)).await;
    host.playing.store(true, Ordering::SeqCst);
    assert_eq!(dl.uninstall(ID).await.unwrap_err().to_string(), "Close the game first");
    assert!(w.build().is_some());
    let mut s = dl.settings_get();
    s.auto_update = false;
    dl.settings_set(s).unwrap();
    w.publish("ours", "0.1.2", 2, &noise(2, MB));
    assert_eq!(dl.check_update(ID).await.unwrap(), UpdateCheck::Available);
    std::fs::remove_dir_all(w.dir("Ours")).unwrap();
    dl.resume(ID).await.unwrap();
    until("the error", || waiting(&dl, ID).is_some_and(|i| i.error.as_deref() == Some("The game's folder is missing"))).await;
    assert!(!w.dir("Ours").exists());
    assert_eq!(w.sent(), 0);
}
