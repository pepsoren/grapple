//! The link between grapple and a running game: a loopback TCP connection, one JSON object per line.
//!
//! grapple listens on `127.0.0.1:<random port>` and starts the game with [`ADDRESS_VAR`] and [`KEY_VAR`]. The game's
//! first line is `{"t":"hello","v":1,"key":...}`; grapple answers with `welcome`. The key opens one connection and is
//! good for a minute. A connection whose first line is anything else (another program, a web page) is closed and
//! does not use the key up. tether tokens never cross the link, and grapple closing never closes the game.
//!
//! Unknown messages and unknown fields are ignored, so either side can grow.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

pub const ADDRESS_VAR: &str = "GRAPPLE_LINK";
pub const KEY_VAR: &str = "GRAPPLE_LINK_KEY";
pub const VERSION: u32 = 1;
/// The longest line a game may send.
pub const MAX_LINE: usize = 16 * 1024;
/// The longest line grapple sends (a long friends list).
pub const MAX_REPLY: usize = 256 * 1024;
const MAX_TEXT: usize = 64;
/// Connections that have not said hello yet.
const MAX_GUESTS: usize = 8;

/// What the game says. `hello` never leaves this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromGame {
    /// The game is here (its `build`, as it names itself).
    Connected { build: String },
    /// Its menu is up: this build works, the old one may go.
    Ready,
    /// A line about what is going on ("City, 3 : 2"), and whether friends can join.
    State { text: String, joinable: bool },
    /// Wants the friends list.
    Friends,
    /// The player picked a friend to invite. Answer with [`ToGame::Invited`].
    Invite { to: String, code: String },
    /// Wants a pass for a server. Answer with [`ToGame::Pass`].
    Pass { server: String },
    /// Its server said this build is too old.
    Update,
    /// Yes or no to something on the [`ToGame::Invites`] list. Answer with [`ToGame::Answered`].
    Answer { id: String, yes: bool },
    /// Send a friend request to this name. Answer with [`ToGame::Added`].
    Add { name: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Line {
    Ready,
    State {
        #[serde(default)]
        text: String,
        #[serde(default)]
        joinable: bool,
    },
    Friends,
    Invite {
        to: String,
        code: String,
    },
    Pass {
        server: String,
    },
    Update,
    Answer {
        id: String,
        yes: bool,
    },
    Add {
        name: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Hello {
    t: String,
    v: u32,
    key: String,
    #[serde(default)]
    build: String,
}

/// A person, as the game sees them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    /// A picture on this computer.
    pub avatar: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Friend {
    #[serde(flatten)]
    pub person: Person,
    /// Playing this game now.
    pub playing: bool,
    pub online: bool,
    /// The name of the game they are in, any game ([`label`]); empty: none.
    pub doing: String,
}

/// Something that waits for the player's yes or no.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub id: String,
    pub kind: WaitingKind,
    pub from: Person,
    /// Unix seconds.
    pub expires: i64,
    /// It brings a code: yes is followed by [`ToGame::Join`].
    pub joinable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitingKind {
    /// An invite to the game on this link.
    Game,
}

/// What of tether a game can use over this link ([`ToGame::Welcome`]'s `can`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Can {
    /// The friends list, with who is online and what they play.
    Presence,
    /// Invites, both ways.
    Invites,
}

/// What grapple says.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ToGame {
    Welcome {
        v: u32,
        /// `None`: signed out.
        me: Option<Person>,
        lang: String,
        /// An invite's code to join at once.
        join: Option<String>,
        /// Empty when signed out.
        can: Vec<Can>,
    },
    /// Signed in or out, or something else about `me` and `can` changed since `welcome`.
    Me {
        me: Option<Person>,
        can: Vec<Can>,
    },
    Friends {
        list: Vec<Friend>,
    },
    /// Everything that waits for an answer, at every change.
    Invites {
        list: Vec<Waiting>,
    },
    Answered {
        id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Added {
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The player pressed Play on an invite while the game was running.
    Join {
        code: String,
    },
    Invited {
        to: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Pass {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        secret: Option<String>,
        /// Unix seconds.
        #[serde(skip_serializing_if = "Option::is_none")]
        expires: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl std::fmt::Debug for ToGame {
    /// Only the kind: a pass is a secret and codes let people into a match.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ToGame::Welcome { .. } => "Welcome",
            ToGame::Me { .. } => "Me",
            ToGame::Friends { .. } => "Friends",
            ToGame::Invites { .. } => "Invites",
            ToGame::Answered { .. } => "Answered",
            ToGame::Added { .. } => "Added",
            ToGame::Join { .. } => "Join",
            ToGame::Invited { .. } => "Invited",
            ToGame::Pass { .. } => "Pass",
        })
    }
}

/// A join code: made by the game's server, at most 200 characters of `A-Z a-z 0-9 _ -`.
pub fn join_code(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Text that goes to or comes from a game: one line, at most 64 characters.
pub fn label(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(MAX_TEXT).collect()
}

/// An id or server name in a message.
fn short_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// How long the key works.
    pub key_for: Duration,
    /// How long a connection may take to say hello.
    pub hello_within: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { key_for: Duration::from_secs(60), hello_within: Duration::from_secs(5) }
    }
}

/// One game's link, from before it starts until it closes.
pub struct Link {
    env: BTreeMap<String, String>,
    pub sender: Sender,
    /// Ends (`None`) when the game is gone, or never came.
    pub events: mpsc::Receiver<FromGame>,
}

/// Talks to the game. Keeps working (as an error) after the game is gone.
#[derive(Clone)]
pub struct Sender(mpsc::Sender<ToGame>);

impl Sender {
    /// False: the game is gone.
    pub async fn send(&self, m: ToGame) -> bool {
        self.0.send(m).await.is_ok()
    }
}

impl Link {
    /// Start listening. `welcome` is what the game gets once it has said hello (make it with [`ToGame::Welcome`]).
    /// Call inside a tokio runtime; dropping the link's `events` closes it.
    pub fn open(welcome: ToGame, limits: Limits) -> io::Result<Link> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(listener)?;
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
        let key = URL_SAFE_NO_PAD.encode(raw);
        let env = BTreeMap::from([(ADDRESS_VAR.to_string(), listener.local_addr()?.to_string()), (KEY_VAR.to_string(), key.clone())]);
        let (sender, outgoing) = mpsc::channel(64);
        let (tell, events) = mpsc::channel(64);
        let own = sender.downgrade();
        tokio::spawn(async move {
            let found = tokio::select! {
                f = tokio::time::timeout(limits.key_for, wait_for_game(listener, key, limits.hello_within)) => f.ok().flatten(),
                _ = tell.closed() => None,
            };
            if let Some((stream, build)) = found {
                let _ = tell.send(FromGame::Connected { build }).await;
                if let Err(e) = talk(stream, welcome, outgoing, own, tell).await {
                    tracing::debug!("link: {e}");
                }
            }
        });
        Ok(Link { env, sender: Sender(sender), events })
    }

    /// The variables to start the game with. They carry the key: never log them.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }
}

/// One line of at most `max` bytes, without its end. `None` at the end of the stream.
async fn read_line<R: AsyncRead + Unpin>(r: &mut BufReader<R>, max: usize, buf: &mut Vec<u8>) -> io::Result<Option<()>> {
    buf.clear();
    let n = (&mut *r).take(max as u64 + 1).read_until(b'\n', buf).await?;
    if buf.last() == Some(&b'\n') {
        buf.pop();
        return Ok(Some(()));
    }
    if n > max { Err(io::Error::other("line too long")) } else { Ok(None) }
}

/// The first connection with the right key. All others are closed; several can be waiting at once, so one that says
/// nothing does not keep the game out.
async fn wait_for_game(listener: TcpListener, key: String, within: Duration) -> Option<(BufReader<TcpStream>, String)> {
    let mut guests = JoinSet::new();
    loop {
        tokio::select! {
            c = listener.accept(), if guests.len() < MAX_GUESTS => match c {
                Ok((s, _)) => {
                    let key = key.clone();
                    guests.spawn(async move { tokio::time::timeout(within, hello(s, &key)).await.ok().flatten() });
                }
                Err(e) => {
                    tracing::debug!("link: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(g) = guests.join_next() => {
                if let Ok(Some(found)) = g {
                    return Some(found);
                }
            }
        }
    }
}

async fn hello(s: TcpStream, key: &str) -> Option<(BufReader<TcpStream>, String)> {
    let _ = s.set_nodelay(true);
    let mut r = BufReader::new(s);
    let mut line = Vec::new();
    read_line(&mut r, MAX_LINE, &mut line).await.ok()??;
    let h: Hello = serde_json::from_slice(&line).ok()?;
    let right = h.t == "hello" && h.v >= VERSION && bool::from(h.key.as_bytes().ct_eq(key.as_bytes()));
    right.then(|| (r, h.build.chars().take(MAX_TEXT).collect()))
}

async fn talk(stream: BufReader<TcpStream>, welcome: ToGame, mut outgoing: mpsc::Receiver<ToGame>, own: mpsc::WeakSender<ToGame>, tell: mpsc::Sender<FromGame>) -> io::Result<()> {
    // Nothing was read past the hello that the reader does not still hold, so split below it.
    let (r, mut w) = tokio::io::split(stream);
    let mut r = BufReader::new(r);
    let write = async {
        write_line(&mut w, &welcome).await?;
        while let Some(m) = outgoing.recv().await {
            write_line(&mut w, &m).await?;
        }
        // Every sender is gone, but the game may still talk.
        std::future::pending::<io::Result<()>>().await
    };
    let read = async {
        let mut line = Vec::new();
        while read_line(&mut r, MAX_LINE, &mut line).await?.is_some() {
            let m = match serde_json::from_slice::<Line>(&line) {
                Ok(Line::Ready) => FromGame::Ready,
                Ok(Line::State { text, joinable }) => FromGame::State { text: label(&text), joinable },
                Ok(Line::Friends) => FromGame::Friends,
                Ok(Line::Invite { to, code }) if short_id(&to) && join_code(&code) => FromGame::Invite { to, code },
                Ok(Line::Invite { to, .. }) => {
                    if let Some(s) = own.upgrade() {
                        let _ = s.send(ToGame::Invited { to: to.chars().take(MAX_TEXT).collect(), ok: false, error: Some("invalid".into()) }).await;
                    }
                    continue;
                }
                Ok(Line::Pass { server }) if short_id(&server) => FromGame::Pass { server },
                Ok(Line::Pass { .. }) => {
                    if let Some(s) = own.upgrade() {
                        let _ = s.send(ToGame::Pass { id: None, secret: None, expires: None, error: Some("invalid".into()) }).await;
                    }
                    continue;
                }
                Ok(Line::Update) => FromGame::Update,
                Ok(Line::Answer { id, yes }) if short_id(&id) => FromGame::Answer { id, yes },
                Ok(Line::Answer { id, .. }) => {
                    if let Some(s) = own.upgrade() {
                        let _ = s.send(ToGame::Answered { id: label(&id), ok: false, error: Some("invalid".into()) }).await;
                    }
                    continue;
                }
                Ok(Line::Add { name }) => FromGame::Add { name: label(&name) },
                Ok(Line::Unknown) | Err(_) => continue,
            };
            if tell.send(m).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    tokio::select! {
        r = read => r,
        w = write => w,
        _ = tell.closed() => Ok(()),
    }
}

async fn write_line<W: AsyncWriteExt + Unpin>(w: &mut W, m: &ToGame) -> io::Result<()> {
    let mut line = serde_json::to_vec(m)?;
    if line.len() >= MAX_REPLY {
        tracing::warn!("link: a {m:?} message is too long and was not sent");
        return Ok(());
    }
    line.push(b'\n');
    w.write_all(&line).await?;
    w.flush().await
}
