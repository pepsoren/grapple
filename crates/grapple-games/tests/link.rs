//! The link, with a small game made of a TCP connection.

use grapple_games::link::*;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

const SOON: Duration = Duration::from_secs(5);

fn limits() -> Limits {
    Limits { key_for: Duration::from_secs(5), hello_within: Duration::from_millis(300) }
}

fn welcome() -> ToGame {
    let me = Person { id: "42".into(), name: "Sam".into(), avatar: None };
    ToGame::Welcome { v: VERSION, me: Some(me), lang: "en".into(), join: Some("abc-1".into()), can: vec![Can::Presence, Can::Invites] }
}

/// What the game's side does: connect, say things, read lines.
struct Game(BufReader<TcpStream>);

impl Game {
    async fn connect(l: &Link) -> Game {
        Game(BufReader::new(TcpStream::connect(&l.env()[ADDRESS_VAR]).await.unwrap()))
    }
    async fn say(&mut self, v: Value) {
        self.raw(format!("{v}\n").as_bytes()).await;
    }
    async fn raw(&mut self, b: &[u8]) {
        let _ = self.0.get_mut().write_all(b).await;
    }
    async fn hears(&mut self) -> Option<Value> {
        let mut s = String::new();
        match timeout(SOON, self.0.read_line(&mut s)).await.expect("no answer") {
            Ok(n) if n > 0 => Some(serde_json::from_str(&s).unwrap()),
            _ => None,
        }
    }
    async fn hello(l: &Link) -> Game {
        let mut g = Game::connect(l).await;
        g.say(json!({"t": "hello", "v": 1, "key": l.env()[KEY_VAR], "build": "0.1.7"})).await;
        g
    }
}

async fn next(l: &mut Link) -> Option<FromGame> {
    timeout(SOON, l.events.recv()).await.expect("no event")
}

#[tokio::test]
async fn a_whole_conversation() {
    let mut l = Link::open(welcome(), limits()).unwrap();
    assert!(l.env()[ADDRESS_VAR].starts_with("127.0.0.1:"));
    assert_eq!(l.env()[KEY_VAR].len(), 43);
    let mut g = Game::hello(&l).await;
    assert_eq!(g.hears().await.unwrap(), json!({"t": "welcome", "v": 1, "me": {"id": "42", "name": "Sam", "avatar": null}, "lang": "en", "join": "abc-1", "can": ["presence", "invites"]}));
    assert_eq!(next(&mut l).await, Some(FromGame::Connected { build: "0.1.7".into() }));

    g.say(json!({"t": "ready"})).await;
    g.say(json!({"t": "from-the-future", "x": 1})).await;
    g.raw(b"not json\n\n").await;
    g.say(json!({"t": "state", "text": format!("City\u{7}{}", "x".repeat(100)), "joinable": true, "extra": 1})).await;
    g.say(json!({"t": "friends"})).await;
    g.say(json!({"t": "invite", "to": "77", "code": "Ab_-9"})).await;
    g.say(json!({"t": "pass", "server": "home"})).await;
    g.say(json!({"t": "update"})).await;
    assert_eq!(next(&mut l).await, Some(FromGame::Ready));
    assert_eq!(next(&mut l).await, Some(FromGame::State { text: format!("City{}", "x".repeat(60)), joinable: true }));
    assert_eq!(next(&mut l).await, Some(FromGame::Friends));
    assert_eq!(next(&mut l).await, Some(FromGame::Invite { to: "77".into(), code: "Ab_-9".into() }));
    assert_eq!(next(&mut l).await, Some(FromGame::Pass { server: "home".into() }));
    assert_eq!(next(&mut l).await, Some(FromGame::Update));

    let mia = Friend { person: Person { id: "77".into(), name: "Mia".into(), avatar: Some("/a/mia.png".into()) }, playing: true, online: true, doing: "Ours".into() };
    assert!(l.sender.send(ToGame::Friends { list: vec![mia] }).await);
    assert!(l.sender.send(ToGame::Join { code: "zz".into() }).await);
    assert!(l.sender.send(ToGame::Invited { to: "77".into(), ok: true, error: None }).await);
    assert!(l.sender.send(ToGame::Pass { id: Some("p".into()), secret: Some("s".into()), expires: Some(9), error: None }).await);
    assert_eq!(g.hears().await.unwrap(), json!({"t": "friends", "list": [{"id": "77", "name": "Mia", "avatar": "/a/mia.png", "playing": true, "online": true, "doing": "Ours"}]}));
    assert_eq!(g.hears().await.unwrap(), json!({"t": "join", "code": "zz"}));
    assert_eq!(g.hears().await.unwrap(), json!({"t": "invited", "to": "77", "ok": true}));
    assert_eq!(g.hears().await.unwrap(), json!({"t": "pass", "id": "p", "secret": "s", "expires": 9}));

    // What waits for the player, and their answer.
    g.say(json!({"t": "answer", "id": "9", "yes": true})).await;
    g.say(json!({"t": "add", "name": "mia\n"})).await;
    assert_eq!(next(&mut l).await, Some(FromGame::Answer { id: "9".into(), yes: true }));
    assert_eq!(next(&mut l).await, Some(FromGame::Add { name: "mia".into() }));
    let from = Person { id: "77".into(), name: "Mia".into(), avatar: None };
    assert!(l.sender.send(ToGame::Invites { list: vec![Waiting { id: "9".into(), kind: WaitingKind::Game, from, expires: 1_800_000_000, joinable: true }] }).await);
    assert!(l.sender.send(ToGame::Answered { id: "9".into(), ok: true, error: None }).await);
    assert!(l.sender.send(ToGame::Added { ok: false, error: Some("unavailable".into()) }).await);
    assert!(l.sender.send(ToGame::Me { me: None, can: vec![] }).await);
    let who = json!({"id": "77", "name": "Mia", "avatar": null});
    assert_eq!(g.hears().await.unwrap(), json!({"t": "invites", "list": [{"id": "9", "kind": "game", "from": who, "expires": 1_800_000_000, "joinable": true}]}));
    assert_eq!(g.hears().await.unwrap(), json!({"t": "answered", "id": "9", "ok": true}));
    assert_eq!(g.hears().await.unwrap(), json!({"t": "added", "ok": false, "error": "unavailable"}));
    assert_eq!(g.hears().await.unwrap(), json!({"t": "me", "me": null, "can": []}));

    drop(g);
    assert_eq!(next(&mut l).await, None);
}

#[tokio::test]
async fn nobody_else_gets_in_and_nobody_uses_the_key_up() {
    let mut l = Link::open(welcome(), limits()).unwrap();
    // A silent one, a web page, wrong keys, a line without an end.
    let mut silent = Game::connect(&l).await;
    let mut web = Game::connect(&l).await;
    web.raw(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
    assert_eq!(web.hears().await, None);
    let key = l.env()[KEY_VAR].clone();
    for first in [json!({"t": "hello", "v": 1, "key": ""}), json!({"t": "hello", "v": 1, "key": key[1..]}), json!({"t": "hello", "v": 0, "key": key}), json!({"t": "ready", "v": 1, "key": key})] {
        let mut g = Game::connect(&l).await;
        g.say(first).await;
        assert_eq!(g.hears().await, None);
    }
    let mut long = Game::connect(&l).await;
    long.raw(&vec![b'x'; MAX_LINE + 10]).await;
    assert_eq!(long.hears().await, None);

    let mut g = Game::hello(&l).await;
    assert_eq!(g.hears().await.unwrap()["t"], "welcome");
    assert_eq!(next(&mut l).await, Some(FromGame::Connected { build: "0.1.7".into() }));
    assert_eq!(silent.hears().await, None);
    // The key is used up: the door is shut.
    assert!(TcpStream::connect(&l.env()[ADDRESS_VAR]).await.is_err());
}

#[tokio::test]
async fn a_key_nobody_uses_runs_out() {
    let mut l = Link::open(welcome(), Limits { key_for: Duration::from_millis(100), ..limits() }).unwrap();
    assert_eq!(next(&mut l).await, None);
    assert!(TcpStream::connect(&l.env()[ADDRESS_VAR]).await.is_err());
    assert!(!l.sender.send(ToGame::Join { code: "a".into() }).await);
}

#[tokio::test]
async fn bad_requests_get_an_answer_and_a_long_line_ends_it() {
    let mut l = Link::open(welcome(), limits()).unwrap();
    let mut g = Game::hello(&l).await;
    g.hears().await.unwrap();
    next(&mut l).await;
    g.say(json!({"t": "invite", "to": "77", "code": "192.168.1.2:8901"})).await;
    assert_eq!(g.hears().await.unwrap(), json!({"t": "invited", "to": "77", "ok": false, "error": "invalid"}));
    g.say(json!({"t": "pass", "server": "a b"})).await;
    assert_eq!(g.hears().await.unwrap(), json!({"t": "pass", "error": "invalid"}));
    g.say(json!({"t": "answer", "id": "", "yes": true})).await;
    assert_eq!(g.hears().await.unwrap(), json!({"t": "answered", "id": "", "ok": false, "error": "invalid"}));
    g.raw(&vec![b'x'; MAX_LINE + 10]).await;
    assert_eq!(next(&mut l).await, None);
}

#[tokio::test]
async fn lines_sent_together_with_hello_are_not_lost() {
    let mut l = Link::open(welcome(), limits()).unwrap();
    let mut g = Game::connect(&l).await;
    let hello = json!({"t": "hello", "v": 1, "key": l.env()[KEY_VAR]});
    g.raw(format!("{hello}\n{{\"t\":\"ready\"}}\n").as_bytes()).await;
    assert_eq!(next(&mut l).await, Some(FromGame::Connected { build: String::new() }));
    assert_eq!(next(&mut l).await, Some(FromGame::Ready));
}

#[tokio::test]
async fn letting_go_of_the_link_closes_it() {
    let l = Link::open(welcome(), limits()).unwrap();
    let mut g = Game::hello(&l).await;
    g.hears().await.unwrap();
    let Link { events, .. } = l;
    drop(events);
    assert_eq!(g.hears().await, None);
}

#[test]
fn a_pass_is_never_printed() {
    let p = ToGame::Pass { id: Some("id1".into()), secret: Some("hush".into()), expires: None, error: None };
    assert_eq!(format!("{p:?}"), "Pass");
    assert!(join_code("Ab_-9") && !join_code("") && !join_code("a.b") && !join_code(&"a".repeat(201)));
}
