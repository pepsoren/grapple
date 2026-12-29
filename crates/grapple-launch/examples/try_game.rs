//! Try published builds on this computer before anyone else gets them: serve them on 127.0.0.1, install the first,
//! update to the next ones, start the last with a link, print what it says, stop it.
//!
//!   try_game <public key> <slug> <empty folder> <out>... [-- <game arguments>]
//!
//! `<out>` are folders grapple-publish made. TRY_SECONDS: how long the game runs (default 14; 0: do not start it).
//! TRY_JOIN: a join code to start with, as if Play was pressed on an invite while the game was closed.
//! TRY_JOIN_LATER: a join code sent while it runs, once its menu is up.
//! TRY_INVITE: the join code of an invite from "Mia" that arrives once the menu is up and waits for the game's answer.
//! Asked for friends, it has four made-up ones, and Mia changes every 5 s.

use grapple_core::fsutil::read_at;
use grapple_core::job::{Control, Progress};
use grapple_core::{Art, Game, GameId, LaunchEvent, Store};
use grapple_games::catalogue::CatalogueGame;
use grapple_games::engine::{Engine, Hosts, Outcome};
use grapple_games::installed;
use grapple_games::link::{Can, Friend, FromGame, Limits, Link, Person, ToGame, VERSION, Waiting, WaitingKind, join_code};
use grapple_launch::grapple_game::LinkOpener;
use grapple_launch::{LaunchSettings, Launcher, MemorySink};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Just enough of a web server: one file name, one range.
async fn answer(c: TcpStream, dir: PathBuf) -> std::io::Result<()> {
    let mut c = BufReader::new(c);
    let (mut name, mut range) = (String::new(), None);
    loop {
        let mut line = String::new();
        if c.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(p) = line.strip_prefix("GET /") {
            name = p.split(' ').next().unwrap_or_default().to_string();
        }
        if let Some((a, b)) = line.to_lowercase().strip_prefix("range: bytes=").and_then(|r| r.trim().split_once('-').map(|(a, b)| (a.parse::<u64>(), b.parse::<u64>())))
            && let (Ok(a), Ok(b)) = (a, b)
        {
            range = Some((a, b));
        }
    }
    let c = c.get_mut();
    let file = Some(dir.join(&name)).filter(|_| grapple_games::list::file_name(&name)).and_then(|p| std::fs::File::open(p).ok());
    let Some(f) = file else {
        return c.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    };
    let size = f.metadata()?.len();
    let (a, b, head) = match range {
        Some((a, b)) if a <= b && b < size => (a, b + 1, format!("206 Partial Content\r\nContent-Range: bytes {a}-{b}/{size}")),
        _ => (0, size, "200 OK".into()),
    };
    c.write_all(format!("HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b - a).as_bytes()).await?;
    let (mut at, mut buf) = (a, vec![0; 256 * 1024]);
    while at < b {
        let n = buf.len().min((b - at) as usize);
        read_at(&f, &mut buf[..n], at)?;
        c.write_all(&buf[..n]).await?;
        at += n as u64;
    }
    Ok(())
}

fn person(id: &str, name: &str) -> Person {
    Person { id: id.into(), name: name.into(), avatar: None }
}

fn friends(slug: &str, turn: u32) -> ToGame {
    let f = |id, name, online, doing: &str| Friend { person: person(id, name), playing: doing == slug, online, doing: doing.into() };
    let mia = ["", slug, "Celeste"][turn as usize % 3];
    ToGame::Friends { list: vec![f("77", "Mia", true, mia), f("78", "Leo", true, ""), f("79", "Nora", false, ""), f("80", "Theo with a rather long name", true, "Doom")] }
}

/// The list of what waits: one invite from Mia, or nothing.
fn waiting(there: bool) -> ToGame {
    let expires = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 + 900;
    let w = Waiting { id: "9".into(), kind: WaitingKind::Game, from: person("77", "Mia"), expires, joinable: true };
    ToGame::Invites { list: if there { vec![w] } else { vec![] } }
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let extra = args.iter().position(|a| a == "--").map(|i| args.split_off(i).split_off(1)).unwrap_or_default();
    let [key, slug, dir, outs @ ..] = &args[..] else { return Err("usage: try_game <public key> <slug> <empty folder> <out>... [-- <game arguments>]".into()) };
    let dir = std::path::absolute(dir)?;
    let code = |var: &str| match std::env::var(var) {
        Ok(c) if !join_code(&c) => Err(format!("{var} is not a join code: 1 to 200 of A-Z a-z 0-9 _ -")),
        c => Ok(c.ok()),
    };
    let (join, later, invite) = (code("TRY_JOIN")?, code("TRY_JOIN_LATER")?, code("TRY_INVITE")?);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = leak(format!("http://{}/{slug}.json", listener.local_addr()?));
    let serving = Arc::new(RwLock::new(PathBuf::new()));
    let s = serving.clone();
    tokio::spawn(async move {
        while let Ok((c, _)) = listener.accept().await {
            let dir = s.read().unwrap().clone();
            tokio::spawn(answer(c, dir));
        }
    });

    let slug = leak(slug.clone());
    let game = CatalogueGame { slug, name: slug, folder: slug, list_url: url, keys: Box::leak(Box::new([leak(key.clone())])) };
    let engine = Engine::new(Hosts::Loopback)?;
    let mut seen = 0;
    for out in outs {
        *serving.write().unwrap() = Path::new(out).to_path_buf();
        let list = engine.fetch_list(&game, seen).await?;
        let plan = engine.plan(&game, &list, &dir).await?;
        let (t, progress) = (Instant::now(), Progress::new());
        let Outcome::Done(c) = engine.install(&game, &list, &dir, &Control::new(), &progress).await? else { return Err("stopped".into()) };
        seen = c.seq;
        println!("{}: {:.1} MB downloaded (planned {:.1}), {:.1} MB on disk, {:.1} s", c.build, progress.network.load(Ordering::Relaxed) as f64 / 1e6, plan.download as f64 / 1e6, c.size as f64 / 1e6, t.elapsed().as_secs_f64());
    }
    let seconds = std::env::var("TRY_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(14);
    if seconds == 0 {
        return Ok(());
    }

    let id = GameId::new(Store::Grapple, slug);
    let g = Game { id: id.clone(), store: Store::Grapple, name: slug.into(), sort_name: slug.into(), installed: true, install_dir: Some(dir.clone()), size_bytes: None, art: Art::default(), store_playtime_min: 0, last_played: None, status: None };
    let started = Instant::now();
    let opener = LinkOpener::new(move |_| {
        let (mut later, mut invite) = (later.clone(), invite.clone());
        let me = Person { id: "1".into(), name: "Sam".into(), avatar: None };
        let mut link = Link::open(ToGame::Welcome { v: VERSION, me: Some(me), lang: "en".into(), join: join.clone(), can: vec![Can::Presence, Can::Invites] }, Limits::default())?;
        let env = link.env().clone();
        tokio::spawn(async move {
            // Made-up friends, once the game asked: one of them starts and stops playing every 5 s.
            let (mut asked, mut turn, mut every) = (false, 0, tokio::time::interval(Duration::from_secs(5)));
            loop {
                let m = tokio::select! {
                    m = link.events.recv() => match m {
                        Some(m) => m,
                        None => break,
                    },
                    _ = every.tick(), if asked => {
                        turn += 1;
                        link.sender.send(friends(slug, turn)).await;
                        continue;
                    }
                };
                println!("{:.1} s: the game says {m:?}", started.elapsed().as_secs_f64());
                match &m {
                    FromGame::Friends => {
                        asked = true;
                        every.reset();
                        link.sender.send(friends(slug, turn)).await;
                    }
                    FromGame::Ready if invite.is_some() => {
                        println!("{:.1} s: an invite from Mia", started.elapsed().as_secs_f64());
                        link.sender.send(waiting(true)).await;
                    }
                    FromGame::Answer { id, yes } => {
                        let code = invite.take_if(|_| id == "9");
                        let ok = code.is_some();
                        if let (true, Some(code)) = (*yes, code) {
                            link.sender.send(ToGame::Join { code }).await;
                        }
                        link.sender.send(ToGame::Answered { id: id.clone(), ok, error: (!ok).then(|| "gone".into()) }).await;
                        link.sender.send(waiting(false)).await;
                    }
                    FromGame::Invite { to, .. } => {
                        link.sender.send(ToGame::Invited { to: to.clone(), ok: true, error: None }).await;
                    }
                    FromGame::Add { .. } => {
                        link.sender.send(ToGame::Added { ok: false, error: Some("unavailable".into()) }).await;
                    }
                    _ => {}
                }
                if m == FromGame::Ready
                    && let Some(code) = later.take()
                {
                    println!("{:.1} s: told to join", started.elapsed().as_secs_f64());
                    link.sender.send(ToGame::Join { code }).await;
                }
            }
            println!("{:.1} s: the link is closed", started.elapsed().as_secs_f64());
        });
        Ok(env)
    });
    let settings = LaunchSettings { log_dir: dir.join("..").join("logs"), grapple_link: Some(opener), grapple_args: [(id.clone(), extra)].into(), ..LaunchSettings::default() };
    let launcher = Launcher::with_sink(Arc::new(MemorySink::default()), settings);
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    launcher.launch(&g, tx).await?;
    println!("{:.1} s: running: {:?}", started.elapsed().as_secs_f64(), launcher.running());
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    println!("freed {:.1} MB of old builds", installed::clean_old(&dir)? as f64 / 1e6);
    launcher.stop(&id).await?;
    let ended = async { while !matches!(rx.recv().await, None | Some(LaunchEvent::Exited { .. })) {} };
    match tokio::time::timeout(Duration::from_secs(15), ended).await {
        Ok(()) => println!("{:.1} s: stopped", started.elapsed().as_secs_f64()),
        Err(_) => return Err("the game did not stop".into()),
    }
    Ok(())
}
