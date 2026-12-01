use super::*;
use crate::api::service_api::{
    DbgjsDesktopPageRef, DesktopAttachResult, DesktopClientMessage, DesktopOptions, DesktopPageApi, DesktopPageEntry,
    DesktopPageInfo, DesktopPageList, DesktopProtocol, DesktopServerMessage, MachineTarget, ProcessRootKind,
};
use linkrpc::prelude::StreamReceiver;

#[async_trait::async_trait]
impl DesktopPageApi for DebuggerService {
    async fn list(&self, _ctx: &CallCtx) -> Result<DesktopPageList, JsonRpcError> {
        let discoveries = [ProcessRootKind::Vscode, ProcessRootKind::Electron, ProcessRootKind::Browser].map(|kind| {
            let service = self.clone();
            async move { ServiceApi::discover_process_trees(&service, &CallCtx::default(), Some(kind), false, true).await }
        });
        let mut pages = Vec::new();
        let mut failures = Vec::new();
        for result in join_all(discoveries).await {
            match result {
                Ok(trees) => {
                    for tree in trees {
                        let group = format!("{} {}", root_kind_label(tree.root_kind), tree.root_process_id);
                        pages.extend(tree.targets.into_iter().filter(|target| target.target.target_type == "page").map(
                            |target| DesktopPageEntry {
                                title: target.target.title,
                                target: to_value(&MachineTarget {
                                    root_pid: tree.root_process_id,
                                    target_id: target.target.target_id,
                                }),
                                group: Some(group.clone()),
                                detail: (!target.target.url.is_empty()).then_some(target.target.url),
                            },
                        ));
                    }
                }
                Err(error) => failures.push(error.message),
            }
        }
        if pages.is_empty() && !failures.is_empty() {
            return Err(JsonRpcError::new(error_codes::INTERNAL_ERROR, format!("discovery failed: {}", failures.join("; "))));
        }
        Ok(DesktopPageList { pages })
    }

    async fn info(&self, ctx: &CallCtx, target: serde_json::Value) -> Result<DesktopPageInfo, JsonRpcError> {
        let (canonical, _, title) = self.desktop_page(ctx, target).await?;
        Ok(DesktopPageInfo { title, available: true, protocol: DesktopProtocol::Rfb, target: canonical })
    }

    async fn attach(
        &self,
        ctx: &CallCtx,
        target: serde_json::Value,
        options: DesktopOptions,
        mut input: StreamReceiver<DesktopClientMessage>,
        output: StreamSender<DesktopServerMessage>,
    ) -> Result<DesktopAttachResult, JsonRpcError> {
        let (_, target_ref, title) = self.desktop_page(ctx, target).await?;
        let _activity = self.connection_activity(&target_ref.connection).await;
        let (debugger, owned) = self.stream_target(&target_ref, "desktop").await?;
        let result = crate::desktop::serve(debugger.clone(), title, options, &mut input, output, ctx.cancelled()).await;
        self.release_stream_target(&target_ref, &debugger, owned).await;
        result
    }
}

impl DebuggerService {
    /// Resolves a `linkrpc.desktop.page` reference to its canonical reference, its target and title.
    async fn desktop_page(
        &self,
        ctx: &CallCtx,
        target: serde_json::Value,
    ) -> Result<(serde_json::Value, TargetRef, String), JsonRpcError> {
        let reference = serde_json::from_value::<DbgjsDesktopPageRef>(target).map_err(|error| {
            JsonRpcError::new(
                error_codes::INVALID_PARAMS,
                format!(
                    "invalid page reference ({error}); dbgjs takes {{ rootPid, targetId }}, {{ window }}, or \
                     {{ connection: {{ contextId, connectionId }}, targetId }}"
                ),
            )
        })?;
        match reference {
            DbgjsDesktopPageRef::Machine(machine) => {
                let (resolved, target_ref, title) = self.machine_target(ctx, &machine).await?;
                Ok((to_value(&resolved), target_ref, title))
            }
            DbgjsDesktopPageRef::Context(target_ref) => {
                let context = ContextApi::get_context(self, ctx, target_ref.connection.context_id.clone()).await?;
                let title = context
                    .target_forest
                    .iter()
                    .find(|node| {
                        node.connection_id == target_ref.connection.connection_id
                            && node.target.target_id == target_ref.target_id
                    })
                    .map(|node| node.target.title.clone())
                    .ok_or_else(|| {
                        JsonRpcError::new(
                            error_codes::INVALID_PARAMS,
                            format!(
                                "target '{}' was not found in connection '{}' of context '{}'",
                                target_ref.target_id, target_ref.connection.connection_id, target_ref.connection.context_id,
                            ),
                        )
                    })?;
                Ok((to_value(&target_ref), target_ref, title))
            }
        }
    }
}

fn to_value(value: &impl Serialize) -> serde_json::Value {
    serde_json::to_value(value).expect("page references serialize to JSON")
}

fn root_kind_label(kind: ProcessRootKind) -> &'static str {
    match kind {
        ProcessRootKind::Vscode => "VS Code",
        ProcessRootKind::Node => "Node.js",
        ProcessRootKind::Electron => "Electron",
        ProcessRootKind::Browser => "Browser",
    }
}
