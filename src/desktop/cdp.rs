//! Loopback-only, 10 ms text-first Chrome DevTools Protocol (CDP) DOM fast lane.
//! Strictly skips password/OTP/card inputs and fails closed within a tight budget.
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const MAX_DIGEST_BYTES: usize = 1200;

const OBSERVE_JS: &str = r#"(() => {
  const skip = (el) => {
    if (!el) return true;
    const tag = (el.tagName || '').toLowerCase();
    const type = (el.getAttribute && (el.getAttribute('type') || '')).toLowerCase();
    const ac = (el.getAttribute && (el.getAttribute('autocomplete') || '')).toLowerCase();
    if (tag === 'input' && type === 'password') return true;
    if (ac.includes('cc-') || ac.includes('one-time-code') || ac.includes('current-password') || ac.includes('new-password')) return true;
    return false;
  };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    if (!r || r.width < 4 || r.height < 4) return false;
    const s = getComputedStyle(el);
    return s.display !== 'none' && s.visibility !== 'hidden' && parseFloat(s.opacity || '1') > 0;
  };
  const vw = Math.max(window.innerWidth || 1, 1);
  const vh = Math.max(window.innerHeight || 1, 1);
  const nodes = [];
  const els = document.querySelectorAll('a,button,input,textarea,select,[role="button"],[role="link"],[role="tab"],[role="menuitem"]');
  for (const el of els) {
    if (nodes.length >= 28) break;
    if (skip(el) || !visible(el)) continue;
    const r = el.getBoundingClientRect();
    const tag = (el.getAttribute('role') || el.tagName || '').toLowerCase();
    const label = (el.getAttribute('aria-label') || el.innerText || el.getAttribute('placeholder') || el.value || '').replace(/\s+/g, ' ').trim().slice(0, 32);
    if (!label) continue;
    nodes.push({
      i: nodes.length + 1,
      tag,
      label,
      x: Math.max(0, Math.min(1, (r.left + r.width / 2) / vw)),
      y: Math.max(0, Math.min(1, (r.top + r.height / 2) / vh))
    });
  }
  const text = (document.body ? document.body.innerText : '').replace(/\s+/g, ' ').trim().slice(0, 400);
  const u = new URL(location.href);
  return { title: (document.title || '').slice(0, 64), url: u.origin + u.pathname, text, nodes };
})()"#;

pub(crate) fn configured_port() -> Option<u16> {
    if std::env::var("DESKDIVE_DISABLE_CDP").as_deref() == Ok("1") {
        return None;
    }
    match std::env::var("DESKDIVE_CDP_PORT") {
        Ok(raw) => raw.trim().parse::<u16>().ok().filter(|&p| p > 0),
        Err(_) => Some(9222),
    }
}

fn is_loopback_ws(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "ws")
        && matches!(
            url.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
        )
}

fn format_digest(val: &Value) -> Option<String> {
    let title = val.get("title").and_then(Value::as_str).unwrap_or("");
    let url = val.get("url").and_then(Value::as_str).unwrap_or("");
    let text = val.get("text").and_then(Value::as_str).unwrap_or("");
    let mut out = format!("CDP page \"{title}\" ({url})");
    if let Some(nodes) = val.get("nodes").and_then(Value::as_array) {
        let mut items = Vec::new();
        for node in nodes {
            let idx = node.get("i").and_then(Value::as_u64).unwrap_or(0);
            let tag = node.get("tag").and_then(Value::as_str).unwrap_or("el");
            let label = node
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .replace('"', "'");
            let x = node.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = node.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            let entry = format!("[{idx}] {tag}:\"{label}\"@({x:.3},{y:.3})");
            items.push(entry);
        }
        if !items.is_empty() {
            out.push_str("\nControls: ");
            for (i, item) in items.iter().enumerate() {
                let sep = if i == 0 { "" } else { "; " };
                if out.len() + sep.len() + item.len() > MAX_DIGEST_BYTES {
                    break;
                }
                out.push_str(sep);
                out.push_str(item);
            }
        }
    }
    if !text.is_empty() && out.len() + 20 < MAX_DIGEST_BYTES {
        let remain = MAX_DIGEST_BYTES - out.len() - 8;
        let snippet: String = text.chars().take(remain.min(280)).collect();
        out.push_str("\nText: ");
        out.push_str(&snippet);
    }
    Some(out)
}

pub(crate) async fn observe_active_tab(
    port: u16,
    active_title: Option<&str>,
    budget: Duration,
) -> Option<String> {
    tokio::time::timeout(budget, async move {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(budget)
            .build()
            .ok()?;
        let list_url = format!("http://127.0.0.1:{port}/json/list");
        let tabs: Vec<Value> = client.get(&list_url).send().await.ok()?.json().await.ok()?;
        let page_tabs: Vec<&Value> = tabs
            .iter()
            .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
            .collect();
        if page_tabs.is_empty() {
            return None;
        }
        let chosen = active_title
            .and_then(|at| {
                let at_l = at.to_ascii_lowercase();
                page_tabs.iter().copied().find(|t| {
                    t.get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|tt| !tt.is_empty() && at_l.contains(&tt.to_ascii_lowercase()))
                })
            })
            .unwrap_or(page_tabs[0]);
        let ws_url = chosen.get("webSocketDebuggerUrl").and_then(Value::as_str)?;
        if !is_loopback_ws(ws_url) {
            return None;
        }
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.ok()?;
        let req = json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {
                "expression": OBSERVE_JS,
                "returnByValue": true
            }
        });
        ws.send(Message::Text(req.to_string().into())).await.ok()?;
        while let Some(msg) = ws.next().await {
            let Ok(Message::Text(txt)) = msg else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<Value>(&txt) else {
                continue;
            };
            if parsed.get("id").and_then(Value::as_u64) == Some(1) {
                let val = parsed.pointer("/result/result/value")?;
                return format_digest(val);
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn cdp_observe_extracts_controls_and_redacts_passwords_over_loopback_ws() {
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();

        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(req["method"], "Runtime.evaluate");
            assert!(req["params"]["expression"].as_str().unwrap().contains("password"));
            let reply = json!({
                "id": req["id"],
                "result": {
                    "result": {
                        "value": {
                            "title": "Test Page",
                            "url": "http://127.0.0.1/search",
                            "text": "Hello BaiStudio",
                            "nodes": [
                                {"i": 1, "tag": "button", "label": "搜索", "x": 0.5, "y": 0.25}
                            ]
                        }
                    }
                }
            });
            ws.send(Message::Text(reply.to_string().into())).await.unwrap();
        });

        let http_task = tokio::spawn(async move {
            let (mut sock, _) = http_listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = json!([{
                "type": "page",
                "title": "Test Page",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/page/1")
            }])
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let digest = observe_active_tab(http_port, Some("Test Page - Google Chrome"), Duration::from_secs(2))
            .await
            .expect("expected CDP digest");
        assert!(digest.contains("CDP page \"Test Page\""));
        assert!(digest.contains("[1] button:\"搜索\"@(0.500,0.250)"));
        assert!(digest.contains("Hello BaiStudio"));
        assert!(!is_loopback_ws("ws://evil.example.com:9222/devtools/page/1"));
        assert!(!is_loopback_ws("wss://127.0.0.1:9222/devtools/page/1"));
        ws_task.await.unwrap();
        http_task.await.unwrap();
    }
}
