//! Installing and updating one Epic game (the algorithm of `docs/DOWNLOADS_PLAN.md` "Install algorithm").
//!
//! 1. Plan: which files to build (all of them for an install; new and changed ones for an update), the space they
//!    need, and for every chunk the places its bytes go.
//! 2. Preallocate every file at its final size.
//!    An update first copies what the installed build already has (one file after another, each one remembered).
//! 3. Download each chunk once (`connections` at a time, ordered by the first file that needs it), verify it,
//!    write it to every place with positional writes, drop it.
//! 4. Journal: finished chunk ids go to `.grapple-download/journal` once their data is synced. Resume skips them.
//! 5. Verify every built file (SHA-1, each good one remembered); re-download a damaged file's chunks once.
//! 6. Finalize: executable bits, links, the manifest file and the `installed.json` entry; for an update, move
//!    staged files over the old ones and remove deleted files.
//!
//! All state of a running job lives in `<install_path>/.grapple-download/` (job.json, the manifest, the journal, the
//! update's staging folder), so a download resumes after a crash or reboot with no network call but the chunks.
//!
//! Throwing a job away ([`discard_blocking`]) deletes the state folder and the files the job itself made, by name:
//! never a folder with whatever is in it.

use crate::chunk;
use crate::error::{Error, Result};
use crate::fsutil::{self, FreeSpaceFn};
use crate::legendary::{self, EpicMeta};
use crate::manifest::{self, FileEntry, Guid, Manifest};
use crate::ratelimit::RateLimit;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub use grapple_core::job::{CANCEL, Control, PAUSE, Phase, Progress};

pub const STATE_DIR: &str = ".grapple-download";
pub const GB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Install,
    Update,
}

#[derive(Clone)]
pub struct EngineConfig {
    pub http: reqwest::Client,
    pub connections: usize,
    /// Waits before each retry of a chunk (0.5 s, 2 s, 5 s).
    pub retry_backoff: Vec<Duration>,
    /// How often written chunks are synced and journaled.
    pub flush_every: Duration,
    pub free_space: FreeSpaceFn,
    /// Space that must stay free besides the game.
    pub reserve: u64,
    pub limit: Arc<RateLimit>,
    /// Is the game running? Asked just before an update replaces its files; if so, the job stops as paused, with only
    /// that step left.
    pub in_use: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl EngineConfig {
    pub fn new(http: reqwest::Client) -> EngineConfig {
        EngineConfig {
            http,
            connections: 8,
            retry_backoff: vec![Duration::from_millis(500), Duration::from_secs(2), Duration::from_secs(5)],
            flush_every: Duration::from_secs(3),
            free_space: fsutil::real_free_space(),
            reserve: GB,
            limit: Arc::new(RateLimit::new(0)),
            in_use: None,
        }
    }
}

/// A build to install: its manifest and the CDN folders its chunks are in.
#[derive(Clone)]
pub struct Build {
    pub manifest_bytes: Vec<u8>,
    pub manifest: Manifest,
    pub base_urls: Vec<String>,
}

impl Build {
    pub fn new(manifest_bytes: Vec<u8>, base_urls: Vec<String>) -> Result<Build> {
        let manifest = manifest::parse(&manifest_bytes)?;
        Ok(Build { manifest_bytes, manifest, base_urls })
    }
}

pub struct Job {
    pub kind: Kind,
    pub meta: EpicMeta,
    /// The game's own folder (`<drive folder>/<FolderName>`).
    pub install_path: PathBuf,
    pub legendary_dir: PathBuf,
    /// Add the install to legendary's game list (`installed.json` and its manifest). Off for Epic's overlay, which
    /// is not a game.
    pub register: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done { version: String, install_size: u64 },
    Paused,
    Cancelled,
}

/// `job.json` in the state folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobFile {
    pub kind: Kind,
    pub app_name: String,
    pub build_version: String,
    pub base_urls: Vec<String>,
    /// Update only: the version that was installed when it began. With another one there by now (Heroic updated the
    /// game meanwhile), the job is worth nothing.
    #[serde(default)]
    pub from_version: Option<String>,
    /// Update only: the files being rebuilt (manifest names).
    #[serde(default)]
    pub changed: Vec<String>,
}

pub fn state_dir(install_path: &Path) -> PathBuf {
    install_path.join(STATE_DIR)
}

/// The job saved in an install folder, with its build (to resume without asking Epic again).
pub fn saved(install_path: &Path) -> Option<(JobFile, Build)> {
    let dir = state_dir(install_path);
    let job = saved_job(&dir)?;
    let bytes = std::fs::read(dir.join("manifest")).ok()?;
    let build = Build::new(bytes, job.base_urls.clone()).ok()?;
    (build.manifest.meta.build_version == job.build_version).then_some((job, build))
}

fn saved_job(state: &Path) -> Option<JobFile> {
    serde_json::from_slice(&std::fs::read(state.join("job.json")).ok()?).ok()
}

/// The saved job `job` can go on with: the same game and kind, and for an update the game is still the version it
/// began with.
pub fn resumable(job: &Job) -> Option<(JobFile, Build)> {
    let (jf, b) = saved(&job.install_path)?;
    let same = jf.kind == job.kind && jf.app_name == job.meta.app_name;
    let fresh = job.kind == Kind::Install || (jf.from_version.is_some() && jf.from_version == installed_version(&job.legendary_dir, &jf.app_name));
    (same && fresh).then_some((jf, b))
}

fn installed_version(legendary_dir: &Path, app: &str) -> Option<String> {
    legendary::installed_entry(legendary_dir, app).ok()??.get("version")?.as_str().map(str::to_string)
}

/// A path as the disk has it (links followed, for the part that exists), to tell whether two are the same folder.
pub(crate) fn real(p: &Path) -> PathBuf {
    let found = fsutil::existing_ancestor(p).and_then(|a| Some(a.canonicalize().ok()?.join(p.strip_prefix(&a).ok()?)));
    let r: PathBuf = found.unwrap_or_else(|| p.to_path_buf()).components().collect();
    if cfg!(windows) { PathBuf::from(r.to_string_lossy().to_lowercase()) } else { r }
}

/// The installed game whose folder this is (by app name).
fn owner(install: &Path, legendary_dir: &Path) -> Result<Option<String>> {
    let here = real(install);
    let egl = grapple_core::egl::default_dir().map(|d| grapple_core::egl::installed(&d)).unwrap_or_default();
    let all = legendary::install_dirs(legendary_dir)?.into_iter().chain(egl.into_iter().map(|g| (g.app_name, g.install_location)));
    Ok(all.into_iter().find(|(_, d)| real(d) == here).map(|(app, _)| app))
}

/// Which files of the manifest are done with a step: their numbers, one a line, added as they finish. Only whole
/// lines count, so a line cut off by a crash is a file done again.
struct Marks {
    have: HashSet<usize>,
    file: Mutex<File>,
}

impl Marks {
    fn open(path: &Path) -> Result<Marks> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let whole = text.rsplit_once('\n').map_or("", |x| x.0);
        let have: HashSet<usize> = whole.lines().filter_map(|l| l.parse().ok()).collect();
        let clean: String = have.iter().map(|n| format!("{n}\n")).collect();
        std::fs::write(path, clean).map_err(io_at(path))?;
        let file = OpenOptions::new().append(true).open(path).map_err(io_at(path))?;
        Ok(Marks { have, file: Mutex::new(file) })
    }

    /// Losing one costs doing that file again, so a mark that cannot be written is no error.
    fn add(&self, n: usize) {
        let _ = self.file.lock().unwrap_or_else(|e| e.into_inner()).write_all(format!("{n}\n").as_bytes());
    }
}

/// Write a file so that after a power cut it is the old one, the new one, or not there: never half of it.
fn write_whole(p: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = p.with_extension("tmp");
    File::create(&tmp).and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all())).map_err(io_at(&tmp))?;
    rename(&tmp, p)?;
    if cfg!(unix)
        && let Some(d) = p.parent().and_then(|d| File::open(d).ok())
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Windows refuses to replace a file a virus scanner is still reading, so a rename gets a few tries there.
fn rename(from: &Path, to: &Path) -> Result<()> {
    let mut tries = if cfg!(windows) { 20 } else { 1 };
    loop {
        tries -= 1;
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(_) if tries > 0 => std::thread::sleep(Duration::from_millis(150)),
            Err(e) => return Err(Error::file(to, e)),
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::Invalid(e.to_string()))
}

fn read_journal(path: &Path) -> HashSet<Guid> {
    std::fs::read_to_string(path).map(|t| t.lines().filter_map(Guid::parse).collect()).unwrap_or_default()
}

/// One place a chunk's bytes go.
#[derive(Debug, Clone, Copy)]
struct Target {
    file: usize,
    file_offset: u64,
    chunk_offset: u32,
    size: u32,
}

struct Plan {
    /// Files to build, as indexes into the manifest's file list.
    files: Vec<usize>,
    /// Where each file is written (the install folder, or staging for an update).
    paths: Vec<PathBuf>,
    /// Chunk index → targets, in download order.
    chunks: Vec<(usize, Vec<Target>)>,
}

fn build_plan(m: &Manifest, files: Vec<usize>, root: &Path) -> Result<Plan> {
    let idx = m.chunk_index();
    let mut order: Vec<usize> = Vec::new();
    let mut targets: HashMap<usize, Vec<Target>> = HashMap::new();
    let mut paths = Vec::with_capacity(files.len());
    for (slot, &fi) in files.iter().enumerate() {
        let f = &m.files[fi];
        let rel = fsutil::safe_rel(&f.name).ok_or_else(|| Error::Format(format!("unsafe file name {:?}", f.name)))?;
        paths.push(root.join(rel));
        if f.is_symlink() {
            continue;
        }
        let mut at = 0u64;
        for p in &f.parts {
            let ci = idx[&p.guid];
            let t = targets.entry(ci).or_insert_with(|| {
                order.push(ci);
                Vec::new()
            });
            t.push(Target { file: slot, file_offset: at, chunk_offset: p.offset, size: p.size });
            at += p.size as u64;
        }
    }
    let chunks = order.into_iter().map(|ci| (ci, targets.remove(&ci).unwrap_or_default())).collect();
    Ok(Plan { files, paths, chunks })
}

/// Bytes of an update that the old build already has: copied from the old file on disk instead of downloaded.
#[derive(Debug, Clone)]
struct Reuse {
    /// The file being built (a slot of [`Plan::files`]).
    file: usize,
    file_offset: u64,
    /// The old file the bytes come from (inside the install folder), and where.
    src: PathBuf,
    src_offset: u64,
    size: u64,
}

/// The installed build's manifest (the version `installed.json` names), if it was kept.
fn old_manifest(legendary_dir: &Path, app: &str) -> Option<Manifest> {
    let entry = legendary::installed_entry(legendary_dir, app).ok()??;
    let version = entry.get("version")?.as_str()?.to_string();
    let bytes = std::fs::read(legendary::manifest_path(legendary_dir, app, &version).ok()?).ok()?;
    manifest::parse(&bytes).ok()
}

/// Turn every target whose bytes the old build has into a [`Reuse`]; a chunk is then downloaded only for the
/// targets left (chunks left with none are dropped). Sources are old files that are still the old build on disk
/// (right size, no link on the way). `changed_ok`: files the update replaces may be sources too (not once moving
/// staged files into place has begun, as those may already hold the new build). Blocking.
fn split_reuse(plan: &mut Plan, m: &Manifest, old: &Manifest, install: &Path, changed: &HashSet<&str>, changed_ok: bool) -> Vec<Reuse> {
    struct At {
        file: usize,
        pos: u64,
        chunk_offset: u32,
        size: u32,
    }
    let mut by_guid: HashMap<Guid, Vec<At>> = HashMap::new();
    let mut src: Vec<Option<PathBuf>> = vec![None; old.files.len()];
    for (fi, f) in old.files.iter().enumerate() {
        if f.is_symlink() || (!changed_ok && changed.contains(f.name.as_str())) {
            continue;
        }
        let Some(rel) = fsutil::safe_rel(&f.name) else { continue };
        let path = install.join(&rel);
        if fsutil::check_no_links(install, &rel).is_err() || !std::fs::symlink_metadata(&path).is_ok_and(|md| md.is_file() && md.len() == f.size()) {
            continue;
        }
        src[fi] = Some(path);
        let mut pos = 0u64;
        for p in &f.parts {
            by_guid.entry(p.guid).or_default().push(At { file: fi, pos, chunk_offset: p.offset, size: p.size });
            pos += p.size as u64;
        }
    }
    let mut out = Vec::new();
    for (ci, targets) in plan.chunks.iter_mut() {
        let Some(have) = by_guid.get(&m.chunks[*ci].guid) else { continue };
        targets.retain(|t| {
            let (start, end) = (t.chunk_offset as u64, t.chunk_offset as u64 + t.size as u64);
            match have.iter().find(|a| a.chunk_offset as u64 <= start && end <= a.chunk_offset as u64 + a.size as u64) {
                Some(a) => {
                    let path = src[a.file].clone().expect("only usable files are indexed");
                    out.push(Reuse { file: t.file, file_offset: t.file_offset, src: path, src_offset: a.pos + (start - a.chunk_offset as u64), size: t.size as u64 });
                    false
                }
                None => true,
            }
        });
    }
    plan.chunks.retain(|(_, t)| !t.is_empty());
    out
}

/// Copy the reused bytes into the files being built, one file after another; a finished one is synced and marked, so
/// a pause keeps it. `numbers`: each slot's number in the manifest. `Ok(false)`: paused or cancelled. Blocking.
fn copy_reused(mut reuse: Vec<Reuse>, paths: &[PathBuf], numbers: &[usize], marks: &Marks, control: &Control, progress: &Progress) -> Result<bool> {
    reuse.sort_by_key(|r| (r.file, r.file_offset));
    let mut buf = vec![0u8; 4 << 20];
    let mut src: Option<(PathBuf, File)> = None;
    let mut kernel = true;
    for parts in reuse.chunk_by(|a, b| a.file == b.file) {
        let p = &paths[parts[0].file];
        let d = fsutil::open_game_file(p, false).map_err(io_at(p))?;
        // Neighbours on both sides are one copy.
        for run in parts.chunk_by(|a, b| a.src == b.src && a.src_offset + a.size == b.src_offset && a.file_offset + a.size == b.file_offset) {
            let r = &run[0];
            if src.as_ref().is_none_or(|(p, _)| *p != r.src) {
                src = Some((r.src.clone(), File::open(&r.src).map_err(io_at(&r.src))?));
            }
            let s = &src.as_ref().expect("just opened").1;
            let (size, mut at) = (run.iter().map(|r| r.size).sum::<u64>(), 0u64);
            while at < size {
                if !control.running() {
                    return Ok(false);
                }
                let (from, to) = (r.src_offset + at, r.file_offset + at);
                let quick = if kernel { copy_in_kernel(s, &d, from, to, size - at) } else { 0 };
                kernel = quick > 0;
                let n = if kernel {
                    quick
                } else {
                    let n = (size - at).min(buf.len() as u64) as usize;
                    fsutil::read_at(s, &mut buf[..n], from).map_err(io_at(&r.src))?;
                    fsutil::write_at(&d, &buf[..n], to).map_err(io_at(p))?;
                    n as u64
                };
                at += n;
                progress.copied.fetch_add(n, Ordering::Relaxed);
            }
        }
        d.sync_data().map_err(io_at(p))?;
        marks.add(numbers[parts[0].file]);
    }
    Ok(true)
}

/// Let the system copy (a part of) the range: on btrfs and XFS both files then share it, which takes no time and no
/// space. That needs whole blocks, so a range that lines up starts with the bytes up to the next block. Returns the
/// bytes copied; 0: not possible here, copy by hand (which also finds out what is wrong, if anything is).
#[cfg(target_os = "linux")]
fn copy_in_kernel(s: &File, d: &File, from: u64, to: u64, size: u64) -> u64 {
    use std::os::fd::AsRawFd;
    const BLOCK: u64 = 4096;
    const AT_ONCE: u64 = 64 << 20;
    let first = to % BLOCK;
    let n = size.min(if first != 0 && from % BLOCK == first { BLOCK - first } else { AT_ONCE });
    let (mut from, mut to) = (from as i64, to as i64);
    // SAFETY: two open files, and offsets that live through the call.
    let r = unsafe { libc::copy_file_range(s.as_raw_fd(), &mut from, d.as_raw_fd(), &mut to, n as usize, 0) };
    u64::try_from(r).unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn copy_in_kernel(_: &File, _: &File, _: u64, _: u64, _: u64) -> u64 {
    0
}

fn io_at(p: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| Error::file(p, e)
}

/// Run a job to its end, a pause or a cancel. `build` is the build to install when there is no saved job to go on with
/// (see [`resumable`]; a saved job wins, so a resumed download never mixes two builds).
pub async fn run(cfg: &EngineConfig, job: &Job, build: Option<Build>, control: Arc<Control>, progress: Arc<Progress>) -> Result<Outcome> {
    let r = run_to_end(cfg, job, build, &control, &progress).await;
    match control.get() {
        CANCEL if !matches!(r, Ok(Outcome::Done { .. })) => {
            let (install, kind, app, ld) = (job.install_path.clone(), job.kind, job.meta.app_name.clone(), job.legendary_dir.clone());
            blocking(move || discard_blocking(&install, kind, &app, &ld)).await?;
            Ok(Outcome::Cancelled)
        }
        // Stopped by the player: what failed on the way out does not matter.
        PAUSE if r.is_err() => Ok(Outcome::Paused),
        _ => r,
    }
}

/// `Outcome::Paused` for every early stop; [`run`] tells a cancel apart.
async fn run_to_end(cfg: &EngineConfig, job: &Job, build: Option<Build>, control: &Arc<Control>, progress: &Arc<Progress>) -> Result<Outcome> {
    progress.set_phase(Phase::Starting);
    let install = job.install_path.clone();
    let sdir = state_dir(&install);
    // Never fetch a whole game again because its folder is gone or its drive is not plugged in.
    if job.kind == Kind::Update && !install.is_dir() {
        return Err(Error::Invalid(NO_FOLDER.into()));
    }
    let (jobfile, build) = match (resumable(job), build) {
        (Some(saved), _) => saved,
        (None, Some(b)) => (start_job(cfg, job, &b).await?, b),
        (None, None) => return Err(Error::Invalid("nothing to resume".into())),
    };
    let m = &build.manifest;

    // Which files, written where.
    let (files, root): (Vec<usize>, PathBuf) = match job.kind {
        Kind::Install => ((0..m.files.len()).collect(), install.clone()),
        Kind::Update => {
            let names: HashSet<&str> = jobfile.changed.iter().map(String::as_str).collect();
            ((0..m.files.len()).filter(|&i| names.contains(m.files[i].name.as_str())).collect(), sdir.join("staging"))
        }
    };
    let mut plan = build_plan(m, files, &root)?;
    let journal_path = sdir.join("journal");
    let done: HashSet<Guid> = read_journal(&journal_path);
    let verified = Arc::new(Marks::open(&sdir.join("verified"))?);
    let entries: Vec<FileEntry> = plan.files.iter().map(|&i| m.files[i].clone()).collect();

    // Files that need nothing more: staged ones already moved into place (an interrupted finalize), and those verified
    // before a pause.
    let (moved, ready): (bool, Vec<bool>) = {
        let (install, root, kind, entries) = (install.clone(), root.clone(), job.kind, entries.clone());
        let known: Vec<(PathBuf, bool)> = plan.paths.iter().cloned().zip(plan.files.iter().map(|n| verified.have.contains(n))).collect();
        blocking(move || {
            let moved: Vec<bool> = entries.iter().map(|f| kind == Kind::Update && staged_and_moved(&install, &root, f)).collect();
            let whole = |(p, seen): &(PathBuf, bool), f: &FileEntry| *seen && std::fs::symlink_metadata(p).is_ok_and(|md| md.is_file() && md.len() == f.size());
            let ready = known.iter().zip(&entries).zip(&moved).map(|((k, f), moved)| *moved || whole(k, f)).collect();
            (moved.contains(&true), ready)
        })
        .await?
    };

    // An update downloads only what the old build does not have: the rest is copied from its files on disk.
    let mut reuse: Vec<Reuse> = Vec::new();
    if job.kind == Kind::Update {
        let (ld, app, inst, changed) = (job.legendary_dir.clone(), job.meta.app_name.clone(), install.clone(), jobfile.changed.clone());
        let (pm, mut p) = (m.clone(), std::mem::replace(&mut plan, Plan { files: Vec::new(), paths: Vec::new(), chunks: Vec::new() }));
        (plan, reuse) = blocking(move || {
            let r = match old_manifest(&ld, &app) {
                Some(old) => split_reuse(&mut p, &pm, &old, &inst, &changed.iter().map(String::as_str).collect(), !moved),
                None => Vec::new(),
            };
            (p, r)
        })
        .await?;
        reuse.retain(|r| !ready[r.file]);
    }

    // Preallocate (idempotent on resume).
    {
        let (root, paths, entries, ready) = (root.clone(), plan.paths.clone(), entries.clone(), ready.clone());
        blocking(move || preallocate(&root, &paths, &entries, &ready)).await??;
    }

    let size = |c: &[(usize, Vec<Target>)]| c.iter().map(|(ci, _)| m.chunks[*ci].download_size()).sum::<u64>();
    let total = size(&plan.chunks);
    for (_, targets) in &mut plan.chunks {
        targets.retain(|t| !ready[t.file]);
    }
    plan.chunks.retain(|(ci, targets)| !targets.is_empty() && !done.contains(&m.chunks[*ci].guid));
    progress.total.store(total, Ordering::Relaxed);
    progress.done.store(total - size(&plan.chunks), Ordering::Relaxed);

    if !reuse.is_empty() {
        let marks = Marks::open(&sdir.join("copies"))?;
        let bytes = |r: &[Reuse]| r.iter().map(|r| r.size).sum::<u64>();
        let all = bytes(&reuse);
        reuse.retain(|r| !marks.have.contains(&plan.files[r.file]));
        progress.to_copy.store(all, Ordering::Relaxed);
        progress.copied.store(all - bytes(&reuse), Ordering::Relaxed);
        progress.set_phase(Phase::Copying);
        let (paths, numbers, c, p) = (plan.paths.clone(), plan.files.clone(), control.clone(), progress.clone());
        if !blocking(move || copy_reused(reuse, &paths, &numbers, &marks, &c, &p)).await?? {
            return Ok(Outcome::Paused);
        }
    }

    // Download what is missing, then verify; a damaged file is fetched again once, whole, from the CDN.
    let mut unchecked: Vec<usize> = (0..plan.files.len()).filter(|&slot| !ready[slot]).collect();
    let mut retry: Option<Plan> = None;
    loop {
        progress.set_phase(Phase::Downloading);
        let p = retry.as_ref().unwrap_or(&plan);
        if !download(cfg, &build, p, p.chunks.clone(), &journal_path, control, progress).await? {
            return Ok(Outcome::Paused);
        }
        progress.set_phase(Phase::Verifying);
        let bad = verify(&install, &root, m, &plan, unchecked, &verified, control).await?;
        if !control.running() {
            return Ok(Outcome::Paused);
        }
        if bad.is_empty() {
            break;
        }
        if retry.is_some() {
            return Err(Error::Damaged);
        }
        tracing::info!("download: {} damaged files in {}, fetching them again", bad.len(), job.meta.app_name);
        let again = build_plan(m, bad.iter().map(|&slot| plan.files[slot]).collect(), &root)?;
        {
            let (root, paths) = (root.clone(), again.paths.clone());
            let files: Vec<FileEntry> = again.files.iter().map(|&i| m.files[i].clone()).collect();
            blocking(move || preallocate(&root, &paths, &files, &vec![false; files.len()])).await??;
        }
        progress.total.fetch_add(size(&again.chunks), Ordering::Relaxed);
        retry = Some(again);
        unchecked = bad;
    }

    if job.kind == Kind::Update && cfg.in_use.as_ref().is_some_and(|f| f()) {
        return Ok(Outcome::Paused);
    }
    progress.set_phase(Phase::Installing);
    let install_size = m.install_size();
    let version = m.meta.build_version.clone();
    {
        let (install, root, legendary_dir, meta, kind, register) =
            (install.clone(), root.clone(), job.legendary_dir.clone(), job.meta.clone(), job.kind, job.register);
        let b = build.clone();
        let files = plan.files.clone();
        blocking(move || finalize(kind, &install, &root, &legendary_dir, &meta, &b, &files, register)).await??;
    }
    Ok(Outcome::Done { version, install_size })
}

pub(crate) const NO_FOLDER: &str = "The game's folder is missing";

/// First start of a job: check the folder and the space, save the manifest and job.json. What an older job left in the
/// state folder goes.
async fn start_job(cfg: &EngineConfig, job: &Job, b: &Build) -> Result<JobFile> {
    let install = job.install_path.clone();
    let m = &b.manifest;
    let mut gone_by_hand = false;
    let (changed, need, from_version) = match job.kind {
        Kind::Install => {
            let (install, app, ld) = (install.clone(), job.meta.app_name.clone(), job.legendary_dir.clone());
            gone_by_hand = blocking(move || free_for_install(&install, &app, &ld)).await??;
            (Vec::new(), m.install_size(), None)
        }
        Kind::Update => {
            let (install2, ld, app, new) = (install.clone(), job.legendary_dir.clone(), job.meta.app_name.clone(), b.manifest.clone());
            let changed = blocking(move || changed_files(&install2, &ld, &app, &new)).await??;
            let need: u64 = m.files.iter().filter(|f| changed.contains(&f.name)).map(FileEntry::size).sum();
            (changed, need, installed_version(&job.legendary_dir, &job.meta.app_name))
        }
    };
    let space = (cfg.free_space)(&install).map_err(io_at(&install))?;
    if space.free < need + cfg.reserve {
        let drive = fsutil::mount_point(&install).unwrap_or_else(|| install.clone());
        return Err(Error::NoSpace(drive.display().to_string()));
    }
    let jf = JobFile { kind: job.kind, app_name: job.meta.app_name.clone(), build_version: m.meta.build_version.clone(), base_urls: b.base_urls.clone(), from_version, changed };
    let (sdir, bytes, json) = (state_dir(&install), b.manifest_bytes.clone(), serde_json::to_vec_pretty(&jf).unwrap_or_default());
    let (ld, app) = (job.legendary_dir.clone(), job.meta.app_name.clone());
    // job.json last and whole: once it is there, the job can be gone on with, and before that no game file is made.
    blocking(move || {
        // Were the entry to stay, the library would show the game as installed from now on.
        if gone_by_hand {
            legendary::remove_installed(&ld, &app)?;
        }
        match std::fs::remove_dir_all(&sdir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::file(&sdir, e)),
            _ => {}
        }
        std::fs::create_dir_all(&sdir).map_err(io_at(&sdir))?;
        write_whole(&sdir.join("manifest"), &bytes)?;
        write_whole(&sdir.join("job.json"), &json)
    })
    .await??;
    Ok(jf)
}

/// May a new install go into this folder? Yes when nothing is there, or only what an install grapple lost track of
/// left behind (its state folder says so). `Ok(true)`: the list of installed games still has the game here, but its
/// folder was deleted by hand.
fn free_for_install(install: &Path, app: &str, legendary_dir: &Path) -> Result<bool> {
    let empty = only_state(install);
    if saved_job(&state_dir(install)).is_some_and(|j| j.app_name != app) {
        return Err(Error::Invalid("Another download uses this folder".into()));
    }
    if !empty && !std::fs::symlink_metadata(state_dir(install)).is_ok_and(|m| m.is_dir()) {
        return Err(Error::Invalid(format!("{} is not empty", install.display())));
    }
    match owner(install, legendary_dir)? {
        None => Ok(false),
        Some(o) if o == app && empty => Ok(true),
        Some(o) if o == app => Err(Error::Invalid("already installed".into())),
        Some(_) => Err(Error::Invalid("Another game uses this folder".into())),
    }
}

/// Update: the files of the new build that are new or differ from the installed ones. With the old build's
/// manifest this is a name + hash comparison; without it, files are hashed.
fn changed_files(install: &Path, legendary_dir: &Path, app: &str, new: &Manifest) -> Result<Vec<String>> {
    let old = old_manifest(legendary_dir, app);
    let old_by: HashMap<&str, &FileEntry> = old.as_ref().map(|o| o.files.iter().map(|f| (f.name.as_str(), f)).collect()).unwrap_or_default();
    let tags = chosen_tags(legendary_dir, app);
    let mut out = Vec::new();
    for f in &new.files {
        let Some(rel) = fsutil::safe_rel(&f.name) else { return Err(Error::Format(format!("unsafe file name {:?}", f.name))) };
        let path = install.join(&rel);
        if !chosen(&tags, f) && std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        let same = if f.is_symlink() {
            // Windows skips links (see `make_link`): there is nothing to compare.
            !cfg!(unix) || std::fs::read_link(&path).is_ok_and(|t| t == Path::new(&f.symlink_target))
        } else {
            let meta = std::fs::symlink_metadata(&path);
            let size_ok = meta.as_ref().is_ok_and(|m| m.is_file() && m.len() == f.size());
            match (old.is_some(), old_by.get(f.name.as_str())) {
                (true, Some(o)) => size_ok && o.sha1 == f.sha1,
                (true, None) => false,
                (false, _) => size_ok && hash_file(&path).is_ok_and(|h| h == f.sha1),
            }
        };
        if !same {
            out.push(f.name.clone());
        }
    }
    Ok(out)
}

/// The optional parts (language packs, HD textures) the game was installed with. Empty: all of it.
fn chosen_tags(legendary_dir: &Path, app: &str) -> Vec<String> {
    let entry = legendary::installed_entry(legendary_dir, app).ok().flatten();
    let tags = entry.as_ref().and_then(|e| e.get("install_tags")).and_then(serde_json::Value::as_array);
    tags.into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect()
}

fn chosen(tags: &[String], f: &FileEntry) -> bool {
    tags.is_empty() || f.install_tags.is_empty() || f.install_tags.iter().any(|t| tags.contains(t))
}

/// An update's staged file that is already in place (a finalize that was interrupted).
fn staged_and_moved(install: &Path, staging: &Path, f: &FileEntry) -> bool {
    let Some(rel) = fsutil::safe_rel(&f.name) else { return false };
    !staging.join(&rel).exists() && std::fs::metadata(install.join(&rel)).is_ok_and(|m| m.len() == f.size()) && hash_file(&install.join(&rel)).is_ok_and(|h| h == f.sha1)
}

fn preallocate(root: &Path, paths: &[PathBuf], files: &[FileEntry], skip: &[bool]) -> Result<()> {
    std::fs::create_dir_all(root).map_err(io_at(root))?;
    for ((p, f), skip) in paths.iter().zip(files).zip(skip) {
        if f.is_symlink() || *skip {
            continue;
        }
        let rel = p.strip_prefix(root).unwrap_or(p);
        fsutil::check_no_links(root, rel).map_err(io_at(p))?;
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(io_at(d))?;
        }
        let file = fsutil::open_game_file(p, true).map_err(io_at(p))?;
        if file.metadata().map(|m| m.len()).unwrap_or(0) != f.size() {
            file.set_len(f.size()).map_err(io_at(p))?;
        }
    }
    Ok(())
}

/// What the workers hand the writer: a chunk's index and its uncompressed window.
type Written = (usize, Vec<u8>);

/// Download `todo`; `Ok(false)` when stopped, `Ok(true)` when every chunk is written.
async fn download(
    cfg: &EngineConfig,
    build: &Build,
    plan: &Plan,
    todo: Vec<(usize, Vec<Target>)>,
    journal_path: &Path,
    control: &Arc<Control>,
    progress: &Arc<Progress>,
) -> Result<bool> {
    if todo.is_empty() {
        return Ok(true);
    }
    let m = &build.manifest;
    let (tx, rx) = tokio::sync::mpsc::channel::<Written>(cfg.connections.max(1));
    let targets: HashMap<usize, Vec<Target>> = todo.iter().cloned().collect();
    let writer = {
        let paths = plan.paths.clone();
        let guids: Vec<Guid> = m.chunks.iter().map(|c| c.guid).collect();
        let journal = journal_path.to_path_buf();
        let every = cfg.flush_every;
        tokio::task::spawn_blocking(move || writer_loop(rx, targets, paths, guids, journal, every))
    };

    let mut queue = todo.into_iter().map(|(ci, _)| ci);
    let mut inflight = FuturesUnordered::new();
    let mut failure: Option<Error> = None;
    loop {
        // Cancel: drop what is in flight at once.
        if control.get() == CANCEL {
            break;
        }
        while failure.is_none() && control.running() && inflight.len() < cfg.connections.max(1) {
            let Some(ci) = queue.next() else { break };
            inflight.push(fetch_chunk(cfg, build, ci, progress.clone()));
        }
        if inflight.is_empty() {
            break;
        }
        let next = tokio::select! {
            r = inflight.next() => r,
            _ = control.changed(), if control.get() != CANCEL => continue,
        };
        if control.get() == CANCEL {
            break;
        }
        match next {
            Some(Ok((ci, data))) => {
                if tx.send((ci, data)).await.is_err() {
                    failure.get_or_insert(Error::Invalid("the writer stopped".into()));
                    continue;
                }
                progress.done.fetch_add(m.chunks[ci].download_size(), Ordering::Relaxed);
            }
            Some(Err(e)) => {
                failure.get_or_insert(e);
            }
            None => break,
        }
    }
    drop(inflight);
    drop(tx);
    writer.await.map_err(|e| Error::Invalid(e.to_string()))??;
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(control.running())
}

/// One chunk: try the base URLs in turn, up to `retry_backoff.len()` retries, and check what arrives.
async fn fetch_chunk(cfg: &EngineConfig, build: &Build, ci: usize, progress: Arc<Progress>) -> Result<Written> {
    let info = &build.manifest.chunks[ci];
    let path = info.path(build.manifest.chunk_dir());
    let bases = &build.base_urls;
    if bases.is_empty() {
        return Err(Error::Gone("no download servers".into()));
    }
    let cap = info.download_size().max(1) * 2 + (1 << 20);
    let mut last = Error::Network("no attempt".into());
    for attempt in 0..=cfg.retry_backoff.len() {
        if attempt > 0 {
            tokio::time::sleep(cfg.retry_backoff[attempt - 1]).await;
        }
        let url = format!("{}/{path}", bases[attempt % bases.len()]);
        match get_limited(cfg, &url, cap, &progress).await.and_then(|raw| chunk::decode(&raw, info)) {
            Ok(data) => return Ok((ci, data)),
            Err(e) => {
                tracing::debug!("chunk {} attempt {}: {e}", info.guid, attempt + 1);
                last = e;
            }
        }
    }
    Err(last)
}

async fn get_limited(cfg: &EngineConfig, url: &str, cap: u64, progress: &Progress) -> Result<Vec<u8>> {
    // No auth header for chunks.
    let mut resp = cfg.http.get(url).timeout(Duration::from_secs(120)).send().await?;
    if !resp.status().is_success() {
        return Err(Error::status("chunk", resp.status()));
    }
    let mut out = Vec::with_capacity(resp.content_length().unwrap_or(0).min(cap) as usize);
    while let Some(piece) = resp.chunk().await? {
        cfg.limit.take(piece.len()).await;
        progress.network.fetch_add(piece.len() as u64, Ordering::Relaxed);
        out.extend_from_slice(&piece);
        if out.len() as u64 > cap {
            return Err(Error::Format("chunk is larger than it should be".into()));
        }
    }
    Ok(out)
}

/// The one thread that writes: positional writes into every target, then (every `every`) sync the touched files
/// and append their chunk ids to the journal. The journal never names a chunk whose data is not on disk.
fn writer_loop(
    mut rx: tokio::sync::mpsc::Receiver<Written>,
    targets: HashMap<usize, Vec<Target>>,
    paths: Vec<PathBuf>,
    guids: Vec<Guid>,
    journal: PathBuf,
    every: Duration,
) -> Result<()> {
    const OPEN_MAX: usize = 64;
    let mut open: HashMap<usize, File> = HashMap::new();
    let mut dirty: HashSet<usize> = HashSet::new();
    let mut pending: Vec<Guid> = Vec::new();
    let mut last = Instant::now();
    let mut jf = OpenOptions::new().create(true).append(true).open(&journal).map_err(io_at(&journal))?;

    let flush = |open: &mut HashMap<usize, File>, dirty: &mut HashSet<usize>, pending: &mut Vec<Guid>, jf: &mut File| -> Result<()> {
        for slot in dirty.drain() {
            let p = &paths[slot];
            match open.get(&slot) {
                Some(f) => f.sync_data().map_err(io_at(p))?,
                None => fsutil::open_game_file(p, false).and_then(|f| f.sync_data()).map_err(io_at(p))?,
            }
        }
        if !pending.is_empty() {
            let mut text = String::with_capacity(pending.len() * 33);
            for g in pending.drain(..) {
                text.push_str(&g.to_string());
                text.push('\n');
            }
            jf.write_all(text.as_bytes()).and_then(|_| jf.sync_data()).map_err(io_at(&journal))?;
        }
        Ok(())
    };

    while let Some((ci, data)) = rx.blocking_recv() {
        for t in targets.get(&ci).map(Vec::as_slice).unwrap_or_default() {
            if !open.contains_key(&t.file) {
                if open.len() >= OPEN_MAX {
                    // Closing is fine: the dirty set syncs by path.
                    open.clear();
                }
                let p = &paths[t.file];
                open.insert(t.file, fsutil::open_game_file(p, false).map_err(io_at(p))?);
            }
            let f = &open[&t.file];
            let end = t.chunk_offset as usize + t.size as usize;
            fsutil::write_at(f, &data[t.chunk_offset as usize..end], t.file_offset).map_err(io_at(&paths[t.file]))?;
            dirty.insert(t.file);
        }
        pending.push(guids[ci]);
        if last.elapsed() >= every {
            flush(&mut open, &mut dirty, &mut pending, &mut jf)?;
            last = Instant::now();
        }
    }
    flush(&mut open, &mut dirty, &mut pending, &mut jf)
}

pub fn hash_file(p: &Path) -> std::io::Result<[u8; 20]> {
    use sha1::{Digest, Sha1};
    let mut f = File::open(p)?;
    let mut h = Sha1::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(h.finalize().into())
}

/// Hash the built files of the slots in `todo`; returns those that do not match. The good ones are marked, so a pause
/// (which ends it early) does not start this over. Uses a few threads.
async fn verify(install: &Path, root: &Path, m: &Manifest, plan: &Plan, todo: Vec<usize>, marks: &Arc<Marks>, control: &Arc<Control>) -> Result<Vec<usize>> {
    let jobs: Vec<(usize, usize, PathBuf, PathBuf, [u8; 20])> = todo
        .into_iter()
        .map(|slot| (slot, plan.files[slot]))
        .filter(|(_, fi)| !m.files[*fi].is_symlink())
        .map(|(slot, fi)| {
            let staged = plan.paths[slot].clone();
            let rel = staged.strip_prefix(root).map(Path::to_path_buf).unwrap_or_default();
            (slot, fi, staged, install.join(rel), m.files[fi].sha1)
        })
        .collect();
    let (marks, control) = (marks.clone(), control.clone());
    blocking(move || {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let bad = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((slot, fi, staged, final_path, want)) = jobs.get(i) else { break };
                        // An update's staged file that was already moved: check it in place.
                        let p = if staged.exists() { staged } else { final_path };
                        match hash_while(p, &control) {
                            Ok(None) => break,
                            Ok(Some(h)) if h == *want => marks.add(*fi),
                            _ => bad.lock().unwrap().push(*slot),
                        }
                    }
                });
            }
        });
        bad.into_inner().unwrap()
    })
    .await
}

/// `None`: stopped on the way.
fn hash_while(p: &Path, control: &Control) -> std::io::Result<Option<[u8; 20]>> {
    use sha1::{Digest, Sha1};
    use std::io::Read;
    let (mut f, mut h, mut buf) = (File::open(p)?, Sha1::new(), vec![0u8; 1 << 20]);
    while control.running() {
        match f.read(&mut buf)? {
            0 => return Ok(Some(h.finalize().into())),
            n => h.update(&buf[..n]),
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn finalize(kind: Kind, install: &Path, root: &Path, legendary_dir: &Path, meta: &EpicMeta, b: &Build, files: &[usize], register: bool) -> Result<()> {
    let m = &b.manifest;
    for &fi in files {
        let f = &m.files[fi];
        let rel = fsutil::safe_rel(&f.name).ok_or_else(|| Error::Format("unsafe file name".into()))?;
        let dest = install.join(&rel);
        if kind == Kind::Update && !f.is_symlink() {
            let staged = root.join(&rel);
            if staged.exists() {
                fsutil::check_no_links(install, &rel).map_err(io_at(&dest))?;
                if let Some(d) = dest.parent() {
                    std::fs::create_dir_all(d).map_err(io_at(d))?;
                }
                rename(&staged, &dest)?;
            }
        }
        if f.is_symlink() {
            make_link(install, &rel, &f.symlink_target)?;
        } else if f.executable() {
            fsutil::set_executable(&dest).map_err(io_at(&dest))?;
        }
    }
    let tags = if kind == Kind::Update { chosen_tags(legendary_dir, &meta.app_name) } else { Vec::new() };
    if kind == Kind::Update
        && let Some(old) = old_manifest(legendary_dir, &meta.app_name)
    {
        for f in left_over(&old, m, |a, b| same_file(install, a, b)) {
            if let Some(rel) = fsutil::safe_rel(&f.name)
                && fsutil::check_no_links(install, &rel).is_ok()
            {
                let _ = std::fs::remove_file(install.join(rel));
            }
        }
    }
    if register {
        legendary::write_manifest_file(legendary_dir, &meta.app_name, &m.meta.build_version, &b.manifest_bytes)?;
        let mut fields = legendary::entry_fields(m, meta, install, &b.base_urls);
        if kind == Kind::Install {
            // All of it is here now, whatever an older entry says.
            fields.insert("install_tags".into(), serde_json::json!([]));
            fields.insert("needs_verification".into(), false.into());
        } else {
            let here = |f: &FileEntry| chosen(&tags, f) || fsutil::safe_rel(&f.name).is_some_and(|r| install.join(r).exists());
            fields.insert("install_size".into(), m.files.iter().filter(|f| here(f)).map(FileEntry::size).sum::<u64>().into());
        }
        legendary::upsert_installed(legendary_dir, &meta.app_name, fields)?;
    }
    let sdir = state_dir(install);
    std::fs::remove_dir_all(&sdir).map_err(io_at(&sdir))?;
    Ok(())
}

/// Files the old build had and the new one does not. Where a name only changed between upper and lower case and the
/// disk makes no difference (`same`), it is the new build's file now.
fn left_over<'a>(old: &'a Manifest, new: &Manifest, same: impl Fn(&str, &str) -> bool) -> Vec<&'a FileEntry> {
    let keep: HashSet<&str> = new.files.iter().map(|f| f.name.as_str()).collect();
    let by_lower: HashMap<String, &str> = new.files.iter().map(|f| (f.name.to_lowercase(), f.name.as_str())).collect();
    old.files.iter().filter(|f| !keep.contains(f.name.as_str()) && !by_lower.get(&f.name.to_lowercase()).is_some_and(|n| same(&f.name, n))).collect()
}

/// Do two names lead to one file? (Both must exist; when in doubt, yes.)
fn same_file(install: &Path, a: &str, b: &str) -> bool {
    let id = |n: &str| fsutil::safe_rel(n).and_then(|r| std::fs::symlink_metadata(install.join(r)).ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((id(a), id(b)), (Some(x), Some(y)) if (x.dev(), x.ino()) == (y.dev(), y.ino()))
    }
    #[cfg(not(unix))]
    {
        id(a).is_some() && id(b).is_some()
    }
}

#[cfg(unix)]
fn make_link(install: &Path, rel: &Path, target: &str) -> Result<()> {
    let dest = install.join(rel);
    fsutil::check_no_links(install, rel).map_err(io_at(&dest))?;
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d).map_err(io_at(d))?;
    }
    if std::fs::symlink_metadata(&dest).is_ok() {
        let _ = std::fs::remove_file(&dest);
    }
    std::os::unix::fs::symlink(target.replace('\\', "/"), &dest).map_err(io_at(&dest))
}

#[cfg(not(unix))]
fn make_link(_install: &Path, rel: &Path, _target: &str) -> Result<()> {
    tracing::warn!("download: skipping the link {} (links need extra rights on Windows)", rel.display());
    Ok(())
}

/// Throw away what a job of the game `app` left in a folder. An update: its state folder, the game stays playable. A
/// new install: also the files it made (the ones its manifest names) and the folders that are empty then. Another
/// game's job, a game installed there meanwhile, and files grapple knows nothing about all stay. Blocking.
pub fn discard_blocking(install: &Path, kind: Kind, app: &str, legendary_dir: &Path) {
    let sdir = state_dir(install);
    if !std::fs::symlink_metadata(&sdir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let job = saved_job(&sdir);
    if job.as_ref().is_some_and(|j| j.app_name != app) {
        return;
    }
    // Unsure (the list cannot be read) counts as in use.
    if kind == Kind::Install && matches!(owner(install, legendary_dir), Ok(None)) {
        let build = std::fs::read(sdir.join("manifest")).ok().and_then(|b| manifest::parse(&b).ok());
        match build.filter(|_| job.is_some_and(|j| j.kind == Kind::Install)) {
            Some(m) => remove_built(install, &m),
            // What the files are is lost (a power cut, in an older grapple). The state folder stays with them: it lets
            // the game be installed here again, over them.
            None if !only_state(install) => return,
            None => {}
        }
    }
    if let Err(e) = std::fs::remove_dir_all(&sdir) {
        tracing::warn!("download: could not remove {}: {e}", sdir.display());
    }
    if kind == Kind::Install {
        // Only when it is empty.
        let _ = std::fs::remove_dir(install);
    }
}

/// Nothing in the folder but grapple's state folder (or no folder at all).
fn only_state(install: &Path) -> bool {
    match std::fs::read_dir(install) {
        Ok(rd) => rd.flatten().all(|e| e.file_name() == STATE_DIR),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Delete the files a manifest names, then the folders they were in, from the deepest up, if nothing else is in them.
fn remove_built(install: &Path, m: &Manifest) {
    let mut dirs = BTreeSet::new();
    for f in &m.files {
        let Some(rel) = fsutil::safe_rel(&f.name).filter(|r| fsutil::check_no_links(install, r).is_ok()) else { continue };
        let _ = std::fs::remove_file(install.join(&rel));
        dirs.extend(rel.ancestors().skip(1).filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf));
    }
    for d in dirs.iter().rev() {
        let _ = std::fs::remove_dir(install.join(d));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{GameSpec, TestFile, build};

    fn named(names: &[&str]) -> Manifest {
        build(&GameSpec { files: names.iter().map(|n| TestFile::new(n, b"x".to_vec())).collect(), ..GameSpec::default() }).manifest
    }

    #[test]
    fn a_file_renamed_by_case_only_is_not_left_over_where_case_makes_no_difference() {
        let (old, new) = (named(&["Foo.dll", "gone.txt", "same.txt"]), named(&["foo.dll", "same.txt"]));
        let names = |same: bool| left_over(&old, &new, |_, _| same).into_iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(true), ["gone.txt"]);
        assert_eq!(names(false), ["Foo.dll", "gone.txt"], "two files on a disk that tells them apart");
    }

    #[test]
    fn a_line_cut_off_by_a_crash_is_not_a_mark() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("marks");
        std::fs::write(&p, "3\n12\n14").unwrap();
        let m = Marks::open(&p).unwrap();
        m.add(5);
        let m = Marks::open(&p).unwrap();
        assert_eq!(m.have, HashSet::from([3, 12, 5]));
    }
}
