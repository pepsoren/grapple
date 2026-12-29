//! A game on disk:
//!
//! ```text
//! <games folder>/Desiri/
//!   current.json          the build that starts, replaced in one step
//!   builds/<folder>/...    the game's files, never changed once they are here
//!   lists/<folder>.json    that build's file list (which pieces it is made of)
//!   staging/               a download that is not finished
//! ```
//!
//! An update is a new folder in `builds`, so a running game is never touched (Windows would not allow it) and a
//! crash at any moment leaves a game that starts.

use crate::error::{Error, Result};
use crate::list::{FileList, build_name, game_path};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Current {
    pub v: u32,
    pub game: String,
    pub build: String,
    pub seq: u64,
    /// The program, relative to the build's folder.
    pub start: String,
    /// The build's folder in `builds`.
    pub folder: String,
    pub size: u64,
}

impl Current {
    pub fn build_dir(&self, game_dir: &Path) -> PathBuf {
        builds(game_dir).join(&self.folder)
    }

    pub fn program(&self, game_dir: &Path) -> PathBuf {
        self.build_dir(game_dir).join(game_path(&self.start).unwrap_or_default())
    }
}

pub(crate) fn builds(game_dir: &Path) -> PathBuf {
    game_dir.join("builds")
}

pub(crate) fn staging(game_dir: &Path) -> PathBuf {
    game_dir.join("staging")
}

pub(crate) fn list_file(game_dir: &Path, folder: &str) -> PathBuf {
    game_dir.join("lists").join(format!("{folder}.json"))
}

/// The installed build, if there is one.
pub fn current(game_dir: &Path) -> Option<Current> {
    let c: Current = serde_json::from_slice(&fs::read(game_dir.join("current.json")).ok()?).ok()?;
    (c.v == 1 && build_name(&c.folder) && game_path(&c.start).is_some()).then_some(c)
}

pub fn file_list(game_dir: &Path, folder: &str) -> Option<FileList> {
    build_name(folder).then(|| fs::read(list_file(game_dir, folder)).ok()).flatten().and_then(|b| FileList::parse(&b).ok())
}

/// Files of the installed build that are missing or have the wrong size (quick: before every start).
pub fn missing(game_dir: &Path, c: &Current) -> Vec<String> {
    let dir = c.build_dir(game_dir);
    let Some(l) = file_list(game_dir, &c.folder) else {
        return if c.program(game_dir).is_file() { Vec::new() } else { vec![c.start.clone()] };
    };
    let whole = |path: &str, size: u64| game_path(path).is_some_and(|p| fs::symlink_metadata(dir.join(p)).is_ok_and(|m| m.is_file() && m.len() == size));
    l.files.iter().filter(|f| !whole(&f.path, f.size)).map(|f| f.path.clone()).collect()
}

pub(crate) fn hash_file(p: &Path) -> io::Result<String> {
    let mut f = File::open(p)?;
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        match f.read(&mut buf)? {
            0 => return Ok(crate::list::hex(&h.finalize())),
            n => h.update(&buf[..n]),
        }
    }
}

/// Windows refuses to rename what a virus scanner is still reading, so a rename gets a few tries there.
pub(crate) fn rename(from: &Path, to: &Path) -> Result<()> {
    let mut tries = if cfg!(windows) { 20 } else { 1 };
    loop {
        tries -= 1;
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(_) if tries > 0 => std::thread::sleep(Duration::from_millis(150)),
            Err(e) => return Err(Error::file(to, e)),
        }
    }
}

/// Write a file so that it is either the old one or the complete new one.
pub(crate) fn write_whole(p: &Path, data: &[u8]) -> Result<()> {
    let tmp = p.with_extension("tmp");
    let write = || -> io::Result<()> {
        if let Some(d) = p.parent() {
            fs::create_dir_all(d)?;
        }
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()
    };
    write().map_err(|e| Error::file(&tmp, e))?;
    rename(&tmp, p)?;
    sync_dir(p.parent().unwrap_or(p));
    Ok(())
}

/// Make renames in a folder last through a power cut (Windows does that by itself).
pub(crate) fn sync_dir(d: &Path) {
    if cfg!(unix)
        && let Ok(f) = File::open(d)
    {
        let _ = f.sync_all();
    }
}

pub(crate) fn set_current(game_dir: &Path, c: &Current) -> Result<()> {
    let b = serde_json::to_vec_pretty(c).map_err(|e| Error::Invalid(e.to_string()))?;
    write_whole(&game_dir.join("current.json"), &b)
}

fn remove_dir(d: &Path) -> Result<()> {
    match fs::symlink_metadata(d) {
        Err(_) => Ok(()),
        // Never through a link: only the link itself goes.
        Ok(m) if !m.is_dir() => fs::remove_file(d).map_err(|e| Error::file(d, e)),
        Ok(_) => fs::remove_dir_all(d).map_err(|e| Error::file(d, e)),
    }
}

/// Delete every build but the current one. Call it once the new build runs well and nothing runs from an old one;
/// a folder Windows still has open stays until the next time. Returns the bytes freed.
pub fn clean_old(game_dir: &Path) -> Result<u64> {
    let Some(cur) = current(game_dir) else { return Ok(0) };
    let mut freed = 0;
    let dir = builds(game_dir);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Ok(0);
    }
    for e in fs::read_dir(&dir).map_err(|e| Error::file(&dir, e))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == cur.folder {
            continue;
        }
        // Renamed first: that fails as a whole while a program runs from it, where deleting would leave half a game.
        let gone = if name.starts_with(".old-") { e.path() } else { dir.join(format!(".old-{name}")) };
        if gone != e.path() && fs::rename(e.path(), &gone).is_err() {
            continue;
        }
        let size = grapple_core::fsutil::dir_size(&gone);
        if remove_dir(&gone).is_ok() {
            freed += size;
            if build_name(&name) {
                let _ = fs::remove_file(list_file(game_dir, &name));
            }
        }
    }
    Ok(freed)
}

/// Throw away a download that was not finished, and the folder when nothing else is in it (a first install).
pub fn discard(game_dir: &Path) -> Result<()> {
    drop_staging(game_dir)?;
    let _ = fs::remove_dir(game_dir);
    Ok(())
}

/// May a game be installed here: nothing there yet, or only what grapple put there for this very game?
pub fn free_for(game_dir: &Path, slug: &str) -> bool {
    if let Some(c) = current(game_dir) {
        return c.game == slug;
    }
    match fs::read_dir(game_dir) {
        Ok(d) => d.flatten().all(|e| ["current.json", "current.tmp", "builds", "lists", "staging"].iter().any(|n| e.file_name() == *n)),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

pub(crate) fn drop_staging(game_dir: &Path) -> Result<()> {
    remove_dir(&staging(game_dir))
}

/// Remove the game. Only what grapple put there: anything else in the folder stays, and so do the game's own
/// settings and saves, which are not in it.
pub fn uninstall(game_dir: &Path) -> Result<()> {
    // First the pointer: from here on the game counts as not installed, whatever happens to the rest.
    let cur = game_dir.join("current.json");
    match fs::remove_file(&cur) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(Error::file(&cur, e)),
        _ => {}
    }
    for d in ["staging", "builds", "lists"] {
        remove_dir(&game_dir.join(d))?;
    }
    let _ = fs::remove_dir(game_dir);
    Ok(())
}
