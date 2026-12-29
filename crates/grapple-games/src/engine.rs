//! Installing and updating a published game.
//!
//! 1. Fetch the signed list and its file list ([`crate::list`] checks both).
//! 2. For every piece of the new build: already in `staging` (an earlier try)? In a build on disk? Else download it.
//!    Every piece is hashed wherever it comes from, so a resume needs no journal and a damaged file on disk is
//!    noticed and downloaded instead.
//! 3. Download the missing pieces as single byte ranges of the pack (GitHub does not do several in one request),
//!    neighbours together.
//! 4. Hash every finished file, move the build into `builds`, point `current.json` at it.

use crate::catalogue::CatalogueGame;
use crate::error::{Error, Result};
use crate::installed::{self, Current};
use crate::list::{FileList, GameList, MAX_FILES_LIST, MAX_LIST, file_name, game_path, open_list, sha256_hex, this_system};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use grapple_core::fsutil::{self, FreeSpaceFn};
use grapple_core::job::{CANCEL, Control, Phase, Progress};
use grapple_core::ratelimit::RateLimit;
use reqwest::{StatusCode, Url, header};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Neighbouring pieces are fetched together up to this much.
const RANGE: u64 = 8 << 20;

/// Where files may come from, redirects included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosts {
    /// GitHub releases: `https://github.com/...` and the file hosts it sends downloads to.
    GitHub,
    /// `http://127.0.0.1:<port>`, for tests and for trying a build before it is published.
    Loopback,
}

impl Hosts {
    pub fn allows(self, u: &Url) -> bool {
        let host = u.host_str().unwrap_or_default();
        let plain = u.username().is_empty() && u.password().is_none();
        plain
            && match self {
                Hosts::GitHub => u.scheme() == "https" && u.port().is_none() && (host == "github.com" || host.ends_with(".githubusercontent.com")),
                Hosts::Loopback => u.scheme() == "http" && host == "127.0.0.1",
            }
    }
}

#[derive(Clone)]
pub struct Engine {
    http: reqwest::Client,
    hosts: Hosts,
    pub connections: usize,
    pub limit: Arc<RateLimit>,
    /// Waits before each retry; a piece that arrives starts the count again.
    pub retry_backoff: Vec<Duration>,
    pub free_space: FreeSpaceFn,
    /// Space that must stay free besides the game.
    pub reserve: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done(Current),
    Paused,
    Cancelled,
}

/// What an install or update would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub build: String,
    /// Bytes to download, given the builds on disk.
    pub download: u64,
    /// The new build's size on disk (the old one stays until the new one has run).
    pub size: u64,
}

/// One place on disk where a piece can be read.
struct Place {
    path: PathBuf,
    at: u64,
}

/// A piece of the new build and the places it goes.
#[derive(Clone)]
struct Need {
    sha256: String,
    size: u32,
    at: u64,
    packed: u32,
    to: Arc<Vec<(PathBuf, u64)>>,
}

fn io_at(p: &Path) -> impl FnOnce(std::io::Error) -> Error {
    move |e| Error::file(p, e)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::Invalid(e.to_string()))?
}

impl Engine {
    pub fn new(hosts: Hosts) -> Result<Engine> {
        let policy = reqwest::redirect::Policy::custom(move |a| {
            if a.previous().len() > 5 {
                a.error("too many redirects")
            } else if hosts.allows(a.url()) {
                a.follow()
            } else {
                a.error("redirected to an unknown server")
            }
        });
        let http = reqwest::Client::builder()
            .user_agent(concat!("grapple/", env!("CARGO_PKG_VERSION")))
            .redirect(policy)
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Engine {
            http,
            hosts,
            connections: 4,
            limit: Arc::new(RateLimit::new(0)),
            retry_backoff: vec![Duration::from_millis(500), Duration::from_secs(2), Duration::from_secs(5)],
            free_space: fsutil::real_free_space(),
            reserve: 1 << 30,
        })
    }

    /// The address of a file next to the list.
    fn beside(&self, game: &CatalogueGame, name: &str) -> Result<Url> {
        let mut u = Url::parse(game.list_url).map_err(|e| Error::Invalid(format!("list address: {e}")))?;
        if !self.hosts.allows(&u) || !file_name(name) {
            return Err(Error::Invalid(format!("not an address grapple downloads from: {name}")));
        }
        u.path_segments_mut().map_err(|()| Error::Invalid("list address".into()))?.pop().push(name);
        Ok(u)
    }

    async fn get_small(&self, u: Url, max: usize) -> Result<Vec<u8>> {
        let mut res = self.http.get(u).send().await?;
        if res.status() != StatusCode::OK {
            return Err(Error::Network(format!("the server answered {}", res.status())));
        }
        let mut out = Vec::new();
        while let Some(b) = res.chunk().await? {
            if out.len() + b.len() > max {
                return Err(Error::List("too large".into()));
            }
            out.extend_from_slice(&b);
        }
        Ok(out)
    }

    /// The game's current list. `seen` is the highest `seq` grapple has seen for it: an older list is refused, so
    /// nobody can send people back to a build with a known hole.
    pub async fn fetch_list(&self, game: &CatalogueGame, seen: u64) -> Result<GameList> {
        let keys = game.public_keys()?;
        let name = game.list_url.rsplit('/').next().unwrap_or_default().to_string();
        let (list, sig) = (self.beside(game, &name)?, self.beside(game, &format!("{name}.sig"))?);
        let (list, sig) = tokio::try_join!(self.get_small(list, MAX_LIST), self.get_small(sig, 1024))?;
        let l = open_list(&list, &sig, &keys, game.slug)?;
        if l.seq < seen {
            return Err(Error::Older { got: l.seq, seen });
        }
        Ok(l)
    }

    async fn fetch_files(&self, game: &CatalogueGame, list: &GameList) -> Result<(Vec<u8>, FileList)> {
        let r = list.system(&this_system())?;
        let bytes = self.get_small(self.beside(game, &r.files)?, MAX_FILES_LIST).await?;
        let files = FileList::open(&bytes, r, &list.build)?;
        Ok((bytes, files))
    }

    /// What installing `list` into `game_dir` would download.
    pub async fn plan(&self, game: &CatalogueGame, list: &GameList, game_dir: &Path) -> Result<Plan> {
        let (_, files) = self.fetch_files(game, list).await?;
        let old = installed::current(game_dir).and_then(|c| installed::file_list(game_dir, &c.folder));
        let have: HashSet<&str> = old.iter().flat_map(|l| &l.chunks).map(|c| c.sha256.as_str()).collect();
        Ok(Plan { build: list.build.clone(), download: files.download_size(&have), size: files.size() })
    }

    /// Install or update to `list`. Pausing keeps what is there; calling it again goes on from it.
    pub async fn install(&self, game: &CatalogueGame, list: &GameList, game_dir: &Path, control: &Arc<Control>, progress: &Arc<Progress>) -> Result<Outcome> {
        let r = self.install_inner(game, list, game_dir, control, progress).await;
        if control.get() == CANCEL && !matches!(r, Ok(Outcome::Done(_))) {
            let dir = game_dir.to_path_buf();
            blocking(move || {
                installed::drop_staging(&dir)?;
                // Only when nothing else is in it (a cancelled first install).
                let _ = fs::remove_dir(&dir);
                Ok(())
            })
            .await?;
            return Ok(Outcome::Cancelled);
        }
        if !control.running() && r.is_err() {
            return Ok(Outcome::Paused);
        }
        r
    }

    async fn install_inner(&self, game: &CatalogueGame, list: &GameList, game_dir: &Path, control: &Arc<Control>, progress: &Arc<Progress>) -> Result<Outcome> {
        progress.set_phase(Phase::Starting);
        if let Some(c) = installed::current(game_dir)
            && c.build == list.build
            && installed::missing(game_dir, &c).is_empty()
        {
            return Ok(Outcome::Done(c));
        }
        let (bytes, files) = self.fetch_files(game, list).await?;
        let files = Arc::new(files);

        let (dir, f, c, p, space, reserve) = (game_dir.to_path_buf(), files.clone(), control.clone(), progress.clone(), self.free_space.clone(), self.reserve);
        let Some(missing) = blocking(move || prepare(&dir, &bytes, &f, &c, &p, &space, reserve)).await? else {
            return Ok(Outcome::Paused);
        };

        progress.set_phase(Phase::Downloading);
        self.download(self.beside(game, &files.pack)?, missing, control, progress).await?;
        if !control.running() {
            return Ok(Outcome::Paused);
        }

        progress.set_phase(Phase::Verifying);
        let (dir, f, c, p, l) = (game_dir.to_path_buf(), files, control.clone(), progress.clone(), list.clone());
        blocking(move || finish(&dir, &f, &l, &c, &p)).await
    }

    async fn download(&self, pack: Url, mut missing: Vec<Need>, control: &Arc<Control>, progress: &Arc<Progress>) -> Result<()> {
        missing.sort_by_key(|n| n.at);
        let mut groups: Vec<Vec<Need>> = Vec::new();
        for n in missing {
            match groups.last_mut() {
                Some(g) if g.last().is_some_and(|l| l.at + u64::from(l.packed) == n.at) && n.at + u64::from(n.packed) - g[0].at <= RANGE => g.push(n),
                _ => groups.push(vec![n]),
            }
        }
        let mut waiting = groups.into_iter();
        let mut running = FuturesUnordered::new();
        loop {
            while running.len() < self.connections.max(1) && control.running() {
                let Some(g) = waiting.next() else { break };
                running.push(self.fetch_group(pack.clone(), g, control.clone(), progress.clone()));
            }
            match running.next().await {
                Some(r) => r?,
                None => return Ok(()),
            }
        }
    }

    async fn fetch_group(&self, pack: Url, group: Vec<Need>, control: Arc<Control>, progress: Arc<Progress>) -> Result<()> {
        let (mut next, mut tries) = (0, 0);
        while next < group.len() && control.running() {
            let before = next;
            let Err(e) = self.fetch_range(&pack, &group, &mut next, &control, &progress).await else { continue };
            if next > before {
                tries = 0;
            }
            // Nothing a retry would change.
            if matches!(e, Error::File { .. } | Error::Invalid(_)) {
                return Err(e);
            }
            let Some(wait) = self.retry_backoff.get(tries) else { return Err(e) };
            tries += 1;
            tracing::info!("games: download: {e}; try {tries}");
            let stop = control.changed();
            tokio::pin!(stop);
            stop.as_mut().enable();
            if control.running() {
                tokio::select! {
                    _ = tokio::time::sleep(*wait) => {}
                    _ = stop => {}
                }
            }
        }
        Ok(())
    }

    /// Fetch `group[*next..]` in one request, moving `next` on as pieces are written.
    async fn fetch_range(&self, pack: &Url, group: &[Need], next: &mut usize, control: &Control, progress: &Arc<Progress>) -> Result<()> {
        let stop = control.changed();
        tokio::pin!(stop);
        stop.as_mut().enable();
        if !control.running() {
            return Ok(());
        }
        let from = group[*next].at;
        let end = group.last().map_or(from, |n| n.at + u64::from(n.packed));
        let request = self.http.get(pack.clone()).header(header::RANGE, format!("bytes={from}-{}", end - 1)).send();
        let mut res = tokio::select! {
            r = request => r?,
            _ = &mut stop => return Ok(()),
        };
        let starts = res.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with(&format!("bytes {from}-")));
        if res.status() != StatusCode::PARTIAL_CONTENT || !starts {
            return Err(Error::Network(format!("the server answered {} to a range", res.status())));
        }
        let mut buf: Vec<u8> = Vec::new();
        while *next < group.len() {
            let piece = tokio::select! {
                r = res.chunk() => r?,
                _ = &mut stop => return Ok(()),
            };
            let Some(piece) = piece else { return Err(Error::Network("the connection ended early".into())) };
            progress.network.fetch_add(piece.len() as u64, Ordering::Relaxed);
            self.limit.take(piece.len()).await;
            buf.extend_from_slice(&piece);
            while let Some(n) = group.get(*next).filter(|n| buf.len() >= n.packed as usize) {
                let rest = buf.split_off(n.packed as usize);
                let (packed, need) = (std::mem::replace(&mut buf, rest), n.clone());
                blocking(move || {
                    let data = unpack(&packed, need.size, &need.sha256)?;
                    write_piece(&data, &need.to)
                })
                .await?;
                progress.done.fetch_add(n.packed.into(), Ordering::Relaxed);
                *next += 1;
            }
        }
        Ok(())
    }
}

/// Unpack a piece; never more than its stated size, and only if it is the right one.
pub(crate) fn unpack(packed: &[u8], size: u32, sha256: &str) -> Result<Vec<u8>> {
    let data = zstd::bulk::decompress(packed, size as usize).map_err(|_| Error::Damaged)?;
    if data.len() == size as usize && sha256_hex(&data) == sha256 { Ok(data) } else { Err(Error::Damaged) }
}

fn write_piece(data: &[u8], to: &[(PathBuf, u64)]) -> Result<()> {
    for (p, at) in to {
        let f = fsutil::open_game_file(p, false).map_err(io_at(p))?;
        fsutil::write_at(&f, data, *at).map_err(io_at(p))?;
    }
    Ok(())
}

fn holds(f: &File, at: u64, size: u32, sha256: &str, buf: &mut Vec<u8>) -> bool {
    buf.resize(size as usize, 0);
    fsutil::read_at(f, buf, at).is_ok() && sha256_hex(buf) == sha256
}

/// Where the pieces of a build in `root` are.
fn places(root: &Path, l: &FileList, into: &mut HashMap<String, Vec<Place>>) {
    for f in &l.files {
        let Some(p) = game_path(&f.path).map(|p| root.join(p)) else { continue };
        let mut at = 0;
        for c in f.chunks.iter().map(|i| &l.chunks[*i as usize]) {
            into.entry(c.sha256.clone()).or_default().push(Place { path: p.clone(), at });
            at += u64::from(c.size);
        }
    }
}

/// The builds on disk whose pieces can be used: installed ones, and other builds a download was stopped for.
fn sources(game_dir: &Path, build: &str) -> HashMap<String, Vec<Place>> {
    let mut out = HashMap::new();
    let names = |d: &Path| -> Vec<String> { fs::read_dir(d).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default() };
    let mut folders = names(&installed::builds(game_dir));
    // The build that runs today first: it is the likeliest to be whole.
    let cur = installed::current(game_dir).map(|c| c.folder);
    folders.sort_by_key(|f| Some(f) != cur.as_ref());
    for f in folders {
        if let Some(l) = installed::file_list(game_dir, &f) {
            places(&installed::builds(game_dir).join(&f), &l, &mut out);
        }
    }
    let staging = installed::staging(game_dir);
    for n in names(&staging) {
        if let Some(b) = n.strip_suffix(".json").filter(|b| *b != build)
            && let Some(l) = fs::read(staging.join(&n)).ok().and_then(|x| FileList::parse(&x).ok())
        {
            places(&staging.join(b), &l, &mut out);
        }
    }
    out
}

/// Make the new build's files and fill in every piece that is already on this computer. Returns what must be
/// downloaded, or `None` when it was paused.
fn prepare(game_dir: &Path, list_bytes: &[u8], files: &FileList, control: &Control, progress: &Progress, space: &FreeSpaceFn, reserve: u64) -> Result<Option<Vec<Need>>> {
    let staging = installed::staging(game_dir);
    let root = staging.join(&files.build);
    // What each piece is for.
    let mut to: HashMap<&str, Vec<(PathBuf, u64)>> = HashMap::new();
    let mut paths = Vec::new();
    for f in &files.files {
        let rel = game_path(&f.path).ok_or_else(|| Error::List("unsafe path".into()))?;
        let p = root.join(&rel);
        let mut at = 0;
        for c in f.chunks.iter().map(|i| &files.chunks[*i as usize]) {
            to.entry(&c.sha256).or_default().push((p.clone(), at));
            at += u64::from(c.size);
        }
        paths.push((rel, p, f.size));
    }

    let mut local = sources(game_dir, &files.build);
    let mut buf = Vec::new();
    // What an earlier try left behind.
    let mut staged: HashSet<(PathBuf, u64)> = HashSet::new();
    let mut seen = HashSet::new();
    let mut chunks = Vec::new();
    for c in &files.chunks {
        if to.contains_key(c.sha256.as_str()) && seen.insert(c.sha256.as_str()) {
            chunks.push(c);
        }
    }
    let mut have = 0;
    for c in &chunks {
        if !control.running() {
            return Ok(None);
        }
        for t in &to[c.sha256.as_str()] {
            if File::open(&t.0).is_ok_and(|f| holds(&f, t.1, c.size, &c.sha256, &mut buf)) {
                staged.insert(t.clone());
                have += u64::from(c.size);
            }
        }
    }

    let free = space(game_dir).map_err(io_at(game_dir))?.free;
    if free < (files.size() - have).saturating_add(reserve) {
        return Err(Error::NoSpace(fsutil::mount_point(game_dir).unwrap_or_else(|| game_dir.to_path_buf()).display().to_string()));
    }
    let inside = Path::new("staging").join(&files.build);
    fsutil::check_no_links(game_dir, &inside.join("x")).map_err(io_at(&staging))?;
    fs::create_dir_all(&root).map_err(io_at(&root))?;
    installed::write_whole(&staging.join(format!("{}.json", files.build)), list_bytes)?;
    for (rel, p, size) in &paths {
        fsutil::check_no_links(game_dir, &inside.join(rel)).map_err(io_at(p))?;
        if let Some(d) = p.parent() {
            fs::create_dir_all(d).map_err(io_at(d))?;
        }
        let f = fsutil::open_game_file(p, true).map_err(io_at(p))?;
        f.set_len(*size).map_err(io_at(p))?;
    }

    let (mut missing, mut total, mut done) = (Vec::new(), 0, 0);
    for c in chunks {
        if !control.running() {
            return Ok(None);
        }
        let all = &to[c.sha256.as_str()];
        let open: Vec<_> = all.iter().filter(|t| !staged.contains(*t)).cloned().collect();
        let known = local.remove(&c.sha256).unwrap_or_default();
        if open.is_empty() {
            // Downloaded before the pause (or copied, when a build here has it).
            if known.is_empty() {
                total += u64::from(c.packed);
                done += u64::from(c.packed);
            }
            continue;
        }
        let here = all.iter().filter(|t| staged.contains(*t)).map(|t| Place { path: t.0.clone(), at: t.1 });
        let copied = here.chain(known).any(|p| File::open(&p.path).is_ok_and(|f| holds(&f, p.at, c.size, &c.sha256, &mut buf)));
        if copied {
            write_piece(&buf, &open)?;
        } else {
            total += u64::from(c.packed);
            missing.push(Need { sha256: c.sha256.clone(), size: c.size, at: c.at, packed: c.packed, to: Arc::new(open) });
        }
    }
    progress.total.store(total, Ordering::Relaxed);
    progress.done.store(done, Ordering::Relaxed);
    Ok(Some(missing))
}

/// Check the finished files and make the build the current one.
fn finish(game_dir: &Path, files: &FileList, list: &GameList, control: &Control, progress: &Progress) -> Result<Outcome> {
    let staging = installed::staging(game_dir);
    let root = staging.join(&files.build);
    for f in &files.files {
        if !control.running() {
            return Ok(Outcome::Paused);
        }
        let p = root.join(game_path(&f.path).ok_or_else(|| Error::List("unsafe path".into()))?);
        if installed::hash_file(&p).map_err(io_at(&p))? != f.sha256 {
            // Every piece was right when it was written, so the disk (or the publisher) is wrong. Start this file over.
            let _ = fs::remove_file(&p);
            return Err(Error::Damaged);
        }
        fsutil::open_game_file(&p, false).and_then(|h| h.sync_all()).map_err(io_at(&p))?;
        if f.exec || f.path == files.start {
            fsutil::set_executable(&p).map_err(io_at(&p))?;
        }
    }
    progress.set_phase(Phase::Installing);
    // A folder of its own even when this build was here before (a repair must not touch files in use).
    let builds = installed::builds(game_dir);
    for d in ["builds/x", "lists/x"] {
        fsutil::check_no_links(game_dir, Path::new(d)).map_err(io_at(game_dir))?;
    }
    fs::create_dir_all(&builds).map_err(io_at(&builds))?;
    let folder = (1..).map(|n| if n == 1 { files.build.clone() } else { format!("{}-{n}", files.build) }).find(|n| fs::symlink_metadata(builds.join(n)).is_err()).unwrap_or_default();
    let bytes = fs::read(staging.join(format!("{}.json", files.build))).map_err(io_at(&staging))?;
    installed::write_whole(&installed::list_file(game_dir, &folder), &bytes)?;
    installed::rename(&root, &builds.join(&folder))?;
    installed::sync_dir(&builds);
    let cur = Current { v: 1, game: list.game.clone(), build: files.build.clone(), seq: list.seq, start: files.start.clone(), folder, size: files.size() };
    installed::set_current(game_dir, &cur)?;
    let _ = installed::drop_staging(game_dir);
    Ok(Outcome::Done(cur))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_servers() {
        let u = |s: &str| Url::parse(s).unwrap();
        for ok in ["https://github.com/a/b/releases/latest/download/x.json", "https://release-assets.githubusercontent.com/x?sig=1"] {
            assert!(Hosts::GitHub.allows(&u(ok)), "{ok}");
        }
        for no in ["http://github.com/a", "https://github.com.evil.example/a", "https://evilgithubusercontent.com/a", "https://github.com:8443/a", "https://u:p@github.com/a", "http://127.0.0.1:1/a", "file:///etc/passwd"] {
            assert!(!Hosts::GitHub.allows(&u(no)), "{no}");
        }
        assert!(Hosts::Loopback.allows(&u("http://127.0.0.1:8080/a")));
        assert!(!Hosts::Loopback.allows(&u("http://192.168.1.2/a")));
    }

    #[test]
    fn a_piece_never_unpacks_past_its_size() {
        let data = vec![7u8; 100_000];
        let packed = zstd::bulk::compress(&data, 3).unwrap();
        assert_eq!(unpack(&packed, 100_000, &sha256_hex(&data)).unwrap(), data);
        assert!(matches!(unpack(&packed, 99_999, &sha256_hex(&data)), Err(Error::Damaged)));
        assert!(matches!(unpack(&packed, 100_001, &sha256_hex(&data)), Err(Error::Damaged)));
        assert!(matches!(unpack(&packed, 100_000, &sha256_hex(b"x")), Err(Error::Damaged)));
    }
}
