//! A fake Chrome DevTools endpoint on 127.0.0.1, answering like Steam's.

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

#[derive(Clone)]
pub struct Fake {
    pub title: String,
    pub page_url: String,
    pub ws_host: Option<String>,
    pub browser: String,
    pub downloads: Vec<&'static str>,
    /// Which call makes a download show up: "continue" or "wizard".
    pub starts_on: &'static str,
    pub seen: Seen,
}

impl Default for Fake {
    fn default() -> Self {
        Fake {
            title: "SharedJSContext".into(),
            page_url: "https://steamloopback.host/routes/".into(),
            ws_host: None,
            browser: "Chrome/126.0.6478.183".into(),
            downloads: vec![
                "EnableAllDownloads", "PauseAppUpdate", "ResumeAppUpdate", "QueueAppUpdate", "SetQueueIndex", "MoveAppUpdateUp", "MoveAppUpdateDown",
                "RemoveFromDownloadList", "RegisterForDownloadItems", "RegisterForDownloadOverview",
            ],
            starts_on: "continue",
            seen: Arc::default(),
        }
    }
}

pub async fn start(f: Fake) -> (u16, Fake) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let st = f.clone();
    let app = Router::new()
        .route("/json/version", get(|State(f): State<Fake>| async move { axum::Json(json!({"Browser": f.browser, "Protocol-Version": "1.3"})) }))
        .route(
            "/json",
            get(move |State(f): State<Fake>| async move {
                let host = f.ws_host.clone().unwrap_or_else(|| format!("127.0.0.1:{port}"));
                axum::Json(json!([
                    {"title": "Steam", "type": "page", "url": "https://steamloopback.host/index.html", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/OTHER")},
                    {"title": f.title, "type": "page", "url": f.page_url, "webSocketDebuggerUrl": format!("ws://{host}/devtools/page/SJC")}
                ]))
            }),
        )
        .route("/devtools/page/SJC", get(|ws: WebSocketUpgrade, State(f): State<Fake>| async move { ws.on_upgrade(move |s| cdp(s, f)) }))
        .with_state(st);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, f)
}

fn binding(payload: Value) -> String {
    json!({"method": "Runtime.bindingCalled", "params": {"name": "grappleDownloads", "payload": payload.to_string(), "executionContextId": 1}}).to_string()
}

fn items(appid: u32) -> Value {
    json!({"kind": "items", "d": true, "items": [{"appid": appid, "active": true, "paused": false, "completed": false, "queue_index": 0,
        "downloaded_bytes": 1000, "total_bytes": 4000, "buildid": 0, "target_buildid": 9, "update_error": ""}]})
}

async fn cdp(mut s: WebSocket, f: Fake) {
    while let Some(Ok(Message::Text(t))) = s.recv().await {
        let v: Value = serde_json::from_str(&t).unwrap();
        let id = v["id"].clone();
        let method = v["method"].as_str().unwrap_or("").to_string();
        let expr = v.pointer("/params/expression").and_then(Value::as_str).map(str::to_string);
        f.seen.lock().unwrap().push((method.clone(), expr.clone()));
        let e = expr.unwrap_or_default();
        let mut after: Vec<String> = Vec::new();
        let value = if e.contains("Object.keys(SteamClient.Downloads)") {
            json!(f.downloads)
        } else if e.contains("Object.keys(SteamClient.Installs)") {
            json!(["SetAppList", "SetInstallFolder", "ContinueInstall", "CancelInstall", "GetInstallManagerInfo", "OpenInstallWizard", "RegisterForShowInstallWizard", "OpenUninstallWizard"])
        } else if e.contains("Object.keys(SteamClient.InstallFolder)") {
            json!(["GetInstallFolders"])
        } else if e.contains("GetInstallFolders()") {
            json!([{"nFolderIndex": 0, "strFolderPath": "/home/j/.local/share/Steam", "bIsDefaultFolder": true}, {"nFolderIndex": 1, "strFolderPath": "/data/SteamLibrary", "bIsDefaultFolder": false}])
        } else if e.contains("GetInstallManagerInfo()") {
            json!({"rgAppIDs": [{"nAppID": 252490, "lDiskSpaceRequiredBytes": 40_000_000_000u64}], "nDiskSpaceRequired": 40_000_000_000u64})
        } else if e.contains("RegisterForDownloadItems") {
            after.push(binding(json!({"kind": "items", "d": false, "items": []})));
            json!(true)
        } else if e.contains("RegisterForDownloadOverview") {
            after.push(binding(json!({"kind": "overview", "o": {"update_appid": 252490, "update_state": "Updating", "paused": false, "update_bytes_downloaded": 1000,
                "update_bytes_to_download": 4000, "update_network_bytes_per_second": 42800000, "update_seconds_remaining": 540, "update_is_install": true}})));
            json!(true)
        } else if (e.contains("ContinueInstall()") && !e.contains("RegisterForShowInstallWizard") && f.starts_on == "continue")
            || (e.contains("OpenInstallWizard") && f.starts_on == "wizard")
        {
            after.push(binding(items(252490)));
            Value::Null
        } else if e.contains("PauseAppUpdate(13)") {
            json!({"error": "TypeError: x"})
        } else {
            Value::Null
        };
        let resp = if method == "Runtime.evaluate" { json!({"id": id, "result": {"result": {"type": "object", "value": value}}}) } else { json!({"id": id, "result": {}}) };
        if s.send(Message::Text(resp.to_string().into())).await.is_err() {
            break;
        }
        for a in after {
            let _ = s.send(Message::Text(a.into())).await;
        }
    }
}

impl Fake {
    /// The calls that switch Steam's downloads, in order: `true` is on.
    pub fn switched(&self) -> Vec<bool> {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter_map(|(_, e)| e.as_deref()?.split_once("EnableAllDownloads(")).map(|(_, rest)| rest.starts_with("true")).collect()
    }
}
