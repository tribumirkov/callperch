use super::{MAX_EVENT_BYTES, Phase, RATE, Realtime, WireError, WireMessage};
use crate::transcription::{TurnId, TurnResult};
use capture_core::audio::SampleInterval;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderValue, StatusCode, header::AUTHORIZATION};
use std::time::Duration;
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Error, Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Copy)]
struct Deadlines {
    setup: Duration,
    send: Duration,
    read: Duration,
    close: Duration,
}

const DEADLINES: Deadlines = Deadlines {
    setup: Duration::from_secs(10),
    send: Duration::from_secs(5),
    read: Duration::from_secs(30),
    close: Duration::from_secs(3),
};

/// A negotiated transcription connection. The caller serializes audio and reads
/// through this connection. Cancelling an in-flight public operation closes the socket.
pub struct RealtimeSocket {
    adapter: Realtime,
    socket: Option<Socket>,
    deadlines: Deadlines,
}

impl RealtimeSocket {
    #[cfg(all(test, unix))]
    pub(crate) async fn connect_fixture(endpoint: &str) -> Result<Self, WireError> {
        Self::connect_to(endpoint, "synthetic-credential", DEADLINES).await
    }

    /// Connect and confirm the transcription configuration under one deadline.
    pub async fn connect(credential: &str) -> Result<Self, WireError> {
        Self::connect_to(Realtime::ENDPOINT, credential, DEADLINES).await
    }

    pub fn valid_credential(credential: &str) -> bool {
        !credential.is_empty()
            && credential.len() <= 4096
            && credential.bytes().all(|byte| byte.is_ascii_graphic())
    }

    async fn connect_to(
        endpoint: &str,
        credential: &str,
        deadlines: Deadlines,
    ) -> Result<Self, WireError> {
        if !Self::valid_credential(credential) {
            return Err(WireError::Unauthorized);
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {credential}"))
            .map_err(|_| WireError::Unauthorized)?;
        auth.set_sensitive(true);
        let mut request = endpoint.into_client_request().map_err(socket_error)?;
        request.headers_mut().insert(AUTHORIZATION, auth);
        let config = WebSocketConfig::default()
            .read_buffer_size(8 * 1024)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_EVENT_BYTES)
            .max_frame_size(Some(MAX_EVENT_BYTES))
            .max_message_size(Some(MAX_EVENT_BYTES));

        timeout(deadlines.setup, async {
            let (mut socket, _) = connect_async_with_config(request, Some(config), true)
                .await
                .map_err(socket_error)?;
            let mut adapter = Realtime::default();
            let update = adapter.session_update()?;
            timeout(deadlines.send, send(&mut socket, update))
                .await
                .map_err(|_| WireError::Timeout)??;
            while !matches!(adapter.phase, Phase::Ready) {
                read_event(&mut socket, &mut adapter).await?;
            }
            Ok(Self {
                adapter,
                socket: Some(socket),
                deadlines,
            })
        })
        .await
        .map_err(|_| WireError::Timeout)?
    }

    /// Send contiguous 24 kHz mono samples for the next turn.
    pub async fn append(&mut self, pcm: &[i16]) -> Result<(), WireError> {
        self.check_open()?;
        let message = self.adapter.append(pcm)?;
        self.send(message).await
    }

    /// Commit the appended audio and return its session-local turn ID.
    pub async fn commit(&mut self, interval: SampleInterval) -> Result<TurnId, WireError> {
        self.check_open()?;
        let (id, message) = self.adapter.commit(interval)?;
        let samples = interval.samples();
        // Realtime requires at least 100 ms on the wire, even at a source
        // gap or the trailing edge. The turn keeps its captured sample range.
        const MIN_COMMIT_SAMPLES: usize = RATE / 10;
        let padding = MIN_COMMIT_SAMPLES.saturating_sub((samples.end - samples.start) as usize);
        if padding != 0 {
            self.send(Realtime::append_message(
                &[0; MIN_COMMIT_SAMPLES][..padding],
            ))
            .await?;
        }
        self.send(message).await?;
        Ok(id)
    }

    /// Poll one incoming frame without taking ownership of the stream. This
    /// read may be selected against browser I/O. The next poll drives queued
    /// WebSocket control replies.
    pub(crate) async fn receive(&mut self) -> Result<Option<TurnResult>, WireError> {
        let socket = self.socket.as_mut().ok_or(WireError::Closed)?;
        match socket
            .next()
            .await
            .ok_or(WireError::Closed)?
            .map_err(socket_error)?
        {
            Message::Text(text) => self.adapter.receive(text.as_bytes()),
            Message::Ping(_) | Message::Pong(_) => Ok(None),
            Message::Close(_) => Err(WireError::Closed),
            _ => Err(WireError::Protocol),
        }
    }

    /// Read one final result, or return immediately if no commits are pending.
    pub async fn next_result(&mut self) -> Result<Option<TurnResult>, WireError> {
        self.check_open()?;
        if self.adapter.pending == 0 {
            return Ok(None);
        }
        let mut socket = self.socket.take().ok_or(WireError::Closed)?;
        let result = timeout(
            self.deadlines.read,
            read_result(&mut socket, &mut self.adapter),
        )
        .await
        .map_err(|_| WireError::Timeout)??;
        self.socket = Some(socket);
        Ok(Some(result))
    }

    /// The bridge can interrupt this wait at the capture cutoff and use the
    /// same connection to drain turns that were already committed.
    pub(crate) async fn next_result_selectable(&mut self) -> Result<TurnResult, WireError> {
        let result = timeout(self.deadlines.read, async {
            loop {
                if let Some(result) = self.receive().await? {
                    return Ok(result);
                }
            }
        })
        .await
        .unwrap_or(Err(WireError::Timeout));
        if result.is_err() {
            self.socket = None;
        }
        result
    }

    /// Drain committed turns under one deadline. Results delivered before an
    /// error remain valid. Commit any trailing audio before calling this method.
    pub async fn flush(&mut self, mut result: impl FnMut(TurnResult)) -> Result<(), WireError> {
        self.check_open()?;
        if self.adapter.buffered_samples != 0 {
            return Err(WireError::InvalidAudio);
        }
        let mut socket = self.socket.take().ok_or(WireError::Closed)?;
        timeout(self.deadlines.read, async {
            while self.adapter.pending != 0 {
                result(read_result(&mut socket, &mut self.adapter).await?);
            }
            Ok(())
        })
        .await
        .map_err(|_| WireError::Timeout)??;
        self.socket = Some(socket);
        Ok(())
    }

    /// Close the connection and wait for the peer's close frame.
    pub async fn close(mut self) -> Result<(), WireError> {
        let Some(mut socket) = self.socket.take() else {
            return Ok(());
        };
        timeout(self.deadlines.close, async {
            socket
                .send(Message::Close(None))
                .await
                .map_err(socket_error)?;
            while let Some(message) = socket.next().await {
                if matches!(message.map_err(socket_error)?, Message::Close(_)) {
                    return Ok(());
                }
            }
            Err(WireError::Closed)
        })
        .await
        .map_err(|_| WireError::Timeout)?
    }

    fn check_open(&self) -> Result<(), WireError> {
        self.socket.as_ref().map(|_| ()).ok_or(WireError::Closed)
    }

    async fn send(&mut self, message: WireMessage) -> Result<(), WireError> {
        // Keep ownership across the await so dropping the future also drops
        // a socket whose delivery state is uncertain.
        let mut socket = self.socket.take().ok_or(WireError::Closed)?;
        timeout(self.deadlines.send, send(&mut socket, message))
            .await
            .map_err(|_| WireError::Timeout)??;
        self.socket = Some(socket);
        Ok(())
    }
}

async fn send(socket: &mut Socket, message: WireMessage) -> Result<(), WireError> {
    socket
        .send(Message::Text(message.0.into()))
        .await
        .map_err(socket_error)
}

async fn read_result(socket: &mut Socket, adapter: &mut Realtime) -> Result<TurnResult, WireError> {
    loop {
        if let Some(result) = read_event(socket, adapter).await? {
            return Ok(result);
        }
    }
}

async fn read_event(
    socket: &mut Socket,
    adapter: &mut Realtime,
) -> Result<Option<TurnResult>, WireError> {
    match socket
        .next()
        .await
        .ok_or(WireError::Closed)?
        .map_err(socket_error)?
    {
        Message::Text(text) => adapter.receive(text.as_bytes()),
        // Tungstenite queues the control response before returning the frame.
        Message::Ping(_) => {
            socket.flush().await.map_err(socket_error)?;
            Ok(None)
        }
        Message::Pong(_) => Ok(None),
        Message::Close(_) => {
            socket.flush().await.map_err(socket_error)?;
            Err(WireError::Closed)
        }
        _ => Err(WireError::Protocol),
    }
}

fn socket_error(error: Error) -> WireError {
    match error {
        Error::Http(response) => match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => WireError::Unauthorized,
            StatusCode::TOO_MANY_REQUESTS => WireError::Quota,
            _ => WireError::Backend,
        },
        Error::ConnectionClosed | Error::AlreadyClosed => WireError::Closed,
        Error::Capacity(_) | Error::WriteBufferFull(_) => WireError::Limit,
        Error::Protocol(_) | Error::Utf8(_) => WireError::Protocol,
        _ => WireError::Transport,
    }
}

#[cfg(test)]
mod tests;
