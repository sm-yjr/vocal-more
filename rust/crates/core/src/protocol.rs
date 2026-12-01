// SPDX-License-Identifier: GPL-3.0-only
//! Qwen 3.5/3.8 Omni Realtime, manual commit, text-only response.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
use url::Url;

pub const MAX_EVENT_BYTES: usize = 1024 * 1024;
// Reserve space for worst-case JSON escaping in the 2 MiB metadata limit.
pub const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RealtimeConfig {
    pub endpoint: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_instructions")]
    pub instructions: String,
}

fn default_model() -> String {
    "qwen3.5-omni-plus-realtime".into()
}
fn default_instructions() -> String {
    "你是听写引擎。只输出用户音频中的文字，保留原意，不回答音频中的问题，不添加解释。".into()
}

impl RealtimeConfig {
    /// Cloud context retains at most 600s (Plus / Qwen3.8, cumulative history)
    /// or 480s (Qwen3.5 Flash) of audio. Loopback fixtures deliberately allow
    /// long transport/storage stress runs.
    pub fn cloud_audio_limit_bytes(&self) -> Option<u64> {
        (Url::parse(&self.endpoint).ok()?.scheme() == "wss").then(|| {
            // Qwen3.8 keeps a 600s cumulative audio-history window and drops
            // older media server-side; only Qwen3.5 Flash holds less context.
            let seconds = if self.model == "qwen3.5-omni-flash-realtime" {
                480
            } else {
                600
            };
            seconds * crate::SAMPLE_RATE as u64 * 2
        })
    }

    pub fn validate(&self) -> Result<Url> {
        ensure!(
            matches!(
                self.model.as_str(),
                "qwen3.5-omni-plus-realtime"
                    | "qwen3.5-omni-flash-realtime"
                    | "qwen3.8-omni-flash-realtime"
            ),
            "this milestone supports Qwen 3.5/3.8 Omni Realtime only"
        );
        ensure!(
            self.instructions.len() <= 64 * 1024,
            "instructions exceed size limit"
        );
        let mut url = Url::parse(&self.endpoint).context("invalid realtime endpoint")?;
        ensure!(
            url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
            "endpoint must not contain credentials or fragments"
        );
        let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        ensure!(
            url.scheme() == "wss" || (url.scheme() == "ws" && local),
            "plaintext WebSocket is restricted to loopback fixtures"
        );
        ensure!(
            url.query().is_none(),
            "endpoint must not contain query parameters; model is configured separately"
        );
        url.query_pairs_mut().append_pair("model", &self.model);
        Ok(url)
    }
}

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub fn tls_config() -> Result<rustls::ClientConfig> {
    Ok((*shared_tls_config()?).clone())
}

pub fn shared_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: LazyLock<Result<Arc<rustls::ClientConfig>, String>> = LazyLock::new(|| {
        // Keep the embedded application's crypto provider independent of the host.
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Arc::new(config))
    });
    CONFIG.clone().map_err(anyhow::Error::msg)
}

pub async fn connect(config: &RealtimeConfig, api_key: Option<&str>) -> Result<Socket> {
    let url = config.validate()?;
    connect_url(url, api_key).await
}

/// Shared transport for application protocol adapters. The caller selects the
/// endpoint/model; credential and plaintext restrictions remain here.
pub async fn connect_url(url: Url, api_key: Option<&str>) -> Result<Socket> {
    connect_url_with_proxy(url, api_key, None).await
}

/// Connect through an explicit application proxy. Loopback fixtures always
/// remain direct so local test servers never leak through a configured proxy.
#[derive(Debug)]
pub struct ConnectFailure {
    message: &'static str,
    transient: bool,
}

impl ConnectFailure {
    pub fn is_transient(&self) -> bool {
        self.transient
    }
}

impl std::fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}
impl std::error::Error for ConnectFailure {}

#[derive(Debug)]
pub struct ProxyConnectStatus(pub u16);

impl std::fmt::Display for ProxyConnectStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP proxy rejected the tunnel (HTTP {})", self.0)
    }
}
impl std::error::Error for ProxyConnectStatus {}

pub const fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

pub async fn connect_url_with_proxy(
    url: Url,
    api_key: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<Socket> {
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "invalid WebSocket endpoint"
    );
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    ensure!(
        url.scheme() == "wss" || (url.scheme() == "ws" && local),
        "plaintext WebSocket is restricted to loopback fixtures"
    );
    let mut request = url.as_str().into_client_request()?;
    let mut connector = None;
    if url.scheme() == "wss" {
        connector = Some(Connector::Rustls(shared_tls_config()?));
        let key = api_key
            .filter(|s| !s.is_empty())
            .context("DASHSCOPE_API_KEY is required for cloud endpoints")?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {key}")
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid API key header"))?,
        );
    }
    // Loopback fixtures never receive the user's API key.
    let wire_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_EVENT_BYTES))
        .max_frame_size(Some(MAX_EVENT_BYTES))
        .write_buffer_size(8 * 1024)
        .max_write_buffer_size(512 * 1024);
    let host = url
        .host_str()
        .context("WebSocket endpoint has no host")?
        .trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .context("WebSocket endpoint has no port")?;
    let stream_result: Result<TcpStream> = if local {
        TcpStream::connect((host, port)).await.map_err(Into::into)
    } else if let Some(proxy_url) = proxy_url.filter(|value| !value.is_empty()) {
        connect_proxy(proxy_url, host, port).await
    } else {
        TcpStream::connect((host, port)).await.map_err(Into::into)
    };
    let stream = stream_result.map_err(|error| {
        if error.is::<ProxyConnectStatus>() {
            error
        } else {
            ConnectFailure {
                message: "WebSocket connection failed",
                transient: error.is::<std::io::Error>(),
            }
            .into()
        }
    })?;
    stream
        .set_nodelay(true)
        .map_err(|_| anyhow::anyhow!("WebSocket connection failed"))?;
    // Do not include the request or authorization header in error strings.
    let (socket, _) = client_async_tls_with_config(request, stream, Some(wire_config), connector)
        .await
        .map_err(|error| {
            use tokio_tungstenite::tungstenite::Error;
            let transient = match error {
                Error::Http(response) => is_transient_http_status(response.status().as_u16()),
                Error::Io(_) | Error::ConnectionClosed |
                    Error::Protocol(tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake) => true,
                _ => false,
            };
            ConnectFailure { message: "WebSocket connection or TLS handshake failed", transient }
        })?;
    Ok(socket)
}

async fn connect_proxy(proxy_url: &str, host: &str, port: u16) -> Result<TcpStream> {
    let proxy = Url::parse(proxy_url).context("invalid proxy URL")?;
    ensure!(
        proxy.username().is_empty() && proxy.password().is_none(),
        "proxy credentials are not supported"
    );
    // URL syntax brackets IPv6 literals; socket address tuples require the
    // unbracketed address. Explicit HTTP :80 is normalized away by url::Url.
    let proxy_host = proxy
        .host_str()
        .context("proxy URL has no host")?
        .trim_matches(['[', ']']);
    let proxy_port = proxy
        .port_or_known_default()
        .context("proxy URL has no port")?;
    match proxy.scheme() {
        "socks5" => Ok(tokio_socks::tcp::Socks5Stream::connect(
            (proxy_host, proxy_port),
            (host, port),
        )
        .await
        .context("SOCKS5 proxy connection failed")?
        .into_inner()),
        "http" => connect_http_tunnel(proxy_host, proxy_port, host, port).await,
        _ => bail!("unsupported proxy scheme"),
    }
}

async fn connect_http_tunnel(
    proxy_host: &str,
    proxy_port: u16,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .context("HTTP proxy connection failed")?;
    let target = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    stream
        .write_all(
            format!(
                "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .context("HTTP proxy request failed")?;

    let mut response = Vec::with_capacity(512);
    let mut chunk = [0_u8; 1024];
    while response.len() < 16 * 1024 {
        let capacity = chunk.len().min(16 * 1024 - response.len());
        // Peek before consuming so the TLS stream starts exactly after the header.
        let size = stream.peek(&mut chunk[..capacity]).await?;
        ensure!(size > 0, "HTTP proxy closed the tunnel response");
        let previous = response.len();
        response.extend_from_slice(&chunk[..size]);
        let search_start = previous.saturating_sub(3);
        let end = response[search_start..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|offset| search_start + offset + 4);
        let consume = end.map_or(size, |end| end - previous);
        stream.read_exact(&mut chunk[..consume]).await?;
        if let Some(end) = end {
            response.truncate(end);
            break;
        }
    }
    ensure!(
        response.ends_with(b"\r\n\r\n"),
        "HTTP proxy response is too large"
    );
    let status = response
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let status: u16 = std::str::from_utf8(status)
        .ok()
        .and_then(|line| line.split_whitespace().nth(1))
        .filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|code| code.parse().ok())
        .context("invalid HTTP proxy response status")?;
    if status != 200 {
        return Err(ProxyConnectStatus(status).into());
    }
    Ok(stream)
}

pub fn session_update(config: &RealtimeConfig) -> Value {
    json!({"event_id": event_id(), "type": "session.update", "session": {
        "modalities": ["text"], "turn_detection": null,
        "audio": {"input": {"format": {"type": "pcm", "sample_rate": crate::SAMPLE_RATE}}},
        "instructions": config.instructions,
    }})
}

fn event_id() -> String {
    format!("event_{}", uuid::Uuid::new_v4().simple())
}

pub fn command(kind: &str) -> Value {
    json!({"event_id": event_id(), "type": kind})
}

pub fn append_event(pcm: &[u8]) -> Value {
    json!({"event_id": event_id(), "type": "input_audio_buffer.append", "audio": STANDARD.encode(pcm)})
}

pub fn append_event_text(pcm: &[u8]) -> String {
    use std::fmt::Write;
    const PREFIX: &str = r#"{"event_id":"event_"#;
    const AUDIO: &str = r#"","type":"input_audio_buffer.append","audio":""#;
    const END: &str = r#""}"#;
    let encoded_len = base64::encoded_len(pcm.len(), true).unwrap();
    let mut frame =
        String::with_capacity(PREFIX.len() + 32 + AUDIO.len() + encoded_len + END.len());
    frame.push_str(PREFIX);
    write!(frame, "{}", uuid::Uuid::new_v4().simple()).unwrap();
    frame.push_str(AUDIO);
    STANDARD.encode_string(pcm, &mut frame);
    frame.push_str(END);
    frame
}

pub async fn send(socket: &mut Socket, value: Value) -> Result<()> {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .context("send realtime event")
}

pub async fn receive(socket: &mut Socket) -> Result<Value> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).context("invalid realtime JSON event");
            }
            Some(Ok(Message::Ping(_))) => socket.flush().await?,
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) | None => {
                bail!("realtime connection closed before completion")
            }
            Some(Ok(_)) => bail!("unexpected binary realtime response"),
            Some(Err(_)) => bail!("realtime connection failed"),
        }
    }
}

/// Each future owns one half of the WebSocket. A terminal read can return
/// even while the writer is waiting for the peer to drain its receive buffer.
pub async fn complete_duplex<T>(
    reader: impl Future<Output = Result<T>>,
    writer: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        result = reader => result,
        result = writer => result,
    }
}

/// Read liveness is independent of write progress. Tungstenite automatically
/// queues a Pong when reading a Ping; the writer also flushes on heartbeats.
pub async fn receive_live<S>(stream: &mut S) -> Result<Value>
where
    S: futures_util::Stream<
            Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(45), stream.next())
            .await
            .context("realtime peer stopped sending frames")?;
        match message {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).context("invalid realtime JSON event");
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) | None => {
                return Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed)
                    .context("realtime connection closed before completion");
            }
            Some(Ok(_)) => bail!("unexpected binary realtime response"),
            Some(Err(error)) => return Err(error).context("realtime connection failed"),
        }
    }
}

pub fn image_message(base64: &str) -> Result<Message> {
    #[derive(Serialize)]
    struct ImageEvent<'a> {
        event_id: String,
        #[serde(rename = "type")]
        kind: &'static str,
        image: &'a str,
    }
    Ok(Message::Text(
        serde_json::to_string(&ImageEvent {
            event_id: event_id(),
            kind: "input_image_buffer.append",
            image: base64,
        })?
        .into(),
    ))
}

const MAX_RESPONSE_PARTS: usize = 1024;

#[derive(Default)]
struct TextPart {
    text: String,
    final_text: bool,
    audio_transcript: bool,
}

/// Assemble response text by output item and content part. Final snapshots
/// replace the matching part and never append a duplicate of its deltas.
#[derive(Default)]
pub struct ResponseText {
    parts: BTreeMap<(u64, u64), TextPart>,
    items: HashMap<String, u64>,
    bytes: usize,
    next_index: u64,
    joined: String,
}

impl ResponseText {
    pub fn text(&self) -> &str {
        if self.parts.len() == 1 {
            &self.parts.first_key_value().unwrap().1.text
        } else {
            &self.joined
        }
    }

    fn item_index(&mut self, id: Option<&str>, position: Option<u64>) -> Result<u64> {
        let position = if let Some(id) = id {
            if let Some(&index) = self.items.get(id) {
                return Ok(index);
            }
            ensure!(
                id.len() <= 256 && self.items.len() < MAX_RESPONSE_PARTS,
                "too many realtime output items"
            );
            let index = position.unwrap_or(self.next_index);
            self.items.insert(id.into(), index);
            index
        } else {
            position.unwrap_or(0)
        };
        self.next_index = self.next_index.max(position.saturating_add(1));
        Ok(position)
    }

    fn set_part(
        &mut self,
        key: (u64, u64),
        text: &str,
        final_text: bool,
        audio: bool,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        ensure!(
            self.parts.len() < MAX_RESPONSE_PARTS || self.parts.contains_key(&key),
            "too many realtime text parts"
        );
        let part = self.parts.entry(key).or_default();
        if (!part.audio_transcript && !part.text.is_empty() && audio)
            || (part.final_text && !final_text && part.audio_transcript == audio)
        {
            return Ok(());
        }
        let replace = final_text || part.audio_transcript != audio;
        let bytes = self.bytes - if replace { part.text.len() } else { 0 } + text.len();
        ensure!(
            bytes <= MAX_TRANSCRIPT_BYTES,
            "transcript exceeds size limit"
        );
        if replace {
            part.text.clear();
        }
        part.text.push_str(text);
        part.final_text = final_text;
        part.audio_transcript = audio;
        self.bytes = bytes;
        Ok(())
    }

    fn read_part(&mut self, item: u64, index: u64, part: &Value) -> Result<()> {
        if let Some(text) = part["text"].as_str().or_else(|| part.as_str()) {
            self.set_part((item, index), text, true, false)?;
        } else if let Some(text) = part["transcript"].as_str() {
            self.set_part((item, index), text, true, true)?;
        }
        Ok(())
    }

    fn read_item(&mut self, index: u64, item: &Value) -> Result<()> {
        if let Some(parts) = item["content"].as_array() {
            for (part_index, part) in parts.iter().enumerate() {
                self.read_part(index, part_index as u64, part)?;
            }
        } else {
            self.read_part(index, 0, item)?;
        }
        Ok(())
    }

    pub fn consume(&mut self, event: &Value) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or("");
        let position = event["output_index"].as_u64();
        let id = event["item_id"]
            .as_str()
            .or_else(|| event["item"]["id"].as_str());
        match kind {
            "response.text.delta"
            | "response.output_text.delta"
            | "response.audio_transcript.delta"
            | "response.text.done"
            | "response.output_text.done"
            | "response.audio_transcript.done" => {
                let item = self.item_index(id, position)?;
                let part = event["content_index"].as_u64().unwrap_or(0);
                let done = kind.ends_with(".done");
                let text = if done {
                    event["text"]
                        .as_str()
                        .or_else(|| event["transcript"].as_str())
                } else {
                    event["delta"].as_str()
                }
                .unwrap_or("");
                self.set_part((item, part), text, done, kind.contains("audio_transcript"))?;
            }
            "response.content_part.done" => {
                let item = self.item_index(id, position)?;
                self.read_part(
                    item,
                    event["content_index"].as_u64().unwrap_or(0),
                    &event["part"],
                )?;
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = self.item_index(id, position)?;
                if kind.ends_with(".done") {
                    self.read_item(item, &event["item"])?;
                }
            }
            "response.done" => {
                let response = &event["response"];
                if let Some(output) = response["output"].as_array() {
                    for (index, item) in output.iter().enumerate() {
                        let index = self.item_index(item["id"].as_str(), Some(index as u64))?;
                        self.read_item(index, item)?;
                    }
                } else if let Some(text) = response["text"].as_str() {
                    self.set_part((0, 0), text, true, false)?;
                }
            }
            _ => return Ok(()),
        }
        if self.parts.len() > 1 {
            self.joined.clear();
            self.joined.reserve(self.bytes);
            for part in self.parts.values() {
                self.joined.push_str(&part.text);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Transcript {
    response: ResponseText,
}

impl Transcript {
    pub fn text(&self) -> &str {
        self.response.text()
    }

    /// Returns completion only on a successful response.done, never a partial.
    pub fn consume(&mut self, value: &Value, committed: bool) -> Result<bool> {
        let kind = value["type"]
            .as_str()
            .context("realtime event has no type")?;
        if kind == "error" {
            // Provider messages can echo instructions or headers. Keep a bounded code only.
            let code = value["error"]["code"].as_str().unwrap_or("unknown");
            let code: String = code
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(80)
                .collect();
            bail!("provider error: {code}");
        }
        if !committed {
            return Ok(false);
        }
        self.response.consume(value)?;
        if kind == "response.done" {
            ensure!(
                value["response"]["status"] == "completed",
                "provider response did not complete successfully"
            );
            ensure!(
                !self.text().is_empty() && self.response.parts.values().any(|part| part.final_text),
                "response.done has no final text"
            );
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_proxy_connect_preserves_transient_and_permanent_statuses() -> Result<()> {
        for (code, transient) in [(503, true), (407, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let proxy = format!("http://{}", listener.local_addr()?);
            let peer = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await?);
                }
                assert!(request.starts_with(b"CONNECT provider.test:443 "));
                stream
                    .write_all(format!("HTTP/1.1 {code} Test\r\n\r\n").as_bytes())
                    .await?;
                Ok::<_, anyhow::Error>(())
            });
            let error = connect_url_with_proxy(
                Url::parse("wss://provider.test")?,
                Some("fixture"),
                Some(&proxy),
            )
            .await
            .unwrap_err();
            let status = error.downcast_ref::<ProxyConnectStatus>().unwrap();
            assert_eq!(status.0, code);
            assert_eq!(is_transient_http_status(status.0), transient);
            peer.await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn terminal_event_is_read_while_websocket_write_is_backpressured() -> Result<()> {
        use std::task::Poll;
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (client, server) = tokio::io::duplex(256);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let (mut sink, mut stream) = client.split();
        let (blocked, blocked_rx) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            blocked_rx.await?;
            // Send completion without ever draining the client's write.
            server
                .send(Message::Text(
                    json!({
                        "type":"response.done",
                        "response":{"status":"completed","text":"completed while blocked"}
                    })
                    .to_string()
                    .into(),
                ))
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let writer = async {
            let write = sink.send(Message::Binary(bytes::Bytes::from(vec![1; 64 * 1024])));
            let mut write = std::pin::pin!(write);
            let mut blocked = Some(blocked);
            std::future::poll_fn(|cx| match write.as_mut().poll(cx) {
                Poll::Pending => {
                    if let Some(blocked) = blocked.take() {
                        let _ = blocked.send(());
                    }
                    Poll::Pending
                }
                Poll::Ready(_) => Poll::Ready(Err(anyhow::anyhow!("writer unexpectedly finished"))),
            })
            .await
        };
        let reader = async {
            let event = receive_live(&mut stream).await?;
            let mut transcript = Transcript::default();
            ensure!(transcript.consume(&event, true)?);
            Ok(transcript.text().to_owned())
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            complete_duplex(reader, writer),
        )
        .await??;
        assert_eq!(result, "completed while blocked");
        peer.await??;
        Ok(())
    }

    #[test]
    fn response_text_orders_items_and_parts_and_reconciles_final_snapshots() -> Result<()> {
        let mut parts = ResponseText::default();
        for event in [
            json!({"type":"response.text.delta","item_id":"second","output_index":1,"content_index":0,"delta":"no no"}),
            json!({"type":"response.text.delta","item_id":"first","output_index":0,"content_index":1,"delta":"好的"}),
            json!({"type":"response.text.delta","item_id":"first","content_index":0,"delta":"哈"}),
            json!({"type":"response.text.done","item_id":"first","content_index":0,"text":"哈哈"}),
            json!({"type":"response.content_part.done","item_id":"first","content_index":1,"part":{"text":"好的好的"}}),
            json!({"type":"response.done","response":{"output":[{"id":"first","content":[{"text":"哈哈"},{"text":"好的好的"}]}]}}),
        ] {
            parts.consume(&event)?;
        }
        assert_eq!(parts.text(), "哈哈好的好的no no");
        Ok(())
    }

    #[tokio::test]
    async fn http_proxy_opens_a_connect_tunnel() -> Result<()> {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let listener = tokio::net::TcpListener::bind(bind).await?;
            let address = listener.local_addr()?;
            let proxy = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut byte = [0_u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).await.unwrap();
                    request.push(byte[0]);
                }
                assert!(request.starts_with(b"CONNECT example.com:443 HTTP/1.1\r\n"));
                stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\nX-Proxy: fixture\r\n\r")
                    .await
                    .unwrap();
                stream.write_all(b"\nproxied").await.unwrap();
                let mut marker = [0_u8; 4];
                stream.read_exact(&mut marker).await.unwrap();
                marker
            });

            let mut stream =
                connect_proxy(&format!("http://{address}"), "example.com", 443).await?;
            let mut payload = [0; 7];
            stream.read_exact(&mut payload).await?;
            assert_eq!(&payload, b"proxied");
            stream.write_all(b"ping").await?;
            assert_eq!(proxy.await?, *b"ping");
        }
        Ok(())
    }

    #[tokio::test]
    async fn ipv6_socks_proxy_performs_handshake_and_carries_payload() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await?;
        let address = listener.local_addr()?;
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut greeting = [0_u8; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).await.unwrap();
            let mut request = [0_u8; 5];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..4], &[5, 1, 0, 3]);
            let mut target = vec![0_u8; request[4] as usize + 2];
            stream.read_exact(&mut target).await.unwrap();
            assert_eq!(&target[..target.len() - 2], b"example.com");
            assert_eq!(&target[target.len() - 2..], &443_u16.to_be_bytes());
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let mut marker = [0_u8; 4];
            stream.read_exact(&mut marker).await.unwrap();
            marker
        });
        let mut stream = connect_proxy(&format!("socks5://{address}"), "example.com", 443).await?;
        stream.write_all(b"ping").await?;
        assert_eq!(proxy.await?, *b"ping");
        Ok(())
    }

    #[test]
    fn explicit_tls_provider_constructs_a_verified_client_without_global_state() -> Result<()> {
        let server = rustls::pki_types::ServerName::try_from("localhost")?;
        let client = rustls::ClientConnection::new(shared_tls_config()?, server)?;
        assert!(client.is_handshaking());
        Ok(())
    }

    #[test]
    fn only_complete_response_publishes_text() -> Result<()> {
        let mut state = Transcript::default();
        assert!(!state.consume(&json!({"type":"response.text.delta","delta":"迟到"}), false)?);
        assert!(state.text().is_empty());
        assert!(!state.consume(&json!({"type":"response.text.delta","delta":"中文"}), true)?);
        assert!(!state.consume(
            &json!({"type":"response.text.done","text":"中文完成"}),
            true
        )?);
        assert!(state.consume(
            &json!({"type":"response.done","response":{"status":"completed"}}),
            true
        )?);
        assert_eq!(state.text(), "中文完成");
        assert!(
            state
                .consume(
                    &json!({"type":"response.done","response":{"status":"failed"}}),
                    true
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn forbids_plaintext_cloud_and_credentials_in_urls() {
        let mut config = RealtimeConfig {
            endpoint: "ws://example.org".into(),
            model: default_model(),
            instructions: default_instructions(),
        };
        assert!(config.validate().is_err());
        config.endpoint = "ws://127.0.0.1:1234/realtime".into();
        assert!(config.validate().is_ok());
        config.endpoint = "wss://key:secret@example.org".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn cloud_audio_is_bounded_by_model_context_and_fixtures_are_separate() {
        let mut config = RealtimeConfig {
            endpoint: "wss://example.org/realtime".into(),
            model: default_model(),
            instructions: default_instructions(),
        };
        assert_eq!(config.cloud_audio_limit_bytes(), Some(19_200_000));
        config.model = "qwen3.5-omni-flash-realtime".into();
        assert_eq!(config.cloud_audio_limit_bytes(), Some(15_360_000));
        config.model = "qwen3.8-omni-flash-realtime".into();
        assert_eq!(config.cloud_audio_limit_bytes(), Some(19_200_000));
        config.endpoint = "ws://127.0.0.1/realtime".into();
        assert_eq!(config.cloud_audio_limit_bytes(), None);
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn serialized_append_frame_round_trips_and_tls_config_is_shared() -> Result<()> {
        for pcm in [&[][..], &[0, 1], &[0, 1, 254], &[0, 1, 254, 255]] {
            let frame: Value = serde_json::from_str(&append_event_text(pcm))?;
            assert_eq!(frame["type"], "input_audio_buffer.append");
            assert_eq!(frame["audio"], append_event(pcm)["audio"]);
            assert_eq!(frame["event_id"].as_str().unwrap().len(), 38);
        }
        assert!(Arc::ptr_eq(&shared_tls_config()?, &shared_tls_config()?));
        Ok(())
    }
}
