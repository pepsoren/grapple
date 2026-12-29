//! The publisher's side, behind the `grapple-publish` program. It lives next to the reader so that both always agree
//! on the format.
//!
//! File names carry the build (`desiri-0.1.644-linux-x86_64.pack`): when a new version is published in the middle of
//! somebody's download, the old pack is simply gone (404) and grapple asks for the new list; it never mixes two.

use crate::catalogue::public_key;
use crate::error::{Error, Result};
use crate::installed::write_whole;
use crate::list::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

/// Piece sizes. Changing them makes everyone's next update a full download.
///
/// Measured on two Desiri builds, 81 versions apart (Linux): pieces of 256 KB make the update 21.7 MB, 128 KB about
/// 17 MB, 64 KB 13.7 MB. Smaller pieces pack a little worse (a full download is 195.2 MB instead of 194.0) and make
/// the file list longer (0.4 MB here).
const MIN: u32 = 16 * 1024;
const AVERAGE: u32 = 64 * 1024;
const MAX: u32 = 256 * 1024;
pub const LEVEL: i32 = 12;

const SECRET_HEADER: &str = "grapple-publish secret key: whoever has it can publish this game. Keep it off servers and out of repos.";

fn at(p: &Path) -> impl FnOnce(std::io::Error) -> Error {
    move |e| Error::file(p, e)
}

/// Make a key pair: the secret goes to `file` (which must not exist), the public key is returned.
pub fn keygen(file: &Path) -> Result<String> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| Error::Invalid(e.to_string()))?;
    let key = SigningKey::from_bytes(&seed);
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(file).and_then(|mut f| writeln!(f, "{SECRET_HEADER}\n{}", STANDARD.encode(seed)).and_then(|()| f.sync_all())).map_err(at(file))?;
    Ok(public_text(&key))
}

pub fn read_key(file: &Path) -> Result<SigningKey> {
    let text = fs::read_to_string(file).map_err(at(file))?;
    let seed = text.lines().nth(1).and_then(|l| STANDARD.decode(l.trim()).ok()).and_then(|b| <[u8; 32]>::try_from(b).ok());
    seed.map(|s| SigningKey::from_bytes(&s)).ok_or_else(|| Error::Invalid(format!("{} is not a grapple-publish secret key", file.display())))
}

pub fn public_text(key: &SigningKey) -> String {
    STANDARD.encode(key.verifying_key().as_bytes())
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for e in fs::read_dir(dir).map_err(at(dir))? {
        let e = e.map_err(at(dir))?;
        let p = e.path();
        let name = e.file_name().into_string().map_err(|_| Error::Invalid(format!("{}: the name is not text", p.display())))?;
        let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let t = e.file_type().map_err(at(&p))?;
        if t.is_dir() {
            walk(&p, &rel, out)?;
        } else if t.is_file() {
            out.push((rel, p));
        } else {
            return Err(Error::Invalid(format!("{}: only ordinary files can be published", p.display())));
        }
    }
    Ok(())
}

pub struct Cut<'a> {
    pub game: &'a str,
    pub build: &'a str,
    /// `linux-x86_64`, `windows-x86_64`.
    pub system: &'a str,
    /// The exported game.
    pub dir: &'a Path,
    /// The program in it to start.
    pub start: &'a str,
    pub level: i32,
}

/// Cut one build for one system into a pack and its file list in `out`. Returns the list and the pack's size.
pub fn cut(c: &Cut, out: &Path) -> Result<(FileList, u64)> {
    let stem = format!("{}-{}-{}", c.game, c.build, c.system);
    if !build_name(c.game) || !build_name(c.build) || !build_name(c.system) {
        return Err(Error::Invalid(format!("{stem:?} cannot be a file name")));
    }
    let mut found = Vec::new();
    walk(c.dir, "", &mut found)?;
    found.sort();
    fs::create_dir_all(out).map_err(at(out))?;
    let (pack, tmp) = (out.join(format!("{stem}.pack")), out.join(format!("{stem}.pack.tmp")));
    let mut w = BufWriter::new(File::create(&tmp).map_err(at(&tmp))?);
    let (mut chunks, mut files, mut index, mut pos) = (Vec::<Chunk>::new(), Vec::new(), HashMap::new(), 0u64);
    let mut packer = zstd::bulk::Compressor::new(c.level).map_err(at(&tmp))?;
    for (path, p) in found {
        let f = File::open(&p).map_err(at(&p))?;
        let meta = f.metadata().map_err(at(&p))?;
        let (mut whole, mut ids, mut size) = (Sha256::new(), Vec::new(), 0u64);
        for piece in fastcdc::v2020::StreamCDC::new(BufReader::new(f), MIN, AVERAGE, MAX) {
            let data = piece.map_err(|e| Error::file(&p, std::io::Error::other(e.to_string())))?.data;
            whole.update(&data);
            size += data.len() as u64;
            let id = match index.get(&sha256_hex(&data)) {
                Some(i) => *i,
                None => {
                    let packed = packer.compress(&data).map_err(at(&tmp))?;
                    w.write_all(&packed).map_err(at(&tmp))?;
                    let i = chunks.len() as u32;
                    let sha256 = sha256_hex(&data);
                    index.insert(sha256.clone(), i);
                    chunks.push(Chunk { sha256, size: data.len() as u32, at: pos, packed: packed.len() as u32 });
                    pos += packed.len() as u64;
                    i
                }
            };
            ids.push(id);
        }
        if size != meta.len() {
            return Err(Error::Invalid(format!("{} changed while it was read", p.display())));
        }
        let exec = path == c.start || executable(&meta);
        files.push(GameFile { path, size, sha256: hex(&whole.finalize()), exec, chunks: ids });
    }
    w.into_inner().map_err(|e| Error::file(&tmp, e.into_error()))?.sync_all().map_err(at(&tmp))?;
    let list = FileList { v: VERSION, build: c.build.into(), start: c.start.into(), pack: format!("{stem}.pack"), chunks, files };
    if let Err(e) = list.check() {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &pack).map_err(at(&pack))?;
    let json = serde_json::to_vec(&list).map_err(|e| Error::Invalid(e.to_string()))?;
    write_whole(&out.join(format!("{stem}.files.json")), &json)?;
    Ok((list, pos))
}

#[cfg(unix)]
fn executable(m: &fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    false
}

pub struct Sign<'a> {
    pub game: &'a str,
    pub name: &'a str,
    pub build: &'a str,
    pub seq: u64,
    pub news: &'a str,
    /// RFC 3339.
    pub published: &'a str,
}

/// Write and sign the list for the cut builds in `out`: `<game>.json` and `<game>.json.sig`.
pub fn sign(s: &Sign, key: &SigningKey, out: &Path) -> Result<GameList> {
    let mut systems = BTreeMap::new();
    let stem = format!("{}-{}-", s.game, s.build);
    for e in fs::read_dir(out).map_err(at(out))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(system) = name.strip_prefix(&stem).and_then(|n| n.strip_suffix(".files.json")) else { continue };
        let bytes = fs::read(e.path()).map_err(at(&e.path()))?;
        // "0.1" must not pick up the lists of "0.1-beta".
        if FileList::parse(&bytes)?.build == s.build {
            systems.insert(system.to_string(), SystemRef { files: name.clone(), sha256: sha256_hex(&bytes), size: bytes.len() as u64 });
        }
    }
    if systems.is_empty() {
        return Err(Error::Invalid(format!("no cut builds of {} {} in {}", s.game, s.build, out.display())));
    }
    let list = GameList {
        v: VERSION,
        game: s.game.into(),
        seq: s.seq,
        name: s.name.into(),
        build: s.build.into(),
        key: key_id(&key.verifying_key()),
        published: s.published.into(),
        news: s.news.into(),
        systems,
    };
    list.check(s.game)?;
    let json = serde_json::to_vec_pretty(&list).map_err(|e| Error::Invalid(e.to_string()))?;
    write_whole(&out.join(format!("{}.json", s.game)), &json)?;
    write_whole(&out.join(format!("{}.json.sig", s.game)), format!("{}\n", STANDARD.encode(key.sign(&json).to_bytes())).as_bytes())?;
    Ok(list)
}

/// Check a folder that is about to be published the way grapple will: the signature, then every piece and every file
/// of every system.
pub fn verify(out: &Path, game: &str, keys: &[&str]) -> Result<GameList> {
    let read = |n: &str| fs::read(out.join(n)).map_err(at(&out.join(n)));
    let keys = keys.iter().map(|k| public_key(k)).collect::<Result<Vec<_>>>()?;
    let list = open_list(&read(&format!("{game}.json"))?, &read(&format!("{game}.json.sig"))?, &keys, game)?;
    for r in list.systems.values() {
        let files = FileList::open(&read(&r.files)?, r, &list.build)?;
        let path = out.join(&files.pack);
        let pack = File::open(&path).map_err(at(&path))?;
        let mut packed = Vec::new();
        for f in &files.files {
            let mut whole = Sha256::new();
            for c in f.chunks.iter().map(|i| &files.chunks[*i as usize]) {
                packed.resize(c.packed as usize, 0);
                grapple_core::fsutil::read_at(&pack, &mut packed, c.at).map_err(at(&path))?;
                whole.update(crate::engine::unpack(&packed, c.size, &c.sha256)?);
            }
            if hex(&whole.finalize()) != f.sha256 {
                return Err(Error::Damaged);
            }
        }
    }
    Ok(list)
}

/// What an update from `old` to `new` costs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateSize {
    pub new_pieces: usize,
    pub pieces: usize,
    pub download: u64,
    pub full: u64,
}

pub fn update_size(old: &FileList, new: &FileList) -> UpdateSize {
    let have: HashSet<&str> = old.chunks.iter().map(|c| c.sha256.as_str()).collect();
    UpdateSize {
        new_pieces: new.chunks.iter().filter(|c| !have.contains(c.sha256.as_str())).count(),
        pieces: new.chunks.len(),
        download: new.download_size(&have),
        full: new.download_size(&HashSet::new()),
    }
}
