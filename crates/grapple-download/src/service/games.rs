//! Grapple's own games in the queue: installs and updates through grapple-games, the update checks, and the check
//! before a start.
//!
//! What the queue's database keeps per game (`game.<slug>`): its folder and the highest `seq` seen. Whether it is
//! installed, and which build, is always read from the folder itself.

use super::*;
use grapple_core::job::CANCEL;
use grapple_games::engine as games_engine;
use grapple_games::installed::{self, Current};
use grapple_games::list::GameList;
use serde::{Deserialize, Serialize};

/// One of grapple's own games, as it is on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrappleGame {
    /// `grapple:<slug>`
    pub id: String,
    pub name: String,
    /// Its folder and build, when it is installed.
    pub installed: Option<(PathBuf, Current)>,
}

/// What to do once [`Downloads::before_start`] is through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeforeStart {
    /// Start what is installed (updated, up to date, or the check did not work).
    Start,
    /// The person stopped or paused the update they waited for: do not start.
    Stopped,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    dir: Option<PathBuf>,
    seen: u64,
}

fn id_of(game: &CatalogueGame) -> String {
    format!("grapple:{}", game.slug)
}

fn key(slug: &str) -> String {
    format!("game.{slug}")
}

/// Is there something to do for this build? The same build under a higher `seq` is not an update.
fn newer(list: &GameList, dir: &Path, cur: &Current) -> bool {
    (list.seq > cur.seq && list.build != cur.build) || !installed::missing(dir, cur).is_empty()
}

impl Downloads {
    pub(super) fn grapple_game(&self, id: &str) -> Option<CatalogueGame> {
        let slug = id.strip_prefix("grapple:")?;
        self.inner.cfg.games.iter().find(|g| g.slug == slug).copied()
    }

    /// Every game grapple offers itself, installed or not.
    pub fn grapple_games(&self) -> Vec<GrappleGame> {
        self.inner.cfg.games.iter().map(|g| GrappleGame { id: id_of(g), name: g.name.into(), installed: self.installed_game(g) }).collect()
    }

    fn record(&self, slug: &str) -> Record {
        self.inner.db.setting(&key(slug)).ok().flatten().unwrap_or_default()
    }

    fn edit_record(&self, slug: &str, f: impl FnOnce(&mut Record)) -> Result<()> {
        let _one = self.inner.records.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = self.record(slug);
        f(&mut r);
        self.inner.db.set_setting(&key(slug), &r)
    }

    fn installed_game(&self, game: &CatalogueGame) -> Option<(PathBuf, Current)> {
        let dir = self.record(game.slug).dir?;
        let cur = installed::current(&dir).filter(|c| c.game == game.slug)?;
        Some((dir, cur))
    }

    pub(super) fn wanted(&self, id: &str) -> bool {
        self.inner.wanted.lock().unwrap().contains(id)
    }

    fn disk(&self, game: &CatalogueGame) -> Arc<tokio::sync::Mutex<()>> {
        self.inner.games_disk.lock().unwrap().entry(game.slug).or_default().clone()
    }

    fn games_engine(&self) -> Engine {
        let mut e = self.inner.cfg.games_engine.clone();
        e.connections = self.settings().connections.clamp(1, 32) as usize;
        e.limit = self.inner.limit.clone();
        e.free_space = self.inner.cfg.engine.free_space.clone();
        e
    }

    /// The game's current list, checked, and remembered as seen.
    async fn fetch_game_list(&self, game: &CatalogueGame) -> Result<GameList> {
        let engine = self.games_engine();
        let seen = self.record(game.slug).seen.max(self.installed_game(game).map_or(0, |(_, c)| c.seq));
        let list = match engine.fetch_list(game, seen).await {
            // The list and its signature are two files: asked for in the moment a release appears, they may not
            // belong together.
            Err(grapple_games::Error::Signature) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                engine.fetch_list(game, seen).await?
            }
            r => r?,
        };
        if list.seq > seen {
            self.edit_record(game.slug, |r| r.seen = r.seen.max(list.seq))?;
        }
        Ok(list)
    }

    // ---- update checks

    pub(super) async fn games_loop(&self) {
        if self.inner.cfg.games.is_empty() {
            return;
        }
        tokio::time::sleep(self.inner.cfg.games_first_check).await;
        loop {
            self.check_games().await;
            tokio::time::sleep(self.inner.cfg.games_check_every).await;
        }
    }

    /// Look for updates of the installed ones. A check that fails changes nothing.
    pub(super) async fn check_games(&self) {
        for g in &self.inner.cfg.games {
            if let Err(e) = self.check_game(g).await {
                tracing::info!("downloads: update check of {}: {e}", g.name);
            }
        }
    }

    /// One look at the list. A newer build goes in the queue (or under "Updates", when updating is not automatic);
    /// otherwise nothing happens at all.
    pub(super) async fn check_game(&self, game: &CatalogueGame) -> Result<()> {
        if self.installed_game(game).is_none() {
            return Ok(());
        }
        let list = self.fetch_game_list(game).await?;
        // Read again: an update may have finished meanwhile.
        let Some((dir, cur)) = self.installed_game(game) else { return Ok(()) };
        let id = id_of(game);
        let row = self.inner.db.get(&id)?.filter(|r| r.state != "done");
        if !newer(&list, &dir, &cur) {
            if row.is_some_and(|r| r.kind == DlKind::Update && matches!(r.state.as_str(), "queued" | "error" | AVAILABLE)) && self.running_is(&id).is_none() {
                self.inner.db.remove(&id)?;
                self.changed();
            }
            return Ok(());
        }
        if row.is_some() {
            return Ok(());
        }
        let auto = self.settings().auto_update;
        self.inner.db.put(&Row {
            id,
            store: DlStore::Grapple,
            kind: DlKind::Update,
            target_dir: tilde(dir.parent().unwrap_or(&dir), &self.inner.cfg.home),
            position: self.inner.db.max_position()? + 1,
            state: if auto { "queued".into() } else { AVAILABLE.into() },
            bytes_done: 0,
            bytes_total: None,
            added_at: now(),
            finished_at: None,
            error: None,
        })?;
        self.inner.wake.notify_one();
        self.changed();
        Ok(())
    }

    /// Before a start: a short look at the list, and when there is a newer build, wait for it (it goes first, even
    /// while downloads are paused or another game runs). No answer in time, or an update that fails, never keeps a
    /// game from starting.
    pub async fn before_start(&self, id: &str) -> BeforeStart {
        let Some(game) = self.grapple_game(id) else { return BeforeStart::Start };
        match tokio::time::timeout(self.inner.cfg.games_check_limit, self.check_game(&game)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::info!("downloads: {id} starts without an update check: {e}");
                return BeforeStart::Start;
            }
            Err(_) => {
                tracing::info!("downloads: {id} starts without an update check: no answer in time");
                return BeforeStart::Start;
            }
        }
        let Ok(Some(row)) = self.inner.db.get(id) else { return BeforeStart::Start };
        let whole = self.installed_game(&game).is_some_and(|(d, c)| installed::missing(&d, &c).is_empty());
        if row.kind != DlKind::Update || row.state == "done" || (row.state == AVAILABLE && whole) {
            return BeforeStart::Start;
        }
        self.inner.wanted.lock().unwrap().insert(id.to_string());
        let end = self.update_first(id).await;
        self.inner.wanted.lock().unwrap().remove(id);
        end
    }

    async fn update_first(&self, id: &str) -> BeforeStart {
        if self.running_is(id).is_none() {
            let first = self.inner.db.min_position().unwrap_or(0) - 1;
            if self.inner.db.set_position(id, first).and_then(|()| self.inner.db.set_state(id, "queued", None)).is_err() {
                return BeforeStart::Start;
            }
        }
        self.make_room_for(id);
        self.inner.wake.notify_one();
        self.changed();
        loop {
            let tick = self.inner.tick.notified();
            tokio::pin!(tick);
            tick.as_mut().enable();
            if self.running_is(id).is_none() {
                match self.inner.db.get(id).map(|r| r.map(|r| r.state)) {
                    Ok(None) => return BeforeStart::Stopped,
                    Ok(Some(s)) => match s.as_str() {
                        "done" | "error" => return BeforeStart::Start,
                        "paused" => return BeforeStart::Stopped,
                        _ => {}
                    },
                    Err(_) => return BeforeStart::Start,
                }
            }
            tokio::select! {
                _ = tick => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    // ---- the queue's work

    /// The game's own folder for a row.
    fn game_dir(&self, row: &Row, game: &CatalogueGame) -> Result<PathBuf> {
        match row.kind {
            DlKind::Install => Ok(fsutil::expand_home(&row.target_dir, &self.inner.cfg.home).join(game.folder)),
            DlKind::Update => self.record(game.slug).dir.ok_or_else(|| Error::Invalid("not installed".into())),
        }
    }

    pub(super) async fn run_game(&self, row: &Row, game: &CatalogueGame, running: &Running) -> Result<Ended> {
        let disk = self.disk(game);
        let _disk = disk.lock().await;
        let dir = self.game_dir(row, game)?;
        let (engine, control) = (self.games_engine(), &running.control);
        // `None`: stopped while asking.
        let ask = || async {
            let stop = control.changed();
            tokio::pin!(stop);
            stop.as_mut().enable();
            if !control.running() {
                return None;
            }
            tokio::select! {
                r = self.fetch_game_list(game) => Some(r),
                _ = stop => None,
            }
        };
        let stopped = || async {
            if control.get() != CANCEL {
                return Ok(Ended::Paused);
            }
            let dir = dir.clone();
            blocking(move || Ok(installed::discard(&dir)?)).await?;
            Ok(Ended::Cancelled)
        };
        let Some(list) = ask().await else { return stopped().await };
        let mut list = list?;
        loop {
            let _ = self.inner.db.set_state(&row.id, "downloading", None);
            match engine.install(game, &list, &dir, control, &running.progress).await {
                Ok(games_engine::Outcome::Done(_)) => {
                    self.edit_record(game.slug, |r| r.dir = Some(dir.clone()))?;
                    return Ok(Ended::Done);
                }
                Ok(games_engine::Outcome::Paused) => return Ok(Ended::Paused),
                Ok(games_engine::Outcome::Cancelled) => return Ok(Ended::Cancelled),
                // A new build published in the middle takes the old files away: go on with the new one. The pieces
                // that are here already count for it. `seq` only goes up, so this ends.
                Err(e @ (grapple_games::Error::Network(_) | grapple_games::Error::List(_) | grapple_games::Error::Damaged)) => match ask().await {
                    None => return stopped().await,
                    Some(Ok(new)) if new.seq > list.seq => list = new,
                    Some(_) => return Err(e.into()),
                },
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Throw away what a paused or waiting download left on disk.
    pub(super) async fn discard_game(&self, row: &Row, game: &CatalogueGame) -> Result<()> {
        // Out of the queue first, so it does not start again meanwhile.
        self.inner.db.remove(&row.id)?;
        let Ok(dir) = self.game_dir(row, game) else { return Ok(()) };
        let disk = self.disk(game);
        let _disk = disk.lock().await;
        blocking(move || Ok(installed::discard(&dir)?)).await
    }

    pub(super) async fn plan_game(&self, game: &CatalogueGame) -> Result<InstallPlan> {
        let list = self.fetch_game_list(game).await?;
        let default = self.epic_default_dir();
        let plan = self.games_engine().plan(game, &list, &default.join(game.folder)).await?;
        let targets = self.epic_dirs().iter().map(|d| self.target(d, Some(plan.size), *d == default)).collect();
        Ok(InstallPlan { game: id_of(game), store: DlStore::Grapple, size_bytes: Some(plan.download), targets, protons: None })
    }

    pub(super) fn may_install(&self, game: &CatalogueGame, target: &Path) -> Result<()> {
        if self.installed_game(game).is_some() {
            return Err(Error::Invalid("already installed".into()));
        }
        let dir = target.join(game.folder);
        if !installed::free_for(&dir, game.slug) {
            return Err(Error::Invalid(format!("{} is already used for something else", tilde(&dir, &self.inner.cfg.home))));
        }
        Ok(())
    }

    pub(super) async fn uninstall_game(&self, game: &CatalogueGame) -> Result<()> {
        let id = id_of(game);
        // Taken by the game's own download for as long as that runs.
        let disk = self.disk(game);
        let Ok(_disk) = disk.try_lock() else { return Err(Error::Invalid("it is downloading".into())) };
        let Some(dir) = self.record(game.slug).dir else { return Err(Error::Invalid("not installed".into())) };
        self.inner.db.remove(&id)?;
        // A folder that is gone, or holds something else by now, is only forgotten.
        if installed::current(&dir).is_some_and(|c| c.game == game.slug) {
            blocking(move || Ok(installed::uninstall(&dir)?)).await?;
        }
        self.edit_record(game.slug, |r| r.dir = None)?;
        self.inner.host.games_changed();
        self.changed();
        Ok(())
    }

    /// The new build works (the game said so): delete the older ones. Left for the next time while a download runs.
    pub async fn clean_old_builds(&self, id: &str) {
        let Some(game) = self.grapple_game(id) else { return };
        let disk = self.disk(&game);
        let Ok(_disk) = disk.try_lock() else { return };
        let Some((dir, _)) = self.installed_game(&game) else { return };
        match blocking(move || Ok(installed::clean_old(&dir)?)).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("downloads: {id}: freed {} MB of old builds", n / 1_000_000),
            Err(e) => tracing::info!("downloads: {id}: old builds: {e}"),
        }
    }
}
