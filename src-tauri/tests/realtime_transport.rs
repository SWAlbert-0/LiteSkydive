// Compile the production connector without loading Tauri/Win32 GUI DLLs.
// Run with cargo test --offline --locked --test realtime_transport.
include!("../src/realtime_ws.rs");

mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};
    use tokio_tungstenite::{accept_async, tungstenite::client::IntoClientRequest};

    fn request() -> Request {
        "wss://voice.example.org:8443/api-ws/v1/realtime?model=test"
            .into_client_request()
            .unwrap()
    }
    fn select(vars: &[(&str, &str)]) -> Result<Option<Url>, ConnectError> {
        route(&request(), |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }
    fn proxy() -> Option<Url> {
        select(&[("HTTPS_PROXY", "http://proxy.test:3128")]).unwrap()
    }

    #[test]
    fn precedence_and_no_proxy() {
        assert!(select(&[]).unwrap().is_none());
        let vars = [
            ("WSS_PROXY", "first:1234"),
            ("https_proxy", "http://second"),
            ("HTTP_PROXY", "third:80"),
            ("ALL_PROXY", "fourth:80"),
        ];
        for (i, name) in ["first", "second", "third", "fourth"].iter().enumerate() {
            assert_eq!(select(&vars[i..]).unwrap().unwrap().host_str(), Some(*name));
        }
        for rule in [
            "*",
            "VOICE.example.org",
            "localhost, .example.org:8443",
            "*.example.org",
        ] {
            assert!(select(&[vars[0], ("no_proxy", rule)]).unwrap().is_none());
        }
        for rule in [
            "example.org:443",
            "ice.example.org",
            "badexample.org",
            "org.invalid",
        ] {
            assert!(select(&[vars[0], ("NO_PROXY", rule)]).unwrap().is_some());
        }
        assert!(bypass("[::1]", 443, "[::1]:443"));
        assert!(bypass("127.0.0.1", 80, "127.0.0.0/8"));
        assert!(bypass("[2001:db8::1]", 80, "2001:db8::/32"));
        assert!(!bypass("127.0.0.1", 80, "127.0.1.0/24"));
    }

    #[test]
    fn invalid_proxy_fails_closed_and_redacts() {
        for raw in [
            "socks5h://proxy:1080",
            "https://proxy",
            "bad port",
            "http://user:secret@proxy:80",
        ] {
            let err = select(&[("WSS_PROXY", raw), ("HTTPS_PROXY", "other:80")]).unwrap_err();
            assert!(matches!(err, ConnectError::Proxy(_)));
            assert!(!err.to_string().contains("secret"));
        }
    }

    async fn read_connect(s: &mut DuplexStream) {
        let expected =
            b"CONNECT voice.example.org:8443 HTTP/1.1\r\nHost: voice.example.org:8443\r\n\r\n";
        let mut bytes = vec![0; expected.len()];
        s.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, expected);
    }

    #[tokio::test]
    async fn direct_and_connect_upgrade() {
        for proxied in [false, true] {
            let (client, mut server) = duplex(4096);
            let req = "ws://voice.example.org:8443/path?model=test"
                .into_client_request()
                .unwrap();
            let connect = open(
                req,
                if proxied { proxy() } else { None },
                |addr| async move {
                    assert_eq!(
                        addr,
                        if proxied {
                            "proxy.test:3128"
                        } else {
                            "voice.example.org:8443"
                        }
                    );
                    Ok(client)
                },
            );
            let remote = async {
                if proxied {
                    read_connect(&mut server).await;
                    server
                        .write_all(b"HTTP/1.1 200 OK\r\nX-Test: yes\r\n")
                        .await
                        .unwrap();
                    tokio::task::yield_now().await;
                    server.write_all(b"\r\n").await.unwrap();
                }
                accept_async(server).await.unwrap()
            };
            let (ws, _) = tokio::join!(connect, remote);
            assert!(ws.is_ok(), "{:?}", ws.err());
        }
    }

    #[tokio::test]
    async fn refused_malformed_truncated_and_oversized() {
        for (reply, expected) in [
            ("HTTP/1.1 403 denied\r\n\r\n", "403"),
            ("HTTP/1.1 407 auth\r\n\r\n", "407"),
            ("bad 200 OK\r\n\r\n", "格式"),
            ("HTTP/1.1 200 OK\r\n", "读取"),
            (&"a".repeat(16384), "过大"),
        ] {
            let (client, mut server) = duplex(20000);
            let remote = async move {
                read_connect(&mut server).await;
                server.write_all(reply.as_bytes()).await.unwrap();
            };
            let (result, _) = tokio::join!(
                open(request(), proxy(), |addr| async move {
                    assert_eq!(addr, "proxy.test:3128");
                    Ok(client)
                }),
                remote
            );
            let e = result.unwrap_err();
            assert!(
                matches!(e, ConnectError::Proxy(_)) && e.to_string().contains(expected),
                "{e}"
            );
        }
    }

    #[tokio::test]
    async fn proxy_dial_failure_is_terminal() {
        let result = open::<DuplexStream, _>(request(), proxy(), |addr| async move {
            assert_eq!(addr, "proxy.test:3128");
            Err(std::io::ErrorKind::ConnectionRefused.into())
        })
        .await;
        assert!(matches!(result, Err(ConnectError::Proxy(_))));
    }

    #[tokio::test]
    async fn wss_uses_target_sni_and_rejects_plaintext() {
        let (client, mut server) = duplex(8192);
        let mut req = request();
        req.headers_mut()
            .insert("Authorization", "test-marker".parse().unwrap());
        let remote = async move {
            read_connect(&mut server).await;
            server.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), 22);
            let _version = server.read_u16().await.unwrap();
            let mut hello = vec![0; server.read_u16().await.unwrap() as usize];
            server.read_exact(&mut hello).await.unwrap();
            let contains = |s: &[u8]| hello.windows(s.len()).any(|w| w == s);
            assert!(contains(b"voice.example.org"));
            assert!(!contains(b"test-marker"));
            server
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .await
                .unwrap();
        };
        let (result, _) = tokio::join!(open(req, proxy(), |_| async move { Ok(client) }), remote);
        assert!(matches!(result,Err(ConnectError::Proxy(ref msg)) if msg.contains("TLS")));
    }

    #[tokio::test]
    #[ignore = "explicit, unauthenticated managed-proxy probe only"]
    async fn unauthenticated_realtime() {
        let host = std::env::var("LS_PROBE_HOST").unwrap();
        let model = std::env::var("LS_PROBE_MODEL").unwrap();
        for token in [&host, &model] {
            assert!(token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c)));
        }
        let req = format!("wss://{host}/api-ws/v1/realtime?model={model}")
            .into_client_request()
            .unwrap();
        assert!(!req.headers().contains_key("authorization"));
        let proxy = route(&req, |k| std::env::var(k).ok())
            .unwrap()
            .expect("proxy required");
        assert_eq!(proxy.host_str(), Some("127.0.0.1"));
        assert_eq!(proxy.port(), Some(3128));
        let err = connect(req, None).await.unwrap_err();
        println!("{host} via HTTP CONNECT: {err}");
        assert!(
            matches!(err,ConnectError::Proxy(ref msg) if msg.starts_with("WebSocket HTTP 401"))
        );
    }
}

#[path = "realtime_transport/session.rs"]
mod session;
