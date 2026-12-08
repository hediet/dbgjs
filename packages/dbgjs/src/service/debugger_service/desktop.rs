use super::*;
use crate::api::service_api::{
    ConnectionStatus, ContextKind, ContextSnapshot, DesktopApi, DesktopAttachResult, DesktopClientMessage, DesktopInfo,
    DesktopOptions, DesktopProtocol, DesktopServerMessage, IdleTimeout, MachineTarget, MachineTargetRef, MutationOptions,
    ProcessRootKind, ServiceApi,
};
use crate::debugger::cdp_runtime::RawCdpTarget;
use linkrpc::prelude::StreamReceiver;

/// The service-managed context that holds one process-tree connection per root for machine targets.
const MACHINE_CONTEXT: &str = "dbgjs.machine";
/// How long a newly connected process tree may take to report a requested target.
const MACHINE_TARGET_TIMEOUT: Duration = Duration::from_secs(5);
/// Machine connections close after this long without discovery or an attached desktop.
const MACHINE_IDLE_TIMEOUT_MS: u64 = 10 * 60 * 1000;

/// Serializes setup per root, so concurrent callers do not configure or connect one tree twice.
static MACHINE_SETUP: std::sync::LazyLock<std::sync::Mutex<BTreeMap<u32, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(Default::default);
/// Roots that could not be connected recently (e.g. WebView2 hosts without an inspector), so
/// repeated discovery reports them without spending another connection attempt.
static MACHINE_FAILURES: std::sync::LazyLock<std::sync::Mutex<BTreeMap<u32, (Instant, String)>>> =
    std::sync::LazyLock::new(Default::default);
/// How long a failed connection attempt is reported instead of retried.
const MACHINE_FAILURE_TTL: Duration = Duration::from_secs(60);

/// Serializes creating the machine context itself.
static MACHINE_CONTEXT_SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[async_trait::async_trait]
impl DesktopApi for DebuggerService {
    async fn info(&self, ctx: &CallCtx, target: MachineTargetRef) -> Result<DesktopInfo, JsonRpcError> {
        let (target, _, title) = self.machine_target(ctx, &target).await?;
        Ok(DesktopInfo {
            title,
            available: true,
            protocol: DesktopProtocol::Rfb,
            target,
        })
    }

    async fn attach(
        &self,
        ctx: &CallCtx,
        target: MachineTargetRef,
        options: DesktopOptions,
        mut input: StreamReceiver<DesktopClientMessage>,
        output: StreamSender<DesktopServerMessage>,
    ) -> Result<DesktopAttachResult, JsonRpcError> {
        let (_, target_ref, title) = self.machine_target(ctx, &target).await?;
        let _activity = self.connection_activity(&target_ref.connection).await;
        let page = self.open_raw_target(&target_ref).await?;
        let result = crate::desktop::serve(page.target.clone(), title, options, &mut input, output, ctx.cancelled()).await;
        page.close().await;
        result
    }
}

/// A CDP session a desktop opened for itself; [`RawTargetSession::close`] detaches it.
struct RawTargetSession {
    target: RawCdpTarget,
    capability: Arc<dyn DebugCapability>,
    handle: DebugSessionHandle,
}

impl RawTargetSession {
    async fn close(self) {
        if let Err(error) = self.capability.close(&self.handle).await {
            eprintln!("failed to close a desktop's CDP session: {error}");
        }
    }
}

impl DebuggerService {
    /// Opens a CDP session to `target_ref` without a target debugger: a desktop only streams
    /// frames and input, and enabling the debugger takes seconds on pages with thousands of
    /// scripts (e.g. Code OSS dev builds).
    async fn open_raw_target(&self, target_ref: &TargetRef) -> Result<RawTargetSession, JsonRpcError> {
        let ConnectionRef { context_id, connection_id } = &target_ref.connection;
        let target_id = self.resolve_target_id(context_id, connection_id, &target_ref.target_id).await?;
        let (_, capability) =
            connected_target_debug_capability(&*self.state.lock().await, context_id, connection_id, &target_id)?;
        let handle = capability
            .open(DebugOpenRequest { pause_on_start: false, steal_existing_owner: false })
            .await
            .map_err(|error| direct_attachment_error(error.to_string(), false))?;
        match capability.take_session(&handle) {
            Ok(session) => Ok(RawTargetSession { target: session.into_raw_target(), capability, handle }),
            Err(error) => {
                let _ = capability.close(&handle).await;
                Err(internal_error(error.to_string()))
            }
        }
    }
}

impl DebuggerService {
    /// Connects `root_pid`'s process tree in the machine context unless it is connected; returns
    /// whether this call connected it.
    pub(super) async fn ensure_machine_connection(&self, ctx: &CallCtx, root_pid: u32) -> Result<bool, JsonRpcError> {
        let context = self.machine_context(ctx).await?;
        let root_setup = MACHINE_SETUP.lock().unwrap().entry(root_pid).or_default().clone();
        let _setup = root_setup.lock().await;
        let connection = machine_connection(root_pid);
        let context = match ContextApi::get_context(self, ctx, MACHINE_CONTEXT.to_owned()).await {
            Ok(current) => current,
            Err(_) => context,
        };
        let existing = context.connections.iter().find(|candidate| candidate.id == connection.connection_id);
        if matches!(existing.map(|candidate| &candidate.status), Some(ConnectionStatus::Connected { .. })) {
            return Ok(false);
        }
        if let Some((failed_at, message)) = MACHINE_FAILURES.lock().unwrap().get(&root_pid)
            && failed_at.elapsed() < MACHINE_FAILURE_TTL
        {
            return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, message.clone()));
        }
        let configuration = ConnectionConfiguration::ProcessTree { root_pid };
        if existing.map(|candidate| &candidate.configuration) != Some(&configuration) {
            ContextApi::put_connection(self, ctx, connection.clone(), configuration).await?;
        }
        let context = ContextApi::connect_connection(self, ctx, connection.clone()).await?;
        match context
            .connections
            .iter()
            .find(|candidate| candidate.id == connection.connection_id)
            .map(|candidate| &candidate.status)
        {
            Some(ConnectionStatus::Failed { message }) => {
                let message = format!("cannot connect to process tree {root_pid}: {message}");
                MACHINE_FAILURES.lock().unwrap().insert(root_pid, (Instant::now(), message.clone()));
                // Process IDs are not reused soon, so a failed root's entry would only accumulate.
                let _ = ContextApi::delete_connection(self, ctx, connection, MutationOptions::default()).await;
                Err(JsonRpcError::new(error_codes::INVALID_PARAMS, message))
            }
            _ => {
                MACHINE_FAILURES.lock().unwrap().remove(&root_pid);
                Ok(true)
            }
        }
    }

    async fn machine_context(&self, ctx: &CallCtx) -> Result<ContextSnapshot, JsonRpcError> {
        let _setup = MACHINE_CONTEXT_SETUP.lock().await;
        if let Ok(context) = ContextApi::get_context(self, ctx, MACHINE_CONTEXT.to_owned()).await {
            if matches!(context.idle_timeout, IdleTimeout::Infinite) {
                return ContextApi::set_context_idle_timeout(
                    self,
                    ctx,
                    MACHINE_CONTEXT.to_owned(),
                    IdleTimeout::After { milliseconds: MACHINE_IDLE_TIMEOUT_MS },
                ).await;
            }
            return Ok(context);
        }
        ContextApi::put_context(
            self,
            ctx,
            MACHINE_CONTEXT.to_owned(),
            ContextKind::Named,
            Some("Machine targets (dbgjs desktops and discovery)".to_owned()),
        ).await?;
        ContextApi::set_context_idle_timeout(
            self,
            ctx,
            MACHINE_CONTEXT.to_owned(),
            IdleTimeout::After { milliseconds: MACHINE_IDLE_TIMEOUT_MS },
        ).await
    }

    /// Resolves `target` to a target of the machine context, connecting its process tree if
    /// needed, and returns the resolved target and its title.
    pub(super) async fn machine_target(
        &self,
        ctx: &CallCtx,
        target: &MachineTargetRef,
    ) -> Result<(MachineTarget, TargetRef, String), JsonRpcError> {
        let target = match target {
            MachineTargetRef::Target(target) => target.clone(),
            MachineTargetRef::Window(window) => self.machine_window(ctx, &window.window).await?,
        };
        self.ensure_machine_connection(ctx, target.root_pid).await?;
        let connection = machine_connection(target.root_pid);
        let deadline = tokio::time::Instant::now() + MACHINE_TARGET_TIMEOUT;
        loop {
            let context = ContextApi::get_context(self, ctx, MACHINE_CONTEXT.to_owned()).await?;
            if let Some(node) = context.target_forest.iter().find(|node| {
                node.connection_id == connection.connection_id && node.target.target_id == target.target_id
            }) {
                let title = node.target.title.clone();
                let target_ref = TargetRef { connection, target_id: target.target_id.clone() };
                return Ok((target, target_ref, title));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, format!(
                    "target '{}' was not found in process tree {}", target.target_id, target.root_pid,
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A page titled `title`: among the machine context's connected process trees, else the first
    /// one a VS Code, Electron, or browser process-tree discovery finds.
    async fn machine_window(&self, ctx: &CallCtx, title: &str) -> Result<MachineTarget, JsonRpcError> {
        if let Ok(context) = ContextApi::get_context(self, ctx, MACHINE_CONTEXT.to_owned()).await {
            let connected = context
                .connections
                .iter()
                .filter(|connection| matches!(connection.status, ConnectionStatus::Connected { .. }))
                .filter_map(|connection| match connection.configuration {
                    ConnectionConfiguration::ProcessTree { root_pid } => Some((connection.id.as_str(), root_pid)),
                    _ => None,
                })
                .collect::<BTreeMap<_, _>>();
            if let Some(found) = context.target_forest.iter().find_map(|node| {
                let root_pid = *connected.get(node.connection_id.as_str())?;
                is_window(&node.target.target_type, &node.target.title, title).then(|| MachineTarget {
                    root_pid,
                    target_id: node.target.target_id.clone(),
                })
            }) {
                return Ok(found);
            }
        }
        // Each kind is discovered in its own task, and the first one that finds the title answers:
        // a VS Code window does not wait for every Electron app and browser to connect. The other
        // discoveries finish in the background, so later lookups find those trees connected.
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        for root_kind in [ProcessRootKind::Vscode, ProcessRootKind::Electron, ProcessRootKind::Browser] {
            let service = self.clone();
            let sender = sender.clone();
            tokio::spawn(async move {
                let discovered =
                    ServiceApi::discover_process_trees(&service, &CallCtx::default(), Some(root_kind), false, true).await;
                let _ = sender.send(discovered);
            });
        }
        drop(sender);
        let mut failures = Vec::new();
        while let Some(result) = receiver.recv().await {
            match result {
                Ok(trees) => {
                    if let Some(found) = trees.iter().find_map(|tree| {
                        tree.targets.iter().find_map(|target| {
                            is_window(&target.target.target_type, &target.target.title, title).then(|| MachineTarget {
                                root_pid: tree.root_process_id,
                                target_id: target.target.target_id.clone(),
                            })
                        })
                    }) {
                        return Ok(found);
                    }
                }
                Err(error) => failures.push(error.message),
            }
        }
        Err(JsonRpcError::new(
            error_codes::INVALID_PARAMS,
            if failures.is_empty() {
                format!("no page is titled \"{title}\"")
            } else {
                format!("no page is titled \"{title}\"; discovery failed: {}", failures.join("; "))
            },
        ))
    }
}

fn is_window(target_type: &str, title: &str, wanted: &str) -> bool {
    target_type == "page" && title.trim().to_lowercase() == wanted.trim().to_lowercase()
}

fn machine_connection(root_pid: u32) -> ConnectionRef {
    ConnectionRef {
        context_id: MACHINE_CONTEXT.to_owned(),
        connection_id: format!("root-{root_pid}"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::discovery::process_tree_source::ProcessTreeTargetSource;
    use crate::connection::providers::raw_session_tests;
    use crate::service::virtual_browser_root::VirtualBrowserRoot;
    use futures_util::StreamExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::time::{Duration, timeout};
    use tokio_tungstenite::accept_async;

    #[test]
    fn windows_match_page_titles_ignoring_case_and_surrounding_whitespace() {
        assert!(is_window("page", " Agents - Visual Studio Code ", "agents - visual studio code"));
        assert!(is_window("page", "Grüße", "GRÜẞE"));
        assert!(!is_window("worker", "Agents", "Agents"));
        assert!(!is_window("page", "Agents 2", "Agents"));
    }

    #[tokio::test]
    async fn machine_context_migrates_legacy_infinite_idle_timeout() {
        let persistence = std::env::temp_dir().join(format!(
            "dbgjs-machine-context-timeout-{}.json",
            std::process::id()
        ));
        let mut state = ServiceState::default();
        super::super::tests::insert_context_with_targets(&mut state, MACHINE_CONTEXT, []);
        let service = super::super::tests::service_with_state(persistence.clone(), state);

        let snapshot = service.machine_context(&CallCtx::default()).await.unwrap();
        assert_eq!(
            snapshot.idle_timeout,
            IdleTimeout::After {
                milliseconds: MACHINE_IDLE_TIMEOUT_MS,
            }
        );
        let _ = std::fs::remove_file(persistence);
    }

    #[tokio::test]
    async fn closing_browser_endpoint_transitions_machine_connection_out_of_connected() {
        let root_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root_addr = root_listener.local_addr().unwrap();
        let (root_release_tx, root_release_rx) = oneshot::channel::<()>();
        let root_server = tokio::spawn(async move {
            let (stream, _) = root_listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = root_release_rx.await;
            let _ = socket.close(None).await;
        });

        let browser_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let browser_addr = browser_listener.local_addr().unwrap();
        let (browser_close_tx, browser_close_rx) = oneshot::channel::<()>();
        let browser_server = tokio::spawn(async move {
            let (stream, _) = browser_listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = browser_close_rx.await;
            let _ = socket.close(None).await;
            let _ = socket.next().await;
        });

        let (source, events) = ProcessTreeTargetSource::start_for_test(
            34128,
            &format!("ws://{root_addr}"),
            Some(&format!("ws://{browser_addr}/devtools/browser/test")),
        )
        .await
        .unwrap();
        let virtual_root = VirtualBrowserRoot::start(source, events).unwrap();
        let runtime = raw_session_tests::runtime_with_transport(1, virtual_root).await;

        let mut state = ServiceState::default();
        super::super::tests::insert_context_with_targets(
            &mut state,
            MACHINE_CONTEXT,
            [("root-34128", 1, vec![])],
        );
        state.runtimes.insert(
            (MACHINE_CONTEXT.to_owned(), "root-34128".to_owned()),
            runtime.clone(),
        );
        let service = super::super::tests::service_with_state(PathBuf::from("unused"), state);
        service.supervise_runtime(
            MACHINE_CONTEXT.to_owned(),
            "root-34128".to_owned(),
            1,
            1,
            runtime,
        );

        let before = ContextApi::get_context(&service, &CallCtx::default(), MACHINE_CONTEXT.to_owned())
            .await
            .unwrap();
        assert!(matches!(
            before.connections[0].status,
            ConnectionStatus::Connected { .. }
        ));

        let _ = browser_close_tx.send(());
        let after = timeout(Duration::from_secs(2), async {
            loop {
                let snapshot =
                    ContextApi::get_context(&service, &CallCtx::default(), MACHINE_CONTEXT.to_owned())
                        .await
                        .unwrap();
                if !matches!(
                    snapshot.connections[0].status,
                    ConnectionStatus::Connected { .. }
                ) {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("supervise_runtime must transition the connection out of Connected");

        match &after.connections[0].status {
            ConnectionStatus::Failed { message } => {
                assert!(
                    message.contains("browser CDP endpoint closed"),
                    "unexpected failure message: {message}"
                );
            }
            other => panic!("expected Failed status after browser endpoint closed, got {other:?}"),
        }

        let _ = root_release_tx.send(());
        let _ = root_server.await;
        let _ = browser_server.await;
    }
}
