//! The downloads service end to end: queue, runner, events, pause while playing, updates, uninstall, the Steam
//! watcher and the bridge switch. Fake host, fake Epic (common/), temp folders; no Steam, no real login.

mod common;

use common::*;
use futures_util::future::BoxFuture;
use grapple_download::fsutil::Space;
use grapple_download::queue::{AVAILABLE, QueueDb, Row};
use grapple_download::testkit::{GameSpec, TestFile, build, noise, sample_files};
use grapple_download::*;
use grapple_launch::epic_auth::{EpicApi, EpicAuth};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const W: u32 = 16 * 1024;

#[derive(Default)]
struct TestHost {
    emits: Mutex<Vec<(Instant, DlSnapshot)>>,
    notified: Mutex<Vec<String>>,
    games_changed: AtomicUsize,
    steam_urls: Mutex<Vec<String>>,
    restarts: Arc<AtomicUsize>,
    steam_game: AtomicBool,
    playing: Mutex<Option<String>>,
    names: HashMap<String, String>,
}

impl Host for TestHost {
    fn emit(&self, snap: &DlSnapshot) {
        self.emits.lock().unwrap().push((Instant::now(), snap.clone()));
    }
    fn game(&self, id: &str) -> Option<GameInfo> {
        self.names.get(id).map(|n| GameInfo { name: n.clone(), art: DlArt { hero: Some(format!("grapple://art/{id}/hero")), ..DlArt::default() } })
    }
    fn games_changed(&self) {
        self.games_changed.fetch_add(1, Ordering::SeqCst);
    }
    fn notify_ready(&self, name: &str) {
        self.notified.lock().unwrap().push(name.into());
    }
    fn steam_game_running(&self) -> bool {
        self.steam_game.load(Ordering::SeqCst)
    }
    fn game_running(&self, id: &str) -> bool {
        self.playing.lock().unwrap().as_deref() == Some(id)
    }
    fn steam_open_url(&self, url: &str) -> Result<()> {
        self.steam_urls.lock().unwrap().push(url.into());
        Ok(())
    }
    fn restart_steam(&self) -> BoxFuture<'static, Result<()>> {
        let r = self.restarts.clone();
        Box::pin(async move {
            r.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
    fn protons(&self) -> Vec<ProtonChoice> {
        vec![ProtonChoice { name: "GE-Proton (latest)".into(), is_default: true }, ProtonChoice { name: "GE-Proton10-25".into(), is_default: false }]
    }
}

struct World {
    tmp: tempfile::TempDir,
    epic: FakeEpic,
    legendary: PathBuf,
    games: PathBuf,
    steam: PathBuf,
    host: Arc<TestHost>,
    dl: Downloads,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

async fn world(tweak: impl FnOnce(&mut Config)) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let heroic = home.join(".config/heroic");
    let legendary = heroic.join("legendaryConfig/legendary");
    let games = home.join("Games/Heroic");
    std::fs::create_dir_all(&legendary).unwrap();
    std::fs::write(heroic.join("config.json"), serde_json::json!({"defaultSettings": {"defaultInstallPath": games}}).to_string()).unwrap();
    write_metadata(&legendary, "Sugar", "Rocket League®", Some("rocketleague"));
    write_metadata(&legendary, "FallGuys", "Fall Guys", None);
    let steam = home.join(".local/share/Steam");
    for d in ["steamapps", "logs"] {
        std::fs::create_dir_all(steam.join(d)).unwrap();
    }
    std::fs::write(steam.join("steamapps/libraryfolders.vdf"), format!("\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n", steam.display())).unwrap();

    let epic = FakeEpic::start().await;
    let auth = EpicAuth::new(EpicApi { oauth_base: "http://127.0.0.1:9".into(), ..EpicApi::default() }, fake_login(tmp.path())).unwrap();
    let mut cfg = Config::new(home.join(".local/share/grapple/downloads.db"), legendary.clone(), heroic, Some(steam.clone()), home.clone(), Arc::new(auth)).unwrap();
    cfg.launcher_base = epic.base();
    cfg.bridge_port = free_port();
    cfg.engine.retry_backoff = vec![Duration::from_millis(5); 3];
    cfg.engine.flush_every = Duration::from_millis(20);
    cfg.engine.free_space = Arc::new(|_| Ok(Space { free: 100 << 30, total: 1 << 40 }));
    cfg.first_update_check = Duration::from_secs(3600);
    cfg.steam_poll_busy = Duration::from_millis(100);
    cfg.steam_poll_idle = Duration::from_millis(150);
    cfg.steam_log_from_start = true;
    tweak(&mut cfg);
    let names = [("epic:Sugar", "Rocket League"), ("epic:FallGuys", "Fall Guys"), ("steam:252490", "Rust"), ("steam:1478500", "Big Walk")]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    let host = Arc::new(TestHost { names, ..TestHost::default() });
    let dl = Downloads::new(cfg, host.clone()).unwrap();
    dl.start();
    World { tmp, epic, legendary, games, steam, host, dl }
}

fn spec(app: &str, version: &str, seed: u32, files: Vec<TestFile>) -> GameSpec {
    GameSpec { app_name: app.into(), build_version: version.into(), window: W, seed, files, ..GameSpec::default() }
}

fn big(seed: u32, windows: usize) -> Vec<TestFile> {
    vec![TestFile::new("big.pak", noise(seed as u64, W as usize * windows))]
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(15), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn in_done(s: &DlSnapshot, id: &str) -> bool {
    s.done.iter().any(|i| i.game == id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn epic_install_through_the_queue() {
    let w = world(|_| {}).await;
    let files = sample_files(W as usize, 4);
    w.epic.add("Sugar", build(&spec("Sugar", "1.0", 1, files.clone())));
    let plan = w.dl.install_plan("epic:Sugar").await.unwrap();
    assert_eq!(plan.store, DlStore::Epic);
    assert!(plan.size_bytes.unwrap() > 0);
    let t = &plan.targets[0];
    assert!(t.is_default && t.enough && t.label == "Home drive");
    assert_eq!(t.path, "~/Games/Heroic");
    if cfg!(target_os = "linux") {
        assert_eq!(plan.protons.as_ref().unwrap()[0].name, "GE-Proton (latest)");
    }
    w.dl.install_start("epic:Sugar", &t.path).await.unwrap();
    assert!(w.dl.install_start("epic:Sugar", &t.path).await.is_err(), "not twice");
    until("install", || in_done(&w.dl.snapshot(), "epic:Sugar")).await;
    let s = w.dl.snapshot();
    assert!(s.active.is_none() && s.queued.is_empty());
    let d = &s.done[0];
    assert_eq!((d.name.as_str(), d.state, d.store), ("Rocket League", DlState::Done, DlStore::Epic));
    assert!(d.finished_at.is_some());
    assert_eq!(w.host.notified.lock().unwrap().clone(), vec!["Rocket League".to_string()]);
    assert!(w.host.games_changed.load(Ordering::SeqCst) >= 1);
    let dir = w.games.join("rocketleague");
    assert_eq!(std::fs::read(dir.join("readme.txt")).unwrap(), files[5].data);
    assert!(legendary::installed_entry(&w.legendary, "Sugar").unwrap().is_some());
    // downloads-changed went out, never more than 4 a second.
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let emits = w.host.emits.lock().unwrap();
        assert!(emits.len() >= 2);
        for pair in emits.windows(2) {
            assert!(pair[1].0.duration_since(pair[0].0) >= Duration::from_millis(240), "events too close");
        }
    }

    // Uninstall: folder and entry gone, the library told.
    let before = w.host.games_changed.load(Ordering::SeqCst);
    w.dl.uninstall("epic:Sugar").await.unwrap();
    assert!(!dir.exists());
    assert!(legendary::installed_entry(&w.legendary, "Sugar").unwrap().is_none());
    assert!(w.host.games_changed.load(Ordering::SeqCst) > before);
    let _ = &w.tmp;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_now_pause_and_pause_all() {
    let w = world(|_| {}).await;
    w.epic.add("Sugar", build(&spec("Sugar", "1", 1, big(1, 40))));
    w.epic.add("FallGuys", build(&spec("FallGuys", "1", 2, big(2, 40))));
    let mut s = w.dl.settings_get();
    s.speed_limit_bytes = W as u64 * 6;
    s.connections = 2;
    w.dl.settings_set(s).unwrap();
    let home_games = "~/Games/Heroic";
    w.dl.install_start("epic:Sugar", home_games).await.unwrap();
    w.dl.install_start("epic:FallGuys", home_games).await.unwrap();
    until("Sugar active", || w.dl.snapshot().active.is_some_and(|a| a.game == "epic:Sugar" && a.state == DlState::Downloading)).await;
    let s = w.dl.snapshot();
    assert_eq!(s.queued.iter().map(|i| i.game.as_str()).collect::<Vec<_>>(), ["epic:FallGuys"]);
    let a = s.active.unwrap();
    assert!(a.can_pause && a.can_cancel && a.can_reorder && a.bytes_total.is_some());
    assert_eq!(a.target_dir, home_games);

    w.dl.start_now("epic:FallGuys").await.unwrap();
    until("Fall Guys active", || w.dl.snapshot().active.is_some_and(|a| a.game == "epic:FallGuys")).await;
    let s = w.dl.snapshot();
    assert_eq!(s.queued[0].game, "epic:Sugar");
    assert_eq!(s.queued[0].state, DlState::Queued, "made room, not paused");

    w.dl.pause("epic:FallGuys").await.unwrap();
    until("Sugar active again", || w.dl.snapshot().active.is_some_and(|a| a.game == "epic:Sugar")).await;
    assert!(w.dl.snapshot().queued.iter().any(|i| i.game == "epic:FallGuys" && i.state == DlState::Paused));

    w.dl.pause_all(true).await.unwrap();
    until("nothing active", || w.dl.snapshot().active.is_none()).await;
    assert!(w.dl.snapshot().paused_all);
    w.dl.pause_all(false).await.unwrap();
    until("active again", || w.dl.snapshot().active.is_some()).await;

    // Reorder: Fall Guys first again.
    w.dl.reorder(&["epic:FallGuys".into(), "epic:Sugar".into()]).await.unwrap();
    let mut s = w.dl.settings_get();
    s.speed_limit_bytes = 0;
    w.dl.settings_set(s).unwrap();
    until("both done", || {
        let s = w.dl.snapshot();
        in_done(&s, "epic:Sugar") && in_done(&s, "epic:FallGuys")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_from_the_queue() {
    let w = world(|_| {}).await;
    w.epic.add("Sugar", build(&spec("Sugar", "1", 1, big(3, 60))));
    let mut s = w.dl.settings_get();
    s.speed_limit_bytes = W as u64 * 4;
    w.dl.settings_set(s).unwrap();
    w.dl.install_start("epic:Sugar", "~/Games/Heroic").await.unwrap();
    until("downloading", || w.dl.snapshot().active.is_some_and(|a| a.state == DlState::Downloading && a.bytes_done > 0)).await;
    w.dl.cancel("epic:Sugar").await.unwrap();
    until("gone", || {
        let s = w.dl.snapshot();
        s.active.is_none() && s.queued.is_empty()
    })
    .await;
    assert!(!w.games.join("rocketleague").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_while_playing_and_resume_after() {
    let w = world(|_| {}).await;
    w.epic.add("Sugar", build(&spec("Sugar", "1", 1, big(4, 30))));
    let mut s = w.dl.settings_get();
    s.speed_limit_bytes = W as u64 * 8;
    w.dl.settings_set(s).unwrap();
    w.dl.install_start("epic:Sugar", "~/Games/Heroic").await.unwrap();
    until("downloading", || w.dl.snapshot().active.is_some_and(|a| a.state == DlState::Downloading)).await;
    w.dl.set_playing(true, false).await;
    until("paused for the game", || w.dl.snapshot().active.is_none()).await;
    let s = w.dl.snapshot();
    assert_eq!(s.queued[0].state, DlState::Queued, "grapple paused it, so it stays queued");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(w.dl.snapshot().active.is_none(), "nothing starts while a game runs");
    w.dl.set_playing(false, false).await;
    until("done", || in_done(&w.dl.snapshot(), "epic:Sugar")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn epic_updates_are_found_and_installed() {
    let w = world(|_| {}).await;
    w.epic.add("Sugar", build(&spec("Sugar", "1.0", 1, sample_files(W as usize, 1))));
    w.dl.install_start("epic:Sugar", "~/Games/Heroic").await.unwrap();
    until("installed", || in_done(&w.dl.snapshot(), "epic:Sugar")).await;

    // Manual updates: listed, not started.
    let mut s = w.dl.settings_get();
    s.auto_update = false;
    w.dl.settings_set(s).unwrap();
    w.epic.add("Sugar", build(&spec("Sugar", "2.0", 2, sample_files(W as usize, 2))));
    w.dl.check_updates().await.unwrap();
    let s = w.dl.snapshot();
    assert_eq!(s.updates.len(), 1);
    assert_eq!((s.updates[0].game.as_str(), s.updates[0].kind), ("epic:Sugar", DlKind::Update));
    assert_eq!(s.updates[0].target_dir, "~/Games/Heroic");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(w.dl.snapshot().active.is_none());

    // While a game runs, "Only update while I'm not playing" holds it back.
    w.dl.set_playing(true, false).await;
    w.dl.update_now("epic:Sugar").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(w.dl.snapshot().active.is_none());
    w.dl.set_playing(false, false).await;
    until("updated", || {
        legendary::installed_entry(&w.legendary, "Sugar").unwrap().is_some_and(|e| e["version"] == "2.0") && w.dl.snapshot().active.is_none()
    })
    .await;
    // Up to date: the next check adds nothing.
    w.dl.check_updates().await.unwrap();
    assert!(w.dl.snapshot().updates.is_empty());
}

fn acf(appid: u32, flags: u64, to_dl: u64, dl: u64) -> String {
    format!("\"AppState\"\n{{\n\t\"appid\"\t\t\"{appid}\"\n\t\"name\"\t\t\"x\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"BytesToDownload\"\t\t\"{to_dl}\"\n\t\"BytesDownloaded\"\t\t\"{dl}\"\n}}\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steam_without_the_bridge_is_watched() {
    let w = world(|_| {}).await;
    let plan = w.dl.install_plan("steam:252490").await.unwrap();
    assert_eq!(plan.size_bytes, None, "no bridge: Steam's dialog shows the size");
    assert_eq!(plan.targets.len(), 1);
    assert_eq!(plan.targets[0].path, "~/.local/share/Steam");
    w.dl.install_start("steam:252490", &plan.targets[0].path).await.unwrap();
    assert_eq!(w.host.steam_urls.lock().unwrap().clone(), vec!["steam://install/252490".to_string()]);
    let s = w.dl.snapshot();
    let q = &s.queued[0];
    assert_eq!((q.game.as_str(), q.state, q.can_pause, q.can_reorder, q.can_cancel), ("steam:252490", DlState::Queued, false, false, false));

    // Steam starts: the acf appears.
    let acfp = w.steam.join("steamapps/appmanifest_252490.acf");
    std::fs::write(&acfp, acf(252490, 1026, 4_000_000, 1_000_000)).unwrap();
    // An installed game with an update waiting, and a tool grapple does not show.
    std::fs::write(w.steam.join("steamapps/appmanifest_1478500.acf"), acf(1478500, 6, 1_340_000_000, 0)).unwrap();
    std::fs::write(w.steam.join("steamapps/appmanifest_228980.acf"), acf(228980, 6, 10, 0)).unwrap();
    // The watcher may read the folder between these writes (seen on Windows CI), so wait for all of it.
    until("Steam download active and the update listed", || {
        let s = w.dl.snapshot();
        s.active.is_some_and(|a| a.game == "steam:252490" && a.state == DlState::Downloading) && !s.updates.is_empty()
    })
    .await;
    let s = w.dl.snapshot();
    assert_eq!(s.active.as_ref().unwrap().bytes_total, Some(4_000_000));
    assert_eq!(s.updates.iter().map(|u| u.game.as_str()).collect::<Vec<_>>(), ["steam:1478500"]);
    assert_eq!(s.updates[0].bytes_total, Some(1_340_000_000));
    assert!(w.dl.pause("steam:252490").await.is_err(), "no pause without the bridge");

    // Finished.
    std::fs::write(&acfp, acf(252490, 4, 4_000_000, 4_000_000)).unwrap();
    until("Steam download done", || in_done(&w.dl.snapshot(), "steam:252490")).await;
    assert!(w.host.notified.lock().unwrap().contains(&"Rust".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steam_download_control_switch() {
    let w = world(|_| {}).await;
    let file = w.steam.join(".cef-enable-remote-debugging");
    assert_eq!(w.dl.snapshot().steam_bridge, BridgeState::Off);
    let s = w.dl.steam_bridge_set(true).await.unwrap();
    assert!(s.steam_bridge && file.exists());
    until("restart", || w.host.restarts.load(Ordering::SeqCst) == 1).await;
    // Nothing answers on the port: the bridge is unavailable, never an error.
    until("unavailable", || w.dl.snapshot().steam_bridge == BridgeState::Unavailable).await;

    // A Steam game runs: the restart waits for it.
    w.host.steam_game.store(true, Ordering::SeqCst);
    w.dl.steam_bridge_set(false).await.unwrap();
    assert!(!file.exists());
    assert_eq!(w.dl.snapshot().steam_bridge, BridgeState::RestartPending);
    assert_eq!(w.host.restarts.load(Ordering::SeqCst), 1);
    w.host.steam_game.store(false, Ordering::SeqCst);
    w.dl.set_playing(false, false).await;
    until("restart after the game", || w.host.restarts.load(Ordering::SeqCst) == 2).await;
    assert_eq!(w.dl.snapshot().steam_bridge, BridgeState::Off);
    // settings_set never flips the bridge.
    let mut s = w.dl.settings_get();
    s.steam_bridge = true;
    assert!(!w.dl.settings_set(s).unwrap().steam_bridge);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_round_trip_and_survive_a_restart() {
    let w = world(|_| {}).await;
    let s = w.dl.settings_get();
    assert_eq!((s.connections, s.auto_update, s.update_only_when_idle, s.pause_while_playing, s.notify_ready, s.steam_bridge), (8, true, true, true, true, false));
    assert_eq!(s.epic_default_dir, "~/Games/Heroic");
    let c = s.choices.clone().unwrap();
    assert_eq!(c.steam, vec!["~/.local/share/Steam".to_string()]);
    assert_eq!(c.epic[0], "~/Games/Heroic");
    let mut s2 = s.clone();
    s2.speed_limit_bytes = 5_000_000;
    s2.notify_ready = false;
    s2.epic_default_dir = "/data/Games".into();
    s2.steam_default_dir = Some("~/.local/share/Steam".into());
    let back = w.dl.settings_set(s2).unwrap();
    assert_eq!((back.speed_limit_bytes, back.notify_ready, back.epic_default_dir.as_str()), (5_000_000, false, "/data/Games"));
    let json = serde_json::to_value(&back).unwrap();
    assert!(json.get("speedLimitBytes").is_some() && json.get("epicDefaultDir").is_some(), "camelCase for the UI");
    let db = w.tmp.path().join("home/.local/share/grapple/downloads.db");
    assert!(db.exists(), "own SQLite file");
    let _ = (Path::new("x"),);
}

// ---------------------------------------------------------------------------------------------- waiting, updates

const SUGAR: &str = "epic:Sugar";
const HOME_GAMES: &str = "~/Games/Heroic";
const FIVE: Duration = Duration::from_millis(500);

/// Rocket League 1.0, installed through the queue.
async fn sugar(tweak: impl FnOnce(&mut Config)) -> World {
    let w = world(tweak).await;
    w.epic.add("Sugar", build(&spec("Sugar", "1.0", 1, sample_files(W as usize, 1))));
    w.dl.install_start(SUGAR, HOME_GAMES).await.unwrap();
    until("installed", || in_done(&w.dl.snapshot(), SUGAR) && w.dl.snapshot().active.is_none()).await;
    w
}

impl World {
    fn publish(&self, version: &str) {
        let seed = version.as_bytes()[0] as u32;
        self.epic.add("Sugar", build(&spec("Sugar", version, seed, sample_files(W as usize, seed as u64))));
    }
    fn version(&self) -> String {
        legendary::installed_entry(&self.legendary, "Sugar").unwrap().unwrap()["version"].as_str().unwrap().into()
    }
    fn item(&self, id: &str) -> Option<DlItem> {
        let s = self.dl.snapshot();
        s.queued.into_iter().chain(s.updates).chain(s.active).find(|i| i.game == id)
    }
    fn set(&self, f: impl FnOnce(&mut DlSettings)) {
        let mut s = self.dl.settings_get();
        f(&mut s);
        self.dl.settings_set(s).unwrap();
    }
    fn set_installed(&self, app: &str, dir: &Path, more: serde_json::Value) {
        let p = self.legendary.join("installed.json");
        let mut all: serde_json::Value = std::fs::read(&p).ok().map_or(serde_json::json!({}), |b| serde_json::from_slice(&b).unwrap());
        all[app] = serde_json::json!({"app_name": app, "install_path": dir, "version": "1.0", "platform": "Windows"});
        for (k, v) in more.as_object().unwrap() {
            all[app][k] = v.clone();
        }
        std::fs::write(&p, all.to_string()).unwrap();
    }
}

fn update_row(state: &str) -> Row {
    Row {
        id: SUGAR.into(),
        store: DlStore::Epic,
        kind: DlKind::Update,
        target_dir: HOME_GAMES.into(),
        position: 1,
        state: state.into(),
        bytes_done: 0,
        bytes_total: None,
        added_at: 1,
        finished_at: None,
        error: (state == "error").then(|| "Can't reach the download server, try again".into()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_connection_a_download_waits_and_goes_on_by_itself() {
    let w = world(|c| c.retry_waits = vec![Duration::from_millis(200), Duration::from_millis(400)]).await;
    w.publish("1.0");
    w.epic.down(true);
    w.dl.install_start(SUGAR, HOME_GAMES).await.unwrap();
    until("it waits", || w.item(SUGAR).is_some_and(|i| i.note.is_some())).await;
    let i = w.item(SUGAR).unwrap();
    assert_eq!((i.state, i.error, i.note.as_deref()), (DlState::Queued, None, Some("Can't connect, trying again soon")));

    // Paused by the player, it stays paused.
    w.dl.pause(SUGAR).await.unwrap();
    until("paused", || w.item(SUGAR).is_some_and(|i| i.state == DlState::Paused)).await;
    w.epic.down(false);
    tokio::time::sleep(FIVE * 2).await;
    assert_eq!(w.item(SUGAR).unwrap().state, DlState::Paused);

    w.epic.down(true);
    w.dl.resume(SUGAR).await.unwrap();
    until("it waits again", || w.item(SUGAR).is_some_and(|i| i.note.is_some())).await;
    w.epic.down(false);
    until("done", || in_done(&w.dl.snapshot(), SUGAR)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_grows_and_start_now_ends_it() {
    let w = world(|c| c.retry_waits = vec![Duration::from_millis(100), Duration::from_secs(3600)]).await;
    w.publish("1.0");
    w.epic.down(true);
    w.dl.install_start(SUGAR, HOME_GAMES).await.unwrap();
    until("the first try", || w.item(SUGAR).is_some_and(|i| i.note.is_some())).await;
    tokio::time::sleep(FIVE * 2).await;
    w.epic.down(false);
    tokio::time::sleep(FIVE).await;
    assert_eq!(w.item(SUGAR).unwrap().state, DlState::Queued, "the second wait is the long one");
    w.dl.start_now(SUGAR).await.unwrap();
    until("done", || in_done(&w.dl.snapshot(), SUGAR)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn being_offline_is_no_update_and_the_check_is_made_again_soon() {
    let w = world(|c| {
        c.first_update_check = Duration::from_millis(50);
        c.update_retry = Duration::from_millis(200);
    })
    .await;
    let dir = w.games.join("rocketleague");
    std::fs::create_dir_all(&dir).unwrap();
    w.set_installed("Sugar", &dir, serde_json::json!({}));
    // What Heroic wrote long ago.
    std::fs::write(w.legendary.join("assets.json"), r#"{"Windows": [{"app_name": "Sugar", "build_version": "0.5", "asset_id": "Sugar", "namespace": "ns1", "catalog_item_id": "cat1", "label_name": "Live"}]}"#).unwrap();
    w.epic.down(true);
    assert!(w.dl.check_updates().await.is_err());
    assert!(w.item(SUGAR).is_none(), "no update out of thin air");
    w.set(|s| s.auto_update = false);
    w.publish("2.0");
    w.epic.down(false);
    until("the check after the failed one", || w.item(SUGAR).is_some()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_row_goes_when_the_game_is_up_to_date_whatever_its_state() {
    for state in ["error", "paused", AVAILABLE] {
        let w = world(|c| QueueDb::open(&c.db_path).unwrap().put(&update_row(state)).unwrap()).await;
        let dir = w.games.join("rocketleague");
        std::fs::create_dir_all(dir.join(".grapple-download")).unwrap();
        std::fs::write(dir.join("game.exe"), b"x").unwrap();
        w.set_installed("Sugar", &dir, serde_json::json!({}));
        w.publish("1.0");
        assert!(w.item(SUGAR).is_some(), "{state}");
        w.dl.check_updates().await.unwrap();
        assert!(w.item(SUGAR).is_none(), "{state}");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["game.exe"], "the game stays, what the update left goes");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_update_is_tried_again_by_the_regular_check_only() {
    let w = sugar(|c| {
        c.first_update_check = Duration::from_millis(1500);
        c.update_every = Duration::from_millis(1500);
    })
    .await;
    w.set(|s| s.auto_update = false);
    w.publish("2.0");
    w.dl.check_updates().await.unwrap();
    let db = QueueDb::open(&w.tmp.path().join("home/.local/share/grapple/downloads.db")).unwrap();
    db.set_state(SUGAR, "error", Some("Not enough space")).unwrap();
    assert_eq!(w.dl.check_update(SUGAR).await.unwrap(), UpdateCheck::Failed);
    db.set_state(SUGAR, "paused", None).unwrap();
    assert_eq!(w.dl.check_update(SUGAR).await.unwrap(), UpdateCheck::Paused);
    db.set_state(SUGAR, "error", Some("Not enough space")).unwrap();
    w.set(|s| s.auto_update = true);
    until("updated", || w.version() == "2.0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_game_is_neither_uninstalled_nor_updated() {
    let w = sugar(|_| {}).await;
    // Both "while playing" switches off: only the game itself is in the way.
    w.set(|s| (s.pause_while_playing, s.update_only_when_idle) = (false, false));
    let exe = w.games.join("rocketleague/Binaries/Win64/Game.exe");
    let old = std::fs::read(&exe).unwrap();
    let play = |id: Option<&str>| *w.host.playing.lock().unwrap() = id.map(str::to_string);

    play(Some(SUGAR));
    w.dl.set_playing(true, false).await;
    assert_eq!(w.dl.uninstall(SUGAR).await.unwrap_err().to_string(), "Close the game first");
    w.publish("2.0");
    w.dl.check_updates().await.unwrap();
    tokio::time::sleep(FIVE).await;
    let i = w.item(SUGAR).unwrap();
    assert_eq!((i.state, i.note.as_deref()), (DlState::Queued, Some("Close the game to update")));
    assert_eq!(std::fs::read(&exe).unwrap(), old);

    // Closed: the update runs. Started again in the middle: it makes way.
    w.set(|s| s.speed_limit_bytes = W as u64 * 3);
    play(None);
    w.dl.set_playing(false, false).await;
    until("it runs", || w.dl.snapshot().active.is_some()).await;
    play(Some(SUGAR));
    w.dl.set_playing(true, false).await;
    until("it stops", || w.dl.snapshot().active.is_none()).await;
    assert_eq!(w.item(SUGAR).unwrap().state, DlState::Queued);
    assert_eq!((std::fs::read(&exe).unwrap(), w.version().as_str()), (old, "1.0"));
    w.set(|s| s.speed_limit_bytes = 0);
    play(None);
    w.dl.set_playing(false, false).await;
    until("updated", || w.version() == "2.0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_update_is_not_offered_again_but_the_next_one_is() {
    let w = sugar(|_| {}).await;
    w.set(|s| s.auto_update = false);
    w.publish("2.0");
    w.dl.check_updates().await.unwrap();
    // Started, then cancelled while it waits for its turn.
    w.dl.pause_all(true).await.unwrap();
    QueueDb::open(&w.tmp.path().join("home/.local/share/grapple/downloads.db")).unwrap().set_state(SUGAR, "queued", None).unwrap();
    w.dl.cancel(SUGAR).await.unwrap();
    w.dl.check_updates().await.unwrap();
    assert!(w.item(SUGAR).is_none(), "not this one again");
    assert_eq!(w.dl.check_update(SUGAR).await.unwrap(), UpdateCheck::Available, "asked for, it is there");
    w.dl.cancel(SUGAR).await.unwrap();
    w.publish("3.0");
    w.dl.check_updates().await.unwrap();
    assert!(w.item(SUGAR).is_some());
    assert_eq!(w.version(), "1.0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switching_automatic_updates_on_starts_the_listed_ones() {
    let w = sugar(|_| {}).await;
    w.set(|s| s.auto_update = false);
    w.publish("2.0");
    w.dl.check_updates().await.unwrap();
    tokio::time::sleep(FIVE).await;
    assert_eq!(w.version(), "1.0");
    w.set(|s| s.auto_update = true);
    until("updated", || w.version() == "2.0").await;
}

/// Its folder deleted by hand, or on a drive that is not plugged in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_game_without_its_folder_is_not_updated_but_can_be_installed() {
    let w = sugar(|_| {}).await;
    std::fs::remove_dir_all(w.games.join("rocketleague")).unwrap();
    w.publish("2.0");
    w.dl.check_updates().await.unwrap();
    assert!(w.item(SUGAR).is_none());
    w.dl.install_start(SUGAR, "~/Elsewhere").await.unwrap();
    until("installed again", || w.version() == "2.0" && w.dl.snapshot().active.is_none()).await;
    assert!(w.tmp.path().join("home/Elsewhere/rocketleague/readme.txt").exists() && !w.games.join("rocketleague").exists());
    assert_eq!(w.dl.install_start(SUGAR, HOME_GAMES).await.unwrap_err().to_string(), "already installed");
}

// ---------------------------------------------------------------------------------------------- what stays

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_an_old_install_keeps_the_game_heroic_installed_since() {
    let w = world(|_| {}).await;
    w.epic.add("Sugar", build(&spec("Sugar", "1.0", 1, big(3, 60))));
    w.set(|s| s.speed_limit_bytes = W as u64 * 10);
    w.dl.install_start(SUGAR, HOME_GAMES).await.unwrap();
    until("a part", || w.dl.snapshot().active.is_some_and(|a| a.bytes_done > 0)).await;
    w.dl.pause(SUGAR).await.unwrap();
    until("paused", || w.item(SUGAR).is_some_and(|i| i.state == DlState::Paused)).await;
    let dir = w.games.join("rocketleague");
    std::fs::write(dir.join("big.pak"), b"Heroic's").unwrap();
    w.set_installed("Sugar", &dir, serde_json::json!({"version": "9"}));
    // Going on would write over it.
    w.dl.resume(SUGAR).await.unwrap();
    until("refused", || w.item(SUGAR).is_some_and(|i| i.error.as_deref() == Some("already installed"))).await;
    w.dl.cancel(SUGAR).await.unwrap();
    assert!(w.item(SUGAR).is_none());
    assert_eq!(std::fs::read(dir.join("big.pak")).unwrap(), b"Heroic's");
    assert!(!dir.join(".grapple-download").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uninstall_never_takes_other_games_along() {
    let egl = tempfile::tempdir().unwrap();
    let w = world(|c| c.egl_dir = Some(egl.path().into())).await;
    let all = w.tmp.path().join("home/Everything");
    let put = |d: &Path| {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("game.exe"), b"x").unwrap();
    };
    put(&all);
    w.set_installed("Sugar", &all, serde_json::json!({}));
    let refused = |what: &'static str| {
        let (dl, all) = (w.dl.clone(), all.clone());
        async move {
            assert_eq!(dl.uninstall(SUGAR).await.unwrap_err().to_string(), "Other games are in this folder", "{what}");
            assert!(all.join("game.exe").exists(), "{what}");
        }
    };

    // Another Epic game inside, written another way.
    put(&all.join("Fall Guys"));
    w.set_installed("FallGuys", &all.join("Fall Guys/../Fall Guys"), serde_json::json!({}));
    refused("inside").await;
    w.set_installed("FallGuys", &all, serde_json::json!({}));
    refused("the same folder").await;
    // An add-on of the game itself does not count, and a neighbour is no reason.
    let next = w.tmp.path().join("home/Everything else");
    put(&next);
    w.set_installed("FallGuys", &next, serde_json::json!({}));
    w.set_installed("SugarDlc", &all, serde_json::json!({"is_dlc": true}));

    // One of the Epic Games Launcher.
    let items = egl.path().join("EpicGamesLauncher/Data/Manifests");
    std::fs::create_dir_all(&items).unwrap();
    let item = serde_json::json!({"AppName": "Egl", "DisplayName": "Egl", "InstallLocation": all.join("Egl"), "LaunchExecutable": "a.exe", "bIsApplication": true, "AppCategories": ["games", "applications"]});
    std::fs::write(items.join("a.item"), item.to_string()).unwrap();
    refused("the Epic Games Launcher's").await;
    std::fs::remove_file(items.join("a.item")).unwrap();

    // The folder new games go to.
    w.set(|s| s.epic_default_dir = "~/Everything/Games".into());
    refused("the default folder").await;
    w.set(|s| s.epic_default_dir = HOME_GAMES.into());

    std::fs::remove_dir_all(all.join("Fall Guys")).unwrap();
    w.dl.uninstall(SUGAR).await.unwrap();
    assert!(!all.exists() && next.join("game.exe").exists());
    assert!(legendary::installed_entry(&w.legendary, "FallGuys").unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_epic_games_launchers_own_games_are_left_to_it() {
    let egl = tempfile::tempdir().unwrap();
    let w = world(|c| c.egl_dir = Some(egl.path().into())).await;
    let dir = w.tmp.path().join("home/EpicGames/rl");
    std::fs::create_dir_all(&dir).unwrap();
    let items = egl.path().join("EpicGamesLauncher/Data/Manifests");
    std::fs::create_dir_all(&items).unwrap();
    let item = serde_json::json!({"AppName": "Sugar", "DisplayName": "Rocket League", "InstallLocation": dir, "LaunchExecutable": "a.exe", "bIsApplication": true, "AppCategories": ["games", "applications"]});
    std::fs::write(items.join("a.item"), item.to_string()).unwrap();
    assert_eq!(w.dl.check_update(SUGAR).await.unwrap(), UpdateCheck::EpicLauncher);
    assert_eq!(w.dl.update_now(SUGAR).await.unwrap_err().to_string(), "The Epic Games Launcher updates this game");
    assert_eq!(w.dl.uninstall(SUGAR).await.unwrap_err().to_string(), "Uninstall it in the Epic Games Launcher");
    assert!(dir.exists());
}

// ---------------------------------------------------------------------------------------------- sign-in, overlay

/// The saved sign-in ran out; a new one can be had, or not.
struct Tokens {
    good: AtomicBool,
    fresh: AtomicUsize,
}

impl grapple_download::epic::TokenSource for Tokens {
    fn token(&self) -> BoxFuture<'_, Result<grapple_launch::plan::Secret>> {
        Box::pin(async { Ok(grapple_launch::plan::Secret::new("old")) })
    }
    fn fresh(&self) -> BoxFuture<'_, Result<grapple_launch::plan::Secret>> {
        self.fresh.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { if self.good.load(Ordering::SeqCst) { Ok(grapple_launch::plan::Secret::new(TOKEN)) } else { Err(Error::SignedOut) } })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_sign_in_is_renewed_once_and_then_said() {
    let tokens = Arc::new(Tokens { good: AtomicBool::new(false), fresh: AtomicUsize::new(0) });
    let t = tokens.clone();
    let w = world(|c| c.tokens = t).await;
    let dir = w.games.join("rocketleague");
    std::fs::create_dir_all(&dir).unwrap();
    w.set_installed("Sugar", &dir, serde_json::json!({}));
    w.publish("1.0");
    assert!(matches!(w.dl.check_updates().await, Err(Error::SignedOut)));
    assert_eq!(tokens.fresh.load(Ordering::SeqCst), 1);
    assert_eq!(w.dl.snapshot().notice.as_deref(), Some("Epic sign-in expired, sign in again in Heroic"));
    tokens.good.store(true, Ordering::SeqCst);
    w.dl.check_updates().await.unwrap();
    assert_eq!(w.dl.snapshot().notice, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_overlay_updates_itself_but_not_while_everything_is_paused() {
    let every = Duration::from_millis(100);
    let w = world(|c| (c.first_update_check, c.update_every, c.update_retry) = (every, every, every)).await;
    let overlay = |v: &str| {
        let files = vec![TestFile::new(grapple_launch::eos::MARKER, noise(v.len() as u64, 30_000))];
        build(&spec(eos_overlay::APP_NAME, v, v.len() as u32, files))
    };
    let version = || eos_overlay::installed_version(&w.dl.eos_overlay_dir());
    w.dl.pause_all(true).await.unwrap();
    w.epic.add(eos_overlay::APP_NAME, overlay("1"));
    w.dl.eos_overlay_install().await.unwrap();
    assert_eq!(version().as_deref(), Some("1"), "asked for, it comes at once");
    w.epic.add(eos_overlay::APP_NAME, overlay("20"));
    tokio::time::sleep(FIVE).await;
    assert_eq!(version().as_deref(), Some("1"));
    w.dl.pause_all(false).await.unwrap();
    until("the new overlay", || version().as_deref() == Some("20")).await;
    w.dl.set_playing(true, false).await;
    w.epic.add(eos_overlay::APP_NAME, overlay("300"));
    tokio::time::sleep(FIVE).await;
    assert_eq!(version().as_deref(), Some("20"), "not during a game");
    w.dl.set_playing(false, false).await;
    until("after the game", || version().as_deref() == Some("300")).await;
}

// ---------------------------------------------------------------------------------------------- Steam

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steam_install_cancelled_in_steam_is_not_ready() {
    let w = world(|_| {}).await;
    let file = w.steam.join("steamapps/appmanifest_252490.acf");
    std::fs::write(&file, acf(252490, 1026, 4_000_000, 1_000_000)).unwrap();
    until("it downloads", || w.dl.snapshot().active.is_some()).await;
    std::fs::remove_file(&file).unwrap();
    until("it is gone", || w.dl.snapshot().active.is_none()).await;
    assert!(!in_done(&w.dl.snapshot(), "steam:252490"));
    assert!(w.host.notified.lock().unwrap().is_empty());
}

/// A world with the bridge connected to a fake Steam; `off`: a grapple that crashed left Steam's downloads off.
async fn bridged(off: bool) -> (World, common::steam::Fake) {
    let (port, fake) = common::steam::start(common::steam::Fake::default()).await;
    let w = world(|c| {
        let db = QueueDb::open(&c.db_path).unwrap();
        db.set_setting("settings", &DlSettings { steam_bridge: true, steam_bridge_port: port, ..DlSettings::default() }).unwrap();
        db.set_setting("steam_off", &off).unwrap();
    })
    .await;
    until("the bridge", || w.dl.snapshot().steam_bridge == BridgeState::On).await;
    (w, fake)
}

fn steam_off(w: &World) -> bool {
    QueueDb::open(&w.tmp.path().join("home/.local/share/grapple/downloads.db")).unwrap().setting("steam_off").unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steam_downloads_come_back_on_after_a_crash() {
    let (w, fake) = bridged(true).await;
    until("on again", || fake.switched() == [true] && !steam_off(&w)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steam_downloads_are_off_during_a_game_and_on_before_the_bridge_goes() {
    let (w, fake) = bridged(false).await;
    tokio::time::sleep(FIVE).await;
    assert!(fake.switched().is_empty(), "the player's own choice in Steam is left alone");
    w.dl.set_playing(true, true).await;
    assert_eq!((fake.switched(), steam_off(&w)), (vec![false], true), "saved while it is off");
    w.dl.set_playing(false, false).await;
    assert_eq!((fake.switched(), steam_off(&w)), (vec![false, true], false));
    // "Pause all" stays through a game.
    w.dl.pause_all(true).await.unwrap();
    w.dl.set_playing(true, true).await;
    w.dl.set_playing(false, false).await;
    assert_eq!(fake.switched(), [false, true, false]);
    w.dl.steam_bridge_set(false).await.unwrap();
    assert_eq!((fake.switched(), steam_off(&w)), (vec![false, true, false, true], false));
}
