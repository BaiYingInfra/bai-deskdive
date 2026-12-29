//! One read-only IPC request on the capture worker. Window layout in a
//! scrolling workspace does not establish desktop bounds or pointer hits.
use super::WindowInfo;
use serde::Deserialize;
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const MAX_REPLY: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Deserialize)]
enum Response {
    FocusedWindow(Option<Window>),
}

#[derive(Deserialize)]
struct Window {
    id: u64,
    title: Option<String>,
    app_id: Option<String>,
    is_focused: Option<bool>,
}

fn parse(line: &[u8]) -> Option<WindowInfo> {
    if line.len() > MAX_REPLY || !line.ends_with(b"\n") {
        return None;
    }
    let Response::FocusedWindow(window) = serde_json::from_slice::<Result<Response, String>>(line)
        .ok()?
        .ok()?;
    let window = window.filter(|w| w.is_focused != Some(false))?;
    Some(WindowInfo {
        id: window.id.to_string(),
        title: window.title.unwrap_or_default(),
        app: window.app_id.filter(|s| !s.trim().is_empty()),
        bounds: None,
        editable: None,
    })
}

async fn focused_window(socket: &Path) -> Option<WindowInfo> {
    // A slow trickle must not restart the deadline after each byte.
    tokio::time::timeout(TIMEOUT, async {
        let mut stream = UnixStream::connect(socket).await.ok()?;
        stream.write_all(b"\"FocusedWindow\"\n").await.ok()?;
        let mut line = Vec::new();
        BufReader::new(stream.take(MAX_REPLY as u64 + 1))
            .read_until(b'\n', &mut line)
            .await
            .ok()?;
        parse(&line)
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn active_window() -> Option<WindowInfo> {
    let socket = std::env::var_os("NIRI_SOCKET")?;
    // Native capture already runs in spawn_blocking.
    tokio::runtime::Handle::try_current()
        .ok()?
        .block_on(focused_window(Path::new(&socket)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_unfocused_malformed_and_oversized_replies_have_no_identity() {
        for line in [
            r#"{"Ok":{"FocusedWindow":null}}"#,
            r#"{"Err":"unsupported"}"#,
            r#"{"Ok":{"Windows":[]}}"#,
            r#"{"Ok":{"FocusedWindow":{"id":1,"is_focused":false}}}"#,
            r#"{"Ok":{"FocusedWindow":{"id":"1"}}}"#,
            r#"{"Ok":{"FocusedWindow":{}}}"#,
            "{",
        ] {
            assert!(parse(format!("{line}\n").as_bytes()).is_none());
        }
        let valid = r#"{"Ok":{"FocusedWindow":{"id":17,"app_id":" "}}}"#;
        assert!(parse(valid.as_bytes()).is_none());
        let mut padded = format!("{valid:width$}\n", width = MAX_REPLY - 1);
        let window = parse(padded.as_bytes()).unwrap();
        assert_eq!(window.id, "17");
        assert_eq!(window.app, None);
        padded.insert(0, ' ');
        assert!(parse(padded.as_bytes()).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_socket_expires_without_a_second_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        assert!(focused_window(&path).await.is_none());
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let mut query = std::pin::pin!(focused_window(&path));
        let (mut stream, _) = tokio::select! {
            _ = &mut query => panic!("request ended before connection"),
            pair = listener.accept() => pair.unwrap(),
        };
        stream.write_all(b"{").await.unwrap();
        tokio::time::advance(TIMEOUT).await;
        assert!(query.await.is_none());
    }
}
