//! How the debugger service is served and reached. One LinkRPC endpoint URI decides whether
//! `dbgjs-service` serves over stdio (`stdio:`), dials a hub (`unix:`, `npipe://`, `ws://`, …),
//! or accepts peers (`listen:unix:…`, `listen:npipe://…`, `listen:ws://…`). The CLI reaches every
//! service the same way, through an endpoint URI plus an optional service id; the local daemon is
//! a `listen:` service whose URI and token are recorded in a private endpoint file.

use std::env;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use atomic_write_file::AtomicWriteFile;
use fs2::FileExt;
use linkrpc::prelude::{CallCtx, DirectoryListParams, DirectoryServiceClient, LinkRpcConnection};
use linkrpc_tokio::{
    BoxError, ConnectError, ConnectOptions, EndpointOptions, ParticipantContext,
    ParticipantOptions, RegistrationMode, RetryOptions, StartedEndpoint, connect_to_hub,
    host_participant,
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use crate::api::service_api::{self, DbgServiceClient, ServiceApi};
use crate::service::debugger_service::DebuggerService;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
pub const LINKRPC_ENDPOINT_ENV: &str = "LINKRPC_ENDPOINT";
pub const LINKRPC_TOKEN_ENV: &str = "LINKRPC_TOKEN";

/// Where the CLI finds the debugger service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceTarget {
    /// The per-user local daemon, started on demand; `state_file` records its endpoint.
    Local { state_file: PathBuf },
    /// A service reached through a LinkRPC endpoint, typically a hub.
    Remote(RemoteServiceEndpoint),
}

/// A LinkRPC endpoint URI (as in `LINKRPC_ENDPOINT`) plus the service id the debugger service
/// is mounted under there. Without a service id, the service is addressed at the root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteServiceEndpoint {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    /// The token to dial with when `endpoint` carries none. Never serialized with the endpoint.
    #[serde(skip)]
    pub token: Option<String>,
}

impl ServiceTarget {
    /// Connect, starting the local daemon if necessary.
    pub async fn ensure(&self) -> Result<DbgServiceClient, LocalRpcError> {
        match self {
            ServiceTarget::Local { state_file } => ensure_service(state_file).await,
            ServiceTarget::Remote(remote) => connect_remote(remote).await,
        }
    }

    /// Connect without starting the local daemon.
    pub async fn connect_existing(&self) -> Result<DbgServiceClient, LocalRpcError> {
        match self {
            ServiceTarget::Local { state_file } => connect_existing(state_file).await,
            ServiceTarget::Remote(remote) => connect_remote(remote).await,
        }
    }
}

pub async fn connect_remote(
    remote: &RemoteServiceEndpoint,
) -> Result<DbgServiceClient, LocalRpcError> {
    connect_endpoint(
        &remote.endpoint,
        remote.token.clone(),
        remote.service_id.as_deref().unwrap_or_default(),
    )
    .await
}

/// Dial `endpoint` and address the debugger service under `service_id` (root when empty),
/// after checking that it exposes this build's interfaces.
async fn connect_endpoint(
    endpoint: &str,
    token: Option<String>,
    service_id: &str,
) -> Result<DbgServiceClient, LocalRpcError> {
    let connection = open_connection(endpoint, token).await?;
    let run = connection.clone();
    tokio::spawn(async move { run.run().await });
    validate_interfaces(&DirectoryServiceClient::with_service(
        connection.clone(),
        service_id.to_owned(),
    ))
    .await?;
    Ok(DbgServiceClient::with_service(connection, service_id))
}

/// Open an unstarted connection, retrying while a named pipe has no free instance.
pub(super) async fn open_connection(
    endpoint: &str,
    token: Option<String>,
) -> Result<LinkRpcConnection, LocalRpcError> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        let options = ConnectOptions {
            endpoint: Some(endpoint.to_owned()),
            endpoint_token: token.clone(),
            ..ConnectOptions::default()
        };
        match connect_to_hub(options).await {
            Ok(connection) => return Ok(connection),
            Err(ConnectError::Io(error))
                if cfg!(windows)
                    && error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(5)).await;
            }
            Err(ConnectError::Io(error)) => return Err(error.into()),
            Err(error) => return Err(LocalRpcError::RemoteConnect(error.to_string())),
        }
    }
}

async fn validate_interfaces(directory: &DirectoryServiceClient) -> Result<(), LocalRpcError> {
    for expected in service_api::interfaces() {
        let listing = directory
            .list(DirectoryListParams {
                interface_id: Some(expected.id().to_owned()),
                ..Default::default()
            })
            .await
            .map_err(|error| LocalRpcError::Rpc(format!("{error:?}")))?;
        let Some(actual) = listing
            .items
            .iter()
            .find(|item| item.interface_id == expected.id())
        else {
            return Err(LocalRpcError::InterfaceMissing(expected.id().to_owned()));
        };
        if actual.interface_hash != expected.schema_hash() {
            return Err(LocalRpcError::InterfaceHashMismatch {
                interface_id: expected.id().to_owned(),
                expected: expected.schema_hash().to_owned(),
                actual: actual.interface_hash.clone(),
            });
        }
    }
    Ok(())
}

/// How `dbgjs-service` serves its one process-wide [`DebuggerService`].
#[derive(Clone, Debug)]
pub struct ServeOptions {
    /// The endpoint URI; `None` uses `LINKRPC_ENDPOINT`.
    pub endpoint: Option<String>,
    /// Overrides the URI's and the environment's token. Listeners require one.
    pub token: Option<String>,
    /// When dialing, the namespace to claim (a descendant of the hub's grant). Otherwise an
    /// additional mount point next to the root.
    pub service_id: Option<String>,
    /// Where contexts persist.
    pub contexts_file: PathBuf,
    /// Record the endpoint URI and token here, for local clients to find this service.
    pub endpoint_file: Option<PathBuf>,
}

/// Serve the debugger service until the endpoint closes (stdio or dial) or the service shuts
/// down. Every peer shares the same service and contexts.
pub async fn serve(options: ServeOptions) -> Result<(), LocalRpcError> {
    let (shutdown_sender, mut shutdown_receiver) = watch::channel(false);
    let service = Arc::new(DebuggerService::load(
        shutdown_sender,
        options.contexts_file.clone(),
    )?);
    service.supervise_idle_connections();
    let socket_directory = prepare_unix_listener_directory(options.endpoint.as_deref())?;
    let host = start_participant(&options, service.clone()).await?;
    let published = match &options.endpoint_file {
        Some(endpoint_file) => {
            let endpoint = LocalServiceEndpoint {
                process_id: std::process::id(),
                address: LocalServiceAddress::Endpoint {
                    endpoint: dialable_endpoint(host.endpoint()),
                },
                token: options.token.clone().unwrap_or_default(),
                description: Some(service_api::service_description()),
            };
            write_endpoint(endpoint_file, &endpoint)?;
            Some((endpoint_file, endpoint))
        }
        None => None,
    };
    eprintln!("dbgjs-service: serving on {}", host.endpoint());
    tokio::select! {
        () = host.closed() => {},
        result = shutdown_receiver.wait_for(|shutdown| *shutdown) => {
            result.map_err(|error| LocalRpcError::Rpc(error.to_string()))?;
        },
    }
    if let Some((endpoint_file, endpoint)) = &published {
        remove_endpoint_if_owned(endpoint_file, endpoint);
    }
    host.close();
    host.closed().await;
    if !*shutdown_receiver.borrow() {
        service
            .shutdown(&CallCtx::default())
            .await
            .map_err(|error| LocalRpcError::Rpc(format!("{error:?}")))?;
        shutdown_receiver
            .wait_for(|shutdown| *shutdown)
            .await
            .map_err(|error| LocalRpcError::Rpc(error.to_string()))?;
    }
    drop(host);
    if let Some(directory) = socket_directory {
        let _ = fs::remove_dir(directory);
    }
    Ok(())
}

/// Serve the local daemon on a fresh private socket or pipe with a random token, recorded in
/// `endpoint_file`.
pub async fn serve_local(endpoint_file: &Path) -> Result<(), LocalRpcError> {
    let contexts_file = persistent_state_file(endpoint_file);
    seed_contexts_file(&contexts_file)?;
    serve(ServeOptions {
        endpoint: Some(local_listen_endpoint()?),
        token: Some(random_token()?),
        service_id: None,
        contexts_file,
        endpoint_file: Some(endpoint_file.to_owned()),
    })
    .await
}

async fn start_participant(
    options: &ServeOptions,
    service: Arc<DebuggerService>,
) -> Result<StartedEndpoint, LocalRpcError> {
    let dials = endpoint_dials(options.endpoint.as_deref());
    let extra_mount = (!dials).then(|| options.service_id.clone()).flatten();
    let setup = move |context: ParticipantContext| {
        let service = service.clone();
        let extra_mount = extra_mount.clone();
        async move {
            let mut mounts = vec![None];
            for service_id in [context.service_id.clone(), extra_mount].into_iter().flatten() {
                if !mounts.contains(&Some(service_id.clone())) {
                    mounts.push(Some(service_id));
                }
            }
            let connection = context.connection();
            for service_id in &mounts {
                service_api::register(connection, service.clone(), service_id.as_deref())?;
            }
            connection.enable_reflection();
            for service_id in mounts.iter().flatten() {
                connection.enable_reflection_for(service_id);
            }
            Ok::<_, BoxError>(())
        }
    };
    let participant_options = || ParticipantOptions {
        endpoint: EndpointOptions {
            endpoint: options.endpoint.clone(),
            token: options.token.clone(),
            ..EndpointOptions::default()
        },
        // Only a dialed hub can grant a namespace. Stdio and listener peers are plain clients,
        // which must not receive a `hubGrantedServiceId::get` request.
        registration_mode: if dials {
            RegistrationMode::All
        } else {
            RegistrationMode::Root
        },
        service_id: dials.then(|| options.service_id.clone()).flatten(),
    };
    // A hub daemon may start its services while its own listener is still coming up.
    let retry = RetryOptions::default();
    let mut attempt = 1;
    loop {
        match host_participant(participant_options(), setup.clone()).await {
            Ok(host) => return Ok(host),
            Err(ConnectError::Io(_) | ConnectError::Ws(_)) if dials && attempt < retry.attempts => {
                attempt += 1;
                sleep(retry.delay).await;
            }
            Err(error) => return Err(LocalRpcError::Serve(error.to_string())),
        }
    }
}

/// Whether `endpoint` (or the environment's) dials out rather than serving stdio or listening.
fn endpoint_dials(endpoint: Option<&str>) -> bool {
    let endpoint = endpoint
        .map(str::to_owned)
        .or_else(|| env::var(LINKRPC_ENDPOINT_ENV).ok())
        .or_else(|| env::var("HUBRPC_ENDPOINT").ok())
        .unwrap_or_default();
    !(endpoint == "stdio" || endpoint.starts_with("stdio:") || is_listen_endpoint(&endpoint))
}

pub fn is_listen_endpoint(endpoint: &str) -> bool {
    endpoint.starts_with("listen:")
}

/// A listener on every interface is dialed locally through loopback.
fn dialable_endpoint(endpoint: &str) -> String {
    endpoint
        .replacen("://0.0.0.0:", "://127.0.0.1:", 1)
        .replacen("://[::]:", "://[::1]:", 1)
}

/// Create the private parent directory of a `listen:unix:` socket; returns it if it was created.
fn prepare_unix_listener_directory(
    endpoint: Option<&str>,
) -> Result<Option<PathBuf>, LocalRpcError> {
    let Some(path) = endpoint.and_then(|endpoint| endpoint.strip_prefix("listen:unix:")) else {
        return Ok(None);
    };
    let path = Path::new(path.split('?').next().unwrap_or_default());
    let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) else {
        return Ok(None);
    };
    Ok(ensure_private_directory(parent)?.then(|| parent.to_owned()))
}

/// A fresh `listen:` URI for the local daemon: a named pipe on Windows, else a Unix socket in a
/// new private directory.
pub fn local_listen_endpoint() -> Result<String, LocalRpcError> {
    #[cfg(windows)]
    {
        let fingerprint = service_api::service_description().contract_fingerprint;
        let fingerprint = &fingerprint[..fingerprint.len().min(16)];
        Ok(format!(
            "listen:npipe://./pipe/dbgjs-{fingerprint}-{}",
            &random_token()?[..32]
        ))
    }
    #[cfg(unix)]
    {
        Ok(format!("listen:unix:{}", unix_socket_path()?.display()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(LocalRpcError::UnsupportedPlatform)
    }
}

#[cfg(unix)]
fn unix_socket_path() -> Result<PathBuf, LocalRpcError> {
    use std::os::unix::ffi::OsStrExt;

    const CONSERVATIVE_SUN_PATH_LIMIT: usize = 100;
    let token = random_token()?;
    let directory_name = format!("dbgjs-{}", &token[..16]);
    let candidates = [
        env::temp_dir().join(&directory_name).join("service.sock"),
        Path::new("/tmp").join(directory_name).join("service.sock"),
    ];
    candidates
        .into_iter()
        .find(|path| path.as_os_str().as_bytes().len() < CONSERVATIVE_SUN_PATH_LIMIT)
        .ok_or(LocalRpcError::UnixSocketPathTooLong)
}

/// Split a `token=` query parameter off an endpoint URI; other parameters are kept as written.
pub fn split_endpoint_token(endpoint: &str) -> (String, Option<String>) {
    let Some((base, query)) = endpoint.split_once('?') else {
        return (endpoint.to_owned(), None);
    };
    let mut token = None;
    let mut kept = Vec::new();
    for parameter in query.split('&') {
        match parameter.strip_prefix("token=") {
            Some(value) => {
                token = Some(percent_decode_str(value).decode_utf8_lossy().into_owned());
            }
            None => kept.push(parameter),
        }
    }
    if token.is_none() {
        return (endpoint.to_owned(), None);
    }
    let endpoint = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    (endpoint, token)
}

/// The local daemon's endpoint file: where it listens, the token it requires, and its contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalServiceEndpoint {
    pub process_id: u32,
    #[serde(flatten)]
    pub address: LocalServiceAddress,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<service_api::ServiceDescription>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocalServiceAddress {
    /// A LinkRPC endpoint URI, dialed with the `hubrpc::initialize` handshake.
    Endpoint { endpoint: String },
    /// A socket or pipe of an older build, which expects a token preamble instead.
    Legacy { transport: LegacyTransportEndpoint },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LegacyTransportEndpoint {
    NamedPipe { pipe_name: String },
    UnixSocket { path: PathBuf },
}

/// The current contract's endpoint file. Older builds used `service.json` in the same directory,
/// so both can run side by side.
pub fn default_state_file() -> PathBuf {
    if let Some(path) = env::var_os("DBGJS_SERVICE_STATE") {
        return PathBuf::from(path);
    }
    default_service_directory()
        .join("services")
        .join(service_api::service_description().contract_fingerprint)
        .join("endpoint.json")
}

pub fn default_service_directory() -> PathBuf {
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_app_data).join("dbgjs");
    }
    if let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir).join("dbgjs");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".cache").join("dbgjs");
    }
    env::temp_dir().join(format!("dbgjs-{}", std::process::id()))
}

/// The contexts file of the service whose endpoint file is `endpoint_file`, next to it, so
/// services of different contracts never write the same file.
pub fn persistent_state_file(endpoint_file: &Path) -> PathBuf {
    endpoint_file.with_extension("contexts.json")
}

/// Seed a missing contexts file of the default local daemon once from the contexts file older
/// builds shared across contracts.
pub fn seed_contexts_file(contexts_file: &Path) -> Result<(), LocalRpcError> {
    let shared = default_service_directory().join("service.contexts.json");
    if contexts_file != persistent_state_file(&default_state_file())
        || env::var_os("DBGJS_SERVICE_STATE").is_some()
        || contexts_file.exists()
        || !shared.exists()
    {
        return Ok(());
    }
    if let Some(parent) = contexts_file.parent() {
        ensure_private_directory(parent)?;
    }
    write_private_file(contexts_file, &fs::read(shared)?)?;
    Ok(())
}

pub fn selection_state_file(endpoint_file: &Path) -> PathBuf {
    shared_state_file(endpoint_file).with_extension("selection.json")
}

/// The hub participant's state file. Unlike the local endpoint, it is shared by all contracts.
pub fn default_hub_state_file() -> PathBuf {
    shared_state_file(&default_state_file()).with_extension("hub.json")
}

/// CLI and hub state live in the service directory, shared by all contracts.
fn shared_state_file(endpoint_file: &Path) -> PathBuf {
    if env::var_os("DBGJS_SERVICE_STATE").is_none() && endpoint_file == default_state_file() {
        default_service_directory().join("service.json")
    } else {
        endpoint_file.to_owned()
    }
}

pub fn startup_error_file(endpoint_file: &Path) -> PathBuf {
    endpoint_file.with_extension("startup-error.txt")
}

pub fn write_startup_error(endpoint_file: &Path, message: &str) -> Result<(), LocalRpcError> {
    let path = startup_error_file(endpoint_file);
    if let Some(parent) = path.parent() {
        ensure_private_directory(parent)?;
    }
    write_private_file(&path, message.as_bytes())?;
    Ok(())
}

pub fn read_endpoint(path: &Path) -> Result<LocalServiceEndpoint, LocalRpcError> {
    let bytes = fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Connect to the service recorded in an endpoint file.
pub async fn connect_endpoint_file(
    endpoint: &LocalServiceEndpoint,
) -> Result<DbgServiceClient, LocalRpcError> {
    match &endpoint.address {
        LocalServiceAddress::Endpoint { endpoint: uri } => {
            connect_endpoint(uri, Some(endpoint.token.clone()), "").await
        }
        LocalServiceAddress::Legacy { .. } => Err(LocalRpcError::LegacyEndpoint),
    }
}

pub async fn connect_existing(state_file: &Path) -> Result<DbgServiceClient, LocalRpcError> {
    timeout(STARTUP_TIMEOUT, connect_existing_inner(state_file))
        .await
        .map_err(|_| LocalRpcError::Rpc("Service connection and contract validation timed out".into()))?
}

async fn connect_existing_inner(state_file: &Path) -> Result<DbgServiceClient, LocalRpcError> {
    let endpoint = read_endpoint(state_file)?;
    let client = connect_endpoint_file(&endpoint).await?;
    let info = client
        .service
        .service_info()
        .await
        .map_err(|error| LocalRpcError::Rpc(format!("{error:?}")))?;
    if info.process_id != endpoint.process_id {
        return Err(LocalRpcError::EndpointOwnerChanged {
            expected: endpoint.process_id,
            actual: info.process_id,
        });
    }
    Ok(client)
}

pub async fn ensure_service(state_file: &Path) -> Result<DbgServiceClient, LocalRpcError> {
    if let Ok(client) = connect_existing(state_file).await {
        return Ok(client);
    }

    if let Some(parent) = state_file.parent() {
        ensure_private_directory(parent)?;
    }
    let startup_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_file.with_extension("startup.lock"))?;
    let lock_deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        match startup_lock.try_lock_exclusive() {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if let Ok(client) = connect_existing(state_file).await {
                    return Ok(client);
                }
                if Instant::now() >= lock_deadline {
                    return Err(LocalRpcError::StartupLockTimeout);
                }
                sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    match connect_existing(state_file).await {
        Ok(client) => return Ok(client),
        Err(error) if error.is_stale_endpoint() => {}
        Err(error) => return Err(error),
    }

    let startup_error = startup_error_file(state_file);
    let _ = fs::remove_file(&startup_error);
    let executable = spawn_service(state_file)?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut last_error = None;
    while Instant::now() < deadline {
        match connect_existing(state_file).await {
            Ok(client) => return Ok(client),
            Err(LocalRpcError::InterfaceHashMismatch {
                interface_id,
                expected,
                actual,
            }) => {
                return Err(LocalRpcError::SpawnedServiceInterfaceMismatch {
                    executable: executable.display().to_string(),
                    interface_id,
                    expected,
                    actual,
                });
            }
            Err(LocalRpcError::InterfaceMissing(interface_id)) => {
                return Err(LocalRpcError::SpawnedServiceInterfaceMissing {
                    executable: executable.display().to_string(),
                    interface_id,
                });
            }
            Err(error) => last_error = Some(error),
        }
        if let Ok(message) = fs::read_to_string(&startup_error) {
            return Err(LocalRpcError::StartupFailed(message));
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err(LocalRpcError::StartupTimeout {
        last_error: last_error.map(Box::new),
    })
}

fn write_endpoint(path: &Path, endpoint: &LocalServiceEndpoint) -> Result<(), LocalRpcError> {
    if let Some(parent) = path.parent() {
        ensure_private_directory(parent)?;
    }
    write_private_file(path, &serde_json::to_vec(endpoint)?)?;
    Ok(())
}

/// Atomically replace `path` with `contents`, readable only by the current user on Unix.
pub fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), std::io::Error> {
    let mut options = atomic_write_file::OpenOptions::new();
    // Create the temporary file owner-only, so the contents are never readable by others.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.commit()?;
    restrict_private_file(path)
}

/// Create `path` (owner-only on Unix) if missing; returns whether it was created.
pub fn ensure_private_directory(path: &Path) -> Result<bool, std::io::Error> {
    let created = match fs::create_dir(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            true
        }
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    if created {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(created)
}

fn restrict_private_file(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let _ = path;
    Ok(())
}

fn remove_endpoint_if_owned(path: &Path, endpoint: &LocalServiceEndpoint) {
    if matches!(read_endpoint(path), Ok(current) if current == *endpoint) {
        let _ = fs::remove_file(path);
    }
}

/// Start the local daemon detached on a fresh `listen:` endpoint. Its token travels in the
/// environment, never on the command line.
fn spawn_service(state_file: &Path) -> Result<PathBuf, LocalRpcError> {
    let executable = match env::var_os("DBGJS_SERVICE_EXE") {
        Some(path) => PathBuf::from(path),
        None => {
            let mut path = env::current_exe()?;
            path.set_file_name(if cfg!(windows) {
                "dbgjs-service.exe"
            } else {
                "dbgjs-service"
            });
            path
        }
    };
    let mut command = Command::new(&executable);
    command
        .arg("--endpoint")
        .arg(local_listen_endpoint()?)
        .arg("--state-file")
        .arg(state_file)
        .env(LINKRPC_TOKEN_ENV, random_token()?)
        .env_remove(LINKRPC_ENDPOINT_ENV)
        .env_remove("HUBRPC_ENDPOINT")
        .env_remove("HUBRPC_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Err(source) = spawn_detached(&mut command) {
        return Err(LocalRpcError::Spawn { executable, source });
    }
    Ok(executable)
}

#[cfg(windows)]
fn spawn_detached(command: &mut Command) -> Result<std::process::Child, std::io::Error> {
    use std::os::windows::process::CommandExt;

    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _std_handles = StdHandlesNotInherited::new();
    command.creation_flags(CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW);
    match command.spawn() {
        Ok(child) => Ok(child),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            command.creation_flags(CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS);
            match command.spawn() {
                Ok(child) => Ok(child),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    command.creation_flags(CREATE_NO_WINDOW);
                    command.spawn()
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// `CreateProcess` passes every inheritable handle to the child, not only the
/// stdio handles it is given. A service that inherits the client's stdout pipe
/// keeps it open for its whole lifetime, so a shell reading the client's output
/// (for example `dbgjs context list | Select-Object`) never sees end of file.
/// The client's own handles stay usable; only their inheritance is suspended
/// while the service is spawned.
#[cfg(windows)]
struct StdHandlesNotInherited(Vec<windows_sys::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl StdHandlesNotInherited {
    fn new() -> Self {
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        let mut suspended = Vec::new();
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: querying and changing flags of this process's own std handles.
            unsafe {
                let handle = GetStdHandle(id);
                let mut flags = 0;
                if !handle.is_null()
                    && handle != INVALID_HANDLE_VALUE
                    && GetHandleInformation(handle, &mut flags) != 0
                    && flags & HANDLE_FLAG_INHERIT != 0
                    && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) != 0
                {
                    suspended.push(handle);
                }
            }
        }
        Self(suspended)
    }
}

#[cfg(windows)]
impl Drop for StdHandlesNotInherited {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        for &handle in &self.0 {
            // SAFETY: restores the flag cleared in `new` on a handle this process owns.
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
        }
    }
}

#[cfg(not(windows))]
fn spawn_detached(command: &mut Command) -> Result<std::process::Child, std::io::Error> {
    command.spawn()
}

fn random_token() -> Result<String, LocalRpcError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| LocalRpcError::Random(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[derive(Debug, thiserror::Error)]
pub enum LocalRpcError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("failed to connect to the debugger service: {0}")]
    RemoteConnect(String),
    #[error("failed to serve the debugger service: {0}")]
    Serve(String),
    #[error(
        "the service was started by an older dbgjs build that uses a legacy transport; \
         stop it with that build or end its process"
    )]
    LegacyEndpoint,
    #[error("local service does not expose required LinkRPC interface '{0}'")]
    InterfaceMissing(String),
    #[error(
        "LinkRPC interface '{interface_id}' hash mismatch: service has {actual}, client expects {expected}"
    )]
    InterfaceHashMismatch {
        interface_id: String,
        expected: String,
        actual: String,
    },
    #[error(
        "spawned service {executable} exposes incompatible LinkRPC interface '{interface_id}' \
         (service has {actual}, client expects {expected}); rebuild it with \
         `cargo build --bin dbgjs-service`"
    )]
    SpawnedServiceInterfaceMismatch {
        executable: String,
        interface_id: String,
        expected: String,
        actual: String,
    },
    #[error(
        "spawned service {executable} is missing required LinkRPC interface '{interface_id}'; \
         rebuild it with `cargo build --bin dbgjs-service`"
    )]
    SpawnedServiceInterfaceMissing {
        executable: String,
        interface_id: String,
    },
    #[error("service endpoint changed owner from process {expected} to {actual}")]
    EndpointOwnerChanged { expected: u32, actual: u32 },
    #[error("failed to spawn {executable}: {source}")]
    Spawn {
        executable: PathBuf,
        source: std::io::Error,
    },
    #[error("service did not become ready before timeout")]
    StartupTimeout {
        last_error: Option<Box<LocalRpcError>>,
    },
    #[error("timed out waiting for another CLI to start the service")]
    StartupLockTimeout,
    #[error("service failed during startup: {0}")]
    StartupFailed(String),
    #[error("service RPC failed: {0}")]
    Rpc(String),
    #[error("failed to generate authentication token: {0}")]
    Random(String),
    #[error(transparent)]
    Persistence(#[from] crate::service::debugger_service::ServicePersistenceError),
    #[error("local RPC is unsupported on this platform")]
    UnsupportedPlatform,
    #[error("no temporary directory can hold a Unix socket path within platform limits")]
    UnixSocketPathTooLong,
}

impl LocalRpcError {
    pub(super) fn is_stale_endpoint(&self) -> bool {
        matches!(self, Self::Io(error)
            if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkrpc::prelude::{CallCtx, JsonRpcError, RegisterOptions, link_rpc_interface};
    use linkrpc_tokio::start_endpoint;

    #[link_rpc_interface(id = "dev.dbgjs.cdp-debugger")]
    trait LegacyLifecycleApi {
        async fn service_info() -> Result<service_api::ServiceInfo, JsonRpcError>;
        async fn shutdown() -> Result<bool, JsonRpcError>;
    }

    struct LegacyLifecycle;

    #[async_trait::async_trait]
    impl LegacyLifecycleApi for LegacyLifecycle {
        async fn service_info(
            &self,
            _ctx: &CallCtx,
        ) -> Result<service_api::ServiceInfo, JsonRpcError> {
            Ok(service_api::ServiceInfo {
                process_id: std::process::id(),
                agent_instance_id: "legacy".into(),
            })
        }

        async fn shutdown(&self, _ctx: &CallCtx) -> Result<bool, JsonRpcError> {
            Ok(true)
        }
    }

    /// Listen with only the lifecycle facet registered, in the current or a legacy schema.
    async fn serve_lifecycle_only(current_schema: bool) -> StartedEndpoint {
        let endpoint = local_listen_endpoint().unwrap();
        prepare_unix_listener_directory(Some(&endpoint)).unwrap();
        start_endpoint(
            EndpointOptions {
                endpoint: Some(endpoint),
                token: Some("test".into()),
                ..EndpointOptions::default()
            },
            move |peer| async move {
                let definition = if current_schema {
                    service_api::service_api::interface()
                } else {
                    legacy_lifecycle_api::interface()
                };
                peer.connection().register(
                    Arc::new(definition),
                    Arc::new(LegacyLifecycleApiServer::new(Arc::new(LegacyLifecycle))),
                    RegisterOptions::default(),
                )?;
                peer.connection().enable_reflection();
                Ok::<_, BoxError>(())
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn service_validation_checks_facets_beyond_lifecycle() {
        let host = serve_lifecycle_only(true).await;
        let result = connect_endpoint(host.endpoint(), Some("test".into()), "").await;
        assert!(matches!(
            result,
            Err(LocalRpcError::InterfaceMissing(id)) if id == service_api::context_api::interface().id()
        ));
    }

    #[tokio::test]
    async fn service_lifecycle_keeps_old_daemon_shutdown_compatible() {
        let host = serve_lifecycle_only(false).await;
        assert!(matches!(
            connect_endpoint(host.endpoint(), Some("test".into()), "").await,
            Err(LocalRpcError::InterfaceHashMismatch { interface_id, .. })
                if interface_id == service_api::service_api::interface().id()
        ));
        let connection = open_connection(host.endpoint(), Some("test".into()))
            .await
            .unwrap();
        let run = connection.clone();
        tokio::spawn(async move { run.run().await });
        let client = DbgServiceClient::new(connection);
        assert_eq!(
            client
                .service
                .service_info()
                .await
                .unwrap()
                .agent_instance_id,
            "legacy"
        );
        assert!(client.service.shutdown().await.unwrap());
    }

    #[test]
    fn endpoint_tokens_are_split_off_and_other_parameters_kept() {
        assert_eq!(
            split_endpoint_token("ws://h:1/p?token=a%2Bb"),
            ("ws://h:1/p".to_owned(), Some("a+b".to_owned()))
        );
        assert_eq!(
            split_endpoint_token("cmd-stdio:?argv=x&token=t&argv=y"),
            ("cmd-stdio:?argv=x&argv=y".to_owned(), Some("t".to_owned()))
        );
        assert_eq!(
            split_endpoint_token("unix:/s.sock"),
            ("unix:/s.sock".to_owned(), None)
        );
    }

    #[test]
    fn endpoint_files_of_older_builds_are_read_as_legacy() {
        let legacy: LocalServiceEndpoint = serde_json::from_value(serde_json::json!({
            "processId": 1,
            "transport": { "kind": "namedPipe", "pipe_name": r"\\.\pipe\dbgjs-x" },
            "token": "t",
        }))
        .unwrap();
        assert_eq!(
            legacy.address,
            LocalServiceAddress::Legacy {
                transport: LegacyTransportEndpoint::NamedPipe {
                    pipe_name: r"\\.\pipe\dbgjs-x".into()
                }
            }
        );
        let current = LocalServiceEndpoint {
            process_id: 1,
            address: LocalServiceAddress::Endpoint {
                endpoint: "npipe://./pipe/dbgjs-x".into(),
            },
            token: "t".into(),
            description: None,
        };
        assert_eq!(
            serde_json::to_value(&current).unwrap(),
            serde_json::json!({ "processId": 1, "endpoint": "npipe://./pipe/dbgjs-x", "token": "t" })
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_directory_setup_preserves_existing_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = env::temp_dir().join(format!(
            "dbgjs-directory-permissions-{}-{}",
            std::process::id(),
            random_token().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(!ensure_private_directory(&root).unwrap());
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let created = root.join("created");
        assert!(ensure_private_directory(&created).unwrap());
        assert_eq!(
            fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn spawned_service_mismatch_reports_the_rebuild_command() {
        let error = LocalRpcError::SpawnedServiceInterfaceMismatch {
            executable: "target/debug/dbgjs-service".to_owned(),
            interface_id: "debugger".to_owned(),
            expected: "new".to_owned(),
            actual: "old".to_owned(),
        };

        let message = error.to_string();
        assert!(message.contains("target/debug/dbgjs-service"));
        assert!(message.contains("service has old, client expects new"));
        assert!(message.contains("cargo build --bin dbgjs-service"));
    }

    // The service shares the runtime; give it its own threads, as in production.
    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_listener_requires_its_token_and_serves_one_shared_service() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint_file = directory.path().join("endpoint.json");
        let server = tokio::spawn(serve(ServeOptions {
            endpoint: Some("listen:ws://0.0.0.0:0".into()),
            token: Some("ws-secret".into()),
            service_id: Some("shared/dbgjs".into()),
            contexts_file: directory.path().join("contexts.json"),
            endpoint_file: Some(endpoint_file.clone()),
        }));
        let endpoint = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(endpoint) = read_endpoint(&endpoint_file) {
                    break endpoint;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let LocalServiceAddress::Endpoint { endpoint: uri } = &endpoint.address else {
            panic!("expected an endpoint URI");
        };
        assert!(uri.starts_with("ws://127.0.0.1:"), "{uri}");
        assert_eq!(endpoint.token, "ws-secret");

        let wrong = RemoteServiceEndpoint {
            endpoint: format!("{uri}?token=wrong"),
            service_id: None,
            token: None,
        };
        assert!(connect_remote(&wrong).await.is_err());
        let root = connect_remote(&RemoteServiceEndpoint {
            endpoint: format!("{uri}?token=ws-secret"),
            service_id: None,
            token: None,
        })
        .await
        .unwrap();
        root.contexts
            .put_context("shared".into(), service_api::ContextKind::Named, None)
            .await
            .unwrap();
        let mounted = connect_remote(&RemoteServiceEndpoint {
            endpoint: uri.clone(),
            service_id: Some("shared/dbgjs".into()),
            token: Some("ws-secret".into()),
        })
        .await
        .unwrap();
        assert!(mounted.contexts.get_context("shared".into()).await.is_ok());

        assert!(mounted.service.shutdown().await.unwrap());
        server.await.unwrap().unwrap();
        assert!(!endpoint_file.exists());
    }

    // The service shares the runtime; give it its own threads, as in production.
    #[tokio::test(flavor = "multi_thread")]
    async fn service_facets_share_state_and_route_over_native_local_ipc() {
        let state_file = env::temp_dir().join(format!(
            "dbgjs-local-rpc-{}-{}.json",
            std::process::id(),
            random_token().unwrap()
        ));
        let server_state_file = state_file.clone();
        let server = tokio::spawn(async move {
            serve_local(&server_state_file).await.unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let client = loop {
            if let Ok(client) = connect_existing(&state_file).await {
                break client;
            }
            assert!(Instant::now() < deadline, "service did not become ready");
            sleep(Duration::from_millis(10)).await;
        };
        let LocalServiceAddress::Endpoint { endpoint } = read_endpoint(&state_file).unwrap().address
        else {
            panic!("expected an endpoint URI");
        };
        assert!(
            endpoint.starts_with(if cfg!(windows) { "npipe://" } else { "unix:" }),
            "{endpoint}"
        );

        let created = client
            .contexts
            .put_context(
                "shop".into(),
                crate::api::service_api::ContextKind::Named,
                Some("Shop".into()),
            )
            .await
            .unwrap();
        assert_eq!(created.revision, 1);

        let connection_ref = service_api::ConnectionRef {
            context_id: "shop".into(),
            connection_id: "server".into(),
        };
        let server_connection = client
            .contexts
            .put_connection(connection_ref.clone(), "ws://127.0.0.1:9229".into())
            .await
            .unwrap();
        assert_eq!(server_connection.connections.len(), 1);
        let browser_connection = client
            .contexts
            .put_connection(
                service_api::ConnectionRef {
                    context_id: "shop".into(),
                    connection_id: "browser".into(),
                },
                "ws://127.0.0.1:9222".into(),
            )
            .await
            .unwrap();
        assert_eq!(
            browser_connection
                .connections
                .iter()
                .map(|connection| connection.id.as_str())
                .collect::<Vec<_>>(),
            vec!["browser", "server"]
        );

        let with_breakpoint = client
            .contexts
            .put_breakpoint(
                "shop".into(),
                "shared-validation".into(),
                "file:///workspace/shared/validation.ts".into(),
                41,
                1,
            )
            .await
            .unwrap();
        assert_eq!(with_breakpoint.breakpoints.len(), 1);
        assert_eq!(
            with_breakpoint.breakpoints[0].status,
            crate::api::service_api::BreakpointStatus::Pending
        );

        assert_eq!(
            client.service.service_info().await.unwrap().process_id,
            std::process::id()
        );
        let formatting = client
            .sources
            .set_source_formatting("shop".into(), service_api::SourceFormattingMode::On)
            .await
            .unwrap();
        assert_eq!(
            client
                .contexts
                .get_context("shop".into())
                .await
                .unwrap()
                .source_formatting,
            formatting,
        );
        assert!(
            client
                .captures
                .list_captures("shop".into())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!client.relay.close_relay("missing".into()).await.unwrap());

        let target_ref = service_api::TargetRef {
            connection: connection_ref,
            target_id: "missing".into(),
        };
        assert!(matches!(
            client
                .targets
                .get_target(target_ref.clone())
                .await
                .unwrap_err(),
            service_api::TargetError::TargetSelectorNotFound { selector } if selector == "missing"
        ));
        assert!(matches!(
            client.coverage.start_coverage(target_ref.clone()).await.unwrap_err(),
            service_api::CoverageError::TargetSelectorNotFound { selector } if selector == "missing"
        ));
        assert!(matches!(
            client.cpu.start_cpu_profile(target_ref.clone(), None).await.unwrap_err(),
            service_api::CpuProfilerError::TargetSelectorNotFound { selector } if selector == "missing"
        ));
        assert!(matches!(
            client.heap.get_heap_snapshot_progress(target_ref.clone()).await.unwrap_err(),
            service_api::HeapProfilerError::TargetSelectorNotFound { selector } if selector == "missing"
        ));
        let errors = [
            client
                .cdp
                .raw_cdp_request(
                    target_ref.clone(),
                    "Runtime.evaluate".into(),
                    serde_json::json!({"expression": "1"}),
                    true,
                )
                .await
                .unwrap_err(),
            client
                .browser
                .click_target(target_ref.clone(), "button".into())
                .await
                .unwrap_err(),
        ];
        for error in errors {
            let linkrpc::prelude::RpcCallError::Remote(error) = error else {
                panic!("expected remote error, got {error:?}");
            };
            assert_eq!(error.code, 1);
            assert_eq!(
                error.message,
                "target selector 'missing' did not match a discovered target; target discovery may be incomplete"
            );
            assert_eq!(error.data.unwrap()["type"], "TargetSelectorNotFound");
        }

        assert!(client.service.shutdown().await.unwrap());
        server.await.unwrap();
        assert!(!state_file.exists());
        let _ = fs::remove_file(persistent_state_file(&state_file));
    }
}
