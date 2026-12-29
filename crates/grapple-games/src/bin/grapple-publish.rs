//! `grapple-publish`: what a game's release script calls. It never uploads anything.

use grapple_games::error::{Error, Result};
use grapple_games::list::FileList;
use grapple_games::publish::{self, Cut, Sign};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "grapple-publish <command>

  keygen  --key FILE                       make a secret key; prints the public key for grapple's catalogue
  public  --key FILE                       print the public key again
  cut     --game G --build B --system S --dir DIR --start PROGRAM --out OUT [--level 1..19]
          S: linux-x86_64 or windows-x86_64
  sign    --game G --name NAME --build B --seq N --key FILE --out OUT [--news FILE] [--published TIME]
          N must be higher than for every build published before
  verify  --game G --public KEY --out OUT  check OUT the way grapple will
  diff    --old FILES.json --new FILES.json   size of an update between two builds

Upload everything in OUT to one draft release, then publish the draft.";

struct Args(HashMap<String, String>);

impl Args {
    fn parse(mut it: impl Iterator<Item = String>) -> Result<Args> {
        let mut m = HashMap::new();
        while let Some(a) = it.next() {
            let k = a.strip_prefix("--").ok_or_else(|| Error::Invalid(format!("unexpected {a:?}")))?;
            let v = it.next().ok_or_else(|| Error::Invalid(format!("--{k} needs a value")))?;
            if m.insert(k.to_string(), v).is_some() {
                return Err(Error::Invalid(format!("--{k} is there twice")));
            }
        }
        Ok(Args(m))
    }
    fn maybe(&mut self, k: &str) -> Option<String> {
        self.0.remove(k)
    }
    fn get(&mut self, k: &str) -> Result<String> {
        self.maybe(k).ok_or_else(|| Error::Invalid(format!("--{k} is missing")))
    }
    fn path(&mut self, k: &str) -> Result<PathBuf> {
        self.get(k).map(PathBuf::from)
    }
    fn done(self) -> Result<()> {
        match self.0.into_keys().next() {
            Some(k) => Err(Error::Invalid(format!("unknown --{k}"))),
            None => Ok(()),
        }
    }
}

fn mb(n: u64) -> String {
    format!("{:.1} MB", n as f64 / 1e6)
}

fn file_list(p: &Path) -> Result<FileList> {
    FileList::parse(&std::fs::read(p).map_err(|e| Error::file(p, e))?)
}

fn number<T: std::str::FromStr>(k: &str, v: String) -> Result<T> {
    v.parse().map_err(|_| Error::Invalid(format!("--{k}: not a number")))
}

fn run(command: &str, mut a: Args) -> Result<()> {
    match command {
        "keygen" => {
            let file = a.path("key")?;
            a.done()?;
            println!("{}", publish::keygen(&file)?);
            eprintln!("The secret key is in {}. Keep a copy somewhere safe: without it no update can be published.", file.display());
        }
        "public" => {
            let file = a.path("key")?;
            a.done()?;
            println!("{}", publish::public_text(&publish::read_key(&file)?));
        }
        "cut" => {
            let (game, build, system, dir, start, out) = (a.get("game")?, a.get("build")?, a.get("system")?, a.path("dir")?, a.get("start")?, a.path("out")?);
            let level = a.maybe("level").map(|l| number("level", l)).transpose()?.unwrap_or(publish::LEVEL);
            a.done()?;
            let (l, packed) = publish::cut(&Cut { game: &game, build: &build, system: &system, dir: &dir, start: &start, level }, &out)?;
            println!("{system}: {} files, {} in {} pieces, {} to download", l.files.len(), mb(l.size()), l.chunks.len(), mb(packed));
        }
        "sign" => {
            let (game, name, build, key, out) = (a.get("game")?, a.get("name")?, a.get("build")?, a.path("key")?, a.path("out")?);
            let seq = number("seq", a.get("seq")?)?;
            let news = a.maybe("news").map(|f| std::fs::read_to_string(&f).map_err(|e| Error::file(f, e))).transpose()?.unwrap_or_default();
            let published = a.maybe("published").unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            a.done()?;
            let key = publish::read_key(&key)?;
            let l = publish::sign(&Sign { game: &game, name: &name, build: &build, seq, news: news.trim(), published: &published }, &key, &out)?;
            println!("signed {} {} (seq {}) for {}", l.name, l.build, l.seq, l.systems.keys().cloned().collect::<Vec<_>>().join(", "));
        }
        "verify" => {
            let (game, public, out) = (a.get("game")?, a.get("public")?, a.path("out")?);
            a.done()?;
            let l = publish::verify(&out, &game, &[&public])?;
            println!("good: {} {} (seq {}) for {}", l.name, l.build, l.seq, l.systems.keys().cloned().collect::<Vec<_>>().join(", "));
        }
        "diff" => {
            let (old, new) = (a.path("old")?, a.path("new")?);
            a.done()?;
            let u = publish::update_size(&file_list(&old)?, &file_list(&new)?);
            println!("{} of {} pieces are new: {} to download instead of {}", u.new_pieces, u.pieces, mb(u.download), mb(u.full));
        }
        _ => return Err(Error::Invalid(USAGE.into())),
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    match Args::parse(args).and_then(|a| run(&command, a)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
