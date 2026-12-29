//! The Steam bridge against a fake Chrome DevTools endpoint on 127.0.0.1 (axum + WebSocket). No Steam.

mod common;

use common::steam::{Fake, start};
use grapple_download::steam_bridge::{self, BridgeEvent, Call, Ns, SteamBridge, Status, discover, is_template};
use std::time::Duration;
use tokio::sync::mpsc;

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn only_the_steam_page_on_loopback_is_accepted() {
    let (port, _) = start(Fake::default()).await;
    let ws = discover(&http(), port).await.unwrap();
    assert!(ws.starts_with(&format!("ws://127.0.0.1:{port}/")) && ws.ends_with("/SJC"));

    let (port, _) = start(Fake { title: "Steam Big Picture".into(), ..Fake::default() }).await;
    assert!(discover(&http(), port).await.is_err(), "wrong title");
    let (port, _) = start(Fake { page_url: "https://evil.example/routes/".into(), ..Fake::default() }).await;
    assert!(discover(&http(), port).await.is_err(), "wrong page host");
    let (port, _) = start(Fake { ws_host: Some("192.168.1.20:8080".into()), ..Fake::default() }).await;
    assert!(discover(&http(), port).await.is_err(), "non-loopback websocket");
    let (port, _) = start(Fake { browser: "SomethingElse/1.0".into(), ..Fake::default() }).await;
    assert!(discover(&http(), port).await.is_err(), "not Chrome");
    // Nothing listening.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert!(discover(&http(), free).await.is_err());
}

async fn connected(port: u16) -> (SteamBridge, mpsc::UnboundedReceiver<BridgeEvent>, Vec<BridgeEvent>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let b = SteamBridge::spawn(port, tx);
    let mut events = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("bridge connects").unwrap();
        let done = ev == BridgeEvent::Connected;
        events.push(ev);
        if done {
            break;
        }
    }
    assert_eq!(b.status(), Status::Connected);
    (b, rx, events)
}

#[tokio::test]
async fn calls_events_and_install() {
    let (port, f) = start(Fake::default()).await;
    let (b, mut rx, early) = connected(port).await;
    // Registration events arrive: the (empty) list and the overview.
    let mut got_overview = early.into_iter().find_map(|e| if let BridgeEvent::Overview(o) = e { Some(o) } else { None });
    for _ in 0..4 {
        if got_overview.is_some() {
            break;
        }
        if let Ok(Some(BridgeEvent::Overview(o))) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            got_overview = Some(o);
        }
    }
    let o = got_overview.expect("overview event");
    assert_eq!((o.appid, o.bytes_per_sec, o.seconds_left, o.to_download), (252490, 42_800_000, 540, 4000));

    b.call(Call::EnableAllDownloads(false)).await.unwrap();
    b.call(Call::SetQueueIndex(892970, 0)).await.unwrap();
    assert!(matches!(b.call(Call::PauseAppUpdate(13)).await, Err(grapple_download::Error::Steam(_))), "Steam's own error comes back");
    assert_eq!(b.install_size(252490).await.unwrap(), Some(40_000_000_000));
    let keys = vec![(0, "/home/j/.local/share/Steam".into()), (1, "/data/SteamLibrary".into())];
    assert_eq!(b.folder_index(std::path::Path::new("/data/SteamLibrary"), &keys).await, Some(1));
    assert_eq!(b.folder_index(std::path::Path::new("/elsewhere"), &keys).await, Some(0), "unsure: Steam's default");
    b.install(252490, 1, Duration::from_secs(2)).await.unwrap();
    assert!(b.items().iter().any(|i| i.appid == 252490 && i.active && i.total == 4000));

    let seen = f.seen.lock().unwrap().clone();
    assert!(seen.iter().any(|(m, _)| m == "Runtime.addBinding"));
    let exprs: Vec<&String> = seen.iter().filter_map(|(_, e)| e.as_ref()).collect();
    assert!(exprs.len() >= 10);
    for e in &exprs {
        assert!(is_template(e), "not a template: {e}");
    }
    // The no-window install sequence, in order.
    let i = exprs.iter().position(|e| e.contains("SetInstallFolder(1)")).unwrap();
    assert!(exprs[i - 1].contains("SetAppList([252490])") && exprs[i + 1].contains("ContinueInstall()"));
    b.stop();
}

#[tokio::test]
async fn missing_functions_are_never_called_and_the_wizard_is_the_fallback() {
    let mut f = Fake { starts_on: "wizard", ..Fake::default() };
    f.downloads.retain(|d| *d != "PauseAppUpdate");
    let (port, f) = start(f).await;
    let (b, _rx, _) = connected(port).await;
    assert!(!b.has(Call::PauseAppUpdate(1)));
    assert!(b.call(Call::PauseAppUpdate(1)).await.is_err());
    assert!(!f.seen.lock().unwrap().iter().any(|(_, e)| e.as_deref().is_some_and(|e| e.contains("PauseAppUpdate"))));
    b.install(252490, 0, Duration::from_millis(400)).await.unwrap();
    let seen = f.seen.lock().unwrap().clone();
    let exprs: Vec<&String> = seen.iter().filter_map(|(_, e)| e.as_ref()).collect();
    let w = exprs.iter().position(|e| e.contains("RegisterForShowInstallWizard")).expect("wizard callback registered");
    assert!(exprs[w + 1].contains("OpenInstallWizard([252490])"));
    assert!(exprs.iter().all(|e| is_template(e)));
}

#[test]
fn template_list_covers_every_call() {
    let t = steam_bridge::templates();
    assert_eq!(t.len(), 22);
    assert!(is_template(&Call::Keys(Ns::Installs).expression()));
    assert!(is_template(&Call::ContinueWizardOnce(3).expression()));
}
