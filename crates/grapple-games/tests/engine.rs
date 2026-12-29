//! Publish made-up builds, serve them on 127.0.0.1, install and update them.

use grapple_core::job::{Control, Progress};
use grapple_games::catalogue::CatalogueGame;
use grapple_games::engine::{Engine, Hosts, Outcome};
use grapple_games::error::Error;
use grapple_games::list::{GameList, this_system};
use grapple_games::publish::{self, Cut, Sign};
use grapple_games::installed;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// How the server misbehaves.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Cut the pack's connection after this many bytes, this many times.
    Cut(usize),
    /// Turn over one bit of every pack answer.
    Damage,
    /// Answer a range with the whole file.
    NoRanges,
    /// Send the pack somewhere else.
    Elsewhere,
}

struct Server {
    url: &'static str,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    fault: Arc<Mutex<Fault>>,
    faults: Arc<AtomicUsize>,
    /// Pack bytes sent.
    sent: Arc<AtomicU64>,
    delay: Arc<Mutex<Duration>>,
}

impl Server {
    async fn start() -> Server {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Box::leak(format!("http://{}/g.json", l.local_addr().unwrap()).into_boxed_str());
        let s = Server {
            url,
            files: Arc::default(),
            fault: Arc::new(Mutex::new(Fault::None)),
            faults: Arc::default(),
            sent: Arc::default(),
            delay: Arc::default(),
        };
        let (files, fault, faults, sent, delay) = (s.files.clone(), s.fault.clone(), s.faults.clone(), s.sent.clone(), s.delay.clone());
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                let (files, fault, faults, sent, delay) = (files.clone(), fault.clone(), faults.clone(), sent.clone(), delay.clone());
                tokio::spawn(async move {
                    let mut c = BufReader::new(c);
                    let (mut path, mut range) = (String::new(), None);
                    loop {
                        let mut line = String::new();
                        if c.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some(p) = line.strip_prefix("GET /") {
                            path = p.split(' ').next().unwrap().to_string();
                        }
                        if let Some(r) = line.to_lowercase().strip_prefix("range: bytes=") {
                            let (a, b) = r.trim().split_once('-').unwrap();
                            range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                        }
                    }
                    let Some(file) = files.lock().unwrap().get(&path).cloned() else {
                        let _ = c.get_mut().write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    };
                    let fault = *fault.lock().unwrap();
                    let pack = range.is_some();
                    if pack && fault == Fault::Elsewhere {
                        let _ = c.get_mut().write_all(b"HTTP/1.1 302 Found\r\nLocation: http://localhost:1/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                    let (head, mut body) = match range.filter(|_| fault != Fault::NoRanges) {
                        Some((a, b)) => (format!("206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}", file.len()), file[a..=b].to_vec()),
                        None => ("200 OK".into(), file),
                    };
                    let full = body.len();
                    if pack && fault == Fault::Damage {
                        let mid = full / 2;
                        body[mid] ^= 1;
                        faults.fetch_add(1, Ordering::SeqCst);
                    }
                    if pack
                        && let Fault::Cut(n) = fault
                        && faults.try_update(Ordering::SeqCst, Ordering::SeqCst, |x| x.checked_sub(1)).is_ok()
                    {
                        body.truncate(n);
                    }
                    let _ = c.get_mut().write_all(format!("HTTP/1.1 {head}\r\nContent-Length: {full}\r\nConnection: close\r\n\r\n").as_bytes()).await;
                    for part in body.chunks(64 * 1024) {
                        let d = *delay.lock().unwrap();
                        if pack && !d.is_zero() {
                            tokio::time::sleep(d).await;
                        }
                        if c.get_mut().write_all(part).await.is_err() {
                            return;
                        }
                        if pack {
                            sent.fetch_add(part.len() as u64, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        s
    }

    fn sent(&self) -> u64 {
        self.sent.swap(0, Ordering::SeqCst)
    }
}

struct World {
    tmp: tempfile::TempDir,
    server: Server,
    key: PathBuf,
    game: CatalogueGame,
    engine: Engine,
}

/// Bytes that do not compress and do not repeat.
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

fn write(dir: &Path, files: &[(&str, Vec<u8>)]) {
    for (p, b) in files {
        let p = dir.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b).unwrap();
    }
}

impl World {
    async fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let server = Server::start().await;
        let key = tmp.path().join("test.key");
        let public = publish::keygen(&key).unwrap();
        let keys: &'static [&'static str] = Box::leak(Box::new([&*Box::leak(public.into_boxed_str())]));
        let mut engine = Engine::new(Hosts::Loopback).unwrap();
        engine.retry_backoff = vec![Duration::from_millis(5); 3];
        engine.reserve = 0;
        let game = CatalogueGame { slug: "g", name: "G", folder: "G", list_url: server.url, keys };
        World { tmp, server, key, game, engine }
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("games").join("G")
    }

    /// Cut, sign and serve a build; the server then has only this one.
    fn publish(&self, seq: u64, files: &[(&str, Vec<u8>)]) -> PathBuf {
        let build = format!("0.1.{seq}");
        let (src, out) = (self.tmp.path().join(format!("src{seq}")), self.tmp.path().join(format!("out{seq}")));
        write(&src, files);
        publish::cut(&Cut { game: "g", build: &build, system: &this_system(), dir: &src, start: "run", level: 3 }, &out).unwrap();
        let key = publish::read_key(&self.key).unwrap();
        publish::sign(&Sign { game: "g", name: "G", build: &build, seq, news: "", published: "2026-12-29T20:00:00Z" }, &key, &out).unwrap();
        publish::verify(&out, "g", self.game.keys).unwrap();
        *self.server.files.lock().unwrap() = fs::read_dir(&out).unwrap().map(|e| e.unwrap()).map(|e| (e.file_name().to_string_lossy().into_owned(), fs::read(e.path()).unwrap())).collect();
        src
    }

    async fn list(&self) -> GameList {
        self.engine.fetch_list(&self.game, 0).await.unwrap()
    }

    async fn install(&self) -> Result<Outcome, Error> {
        self.engine.install(&self.game, &self.list().await, &self.dir(), &Control::new(), &Progress::new()).await
    }

    fn same_as(&self, src: &Path) {
        let c = installed::current(&self.dir()).unwrap();
        let dir = c.build_dir(&self.dir());
        assert!(installed::missing(&self.dir(), &c).is_empty());
        let mut n = 0;
        let mut stack = vec![src.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(d).unwrap().flatten() {
                if e.path().is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                    assert!(fs::read(e.path()).unwrap() == fs::read(dir.join(e.path().strip_prefix(src).unwrap())).unwrap(), "{:?}", e.path());
                }
            }
        }
        assert!(n > 0);
        assert!(!self.dir().join("staging").exists());
    }
}

fn first() -> Vec<(&'static str, Vec<u8>)> {
    vec![("run", noise(1, 300_000)), ("data.pck", noise(2, 6_000_000)), ("lib/empty.txt", vec![]), ("lib/zeros.bin", vec![0; 3_000_000])]
}

/// The same with 1000 bytes put in near the start of the big file, and a new file.
fn second() -> Vec<(&'static str, Vec<u8>)> {
    let mut f = first();
    let extra = noise(3, 1000);
    f[1].1.splice(500_000..500_000, extra);
    f.push(("lib/new.bin", noise(4, 200_000)));
    f
}

#[tokio::test]
async fn install_then_a_small_update_then_clean_up() {
    let w = World::new().await;
    let src = w.publish(1, &first());
    let plan = w.engine.plan(&w.game, &w.list().await, &w.dir()).await.unwrap();
    assert_eq!(plan.size, 9_300_000);
    let progress = Progress::new();
    let out = w.engine.install(&w.game, &w.list().await, &w.dir(), &Control::new(), &progress).await.unwrap();
    let Outcome::Done(c) = out else { panic!("{out:?}") };
    assert_eq!((c.build.as_str(), c.seq), ("0.1.1", 1));
    w.same_as(&src);
    let full = w.server.sent();
    assert_eq!(full, plan.download);
    assert_eq!((progress.done.load(Ordering::Relaxed), progress.total.load(Ordering::Relaxed)), (full, full));
    // Zeros are one piece, not twelve.
    assert!(full < 6_600_000, "{full}");
    #[cfg(unix)]
    assert_ne!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(c.program(&w.dir())).unwrap().permissions()) & 0o111, 0);

    // Nothing to do: nothing downloaded.
    assert!(matches!(w.install().await.unwrap(), Outcome::Done(_)));
    assert_eq!(w.server.sent(), 0);

    let src = w.publish(2, &second());
    let plan = w.engine.plan(&w.game, &w.list().await, &w.dir()).await.unwrap();
    let Outcome::Done(c2) = w.install().await.unwrap() else { panic!() };
    w.same_as(&src);
    let update = w.server.sent();
    assert_eq!(update, plan.download);
    assert!(update < 2_500_000, "an insertion of 1000 bytes cost {update}");
    // The old build is still whole, in case it is running; then it goes.
    assert!(c.program(&w.dir()).is_file());
    assert!(installed::clean_old(&w.dir()).unwrap() >= 9_300_000);
    assert!(!c.build_dir(&w.dir()).exists() && c2.program(&w.dir()).is_file());
    w.same_as(&src);
}

#[tokio::test]
async fn broken_connections_are_picked_up_where_they_stopped() {
    let w = World::new().await;
    let src = w.publish(1, &first());
    *w.server.fault.lock().unwrap() = Fault::Cut(900_000);
    w.server.faults.store(3, Ordering::SeqCst);
    assert!(matches!(w.install().await.unwrap(), Outcome::Done(_)));
    w.same_as(&src);
    let sent = w.server.sent();
    assert!(sent < 6_300_000 + 3 * 1_100_000, "{sent}");
}

#[tokio::test]
async fn damaged_data_is_never_installed() {
    let w = World::new().await;
    w.publish(1, &first());
    *w.server.fault.lock().unwrap() = Fault::Damage;
    assert!(matches!(w.install().await, Err(Error::Damaged)));
    assert!(w.server.faults.load(Ordering::SeqCst) >= 4, "it tries again first");
    assert!(installed::current(&w.dir()).is_none());
    // Once the server is well, it goes on.
    *w.server.fault.lock().unwrap() = Fault::None;
    assert!(matches!(w.install().await.unwrap(), Outcome::Done(_)));
}

#[tokio::test]
async fn servers_that_do_not_do_as_asked() {
    let w = World::new().await;
    w.publish(1, &first());
    for f in [Fault::NoRanges, Fault::Elsewhere] {
        *w.server.fault.lock().unwrap() = f;
        assert!(matches!(w.install().await, Err(Error::Network(_))));
        assert!(installed::current(&w.dir()).is_none());
    }
    // The pack is gone (a newer version was published meanwhile).
    *w.server.fault.lock().unwrap() = Fault::None;
    let list = w.list().await;
    w.server.files.lock().unwrap().retain(|n, _| !n.ends_with(".pack"));
    assert!(matches!(w.engine.install(&w.game, &list, &w.dir(), &Control::new(), &Progress::new()).await, Err(Error::Network(_))));
}

#[tokio::test]
async fn only_the_publishers_lists_and_never_an_older_one() {
    let w = World::new().await;
    w.publish(5, &first());
    assert!(w.engine.fetch_list(&w.game, 5).await.is_ok());
    assert!(matches!(w.engine.fetch_list(&w.game, 6).await, Err(Error::Older { got: 5, seen: 6 })));
    // Another key.
    let other = publish::keygen(&w.tmp.path().join("other.key")).unwrap();
    let keys: &'static [&'static str] = Box::leak(Box::new([&*Box::leak(other.into_boxed_str())]));
    assert!(matches!(w.engine.fetch_list(&CatalogueGame { keys, ..w.game }, 0).await, Err(Error::Signature)));
    // A changed file list.
    let list = w.list().await;
    for (n, b) in w.server.files.lock().unwrap().iter_mut() {
        if n.ends_with(".files.json") {
            let at = b.windows(3).position(|x| x == b"run").unwrap();
            b[at] = b'x';
        }
    }
    assert!(matches!(w.engine.install(&w.game, &list, &w.dir(), &Control::new(), &Progress::new()).await, Err(Error::Damaged)));
    assert!(!w.dir().exists());
    // An address grapple does not download from.
    let far = CatalogueGame { list_url: "http://192.0.2.1/g.json", ..w.game };
    assert!(matches!(w.engine.fetch_list(&far, 0).await, Err(Error::Invalid(_))));
}

/// Start an install, stop it with `stop` once a megabyte has arrived.
async fn stopped(w: &World, stop: fn(&Control)) -> Outcome {
    *w.server.delay.lock().unwrap() = Duration::from_millis(10);
    let (control, progress, list) = (Control::new(), Progress::new(), w.list().await);
    let dir = w.dir();
    let install = w.engine.install(&w.game, &list, &dir, &control, &progress);
    let watch = async {
        while progress.done.load(Ordering::Relaxed) < 1_000_000 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop(&control);
    };
    let (out, ()) = tokio::join!(install, watch);
    *w.server.delay.lock().unwrap() = Duration::ZERO;
    out.unwrap()
}

#[tokio::test]
async fn pause_and_go_on() {
    let w = World::new().await;
    let src = w.publish(1, &first());
    assert_eq!(stopped(&w, Control::pause).await, Outcome::Paused);
    assert!(installed::current(&w.dir()).is_none());
    tokio::time::sleep(Duration::from_millis(100)).await;
    w.server.sent();
    let progress = Progress::new();
    let out = w.engine.install(&w.game, &w.list().await, &w.dir(), &Control::new(), &progress).await.unwrap();
    assert!(matches!(out, Outcome::Done(_)));
    w.same_as(&src);
    let (rest, total) = (w.server.sent(), progress.total.load(Ordering::Relaxed));
    assert!(rest + 1_000_000 <= total, "{rest} of {total} downloaded again");
    assert_eq!(progress.done.load(Ordering::Relaxed), total);
}

#[tokio::test]
async fn cancel_leaves_nothing_new() {
    let w = World::new().await;
    let src = w.publish(1, &first());
    assert_eq!(stopped(&w, Control::cancel).await, Outcome::Cancelled);
    assert!(!w.dir().exists());

    assert!(matches!(w.install().await.unwrap(), Outcome::Done(_)));
    let mut big = first();
    big.push(("more.bin", noise(9, 4_000_000)));
    w.publish(2, &big);
    assert_eq!(stopped(&w, Control::cancel).await, Outcome::Cancelled);
    assert_eq!(installed::current(&w.dir()).unwrap().build, "0.1.1");
    w.same_as(&src);
}

#[tokio::test]
async fn a_version_published_during_a_pause_uses_what_is_there() {
    let w = World::new().await;
    w.publish(1, &first());
    assert_eq!(stopped(&w, Control::pause).await, Outcome::Paused);
    tokio::time::sleep(Duration::from_millis(100)).await;
    w.server.sent();
    let src = w.publish(2, &second());
    assert!(matches!(w.install().await.unwrap(), Outcome::Done(_)));
    w.same_as(&src);
    let sent = w.server.sent();
    assert!(sent < 6_300_000, "{sent}");
}

#[tokio::test]
async fn a_damaged_install_is_repaired_with_little() {
    let w = World::new().await;
    let src = w.publish(1, &first());
    w.install().await.unwrap();
    w.server.sent();
    let c = installed::current(&w.dir()).unwrap();
    fs::remove_file(c.program(&w.dir())).unwrap();
    assert_eq!(installed::missing(&w.dir(), &c), ["run"]);
    // Same size, other bytes: only the hashes notice.
    let data = c.build_dir(&w.dir()).join("data.pck");
    let mut b = fs::read(&data).unwrap();
    b[3_000_000] ^= 1;
    fs::write(&data, b).unwrap();
    let Outcome::Done(c2) = w.install().await.unwrap() else { panic!() };
    assert_eq!((c2.build.as_str(), c2.folder.as_str()), ("0.1.1", "0.1.1-2"));
    w.same_as(&src);
    let sent = w.server.sent();
    assert!((300_000..1_500_000).contains(&sent), "{sent}");
}

#[tokio::test]
async fn no_space_is_said_before_anything_is_written() {
    let mut w = World::new().await;
    w.publish(1, &first());
    w.engine.free_space = Arc::new(|_| Ok(grapple_core::fsutil::Space { free: 9_000_000, total: 1 << 40 }));
    assert!(matches!(w.install().await, Err(Error::NoSpace(_))));
    assert!(!w.dir().exists());
    assert_eq!(w.server.sent(), 0);
}

#[tokio::test]
async fn uninstall_takes_only_its_own() {
    let w = World::new().await;
    w.publish(1, &first());
    w.install().await.unwrap();
    fs::write(w.dir().join("mine.txt"), "keep").unwrap();
    installed::uninstall(&w.dir()).unwrap();
    assert!(installed::current(&w.dir()).is_none());
    assert_eq!(fs::read_dir(w.dir()).unwrap().count(), 1);
    fs::remove_file(w.dir().join("mine.txt")).unwrap();
    installed::uninstall(&w.dir()).unwrap();
    assert!(!w.dir().exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_never_leads_out_of_the_games_folder() {
    let w = World::new().await;
    w.publish(1, &first());
    let outside = w.tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(w.dir()).unwrap();
    std::os::unix::fs::symlink(&outside, w.dir().join("staging")).unwrap();
    assert!(w.install().await.is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    // Removing the game removes the link, not what it points to.
    fs::write(outside.join("keep"), "x").unwrap();
    installed::uninstall(&w.dir()).unwrap();
    assert!(outside.join("keep").exists());
}

#[test]
fn publishing_refuses_what_players_could_not_use() {
    let tmp = tempfile::tempdir().unwrap();
    let (src, out) = (tmp.path().join("src"), tmp.path().join("out"));
    write(&src, &[("run", vec![1; 10])]);
    let cut = |build: &str, start: &str| publish::cut(&Cut { game: "g", build, system: "linux-x86_64", dir: &src, start, level: 3 }, &out);
    assert!(cut("1", "run").is_ok());
    assert!(cut("../1", "run").is_err());
    assert!(cut("1", "missing").is_err());
    // The same input gives the same pack.
    let read = || (fs::read(out.join("g-1-linux-x86_64.pack")).unwrap(), fs::read(out.join("g-1-linux-x86_64.files.json")).unwrap());
    let one = read();
    cut("1", "run").unwrap();
    assert_eq!(one, read());
    #[cfg(unix)]
    {
        write(&src, &[("aux.txt", vec![1])]);
        assert!(cut("1", "run").is_err());
        fs::remove_file(src.join("aux.txt")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", src.join("link")).unwrap();
        assert!(cut("1", "run").is_err());
    }
    let key = tmp.path().join("k");
    let public = publish::keygen(&key).unwrap();
    assert!(publish::keygen(&key).is_err(), "a key is never overwritten");
    assert_eq!(publish::public_text(&publish::read_key(&key).unwrap()), public);
}
