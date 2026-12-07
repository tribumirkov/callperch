//! Standalone HTTP and capture runtime for an injected, nonblocking supervisor.

use std::{
    io,
    net::SocketAddr,
    thread,
    time::{Duration, Instant},
};

use axum::Router;
use capture_core::schedule::{SchedulePolicy, UtcMillis};
use time::OffsetDateTime;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
    task::{JoinError, spawn_blocking},
    time::timeout,
};

use crate::{
    config::Config,
    http::{self, Readiness},
    journal::JournalError,
    runner::{Now, Observation, Poll, RunKey, Runner, RunnerError, Supervisor},
};

mod drain;

const OBSERVATION_CAPACITY: usize = 64;
const OBSERVATIONS_PER_POLL: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
// Allow a journal transaction already in progress to finish after the reap deadline.
const SHUTDOWN_IO_ALLOWANCE: Duration = Duration::from_secs(3);

pub type SupervisorEvent = (RunKey, Observation);

#[derive(Clone)]
pub struct Observations {
    sender: mpsc::Sender<SupervisorEvent>,
    epoch: Instant,
}

impl Observations {
    #[cfg(all(test, unix))]
    pub(crate) fn fixture() -> (Self, mpsc::Receiver<SupervisorEvent>) {
        let (sender, events) = mpsc::channel(OBSERVATION_CAPACITY);
        (
            Self {
                sender,
                epoch: Instant::now(),
            },
            events,
        )
    }

    /// Supervisor deadlines use this elapsed clock. Observation payloads carry no
    /// timestamps for enforcing those deadlines.
    pub fn elapsed(&self) -> Duration {
        self.epoch.elapsed()
    }

    #[cfg(unix)]
    pub(crate) fn instant(&self, deadline: Duration) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.epoch + deadline)
    }

    /// Backpressure the async producer without blocking the runner.
    #[cfg(unix)]
    pub(crate) async fn send(&self, event: SupervisorEvent) -> bool {
        self.sender.send(event).await.is_ok()
    }

    #[cfg(unix)]
    pub(crate) async fn closed(&self) {
        self.sender.closed().await;
    }

    /// Keep a full event for retry or handle overload at the adapter boundary.
    /// Calling this from a supervisor method never blocks the runner.
    #[allow(
        clippy::result_large_err,
        reason = "Return the original observation for retry without allocating on saturation"
    )]
    pub fn try_send(
        &self,
        event: SupervisorEvent,
    ) -> Result<(), mpsc::error::TrySendError<SupervisorEvent>> {
        self.sender.try_send(event)
    }
}

#[derive(Debug)]
pub enum RuntimeError {
    Http(io::Error),
    Journal(JournalError),
    Runner(RunnerError),
    SetupWorker(JoinError),
    ActorStart(io::Error),
    ActorStopped,
    ShutdownTimeout,
}

pub struct Service<S> {
    listener: TcpListener,
    router: Router,
    runner: Runner<S>,
    readiness: Readiness,
    epoch: Instant,
    events: mpsc::Receiver<SupervisorEvent>,
    shutdown_budget: Duration,
    schedule_policy: SchedulePolicy,
}

impl<S: Supervisor + Send + 'static> Service<S> {
    /// Bind the configured listener and prepare separate migrated journal
    /// connections. The factory receives only the bounded observation sender
    /// and its monotonic clock. Supervisor methods must return promptly.
    pub async fn bind(
        config: Config,
        supervisor: impl FnOnce(Observations) -> S + Send + 'static,
    ) -> Result<Self, RuntimeError> {
        let listener = TcpListener::bind(config.bind_addr())
            .await
            .map_err(RuntimeError::Http)?;
        let readiness = Readiness::default();
        let runner_readiness = readiness.clone();
        let (sender, events) = mpsc::channel(OBSERVATION_CAPACITY);
        let epoch = Instant::now();
        let schedule_policy = config.scheduling_policy().schedule;
        let (router, runner, shutdown_budget) = spawn_blocking(move || {
            let runner_journal = config.open_journal()?;
            let http_journal = config.open_journal()?;
            let (codec, limits, shutdown_budget) = config.runtime_settings();
            let runner = Runner::new(
                runner_journal,
                codec,
                supervisor(Observations { sender, epoch }),
                runner_readiness.clone(),
                limits,
            );
            let router = config.into_router(http_journal, utc_now, runner_readiness);
            Ok::<_, JournalError>((router, runner, shutdown_budget))
        })
        .await
        .map_err(RuntimeError::SetupWorker)?
        .map_err(RuntimeError::Journal)?;
        Ok(Self {
            listener,
            router,
            runner,
            readiness,
            epoch,
            events,
            shutdown_budget,
            schedule_policy,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serve while recovery and capture run on one blocking worker. Resolving
    /// the signal stops HTTP acceptance and new launches, then drains HTTP and
    /// fences the active run. Dropping this future also requests worker cleanup.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> Result<(), RuntimeError> {
        let Self {
            listener,
            router,
            runner,
            readiness,
            epoch,
            events,
            shutdown_budget,
            schedule_policy,
        } = self;
        let (stop, signal) = watch::channel(None);
        let listener = drain::DrainListener {
            listener,
            stop: signal.clone(),
            epoch,
            budget: shutdown_budget,
        };
        let mut http_signal = signal.clone();
        let (finished, mut worker) = oneshot::channel();
        thread::Builder::new()
            .name("callperch-runner".into())
            .spawn(move || {
                let result = run_actor(
                    runner,
                    epoch,
                    events,
                    signal,
                    shutdown_budget,
                    schedule_policy,
                );
                let _ = finished.send(result);
            })
            .map_err(RuntimeError::ActorStart)?;
        let mut server = std::pin::pin!(http::serve(listener, router, async move {
            let _ = http_signal.wait_for(Option::is_some).await;
        }));
        let mut shutdown = std::pin::pin!(shutdown);
        let (worker_result, server_result) = tokio::select! {
            biased;
            () = &mut shutdown => (None, None),
            result = &mut worker => (Some(result), None),
            result = &mut server => (None, Some(result)),
        };

        readiness.stop();
        stop.send_replace(Some(epoch.elapsed().saturating_add(shutdown_budget)));
        let drained = timeout(shutdown_budget + SHUTDOWN_IO_ALLOWANCE, async {
            tokio::join!(
                async {
                    match worker_result {
                        Some(result) => result,
                        None => worker.await,
                    }
                },
                async {
                    match server_result {
                        Some(result) => result,
                        None => server.await,
                    }
                }
            )
        })
        .await;

        let result = match drained {
            Ok((worker, http)) => worker
                .map_err(|_| RuntimeError::ActorStopped)
                .and_then(|result| result.map_err(RuntimeError::Runner))
                .and(http.map_err(RuntimeError::Http)),
            Err(_) => Err(RuntimeError::ShutdownTimeout),
        };
        if let Err(error) = &result {
            eprintln!(
                "component=runtime event=stopped reason={}",
                error.category()
            );
        }
        result
    }
}

impl RuntimeError {
    pub fn category(&self) -> &'static str {
        match self {
            Self::Http(_) => "http",
            Self::Journal(_) | Self::Runner(RunnerError::Journal(_)) => "journal",
            Self::Runner(RunnerError::CleanupTimeout(_)) => "cleanup_timeout",
            Self::Runner(RunnerError::Supervisor(_)) => "supervisor",
            Self::Runner(_) => "runner",
            Self::SetupWorker(_) | Self::ActorStart(_) | Self::ActorStopped => "worker",
            Self::ShutdownTimeout => "shutdown_timeout",
        }
    }
}

fn utc_now() -> UtcMillis {
    UtcMillis(
        OffsetDateTime::now_utc()
            .unix_timestamp_nanos()
            .div_euclid(1_000_000) as i64,
    )
}

fn run_actor(
    mut runner: Runner<impl Supervisor>,
    epoch: Instant,
    mut events: mpsc::Receiver<SupervisorEvent>,
    stop: watch::Receiver<Option<Duration>>,
    shutdown_budget: Duration,
    schedule_policy: SchedulePolicy,
) -> Result<(), RunnerError> {
    let clock = || Now {
        utc: utc_now(),
        elapsed: epoch.elapsed(),
    };
    let running = || stop.borrow().is_none() && stop.has_changed().is_ok();
    let mut next_sweep = Duration::ZERO;

    while running() {
        let elapsed = epoch.elapsed();
        if elapsed >= next_sweep {
            runner.sweep_expired(utc_now, schedule_policy)?;
            next_sweep = elapsed.saturating_add(SWEEP_INTERVAL);
        }
        runner.poll_while(clock, running)?;

        // Cancellation is durable in SQLite. Poll even if the event source
        // is constantly full or has disconnected.
        for _ in 0..OBSERVATIONS_PER_POLL {
            if !running() {
                break;
            }
            let Ok((key, event)) = events.try_recv() else {
                thread::sleep(POLL_INTERVAL);
                break;
            };
            runner.observe(key, clock(), event)?;
        }
    }

    events.close();
    let deadline = stop
        .borrow()
        .unwrap_or_else(|| epoch.elapsed().saturating_add(shutdown_budget));
    while runner.shutdown(clock(), deadline)? != Poll::Idle {
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_sub(epoch.elapsed())));
    }
    Ok(())
}
