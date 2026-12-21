//! One authorized Upstox V3 WebSocket.
use super::*;
use std::net::{TcpStream, ToSocketAddrs};
use tungstenite::{Message as WsMessage, WebSocket, stream::MaybeTlsStream};

pub(super) enum Poll {
    Data(Vec<u8>, i64),
    Heartbeat,
    Idle,
}

pub(super) trait Transport {
    fn revision(&self) -> std::result::Result<String, &'static str>;
    /// Open the socket and subscribe `keys` in `mode`, if any.
    fn connect(&mut self, mode: &str, keys: &[String]) -> std::result::Result<(), &'static str>;
    fn subscription(
        &mut self,
        method: &str,
        mode: &str,
        keys: &[String],
    ) -> std::result::Result<(), &'static str>;
    fn poll(&mut self) -> std::result::Result<Poll, &'static str>;
    fn close(&mut self);
}

pub(super) struct Network {
    pub settings: Settings,
    pub client: data::Client,
    pub config: Config,
    pub socket: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
}

impl Transport for Network {
    fn revision(&self) -> std::result::Result<String, &'static str> {
        data::application_token(&self.config)
            .map(|token| digest(token.as_bytes()))
            .map_err(|_| "feed_credential_unavailable")
    }
    fn connect(&mut self, mode: &str, keys: &[String]) -> std::result::Result<(), &'static str> {
        // A new single-use URL is authorized on every attempt. Never retain/log it.
        self.close();
        let token =
            data::application_token(&self.config).map_err(|_| "feed_credential_unavailable")?;
        data::reserve(&self.config, millis())
            .map_err(|_| "feed_authorization_quota_or_journal_blocked")?;
        let body = self
            .client
            .get(
                "https://api.upstox.com/v3/feed/market-data-feed/authorize",
                Some(&token),
                16384,
            )
            .map_err(|_| "feed_authorization_failed")?;
        let value: Value = serde_json::from_str(&body).map_err(|_| "feed_authorization_invalid")?;
        if value["status"] != "success" {
            return Err("feed_authorization_failed");
        }
        let url = value["data"]["authorized_redirect_uri"]
            .as_str()
            .ok_or("feed_authorization_invalid")?;
        let uri: ureq::http::Uri = url.parse().map_err(|_| "feed_authorization_invalid")?;
        let host = uri
            .host()
            .filter(|h| h.ends_with(".upstox.com"))
            .ok_or("feed_authorization_host_invalid")?;
        if uri.scheme_str() != Some("wss")
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || uri.port_u16().is_some_and(|p| p != 443)
        {
            return Err("feed_authorization_host_invalid");
        }
        let addresses = (host, 443)
            .to_socket_addrs()
            .map_err(|_| "feed_connect_failed")?;
        let mut stream = None;
        for address in addresses.take(self.settings.max_connect_addresses) {
            if let Ok(connection) = TcpStream::connect_timeout(
                &address,
                Duration::from_millis(self.settings.connect_timeout_ms),
            ) {
                stream = Some(connection);
                break;
            }
        }
        let stream = stream.ok_or("feed_connect_failed")?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_millis(
                self.settings.handshake_io_timeout_ms,
            )))
            .map_err(|_| "feed_socket_timeout_failed")?;
        stream
            .set_write_timeout(Some(Duration::from_millis(
                self.settings.handshake_io_timeout_ms,
            )))
            .map_err(|_| "feed_socket_timeout_failed")?;
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(1_000_000))
            .max_frame_size(Some(1_000_000));
        let (mut socket, _) = tungstenite::client_tls_with_config(url, stream, Some(config), None)
            .map_err(|_| "feed_handshake_failed")?;
        match socket.get_mut() {
            MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(Duration::from_millis(
                self.settings.read_poll_timeout_ms,
            ))),
            MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(Some(Duration::from_millis(
                self.settings.read_poll_timeout_ms,
            ))),
            _ => return Err("feed_tls_unsupported"),
        }
        .map_err(|_| "feed_socket_timeout_failed")?;
        self.socket = Some(socket);
        if !keys.is_empty() {
            self.subscription("sub", mode, keys)?;
        }
        Ok(())
    }
    fn subscription(
        &mut self,
        method: &str,
        mode: &str,
        keys: &[String],
    ) -> std::result::Result<(), &'static str> {
        static REQUEST_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let message = json!({
            "guid": format!("nivra-{}-{sequence}", millis()),
            "method": method,
            "data": {"mode": mode, "instrumentKeys": keys},
        });
        self.socket
            .as_mut()
            .ok_or("feed_disconnected")?
            .send(WsMessage::Binary(
                serde_json::to_vec(&message)
                    .map_err(|_| "feed_subscription_invalid")?
                    .into(),
            ))
            .map_err(|_| "feed_subscribe_failed")
    }
    fn poll(&mut self) -> std::result::Result<Poll, &'static str> {
        let socket = self.socket.as_mut().ok_or("feed_disconnected")?;
        match socket.read() {
            Ok(WsMessage::Binary(bytes)) => Ok(Poll::Data(bytes.to_vec(), millis())),
            Ok(WsMessage::Ping(_)) => {
                socket.flush().map_err(|_| "feed_heartbeat_failed")?;
                Ok(Poll::Heartbeat)
            }
            Ok(WsMessage::Pong(_)) => Ok(Poll::Heartbeat),
            Ok(WsMessage::Close(_)) => Err("feed_closed"),
            Ok(_) => Err("feed_message_not_binary"),
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(Poll::Idle)
            }
            Err(_) => Err("feed_read_failed"),
        }
    }
    fn close(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            let _ = socket.close(None);
        }
    }
}
