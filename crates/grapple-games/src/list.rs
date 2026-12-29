//! The two lists of a published game. Nothing here is believed before its signature (the list) or its SHA-256 (the
//! file list, named in the list) is right, and even then every name and number is checked: a list decides where
//! grapple writes and what it starts.

use crate::error::{Error, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use grapple_core::fsutil::safe_rel;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

/// The format both lists are in.
pub const VERSION: u32 = 1;
pub const MAX_LIST: usize = 256 * 1024;
pub const MAX_FILES_LIST: usize = 32 * 1024 * 1024;
/// The largest piece accepted (grapple-publish cuts at most 256 KB).
pub const MAX_CHUNK: u32 = 4 * 1024 * 1024;
const MAX_NEWS: usize = 2000;
const MAX_GAME_SIZE: u64 = 500 << 30;

/// `<game>.json`, signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameList {
    pub v: u32,
    pub game: String,
    /// Goes up with every published build.
    pub seq: u64,
    pub name: String,
    pub build: String,
    /// [`key_id`] of the key it is signed with.
    pub key: String,
    pub published: String,
    #[serde(default)]
    pub news: String,
    /// By [`this_system`].
    pub systems: BTreeMap<String, SystemRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemRef {
    /// File name of the file list, next to the list.
    pub files: String,
    pub sha256: String,
    pub size: u64,
}

/// `<game>-<build>-<system>.files.json`: one build for one system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileList {
    pub v: u32,
    pub build: String,
    /// The program to start: a path in `files`.
    pub start: String,
    /// File name of the pack, next to the list.
    pub pack: String,
    pub chunks: Vec<Chunk>,
    pub files: Vec<GameFile>,
}

/// A piece of the game: one zstd frame in the pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    /// Of the unpacked bytes.
    pub sha256: String,
    pub size: u32,
    pub at: u64,
    pub packed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameFile {
    /// Relative, with `/`.
    pub path: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub exec: bool,
    /// Indexes into `chunks`, in order.
    pub chunks: Vec<u32>,
}

/// The name of the running system in a list: `linux-x86_64`, `windows-x86_64`.
pub fn this_system() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A short name for a public key (the first 8 bytes of its SHA-256).
pub fn key_id(key: &VerifyingKey) -> String {
    hex(&Sha256::digest(key.as_bytes())[..8])
}

/// A build name is also a folder name: letters, digits, `.`, `_`, `-`; no dot at either end, no `..`.
pub fn build_name(s: &str) -> bool {
    s.len() <= 64 && file_name(s) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) && !s.starts_with('.') && !s.contains("..")
}

/// One path part that Linux and Windows both accept as an ordinary file name.
pub fn file_name(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.strip_prefix("COM").or(stem.strip_prefix("LPT")).is_some_and(|n| n.chars().count() == 1 && n.chars().all(|c| c.is_ascii_digit() || "¹²³".contains(c))));
    !s.is_empty() && s.len() <= 255 && s != "." && s != ".." && !device && !s.ends_with(['.', ' ']) && !s.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}

/// A game file's path, if it is safe on every system.
pub fn game_path(s: &str) -> Option<PathBuf> {
    (s.len() <= 1024 && s.split('/').all(file_name)).then(|| safe_rel(s)).flatten()
}

fn bad(m: impl Into<String>) -> Error {
    Error::List(m.into())
}

/// Read a list, if one of `keys` signed exactly these bytes and it is about `game`. `signature` is the `.sig` file.
pub fn open_list(bytes: &[u8], signature: &[u8], keys: &[VerifyingKey], game: &str) -> Result<GameList> {
    if bytes.len() > MAX_LIST {
        return Err(bad("too large"));
    }
    let sig = std::str::from_utf8(signature).ok().and_then(|s| STANDARD.decode(s.trim()).ok()).and_then(|s| Signature::from_slice(&s).ok()).ok_or(Error::Signature)?;
    let key = keys.iter().find(|k| k.verify_strict(bytes, &sig).is_ok()).ok_or(Error::Signature)?;
    let list: GameList = serde_json::from_slice(bytes).map_err(|e| bad(e.to_string()))?;
    list.check(game)?;
    if list.key != key_id(key) {
        return Err(bad("names another key than the one it is signed with"));
    }
    Ok(list)
}

impl GameList {
    pub fn check(&self, game: &str) -> Result<()> {
        if self.v != VERSION {
            return Err(bad(format!("version {} is newer than this grapple", self.v)));
        }
        if self.game != game {
            return Err(bad(format!("is about {:?}, not {game:?}", self.game)));
        }
        if !build_name(&self.build) {
            return Err(bad(format!("build name {:?}", self.build)));
        }
        if self.news.chars().count() > MAX_NEWS || self.name.is_empty() || self.name.chars().count() > 100 || self.published.len() > 64 {
            return Err(bad("text too long or missing"));
        }
        for (system, r) in &self.systems {
            if !file_name(&r.files) || !is_sha256(&r.sha256) || r.size == 0 || r.size > MAX_FILES_LIST as u64 {
                return Err(bad(format!("entry for {system}")));
            }
        }
        Ok(())
    }

    pub fn system(&self, system: &str) -> Result<&SystemRef> {
        self.systems.get(system).ok_or_else(|| Error::System(system.into()))
    }
}

impl FileList {
    /// Read the file list a (signed) list names.
    pub fn open(bytes: &[u8], from: &SystemRef, build: &str) -> Result<FileList> {
        if bytes.len() as u64 != from.size || sha256_hex(bytes) != from.sha256 {
            return Err(Error::Damaged);
        }
        let l = Self::parse(bytes)?;
        if l.build != build {
            return Err(bad(format!("file list of build {:?}, not {build:?}", l.build)));
        }
        Ok(l)
    }

    pub fn parse(bytes: &[u8]) -> Result<FileList> {
        let l: FileList = serde_json::from_slice(bytes).map_err(|e| bad(e.to_string()))?;
        l.check()?;
        Ok(l)
    }

    pub fn check(&self) -> Result<()> {
        if self.v != VERSION {
            return Err(bad(format!("version {} is newer than this grapple", self.v)));
        }
        if !build_name(&self.build) || !file_name(&self.pack) {
            return Err(bad("build or pack name"));
        }
        for (i, c) in self.chunks.iter().enumerate() {
            if !is_sha256(&c.sha256) || c.size == 0 || c.size > MAX_CHUNK || c.packed == 0 || c.packed > MAX_CHUNK + MAX_CHUNK / 8 || c.at.checked_add(c.packed.into()).is_none() {
                return Err(bad(format!("piece {i}")));
            }
        }
        // Windows and macOS ignore case, so two names that differ only there would be one file.
        let (mut names, mut folders) = (HashSet::new(), HashSet::new());
        let mut total = 0u64;
        for f in &self.files {
            let wrong = |what: &str| bad(format!("{:?}: {what}", f.path));
            if game_path(&f.path).is_none() {
                return Err(wrong("not a safe path"));
            }
            let lower = f.path.to_lowercase();
            for (i, _) in lower.match_indices('/') {
                folders.insert(lower[..i].to_string());
            }
            if !names.insert(lower) {
                return Err(wrong("twice"));
            }
            if !is_sha256(&f.sha256) {
                return Err(wrong("hash"));
            }
            let mut size = 0u64;
            for i in &f.chunks {
                size += u64::from(self.chunks.get(*i as usize).ok_or_else(|| wrong("piece"))?.size);
            }
            if size != f.size {
                return Err(wrong("size"));
            }
            total = total.saturating_add(size);
        }
        if names.intersection(&folders).next().is_some() {
            return Err(bad("a name is a file and a folder"));
        }
        if total > MAX_GAME_SIZE {
            return Err(bad("too large"));
        }
        if !self.files.iter().any(|f| f.path == self.start) {
            return Err(bad("the program to start is not in it"));
        }
        Ok(())
    }

    /// Size on disk.
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Bytes to download when only the pieces in `have` (their SHA-256) are there.
    pub fn download_size(&self, have: &HashSet<&str>) -> u64 {
        let mut seen = HashSet::new();
        self.chunks.iter().filter(|c| !have.contains(c.sha256.as_str()) && seen.insert(&c.sha256)).map(|c| u64::from(c.packed)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn list(key: &SigningKey) -> GameList {
        GameList {
            v: 1,
            game: "g".into(),
            seq: 7,
            name: "G".into(),
            build: "0.1.7".into(),
            key: key_id(&key.verifying_key()),
            published: "2026-12-29T20:00:00Z".into(),
            news: String::new(),
            systems: BTreeMap::new(),
        }
    }

    fn signed(l: &GameList, key: &SigningKey) -> (Vec<u8>, String) {
        let b = serde_json::to_vec(l).unwrap();
        let s = STANDARD.encode(key.sign(&b).to_bytes());
        (b, s)
    }

    #[test]
    fn only_the_publishers_signature_opens_a_list() {
        let (key, spare, other) = (SigningKey::from_bytes(&[1; 32]), SigningKey::from_bytes(&[2; 32]), SigningKey::from_bytes(&[3; 32]));
        let keys = [key.verifying_key(), spare.verifying_key()];
        for k in [&key, &spare] {
            let (b, s) = signed(&list(k), k);
            assert_eq!(open_list(&b, format!("{s}\n").as_bytes(), &keys, "g").unwrap().seq, 7);
        }
        let (b, s) = signed(&list(&other), &other);
        assert!(matches!(open_list(&b, s.as_bytes(), &keys, "g"), Err(Error::Signature)));

        let (b, s) = signed(&list(&key), &key);
        let mut changed = b.clone();
        let at = changed.iter().position(|c| *c == b'7').unwrap();
        changed[at] = b'8';
        assert!(matches!(open_list(&changed, s.as_bytes(), &keys, "g"), Err(Error::Signature)));
        for sig in ["", "nonsense", "AAAA"] {
            assert!(matches!(open_list(&b, sig.as_bytes(), &keys, "g"), Err(Error::Signature)));
        }
        assert!(matches!(open_list(&b, s.as_bytes(), &[], "g"), Err(Error::Signature)));
        // Signed, but for another game, or naming the other key.
        assert!(matches!(open_list(&b, s.as_bytes(), &keys, "h"), Err(Error::List(_))));
        let (b, s) = signed(&list(&spare), &key);
        assert!(matches!(open_list(&b, s.as_bytes(), &keys, "g"), Err(Error::List(_))));
    }

    #[test]
    fn a_signed_list_is_still_checked() {
        let key = SigningKey::from_bytes(&[1; 32]);
        let bad_with = |f: &dyn Fn(&mut GameList)| {
            let mut l = list(&key);
            f(&mut l);
            let (b, s) = signed(&l, &key);
            assert!(matches!(open_list(&b, s.as_bytes(), &[key.verifying_key()], "g"), Err(Error::List(_))), "{l:?}");
        };
        bad_with(&|l| l.v = 2);
        for b in ["", "..", "../x", "a/b", ".hidden", "1.0.", "a..b", "con", "a b"] {
            bad_with(&|l| l.build = b.into());
        }
        bad_with(&|l| l.news = "x".repeat(2001));
        bad_with(&|l| {
            l.systems.insert("linux-x86_64".into(), SystemRef { files: "../x".into(), sha256: "0".repeat(64), size: 1 });
        });
    }

    fn files() -> FileList {
        let c = |n: u8, at| Chunk { sha256: hex(&[n; 32]), size: 10, at, packed: 5 };
        FileList {
            v: 1,
            build: "1".into(),
            start: "bin/run".into(),
            pack: "g.pack".into(),
            chunks: vec![c(1, 0), c(2, 5)],
            files: vec![
                GameFile { path: "bin/run".into(), size: 10, sha256: "a".repeat(64), exec: true, chunks: vec![0] },
                GameFile { path: "data".into(), size: 30, sha256: "b".repeat(64), exec: false, chunks: vec![1, 0, 1] },
            ],
        }
    }

    #[test]
    fn file_lists_are_checked() {
        let good = files();
        good.check().unwrap();
        assert_eq!((good.size(), good.download_size(&HashSet::new())), (40, 10));
        assert_eq!(good.download_size(&HashSet::from([good.chunks[0].sha256.as_str()])), 5);

        let bad_with = |f: &dyn Fn(&mut FileList)| {
            let mut l = files();
            f(&mut l);
            assert!(l.check().is_err(), "{l:?}");
        };
        for p in ["", "/etc/x", "../x", "a/../b", "a\\b", "C:x", "a//b", "nul", "aux.txt", "x/COM1.log", "a.", "a ", "a\nb", "a:stream", "BIN/RUN", "bin", "data/x"] {
            bad_with(&|l| l.files.push(GameFile { path: p.into(), size: 0, sha256: "a".repeat(64), exec: false, chunks: vec![] }));
        }
        bad_with(&|l| l.start = "missing".into());
        bad_with(&|l| l.pack = "http://x/y".into());
        bad_with(&|l| l.files[0].size = 11);
        bad_with(&|l| l.files[0].chunks = vec![9]);
        bad_with(&|l| l.files[0].sha256 = "A".repeat(64));
        bad_with(&|l| l.chunks[0].size = 0);
        bad_with(&|l| l.chunks[0].size = MAX_CHUNK + 1);
        bad_with(&|l| l.chunks[0].at = u64::MAX);
    }

    #[test]
    fn a_file_list_must_be_the_one_the_list_names() {
        let b = serde_json::to_vec(&files()).unwrap();
        let r = SystemRef { files: "f".into(), sha256: sha256_hex(&b), size: b.len() as u64 };
        assert!(FileList::open(&b, &r, "1").is_ok());
        assert!(matches!(FileList::open(&b, &r, "2"), Err(Error::List(_))));
        assert!(matches!(FileList::open(&b[1..], &r, "1"), Err(Error::Damaged)));
        assert!(matches!(FileList::open(&b, &SystemRef { sha256: "0".repeat(64), ..r }, "1"), Err(Error::Damaged)));
    }
}
