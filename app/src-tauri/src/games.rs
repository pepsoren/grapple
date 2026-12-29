//! Grapple's own games in the app (real backend only): the update check before a start, the link to a running game,
//! and invites both ways. Installing and updating is grapple-download's queue; the link's protocol is
//! `grapple_games::link`.
//!
//! An invite carries `<slug>1:<code>` as its join text. The code is made by the game's own server and means nothing
//! to grapple: it is checked for its form, handed to the game, kept in memory only and never logged.

#[cfg(test)]
#[path = "../../../crates/grapple-tether/tests/common/mod.rs"]
mod fake_tether;

use crate::invites::{LibGame, PlayAction, wire_id};
use crate::tether_svc::{FriendDto, TetherService};
use grapple_core::{Art, Db, Game, GameId, LaunchEvent, Store, sort_name};
use grapple_download::{BeforeStart, Downloads};
use grapple_games::link::{Can, Friend, FromGame, Limits, Link, Person, Sender, ToGame, VERSION, Waiting, WaitingKind, join_code, label};
use grapple_launch::Launcher;
use grapple_launch::grapple_game::LinkOpener;
use grapple_tether::InviteJoin;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc};

/// The step shown while a start waits for the update check, and for the update.
const STEP_UPDATE: &str = "Checking for updates";
/// A code is good for as long as its invite.
const JOIN_FOR: Duration = Duration::from_secs(grapple_tether::INVITE_EXPIRES_DEFAULT_SECS as u64);
/// A game that says "I am too old" again and again gets one look at the list per this long.
const UPDATE_ASKS: Duration = Duration::from_secs(60);
/// Invites and answers a game may have on their way at once.
const INVITES_AT_ONCE: usize = 4;
/// The friends list goes to a game again when it changed, at most this often.
const FRIENDS_EVERY: Duration = Duration::from_secs(2);
/// The longest friends list a game gets (a line has a limit), those online first.
const FRIENDS_MAX: usize = 400;

/// What a running game told grapple (`game-link`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LinkState {
    pub game: String,
    /// The game talks to grapple.
    pub connected: bool,
    /// Its menu is up.
    pub ready: bool,
    /// What is going on, in its own words ("City, 3 : 2").
    pub text: String,
    /// Friends can join now.
    pub joinable: bool,
}

/// One of grapple's own games (`grapple_games`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnGameDto {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub build: Option<String>,
    pub size_bytes: Option<u64>,
    pub link: Option<LinkState>,
}

/// What a game was last told about tether; it hears again only what changed.
struct Told {
    me: Option<Person>,
    can: Vec<Can>,
    /// `None`: it has not asked for them.
    friends: Option<Vec<Friend>>,
    friends_at: Instant,
    invites: Vec<Waiting>,
}

struct Live {
    /// Which start this link belongs to.
    n: u64,
    sender: Sender,
    state: LinkState,
}

struct Inner {
    db: Db,
    downloads: Downloads,
    launcher: Launcher,
    tether: TetherService,
    events: mpsc::Sender<LaunchEvent>,
    tell: Box<dyn Fn(&LinkState) + Send + Sync>,
    links: Mutex<HashMap<String, Live>>,
    starts: Mutex<u64>,
    /// Codes for the next start of a game.
    joins: Mutex<HashMap<String, (String, Instant)>>,
    starting: Mutex<HashSet<String>>,
    asked: Mutex<HashMap<String, Instant>>,
    /// Their pictures, by id.
    arts: HashMap<String, Art>,
}

#[derive(Clone)]
pub struct Games {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_own(id: &str) -> bool {
    id.starts_with("grapple:")
}

fn slug(id: &str) -> &str {
    id.strip_prefix("grapple:").unwrap_or(id)
}

/// The code in an invite's join text, if it is one for this game.
fn code_in(id: &str, join: &str) -> Option<String> {
    let code = join.trim().strip_prefix(slug(id))?.strip_prefix("1:")?;
    join_code(code).then(|| code.to_string())
}

fn join_text(id: &str, code: &str) -> String {
    format!("{}1:{code}", slug(id))
}

/// The system's language, two letters.
fn language(vars: impl Fn(&str) -> Option<String>) -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| vars(v).filter(|s| !s.is_empty()))
        .and_then(|l| l.split(['_', '.', '-', '@']).next().filter(|l| (2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphabetic())).map(str::to_ascii_lowercase))
        .unwrap_or_else(|| "en".into())
}

fn game_of(id: &str, name: &str, art: Art) -> Game {
    Game {
        id: GameId(id.into()),
        store: Store::Grapple,
        name: name.into(),
        sort_name: sort_name(name),
        installed: false,
        install_dir: None,
        size_bytes: None,
        art,
        store_playtime_min: 0,
        last_played: None,
        status: None,
    }
}

impl Games {
    /// Also gives the launcher its way to open a link. `tell` gets every change of a link's state.
    pub fn new(
        db: Db,
        downloads: Downloads,
        launcher: Launcher,
        tether: TetherService,
        events: mpsc::Sender<LaunchEvent>,
        art_dir: &Path,
        tell: impl Fn(&LinkState) + Send + Sync + 'static,
    ) -> Games {
        let arts = downloads.grapple_games().into_iter().map(|g| (g.id.clone(), crate::own_art::art(art_dir, slug(&g.id)))).collect();
        let me = Games {
            inner: Arc::new(Inner {
                arts,
                db,
                downloads,
                launcher,
                tether,
                events,
                tell: Box::new(tell),
                links: Mutex::default(),
                starts: Mutex::default(),
                joins: Mutex::default(),
                starting: Mutex::default(),
                asked: Mutex::default(),
            }),
        };
        // Weak: the launcher is held in there too.
        let weak = Arc::downgrade(&me.inner);
        let mut s = (*me.inner.launcher.settings()).clone();
        s.grapple_link = Some(LinkOpener::new(move |id| match weak.upgrade() {
            Some(inner) => Games { inner }.open_link(id),
            None => Ok(BTreeMap::new()),
        }));
        me.inner.launcher.update_settings(s);
        me
    }

    // ---- the library

    fn art(&self, id: &str) -> Art {
        self.inner.arts.get(id).cloned().unwrap_or_default()
    }

    fn game(&self, id: &str, name: &str) -> Game {
        game_of(id, name, self.art(id))
    }

    /// Bring the library's entries in line with what is on disk. A game that was uninstalled stays, as not installed.
    pub fn sync_library(&self) -> anyhow::Result<()> {
        let known = self.inner.db.games()?;
        for g in self.inner.downloads.grapple_games() {
            let old = known.iter().find(|k| k.id.0 == g.id);
            if old.is_none() && g.installed.is_none() {
                continue;
            }
            let mut new = old.cloned().unwrap_or_else(|| self.game(&g.id, &g.name));
            new.name = g.name.clone();
            new.art = self.art(&g.id);
            new.sort_name = sort_name(&g.name);
            new.installed = g.installed.is_some();
            (new.install_dir, new.size_bytes) = g.installed.map(|(dir, cur)| (dir, cur.size)).unzip();
            if old != Some(&new) {
                self.inner.db.put_game(&new)?;
            }
        }
        Ok(())
    }

    /// The games grapple could install that are not in this library.
    pub fn offered(&self, library: &[Game]) -> Vec<Game> {
        self.inner.downloads.grapple_games().iter().filter(|g| library.iter().all(|l| l.id.0 != g.id)).map(|g| self.game(&g.id, &g.name)).collect()
    }

    pub fn list(&self) -> Vec<OwnGameDto> {
        let links = lock(&self.inner.links);
        self.inner
            .downloads
            .grapple_games()
            .into_iter()
            .map(|g| {
                let cur = g.installed.map(|(_, c)| c);
                OwnGameDto {
                    link: links.get(&g.id).map(|l| l.state.clone()),
                    installed: cur.is_some(),
                    size_bytes: cur.as_ref().map(|c| c.size),
                    build: cur.map(|c| c.build),
                    id: g.id,
                    name: g.name,
                }
            })
            .collect()
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.inner.launcher.running().iter().any(|(g, _)| g.0 == id)
    }

    // ---- starting

    /// Play: update first when there is a newer build, then start it. Progress and failures go out as launch events.
    pub async fn play(&self, game: &Game) {
        let id = game.id.0.clone();
        // Pressed twice, or Play on an invite while it updates: it is on its way.
        if !lock(&self.inner.starting).insert(id.clone()) {
            return;
        }
        let started = self.start(game).await;
        lock(&self.inner.starting).remove(&id);
        if !started {
            self.forget_join(&id);
        }
    }

    async fn start(&self, game: &Game) -> bool {
        let id = &game.id.0;
        let step = |done| LaunchEvent::Step { label: STEP_UPDATE.into(), done };
        if !self.is_running(id) {
            let _ = self.inner.events.send(step(false)).await;
            if self.inner.downloads.before_start(id).await == BeforeStart::Stopped {
                let _ = self.inner.events.send(LaunchEvent::Failed { game: game.id.clone(), message: "The update was stopped".into() }).await;
                return false;
            }
            let _ = self.inner.events.send(step(true)).await;
        }
        match self.inner.launcher.launch(game, self.inner.events.clone()).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("launch of {id} failed: {e}");
                false
            }
        }
    }

    // ---- invites

    /// Play on an invite to one of grapple's own games. `Ok(true)`: the caller starts the game now (the code goes with
    /// it). `Ok(false)`: nothing more to do; the running game was told, or the code waits for the install.
    pub async fn on_invite(&self, action: &PlayAction, name: &str, join: Option<&str>) -> Result<bool, String> {
        let Some(id) = action.library_game() else { return Ok(false) };
        let code = join.and_then(|j| code_in(id, j));
        let live = lock(&self.inner.links).get(id).map(|l| l.sender.clone());
        if let (Some(link), Some(code)) = (live, &code)
            && link.send(ToGame::Join { code: code.clone() }).await
        {
            return Ok(false);
        }
        if self.is_running(id) {
            // Nothing to join: it is there already.
            return if code.is_none() { Ok(false) } else { Err(format!("Close {name}, then join again")) };
        }
        let mut joins = lock(&self.inner.joins);
        match code {
            Some(c) => joins.insert(id.to_string(), (c, Instant::now())),
            // An older invite's code is not this one's.
            None => joins.remove(id),
        };
        Ok(matches!(action, PlayAction::Launch { .. }))
    }

    /// The first install finished: was it for an invite?
    pub fn has_join(&self, id: &str) -> bool {
        lock(&self.inner.joins).get(id).is_some_and(|(_, at)| at.elapsed() < JOIN_FOR)
    }

    /// The start or the install was called off.
    pub fn forget_join(&self, id: &str) {
        lock(&self.inner.joins).remove(id);
    }

    // ---- the link

    fn person(&self, id: &str, name: &str) -> Person {
        Person { id: id.into(), name: name.into(), avatar: self.inner.tether.avatar(id).map(|f| f.path.to_string_lossy().into_owned()) }
    }

    /// Who is signed in, and what a game can use of tether now.
    fn me(&self) -> (Option<Person>, Vec<Can>) {
        let snap = self.inner.tether.snapshot();
        let Some(me) = snap.me.filter(|_| snap.signed_in) else { return (None, Vec::new()) };
        let mut can = vec![Can::Presence];
        // "off" is a connection still being made.
        if !matches!(self.inner.tether.invites_snapshot().status, "unsupported" | "needs_consent") {
            can.push(Can::Invites);
        }
        (Some(self.person(&me.id, &me.name)), can)
    }

    fn friends(&self, id: &str) -> Vec<Friend> {
        let name = self.name(id);
        let mut all = self.inner.tether.snapshot().friends;
        if all.len() > FRIENDS_MAX {
            all.sort_by_key(|f| !f.online);
            all.truncate(FRIENDS_MAX);
        }
        all.iter()
            .map(|f| Friend {
                person: self.person(&f.id, &f.name),
                playing: plays(f, id, &name),
                online: f.online,
                doing: f.playing.as_ref().map(|p| label(&p.name)).unwrap_or_default(),
            })
            .collect()
    }

    /// Open invites to this game.
    fn waiting(&self, id: &str) -> Vec<Waiting> {
        let wire = wire_id(id);
        let all = self.inner.tether.invites_snapshot().invites;
        all.into_iter()
            .filter(|i| !i.outgoing && i.game.id == wire && matches!(i.state.as_str(), "sent" | "seen"))
            .map(|i| Waiting { from: self.person(&i.friend.id, &i.friend.name), id: i.id, kind: WaitingKind::Game, expires: i.expires_at / 1000, joinable: i.joinable })
            .collect()
    }

    /// Tell the game what changed in tether. True: the friends changed too, but were sent a moment ago.
    async fn tell_news(&self, id: &str, game: &Sender, told: &mut Told) -> bool {
        let (me, can) = self.me();
        if (&me, &can) != (&told.me, &told.can) {
            game.send(ToGame::Me { me: me.clone(), can: can.clone() }).await;
            (told.me, told.can) = (me, can);
        }
        let list = self.waiting(id);
        if list != told.invites {
            game.send(ToGame::Invites { list: list.clone() }).await;
            told.invites = list;
        }
        let Some(before) = &told.friends else { return false };
        let list = self.friends(id);
        if list == *before {
            return false;
        }
        if told.friends_at.elapsed() < FRIENDS_EVERY {
            return true;
        }
        self.tell_friends(game, told, list).await;
        false
    }

    async fn tell_friends(&self, game: &Sender, told: &mut Told, list: Vec<Friend>) {
        game.send(ToGame::Friends { list: list.clone() }).await;
        (told.friends, told.friends_at) = (Some(list), Instant::now());
    }

    /// Yes or no, inside the game, to an invite on its list. A code goes to the game before the answer does.
    async fn answer(&self, id: &str, invite: &str, yes: bool, game: &Sender) -> Result<(), &'static str> {
        if !self.waiting(id).iter().any(|w| w.id == invite) {
            return Err("gone");
        }
        let join = self.inner.tether.answer_from_game(invite, yes).await?;
        if let Some(InviteJoin::Text(t)) = &join
            && let Some(code) = code_in(id, t.expose())
        {
            game.send(ToGame::Join { code }).await;
        }
        Ok(())
    }

    /// Called by the launcher just before the game starts.
    fn open_link(&self, id: &GameId) -> std::io::Result<BTreeMap<String, String>> {
        let id = id.0.clone();
        let (me, can) = self.me();
        let join = lock(&self.inner.joins).remove(&id).filter(|(_, at)| at.elapsed() < JOIN_FOR).map(|(c, _)| c);
        let told = Told { me: me.clone(), can: can.clone(), friends: None, friends_at: Instant::now(), invites: Vec::new() };
        let link = Link::open(ToGame::Welcome { v: VERSION, me, lang: language(|v| std::env::var(v).ok()), join, can }, Limits::default())?;
        let env = link.env().clone();
        let n = {
            let mut s = lock(&self.inner.starts);
            *s += 1;
            *s
        };
        let state = LinkState { game: id.clone(), ..LinkState::default() };
        lock(&self.inner.links).insert(id.clone(), Live { n, sender: link.sender.clone(), state });
        let me = self.clone();
        tokio::spawn(async move { me.listen(id, n, link, told).await });
        Ok(env)
    }

    fn change(&self, id: &str, n: u64, f: impl FnOnce(&mut LinkState)) {
        let state = {
            let mut links = lock(&self.inner.links);
            let Some(l) = links.get_mut(id).filter(|l| l.n == n) else { return };
            let before = l.state.clone();
            f(&mut l.state);
            if l.state == before {
                return;
            }
            l.state.clone()
        };
        (self.inner.tell)(&state);
    }

    async fn listen(&self, id: String, n: u64, mut link: Link, mut told: Told) {
        let inviting = Arc::new(Semaphore::new(INVITES_AT_ONCE));
        let answering: Arc<Mutex<HashSet<String>>> = Arc::default();
        let mut changes = self.inner.tether.changes();
        // The game is there; it has friends to hear about later.
        let (mut connected, mut later) = (false, false);
        loop {
            let m = tokio::select! {
                m = link.events.recv() => match m {
                    Some(m) => m,
                    None => break,
                },
                Ok(()) = changes.changed(), if connected => {
                    later = self.tell_news(&id, &link.sender, &mut told).await;
                    continue;
                }
                _ = tokio::time::sleep(FRIENDS_EVERY.saturating_sub(told.friends_at.elapsed())), if later => {
                    later = self.tell_news(&id, &link.sender, &mut told).await;
                    continue;
                }
            };
            match m {
                FromGame::Connected { build } => {
                    tracing::info!("{id}: build {build} is connected");
                    self.change(&id, n, |s| s.connected = true);
                    connected = true;
                    // What waits already, and what changed while it started.
                    self.tell_news(&id, &link.sender, &mut told).await;
                }
                FromGame::Ready => {
                    self.change(&id, n, |s| s.ready = true);
                    let (me, id) = (self.clone(), id.clone());
                    tokio::spawn(async move { me.inner.downloads.clean_old_builds(&id).await });
                }
                FromGame::State { text, joinable } => self.change(&id, n, |s| (s.text, s.joinable) = (text, joinable)),
                FromGame::Friends => {
                    let list = self.friends(&id);
                    self.tell_friends(&link.sender, &mut told, list).await;
                    later = false;
                }
                FromGame::Invite { to, code } => {
                    let (me, id, sender) = (self.clone(), id.clone(), link.sender.clone());
                    let Ok(slot) = inviting.clone().try_acquire_owned() else {
                        sender.send(ToGame::Invited { to, ok: false, error: Some("too_many".into()) }).await;
                        continue;
                    };
                    tokio::spawn(async move {
                        let r = me.invite(&id, &to, &code).await;
                        sender.send(ToGame::Invited { to, ok: r.is_ok(), error: r.err().map(String::from) }).await;
                        drop(slot);
                    });
                }
                FromGame::Answer { id: invite, yes } => {
                    // Said twice: the first one's answer is the answer.
                    if !lock(&answering).insert(invite.clone()) {
                        continue;
                    }
                    let (me, id, sender, answering) = (self.clone(), id.clone(), link.sender.clone(), answering.clone());
                    let slot = inviting.clone().try_acquire_owned();
                    tokio::spawn(async move {
                        let r = match &slot {
                            Ok(_) => me.answer(&id, &invite, yes, &sender).await,
                            Err(_) => Err("too_many"),
                        };
                        lock(&answering).remove(&invite);
                        sender.send(ToGame::Answered { id: invite, ok: r.is_ok(), error: r.err().map(String::from) }).await;
                    });
                }
                // Not something tether lets grapple do.
                FromGame::Add { .. } => {
                    link.sender.send(ToGame::Added { ok: false, error: Some("unavailable".into()) }).await;
                }
                // tether has no passes yet.
                FromGame::Pass { .. } => {
                    link.sender.send(ToGame::Pass { id: None, secret: None, expires: None, error: Some("unavailable".into()) }).await;
                }
                FromGame::Update => self.look_for_update(&id),
            }
        }
        let gone = {
            let mut links = lock(&self.inner.links);
            links.get(&id).is_some_and(|l| l.n == n) && links.remove(&id).is_some()
        };
        if gone {
            (self.inner.tell)(&LinkState { game: id, ..LinkState::default() });
        }
    }

    fn name(&self, id: &str) -> String {
        self.inner.downloads.grapple_games().into_iter().find(|g| g.id == id).map(|g| g.name).unwrap_or_default()
    }

    async fn invite(&self, id: &str, to: &str, code: &str) -> Result<(), &'static str> {
        let join = InviteJoin::text(&join_text(id, code)).map_err(|_| "invalid")?;
        let game = self.inner.db.games().unwrap_or_default().into_iter().find(|g| g.id.0 == id).unwrap_or_else(|| self.game(id, &self.name(id)));
        self.inner.tether.invite_from_game(&game, to, &join).await
    }

    /// The game's server said its build is too old. Around a release that can be true before the new build is there,
    /// so this is one look at the list and nothing else: what it finds goes in the queue, and if there is nothing,
    /// nothing happens. The next start looks again.
    fn look_for_update(&self, id: &str) {
        {
            let mut asked = lock(&self.inner.asked);
            if asked.get(id).is_some_and(|t| t.elapsed() < UPDATE_ASKS) {
                return;
            }
            asked.insert(id.to_string(), Instant::now());
        }
        let (me, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            if let Err(e) = me.inner.downloads.check_update(&id).await {
                tracing::info!("{id}: asked for an update: {e}");
            }
        });
    }
}

fn plays(f: &FriendDto, id: &str, name: &str) -> bool {
    f.playing.as_ref().is_some_and(|p| p.game == id || sort_name(&p.name) == sort_name(name))
}

/// What Play on an invite finds here: the library, and what grapple could install.
pub fn invite_library(games: &[Game], offered: &[Game]) -> Vec<LibGame> {
    games.iter().chain(offered).map(LibGame::of).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_travel_with_the_games_name_and_only_as_codes() {
        assert_eq!(join_text("grapple:ours", "ab_-9"), "ours1:ab_-9");
        assert_eq!(code_in("grapple:ours", " ours1:ab_-9 ").as_deref(), Some("ab_-9"));
        for bad in ["ab_-9", "other1:ab", "ours2:ab", "ours1:", "ours1:a b", "ours1:1.2.3.4:80", "ours1:a;b"] {
            assert_eq!(code_in("grapple:ours", bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_language_is_two_letters() {
        let l = |v: &'static str| language(move |n| (n == "LANG").then(|| v.to_string()));
        assert_eq!((l("de_DE.UTF-8"), l("pt-BR"), l("C"), l("POSIX"), l("")), ("de".into(), "pt".into(), "en".into(), "en".into(), "en".into()));
    }

    /// The whole way, with a made-up game (a shell script that speaks the link), a made-up publisher and the fake
    /// tether, all on 127.0.0.1.
    #[cfg(target_os = "linux")]
    mod whole {
        use super::super::fake_tether::{Fake, FakeBrowser, ServerCmd};
        use super::*;
        use crate::invites::decide;
        use crate::tether_svc::{Deps, PlayRequest};
        use axum::Router;
        use axum::extract::{Path as UrlPath, State};
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use futures_util::future::BoxFuture;
        use grapple_download::{Config, DlSnapshot, GameInfo, Host, ProtonChoice};
        use grapple_games::catalogue::CatalogueGame;
        use grapple_games::engine::{Engine, Hosts};
        use grapple_games::list::this_system;
        use grapple_games::publish::{self, Cut, Sign};
        use grapple_launch::epic_auth::{EpicApi, EpicAuth};
        use grapple_launch::{LaunchSettings, MemorySink};
        use grapple_tether::{MemoryStore, Tether, TetherConfig};
        use serde_json::{Value, json};
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};


        /// Says hello, writes down every line it gets (`heard`), and says what it finds in `say`.
        const GAME: &str = r#"#!/usr/bin/env bash
cd "$(dirname "$0")/../.."
[ -n "$GRAPPLE_LINK" ] || exec sleep 60
exec 3<>"/dev/tcp/${GRAPPLE_LINK%:*}/${GRAPPLE_LINK#*:}" || exit 1
echo "{\"t\":\"hello\",\"v\":1,\"key\":\"$GRAPPLE_LINK_KEY\",\"build\":\"BUILD\"}" >&3
while true; do
  if IFS= read -r -t 0.1 -u 3 line; then echo "$line" >> heard; elif [ $? -le 128 ]; then exit 0; fi
  if [ -f say ]; then mv say said; cat said >&3; fi
done
"#;

        async fn file(State((dir, lists)): State<(PathBuf, Arc<AtomicUsize>)>, UrlPath(name): UrlPath<String>, h: HeaderMap) -> Response {
            if name.ends_with(".json") && !name.ends_with(".files.json") {
                lists.fetch_add(1, Ordering::SeqCst);
            }
            let Ok(b) = std::fs::read(dir.join(name)) else { return StatusCode::NOT_FOUND.into_response() };
            let range = h.get(header::RANGE).and_then(|r| r.to_str().ok()?.strip_prefix("bytes=")?.split_once('-')).map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
            match range {
                Some((x, y)) => (StatusCode::PARTIAL_CONTENT, [(header::CONTENT_RANGE, format!("bytes {x}-{y}/{}", b.len()))], b[x..=y].to_vec()).into_response(),
                None => b.into_response(),
            }
        }

        struct NoHost;
        impl Host for NoHost {
            fn emit(&self, _: &DlSnapshot) {}
            fn game(&self, _: &str) -> Option<GameInfo> {
                None
            }
            fn games_changed(&self) {}
            fn notify_ready(&self, _: &str) {}
            fn steam_game_running(&self) -> bool {
                false
            }
            fn steam_open_url(&self, _: &str) -> grapple_download::Result<()> {
                Ok(())
            }
            fn restart_steam(&self) -> BoxFuture<'static, grapple_download::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn protons(&self) -> Vec<ProtonChoice> {
                Vec::new()
            }
        }

        struct World {
            /// A game of its own for every test: the launcher finds a game's processes by its id, whoever started them.
            slug: &'static str,
            id: String,
            tmp: tempfile::TempDir,
            fake: Fake,
            svc: TetherService,
            plays: mpsc::UnboundedReceiver<PlayRequest>,
            downloads: Downloads,
            launcher: Launcher,
            games: Games,
            states: Arc<Mutex<Vec<LinkState>>>,
            events: mpsc::Receiver<LaunchEvent>,
            lists: Arc<AtomicUsize>,
            db: Db,
        }

        impl World {
            async fn new(signed_in: bool) -> World {
                let tmp = tempfile::tempdir().unwrap();
                let (home, out) = (tmp.path().join("home"), tmp.path().join("out"));
                std::fs::create_dir_all(&home).unwrap();
                std::fs::create_dir_all(&out).unwrap();
                let lists = Arc::new(AtomicUsize::new(0));
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let at = l.local_addr().unwrap();
                let app = Router::new().route("/{name}", axum::routing::get(file)).with_state((out, lists.clone()));
                tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
                let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let slug = leak(format!("ours-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
                let key = leak(publish::keygen(&tmp.path().join("key")).unwrap());

                let fake = Fake::start().await;
                let (played, plays) = mpsc::unbounded_channel();
                let origin = fake.origin();
                let db = Db::open_in_memory().unwrap();
                let svc = TetherService::spawn(Deps {
                    db: db.clone(),
                    make_tether: Arc::new(move |_| Tether::new(TetherConfig::new(&origin)?, Arc::new(MemoryStore::new()))),
                    browser: Arc::new(FakeBrowser::new(fake.origin())),
                    emit: Arc::new(|_| {}),
                    icon_dir: tmp.path().join("icons"),
                    avatar_dir: tmp.path().join("avatars"),
                    desktop_settings: None,
                    emit_invites: Arc::new(|_| {}),
                    play: Arc::new(move |r| {
                        let _ = played.send(r);
                    }),
                });
                svc.start();
                if signed_in {
                    svc.sign_in().await.unwrap();
                    let s = svc.clone();
                    until("tether", || s.snapshot().connection == "online" && s.invites_snapshot().status == "ready").await;
                }

                let auth = EpicAuth::new(EpicApi { oauth_base: "http://127.0.0.1:9".into(), ..EpicApi::default() }, home.join("none.json")).unwrap();
                let mut c = Config::new(home.join("downloads.db"), home.join("legendary"), home.join("heroic"), None, home.clone(), Arc::new(auth)).unwrap();
                c.first_update_check = Duration::from_secs(3600);
                c.games_first_check = Duration::from_secs(3600);
                c.games = vec![CatalogueGame { slug, name: "Ours", folder: "Ours", list_url: leak(format!("http://{at}/{slug}.json")), keys: Box::leak(Box::new([key])) }];
                c.games_engine = Engine::new(Hosts::Loopback).unwrap();
                c.games_engine.reserve = 0;
                let downloads = Downloads::new(c, Arc::new(NoHost)).unwrap();
                downloads.start();
                let launcher = Launcher::with_sink(Arc::new(MemorySink::default()), LaunchSettings { log_dir: tmp.path().join("logs"), ..LaunchSettings::default() });
                let (tx, events) = mpsc::channel(256);
                let states: Arc<Mutex<Vec<LinkState>>> = Arc::default();
                let sink = states.clone();
                let games = Games::new(db.clone(), downloads.clone(), launcher.clone(), svc.clone(), tx, &tmp.path().join("own-art"), move |s| lock(&sink).push(s.clone()));
                World { slug, id: format!("grapple:{slug}"), tmp, fake, svc, plays, downloads, launcher, games, states, events, lists, db }
            }

            fn publish(&self, build: &str, seq: u64) {
                let src = self.tmp.path().join("src").join(build);
                std::fs::create_dir_all(&src).unwrap();
                std::fs::write(src.join("run"), GAME.replace("BUILD", build)).unwrap();
                let out = self.tmp.path().join("out");
                publish::cut(&Cut { game: self.slug, build, system: &this_system(), dir: &src, start: "run", level: 1 }, &out).unwrap();
                let key = publish::read_key(&self.tmp.path().join("key")).unwrap();
                publish::sign(&Sign { game: self.slug, name: "Ours", build, seq, news: "", published: "2026-12-29T00:00:00Z" }, &key, &out).unwrap();
            }

            async fn install(&self) {
                self.downloads.install_start(&self.id, "~/Games").await.unwrap();
                until("installed", || self.games.list()[0].installed).await;
                self.games.sync_library().unwrap();
            }

            fn dir(&self) -> PathBuf {
                self.tmp.path().join("home/Games/Ours")
            }

            fn game(&self) -> Game {
                self.db.games().unwrap().into_iter().find(|g| g.id.0 == self.id).unwrap()
            }

            /// The lines of one kind the game got.
            fn heard(&self, t: &str) -> Vec<Value> {
                let text = std::fs::read_to_string(self.dir().join("heard")).unwrap_or_default();
                text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["t"] == t).collect()
            }

            async fn say(&self, lines: &[Value]) {
                let b = self.dir();
                until("the last words are said", || !b.join("say").exists()).await;
                std::fs::write(b.join("say.new"), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
                std::fs::rename(b.join("say.new"), b.join("say")).unwrap();
            }

            fn link(&self) -> LinkState {
                self.games.list()[0].link.clone().unwrap_or_default()
            }

            /// Play on an invite, the way the backend does it.
            async fn invited(&self, r: &PlayRequest) -> (PlayAction, Result<bool, String>) {
                let all = self.db.games().unwrap();
                let action = decide(&r.game.id, &r.game.name, &invite_library(&all, &self.games.offered(&all)));
                let join = r.join.as_ref().map(|InviteJoin::Text(t)| t.expose().to_string());
                let go = self.games.on_invite(&action, &r.game.name, join.as_deref()).await;
                (action, go)
            }

            /// A friend's invite, accepted in tether.
            async fn play_in_tether(&mut self, code: &str) -> PlayRequest {
                let invite = json!({ "id": "1", "channel_id": "5", "message_id": "6", "sender_id": "200", "recipient_id": "100", "game": { "id": format!("manual:{}", self.slug), "name": "Ours", "image": null },
                    "state": "accepted", "joinable": true, "created_at": "2026-12-29T00:00:00.000Z", "expires_at": "2099-01-01T00:00:00.000Z" });
                self.fake.cmd(ServerCmd::Send("GAME_INVITE_PLAY", json!({ "invite": invite, "join": { "kind": "text", "value": format!("{}1:{code}", self.slug) } })));
                tokio::time::timeout(Duration::from_secs(5), self.plays.recv()).await.expect("tether tells grapple").unwrap()
            }

            async fn stop(&self) {
                self.launcher.stop(&GameId(self.id.clone())).await.unwrap();
                until("it is closed", || !self.games.is_running(&self.id) && self.games.list()[0].link.is_none()).await;
            }
        }

        async fn until(what: &str, mut f: impl FnMut() -> bool) {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < Duration::from_secs(15), "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn builds(d: &Path) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(d.join("builds")).unwrap().flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn invites_both_ways() {
            let mut w = World::new(true).await;
            w.publish("0.1.1", 1);

            // Not installed: the install, with the code kept for it.
            assert!(w.games.offered(&[]).iter().any(|g| g.id.0 == w.id));
            let r = w.play_in_tether("first").await;
            let (action, go) = w.invited(&r).await;
            assert_eq!((action, go), (PlayAction::Install { game: w.id.clone() }, Ok(false)));
            assert!(w.games.has_join(&w.id));
            w.install().await;
            assert!(w.games.offered(&w.db.games().unwrap()).is_empty());
            w.games.play(&w.game()).await;
            until("welcome", || !w.heard("welcome").is_empty()).await;
            let hi = w.heard("welcome").remove(0);
            assert_eq!((hi["join"].as_str(), hi["me"]["id"].as_str()), (Some("first"), Some("100")));
            assert!(!w.games.has_join(&w.id), "used once");

            // Running: told over the link.
            let r = w.play_in_tether("second").await;
            assert_eq!(w.invited(&r).await.1, Ok(false));
            until("join", || w.heard("join").iter().any(|j| j["code"] == "second")).await;

            // Out: the friend picked in the game gets an invite with the code, through tether.
            w.say(&[json!({"t": "ready"}), json!({"t": "state", "text": "Lobby", "joinable": true}), json!({"t": "friends"})]).await;
            until("friends", || !w.heard("friends").is_empty()).await;
            assert!(w.heard("friends")[0]["list"].as_array().unwrap().iter().any(|f| f["id"] == "200" && f["playing"] == false));
            assert_eq!(w.link(), LinkState { game: w.id.clone(), connected: true, ready: true, text: "Lobby".into(), joinable: true });
            w.say(&[json!({"t": "invite", "to": "200", "code": "ours-code_1"}), json!({"t": "pass", "server": "home"})]).await;
            until("the answer", || !w.heard("invited").is_empty() && !w.heard("pass").is_empty()).await;
            assert_eq!(w.heard("invited")[0], json!({"t": "invited", "to": "200", "ok": true}));
            assert_eq!(w.heard("pass")[0]["error"], "unavailable");
            let wire = format!("manual:{}", w.slug);
            let post = w.fake.with(|s| s.invite_posts.last().cloned().unwrap());
            assert_eq!(post, json!({"recipient_id": "200", "game": {"id": wire, "name": "Ours"}, "expires_in": 900, "join": {"kind": "text", "value": format!("{}1:ours-code_1", w.slug)}}));
            until("grapple lists it too", || w.svc.invites_snapshot().invites.iter().any(|i| i.outgoing && i.game.id == wire)).await;
            // Nobody grapple may invite, and too many.
            w.say(&[json!({"t": "invite", "to": "400", "code": "x"})]).await;
            until("refused", || w.heard("invited").iter().any(|i| i["to"] == "400" && i["ok"] == false && i["error"] == "cannot_invite")).await;
            w.fake.with(|s| s.sends_left = Some(0));
            w.say(&[json!({"t": "invite", "to": "300", "code": "x"})]).await;
            until("limited", || w.heard("invited").iter().any(|i| i["to"] == "300" && i["error"] == "too_many")).await;

            // Installed, not running: started with the code, updated first.
            w.stop().await;
            w.publish("0.1.2", 2);
            let r = w.play_in_tether("third").await;
            let (action, go) = w.invited(&r).await;
            assert_eq!((action, go), (PlayAction::Launch { game: w.id.clone() }, Ok(true)));
            w.games.play(&w.game()).await;
            until("welcome again", || w.heard("welcome").len() == 2).await;
            assert_eq!(w.heard("welcome")[1]["join"], "third");
            assert_eq!(w.games.list()[0].build.as_deref(), Some("0.1.2"));
            // The old build goes once the new one is up.
            assert_eq!(builds(&w.dir()), ["0.1.1", "0.1.2"]);
            w.say(&[json!({"t": "ready"})]).await;
            until("the old build is gone", || builds(&w.dir()) == ["0.1.2"]).await;

            // An invite without anything to join just finds it running, and codes that are none are dropped.
            let mut r = r;
            r.join = Some(InviteJoin::text("somewhere else").unwrap());
            assert_eq!(w.invited(&r).await.1, Ok(false));
            assert_eq!(w.heard("join").len(), 1);
            w.stop().await;
            assert_eq!(lock(&w.states).last().unwrap(), &LinkState { game: w.id.clone(), ..LinkState::default() });
        }

        /// What the game's own social list shows: friends as they change, invites with yes and no.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn friends_and_invites_inside_the_game() {
            let w = World::new(true).await;
            w.publish("0.1.1", 1);
            w.install().await;
            // From a friend, an open invite to this game, with or without something to join; or to another game.
            let invited = |id: &str, game: &str, code: Option<&str>| {
                let i = json!({ "id": id, "channel_id": "5", "message_id": id, "sender_id": "200", "recipient_id": "100", "game": { "id": game, "name": "Ours", "image": null },
                    "state": "sent", "joinable": code.is_some(), "created_at": "2026-12-29T00:00:00.000Z", "expires_at": "2099-01-01T00:00:00.000Z" });
                w.fake.with(|s| {
                    s.invites.push(i.clone());
                    if let Some(c) = code {
                        s.joins.insert(id.into(), json!({ "kind": "text", "value": format!("{}1:{c}", w.slug) }));
                    }
                });
                w.fake.cmd(ServerCmd::Send("GAME_INVITE_CREATE", json!({ "invite": i })));
            };
            let wire = format!("manual:{}", w.slug);
            let ids = |v: &Value| v["list"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
            let last = |t: &str| w.heard(t).pop().unwrap_or_default();

            // One waits before the game starts: told right after the welcome.
            invited("11", &wire, Some("room-1"));
            until("the invite", || !w.svc.invites_snapshot().invites.is_empty()).await;
            w.games.play(&w.game()).await;
            until("the list", || !w.heard("invites").is_empty()).await;
            assert_eq!(w.heard("welcome")[0]["can"], json!(["presence", "invites"]));
            assert_eq!(last("invites")["list"], json!([{ "id": "11", "kind": "game", "from": { "id": "200", "name": "Rowan", "avatar": null }, "expires": 4_070_908_800i64, "joinable": true }]));
            // Another game's is not its business, and cannot be answered from here.
            invited("12", "steam:252950", None);
            invited("13", &wire, None);
            until("two", || ids(&last("invites")).len() == 2).await;
            assert!(!ids(&last("invites")).contains(&"12".to_string()));
            w.say(&[json!({"t": "answer", "id": "12", "yes": true}), json!({"t": "add", "name": "mira"})]).await;
            until("no", || w.heard("answered").iter().any(|a| *a == json!({"t": "answered", "id": "12", "ok": false, "error": "gone"}))).await;
            assert_eq!(w.fake.invite("12")["state"], "sent");
            until("add", || w.heard("added") == [json!({"t": "added", "ok": false, "error": "unavailable"})]).await;

            // Yes: the code, then the answer, and it leaves the list. Said twice, joined once.
            w.say(&[json!({"t": "answer", "id": "11", "yes": true}), json!({"t": "answer", "id": "11", "yes": true})]).await;
            until("yes", || w.heard("answered").iter().any(|a| a["id"] == "11" && a["ok"] == true)).await;
            assert_eq!(w.heard("join"), [json!({"t": "join", "code": "room-1"})]);
            until("one left", || ids(&last("invites")) == ["13"]).await;
            assert_eq!(w.fake.invite("11")["state"], "accepted");
            // No.
            w.say(&[json!({"t": "answer", "id": "13", "yes": false})]).await;
            until("none left", || ids(&last("invites")).is_empty()).await;
            assert_eq!(w.fake.invite("13")["state"], "declined");
            assert_eq!(w.heard("join").len(), 1);

            // Friends: nothing unasked, then again at every change, not more often than every 2 s.
            let mira = |game: Option<&str>| {
                let a: Vec<Value> = game.iter().map(|g| json!({ "name": g, "type": 0, "created_at": 2, "timestamps": { "start": 1 } })).collect();
                w.fake.cmd(ServerCmd::Send("PRESENCE_UPDATE", json!({ "user": { "id": "300" }, "status": if a.is_empty() { "offline" } else { "online" }, "activities": a })));
            };
            assert!(w.heard("friends").is_empty());
            let find = |v: &Value| v["list"].as_array().unwrap().iter().find(|f| f["id"] == "300").cloned().unwrap();
            w.say(&[json!({"t": "friends"})]).await;
            until("friends", || w.heard("friends").len() == 1).await;
            let asked = Instant::now();
            for g in ["Celeste", "Doom", "Ours"] {
                mira(Some(g));
            }
            until("the news", || w.heard("friends").len() == 2).await;
            assert!(asked.elapsed() > Duration::from_millis(1500), "{:?}", asked.elapsed());
            let f = find(&last("friends"));
            assert_eq!((&f["online"], &f["doing"], &f["playing"]), (&json!(true), &json!("Ours"), &json!(true)));
            mira(None);
            until("offline", || find(&last("friends"))["online"] == false).await;
            assert_eq!((w.heard("friends").len(), &find(&last("friends"))["doing"]), (3, &json!("")));

            // Signed out while it runs: told, and everything of tether goes away.
            assert!(w.heard("me").iter().all(|m| !m["me"].is_null()));
            w.svc.sign_out().await.unwrap();
            until("signed out", || last("me") == json!({"t": "me", "me": null, "can": []})).await;
            until("no friends", || last("friends")["list"] == json!([])).await;
            w.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn too_old_is_one_look_at_the_list() {
            let w = World::new(false).await;
            w.publish("0.1.1", 1);
            w.install().await;
            w.games.play(&w.game()).await;
            until("welcome", || !w.heard("welcome").is_empty()).await;
            assert!(w.heard("welcome")[0]["me"].is_null(), "signed out");
            w.lists.store(0, Ordering::SeqCst);

            // Said over and over, while there is nothing newer.
            for _ in 0..5 {
                w.say(&[json!({"t": "update"}), json!({"t": "update"})]).await;
            }
            until("the look", || w.lists.load(Ordering::SeqCst) == 1).await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(w.lists.load(Ordering::SeqCst), 1);
            let s = w.downloads.snapshot();
            assert!(s.active.is_none() && s.updates.is_empty() && w.games.is_running(&w.id));

            // Signed out, inviting says so.
            w.say(&[json!({"t": "invite", "to": "200", "code": "x"})]).await;
            until("signed out", || w.heard("invited").iter().any(|i| i["error"] == "signed_out")).await;

            // Once the build is there, the next asked-for look finds it. The game that runs is left alone.
            w.publish("0.1.2", 2);
            lock(&w.games.inner.asked).clear();
            w.say(&[json!({"t": "update"})]).await;
            until("the update", || w.games.list()[0].build.as_deref() == Some("0.1.2")).await;
            assert!(w.games.is_running(&w.id) && builds(&w.dir()).contains(&"0.1.1".to_string()));
            w.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_start_that_cannot_happen_says_so_and_forgets_the_code() {
            let mut w = World::new(true).await;
            w.publish("0.1.1", 1);
            w.install().await;
            let r = w.play_in_tether("late").await;
            assert_eq!(w.invited(&r).await.1, Ok(true));
            std::fs::remove_dir_all(w.dir().join("builds")).unwrap();
            std::fs::remove_dir_all(w.tmp.path().join("out")).unwrap();
            w.games.play(&w.game()).await;
            assert!(!w.games.has_join(&w.id) && !w.games.is_running(&w.id));
            let mut failed = false;
            while let Ok(e) = w.events.try_recv() {
                failed |= matches!(e, LaunchEvent::Failed { .. });
            }
            assert!(failed);

            // Uninstalled: it stays in the library, and can be installed again.
            let _ = std::fs::create_dir_all(w.dir().join("builds"));
            w.downloads.uninstall(&w.id).await.unwrap();
            w.games.sync_library().unwrap();
            let g = w.game();
            assert!(!g.installed && g.install_dir.is_none());
            assert_eq!(decide(&format!("manual:{}", w.slug), "Ours", &invite_library(&[g], &[])), PlayAction::Install { game: w.id.clone() });
        }
    }
}
