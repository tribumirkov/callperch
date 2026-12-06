use std::{
    env,
    ffi::OsString,
    os::unix::net::SocketAddr,
    path::{Component, PathBuf},
    time::Duration,
};

use callperch::{
    browser_supervisor::BrowserSupervisor,
    config::{Config, ConfigError},
    runtime::Service,
    transcription::RealtimeSocket,
};
use tokio::{
    runtime::{Builder, Handle},
    signal::unix::{Signal, SignalKind, signal},
};

#[cfg(target_os = "linux")]
pub(crate) mod sidecar;

const SOCKET: &str = "CALLPERCH_BROWSER_SOCKET";
const OPENAI_KEY: &str = "OPENAI_API_KEY";

fn absolute_path(
    get: &impl Fn(&str) -> Option<OsString>,
    name: &'static str,
) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(get(name).ok_or(ConfigError::Missing(name))?);
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.as_os_str().as_encoded_bytes().contains(&0)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(ConfigError::Invalid(name));
    }
    Ok(path)
}

fn socket_path(get: &impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, ConfigError> {
    let path = absolute_path(get, SOCKET)?;
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
        return Err(ConfigError::Invalid(SOCKET));
    }
    SocketAddr::from_pathname(&path).map_err(|_| ConfigError::Invalid(SOCKET))?;
    Ok(path)
}

fn openai_key(get: &impl Fn(&str) -> Option<OsString>) -> Result<String, ConfigError> {
    get(OPENAI_KEY)
        .ok_or(ConfigError::Missing(OPENAI_KEY))?
        .into_string()
        .ok()
        .filter(|value| RealtimeSocket::valid_credential(value))
        .ok_or(ConfigError::Invalid(OPENAI_KEY))
}

struct Shutdown {
    interrupt: Signal,
    terminate: Signal,
}

impl Shutdown {
    fn install() -> Result<Self, String> {
        (|| {
            Ok::<_, std::io::Error>(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        })()
        .map_err(|_| "signal setup failed".into())
    }

    async fn wait(mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

fn run(future: impl Future<Output = Result<(), String>>) -> Result<(), String> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "async runtime setup failed")?;
    let result = runtime.block_on(future);
    // Startup can be cancelled while a blocking journal operation is in flight.
    runtime.shutdown_timeout(Duration::from_secs(3));
    result
}

pub(super) fn serve() -> Result<(), String> {
    let config = Config::from_env().map_err(|error| error.to_string())?;
    let socket = socket_path(&|name| env::var_os(name)).map_err(|error| error.to_string())?;
    let credential = openai_key(&|name| env::var_os(name)).map_err(|error| error.to_string())?;
    run(async move {
        let shutdown = Shutdown::install()?.wait();
        tokio::pin!(shutdown);
        let runtime = Handle::current();
        let service = tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            service = Service::bind(config, move |observations| {
                BrowserSupervisor::openai(runtime, socket, observations, credential)
            }) => service.map_err(|error| format!("service setup failed ({})", error.category()))?,
        };
        service
            .run(shutdown)
            .await
            .map_err(|_| "service stopped with an error".into())
    })
}
