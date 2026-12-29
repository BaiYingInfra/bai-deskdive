use std::{path::Path, time::Duration};

use super::{
    Transport,
    test_support::{check_child, isolated_test, request_head},
};
use tokio::{
    io::{AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const CA: &[u8] = include_bytes!("../../../../tests/fixtures/tls/ca.pem.fixture");
const TEST_HOST: &str = "localhost";
const CHILD: &str = "DESKDIVE_CA_TRUST_CHILD";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trust {
    Trusted,
    WrongHost,
    UnknownIssuer,
    InvalidBundle,
}

#[tokio::test]
async fn ssl_cert_file() {
    let case = std::env::var_os(CHILD);
    if case.as_deref().is_some_and(|case| case == "trusted") {
        check_both(TEST_HOST, Trust::Trusted).await;
        check_both("127.0.0.1", Trust::WrongHost).await;
    } else if let Some(case) = case {
        let expected = if case == "unusable" {
            Trust::InvalidBundle
        } else {
            Trust::UnknownIssuer
        };
        check_both(TEST_HOST, expected).await;
    } else {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.pem");
        let malformed = dir.path().join("malformed.pem");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(
            &malformed,
            b"-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        for path in [dir.path().join("missing.pem"), empty, malformed] {
            run_child("ssl_cert_file", "unusable", Some(&path)).await;
        }

        run_child("ssl_cert_file", "untrusted", None).await;
        let bundle = dir.path().join("trusted.pem");
        std::fs::write(&bundle, CA).unwrap();
        run_child("ssl_cert_file", "trusted", Some(&bundle)).await;
    }
}

#[tokio::test]
#[ignore = "install tests/fixtures/tls/ca.pem.fixture as a system root in a disposable environment"]
async fn system_ca_store() {
    if std::env::var_os(CHILD).is_some() {
        assert!(std::env::var_os("SSL_CERT_FILE").is_none());
        assert!(std::env::var_os("SSL_CERT_DIR").is_none());
        check_both(TEST_HOST, Trust::Trusted).await;
    } else {
        run_child("system_ca_store", "native", None).await;
    }
}

async fn run_child(test: &str, case: &str, ca_file: Option<&Path>) {
    // One HTTPS and one WSS exchange per certificate check, including
    // a hostname mismatch when the certificate itself is trusted.
    let tunnels = match case {
        "trusted" => 4,
        // A bad explicit Schannel bundle is rejected before opening a socket.
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        "unusable" => 0,
        _ => 2,
    };
    let key = if case == "trusted" {
        "HTTPS_PROXY"
    } else {
        "https_proxy"
    };
    for (exclude, count) in [("localhost,127.0.0.1", 0), ("other.invalid", tunnels)] {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut command = isolated_test(module_path!(), test);
        command
            .env(CHILD, case)
            .env(key, format!("http://{}", proxy.local_addr().unwrap()))
            .env("NO_PROXY", exclude)
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
        if let Some(path) = ca_file {
            command.env("SSL_CERT_FILE", path);
        }
        let server = async {
            for _ in 0..count {
                relay_connect(&proxy).await;
            }
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(check_child(&mut command), server)
        })
        .await
        .unwrap();
    }
}

async fn relay_connect(proxy: &TcpListener) {
    let (mut socket, _) = proxy.accept().await.unwrap();
    let head = request_head(&mut socket).await;
    let target = head
        .strip_prefix("CONNECT ")
        .unwrap()
        .split_once(" HTTP/1.1\r\n")
        .unwrap()
        .0;
    let (host, port) = target.rsplit_once(':').unwrap();
    assert!(matches!(host, "localhost" | "127.0.0.1"));
    assert!(!head.to_ascii_lowercase().contains("x-project"));
    let mut origin = TcpStream::connect(("127.0.0.1", port.parse().unwrap()))
        .await
        .unwrap();
    socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    let _ = copy_bidirectional(&mut socket, &mut origin).await;
}

async fn exchange(url: &str) -> bool {
    let mut transport = Transport::new(url, None, "authorization").unwrap();
    transport.public_http_headers = toml::from_str("x-project = 'http-only'").unwrap();
    let result = if transport.websocket() {
        transport.connect("").await.map(|_| true)
    } else {
        transport
            .post("")
            .send()
            .await
            .map(|response| response.status() == 204)
            .map_err(|error| super::transport_error("HTTP request failed", &error))
    };
    result.unwrap_or_else(|error| {
        assert!(error.to_string().contains("TLS"), "{error}");
        false
    })
}

#[cfg(not(all(target_os = "windows", target_arch = "aarch64")))]
async fn check_both(host: &str, expected: Trust) {
    use std::sync::Arc;
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{AlertDescription, Error, ServerConfig, pki_types::PrivatePkcs8KeyDer},
    };
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let expected_alert = match expected {
        Trust::Trusted => None,
        Trust::WrongHost => Some(AlertDescription::BadCertificate),
        Trust::UnknownIssuer | Trust::InvalidBundle => Some(AlertDescription::UnknownCA),
    };
    let cert = include_bytes!("../../../../tests/fixtures/tls/localhost.der").as_slice();
    let key = PrivatePkcs8KeyDer::from(
        include_bytes!("../../../../tests/fixtures/tls/localhost-test-key.der").as_slice(),
    );
    #[allow(deprecated, reason = "The v0.4.0 transport uses ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], key.into())
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    for scheme in ["https", "wss"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "{scheme}://{host}:{}",
            listener.local_addr().unwrap().port()
        );
        let client = exchange(&url);
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let result = acceptor.accept(socket).await;
            if let Some(expected) = expected_alert {
                let Err(error) = result else {
                    panic!("{url}: TLS accepted a certificate that should be rejected");
                };
                assert!(
                    matches!(
                        error.get_ref().and_then(|error| error.downcast_ref::<Error>()),
                        Some(Error::AlertReceived(alert)) if *alert == expected
                    ),
                    "{url}: expected {expected:?}, got {error}",
                );
                return;
            }
            let mut socket = result.unwrap_or_else(|error| panic!("{url}: {error}"));
            assert_eq!(socket.get_ref().1.server_name(), Some(TEST_HOST));
            if scheme == "wss" {
                tokio_tungstenite::accept_hdr_async(socket, |req: &Request, res: Response| {
                    assert!(!req.headers().contains_key("x-project"));
                    Ok(res)
                })
                .await
                .unwrap();
            } else {
                let head = request_head(&mut socket).await.to_ascii_lowercase();
                assert!(head.starts_with("post "));
                assert!(head.contains("\r\nx-project: http-only\r\n"));
                socket
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
            }
        };
        let (success, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap_or_else(|_| panic!("{url}: loopback exchange timed out"));
        assert_eq!(success, expected_alert.is_none(), "{url}");
    }
}

// Use the same DER fixtures without pulling a rustls provider into ARM64 tests.
#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
async fn check_both(host: &str, expected: Trust) {
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command,
    };
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    const SERVER: &str = r#"
import base64, hashlib, socket, ssl, sys, tempfile
from pathlib import Path

scheme, trusted = sys.argv[1:]
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
with tempfile.TemporaryDirectory() as directory:
    chain = Path(directory) / "server.pem"
    key = base64.encodebytes(Path("localhost-test-key.der").read_bytes()).decode("ascii")
    cert = ssl.DER_cert_to_PEM_cert(Path("localhost.der").read_bytes())
    chain.write_text(cert + "-----BEGIN PRIVATE KEY-----\n" + key + "-----END PRIVATE KEY-----\n", encoding="ascii")
    context.load_cert_chain(chain)
names = []
context.set_servername_callback(lambda sock, name, ctx: names.append(name))
with socket.socket() as listener:
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    print(listener.getsockname()[1], flush=True)
    peer, _ = listener.accept()
peer.settimeout(4)
head = b""
try:
    with context.wrap_socket(peer, server_side=True) as tls:
        while b"\r\n\r\n" not in head:
            block = tls.recv(4096)
            if not block:
                break
            head += block
        if trusted == "yes":
            assert names == ["localhost"], names
            lines = head.decode("ascii").split("\r\n")
            headers = {k.lower(): v.strip() for k, v in (line.split(":", 1) for line in lines[1:] if line)}
            if scheme == "https":
                assert lines[0].startswith("POST ") and headers["x-project"] == "http-only"
                tls.sendall(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            else:
                assert lines[0].startswith("GET ") and "x-project" not in headers
                key = headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
                accept = base64.b64encode(hashlib.sha1(key.encode("ascii")).digest())
                tls.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
except (ssl.SSLError, ConnectionError):
    if trusted == "yes":
        raise
if trusted == "no":
    assert not head, "client sent data before verifying the certificate"
"#;
    for scheme in ["https", "wss"] {
        if expected == Trust::InvalidBundle {
            let url = format!("{scheme}://{host}");
            assert!(matches!(
                Transport::new(&url, None, "authorization"),
                Err(super::ModelError::Config(_))
            ));
            if scheme == "wss" {
                let request = url.into_client_request().unwrap();
                assert!(matches!(
                    super::dial_ws(request).await,
                    Err(super::ModelError::Config(_))
                ));
            }
            continue;
        }
        let trusted = expected == Trust::Trusted;
        timeout(Duration::from_secs(5), async {
            let mut child = Command::new("python")
                .args([
                    "-I",
                    "-c",
                    SERVER,
                    scheme,
                    if trusted { "yes" } else { "no" },
                ])
                .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls"))
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("Python 3 is required for the Windows ARM64 TLS fixture");
            let mut port = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut port)
                .await
                .unwrap();
            let port: u16 = port.trim().parse().expect("TLS fixture did not start");
            let url = format!("{scheme}://{host}:{port}");
            assert_eq!(exchange(&url).await, trusted, "{url}");
            assert!(child.wait().await.unwrap().success(), "{url}");
        })
        .await
        .expect("TLS loopback exchange timed out");
    }
}
