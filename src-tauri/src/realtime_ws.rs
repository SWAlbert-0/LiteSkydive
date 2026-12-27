// Shared Realtime transport. Select the route once, before any target DNS lookup.
use reqwest::Url;
use std::{fmt, net::IpAddr, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    client_async_tls,
    tungstenite::{handshake::client::Request, Error},
    MaybeTlsStream, WebSocketStream,
};

pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
pub(crate) enum ConnectError {
    Direct(String),
    Proxy(String),
}
impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct(s) => f.write_str(s),
            Self::Proxy(s) => write!(f, "HTTP proxy: {s}"),
        }
    }
}

fn unbracket(s: &str) -> &str {
    s.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(s)
}

fn in_network(host: &str, network: &str, bits: &str) -> bool {
    let Ok(n) = bits.parse::<u32>() else {
        return false;
    };
    match (host.parse::<IpAddr>(), network.parse::<IpAddr>()) {
        (Ok(IpAddr::V4(a)), Ok(IpAddr::V4(b))) => {
            (u32::from(a) ^ u32::from(b)).leading_zeros() >= n
        }
        (Ok(IpAddr::V6(a)), Ok(IpAddr::V6(b))) => {
            (u128::from(a) ^ u128::from(b)).leading_zeros() >= n
        }
        _ => false,
    }
}

fn bypass(host: &str, port: u16, list: &str) -> bool {
    let host = unbracket(host).trim_end_matches('.').to_ascii_lowercase();
    list.split(',').map(str::trim).any(|rule| {
        if rule == "*" {
            return true;
        }
        if let Some((network, bits)) = rule.split_once('/') {
            return in_network(&host, network, bits);
        }
        let rule = match rule.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') || h.ends_with(']') => {
                if p.parse::<u16>() != Ok(port) {
                    return false;
                }
                h
            }
            _ => rule,
        };
        let rule = unbracket(rule).trim_end_matches('.').to_ascii_lowercase();
        if let Ok(ip) = host.parse::<IpAddr>() {
            return rule.parse::<IpAddr>() == Ok(ip);
        }
        let suffix = rule
            .strip_prefix("*.")
            .unwrap_or(&rule)
            .trim_start_matches('.');
        !suffix.is_empty()
            && (host == suffix || host.strip_suffix(suffix).is_some_and(|p| p.ends_with('.')))
    })
}

fn route(req: &Request, get: impl Fn(&str) -> Option<String>) -> Result<Option<Url>, ConnectError> {
    let value = |key: &str| {
        [key.to_owned(), key.to_ascii_lowercase()]
            .into_iter()
            .filter_map(|k| get(&k))
            .find(|v| !v.trim().is_empty())
    };
    let uri = req.uri();
    let secure = uri.scheme_str() == Some("wss");
    let host = uri
        .host()
        .ok_or_else(|| ConnectError::Proxy("目标缺少主机名".into()))?;
    let port = target_port(req);
    if value("NO_PROXY").is_some_and(|list| bypass(host, port, &list)) {
        return Ok(None);
    }
    let keys: &[&str] = if secure {
        &["WSS_PROXY", "HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
    } else {
        &["WS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
    };
    let Some(raw) = keys.iter().find_map(|k| value(k)) else {
        return Ok(None);
    };
    let raw = raw.trim();
    let address = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("http://{raw}")
    };
    let invalid =
        || ConnectError::Proxy("需要有效的 HTTP CONNECT 代理地址（不支持内嵌凭据）".into());
    let url = Url::parse(&address).map_err(|_| invalid())?;
    if url.scheme() != "http"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(invalid());
    }
    Ok(Some(url))
}

async fn tunnel(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    target: &str,
) -> Result<(), String> {
    // Never forward origin headers, query strings or credentials to the proxy.
    socket
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await
        .map_err(|e| format!("发送 CONNECT 失败: {e}"))?;
    let mut header = Vec::new();
    // Stop exactly at the header boundary, leaving the stream intact for TLS.
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() >= 16384 {
            return Err("CONNECT 响应头过大".into());
        }
        header.push(
            socket
                .read_u8()
                .await
                .map_err(|e| format!("读取 CONNECT 响应失败: {e}"))?,
        );
    }
    let line = header.split(|b| *b == b'\r').next().unwrap_or_default();
    let mut fields = line.split(|b| *b == b' ');
    let invalid = || "CONNECT 响应格式错误".to_string();
    if !matches!(fields.next(), Some(b"HTTP/1.1" | b"HTTP/1.0")) {
        return Err(invalid());
    }
    let code = fields
        .next()
        .filter(|c| c.len() == 3 && c.iter().all(u8::is_ascii_digit))
        .ok_or_else(invalid)?;
    if code[0] != b'2' {
        return Err(format!("HTTP CONNECT {}", String::from_utf8_lossy(code)));
    }
    Ok(())
}

fn handshake_error(e: Error) -> String {
    match e {
        Error::Http(r) => format!("WebSocket HTTP {}", r.status()),
        Error::Io(e) => format!("TLS/IO: {e}"),
        Error::Tls(e) => format!("TLS: {e}"),
        _ => "WebSocket 握手失败".into(),
    }
}

// A successful WebSocket upgrade alone does not mean the server accepted the session.
async fn start_session<S>(
    ws: &mut WebSocketStream<S>,
    update: &serde_json::Value,
    budget: Duration,
) -> Result<(), &'static str>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    timeout(budget, async {
        ws.send(Message::Text(update.to_string().into()))
            .await
            .map_err(|_| "发送 session.update 失败")?;
        while let Some(frame) = ws.next().await {
            match frame.map_err(|_| "等待 session.updated 时连接异常")? {
                Message::Text(text) => {
                    let event: serde_json::Value =
                        serde_json::from_str(&text).map_err(|_| "会话初始化响应不是有效 JSON")?;
                    match event.get("type").and_then(|v| v.as_str()) {
                        Some("session.updated") => return Ok(()),
                        // The server may echo instructions or credentials in an error body.
                        Some("error") => return Err("服务端拒绝 session.update"),
                        Some(_) => continue,
                        None => return Err("会话初始化响应缺少事件类型"),
                    }
                }
                Message::Ping(_) => {
                    // Tungstenite queues the Pong when reading the Ping.
                    ws.flush().await.map_err(|_| "会话初始化期间心跳响应失败")?;
                }
                Message::Close(_) => break,
                _ => continue,
            }
        }
        Err("收到 session.updated 前连接已关闭")
    })
    .await
    .map_err(|_| "等待 session.updated 超时")?
}

pub(crate) async fn connect(
    req: Request,
    update: Option<&serde_json::Value>,
) -> Result<WsStream, ConnectError> {
    let proxy = route(&req, |key| {
        std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
    })?;
    let proxied = proxy.is_some();
    let mut ws = open(req, proxy, TcpStream::connect).await?;
    if let Some(update) = update {
        start_session(&mut ws, update, Duration::from_secs(5))
            .await
            .map_err(|message| {
                if proxied {
                    ConnectError::Proxy(message.into())
                } else {
                    ConnectError::Direct(message.into())
                }
            })?;
    }
    Ok(ws)
}

fn target_port(req: &Request) -> u16 {
    req.uri()
        .port_u16()
        .unwrap_or(if req.uri().scheme_str() == Some("wss") {
            443
        } else {
            80
        })
}

// A single dial for either route. No direct retry after a proxy failure.
async fn open<S, F>(
    req: Request,
    proxy: Option<Url>,
    dial: impl FnOnce(String) -> F,
) -> Result<WebSocketStream<MaybeTlsStream<S>>, ConnectError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: std::future::Future<Output = std::io::Result<S>>,
{
    let error = if proxy.is_some() {
        ConnectError::Proxy
    } else {
        ConnectError::Direct
    };
    timeout(Duration::from_secs(10), async {
        let host = req.uri().host().ok_or("目标缺少主机名")?;
        let target = format!("{}:{}", host, target_port(&req));
        let address = match &proxy {
            Some(p) => format!(
                "{}:{}",
                p.host_str().ok_or("代理缺少主机名")?,
                p.port().unwrap_or(80)
            ),
            None => target.clone(),
        };
        let mut socket = dial(address)
            .await
            .map_err(|e| format!("TCP 连接失败: {e}"))?;
        if proxy.is_some() {
            tunnel(&mut socket, &target).await?;
        }
        // Original URI drives SNI, certificate validation and the Upgrade request.
        client_async_tls(req, socket)
            .await
            .map(|(ws, _)| ws)
            .map_err(handshake_error)
    })
    .await
    .map_err(|_| error("连接超时".into()))?
    .map_err(error)
}
