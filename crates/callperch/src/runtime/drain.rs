use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::serve::Listener;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::watch,
};

pub(super) struct DrainListener {
    pub listener: TcpListener,
    pub stop: watch::Receiver<Option<Duration>>,
    pub epoch: Instant,
    pub budget: Duration,
}

impl Listener for DrainListener {
    type Io = DrainStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, addr) = Listener::accept(&mut self.listener).await;
        let mut stop = self.stop.clone();
        let epoch = self.epoch;
        let budget = self.budget;
        let deadline = Box::pin(async move {
            let at = stop
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|value| *value);
            let remaining = at.map_or(budget, |at| at.saturating_sub(epoch.elapsed()));
            tokio::time::sleep(remaining).await;
        });
        (
            DrainStream {
                stream,
                deadline: Some(deadline),
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

// Axum owns the connection tasks. Force their transport closed if graceful
// drain expires, even when a client stops reading or sending its request body.
pub(super) struct DrainStream {
    stream: TcpStream,
    deadline: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl DrainStream {
    fn poll_io<T>(
        &mut self,
        cx: &mut Context<'_>,
        io: impl FnOnce(Pin<&mut TcpStream>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if self
            .deadline
            .as_mut()
            .is_none_or(|deadline| deadline.as_mut().poll(cx).is_ready())
        {
            self.deadline = None;
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        io(Pin::new(&mut self.stream), cx)
    }
}

impl AsyncRead for DrainStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_io(cx, |stream, cx| stream.poll_read(cx, buf))
    }
}

impl AsyncWrite for DrainStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_io(cx, |stream, cx| stream.poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_io(cx, AsyncWrite::poll_flush)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
