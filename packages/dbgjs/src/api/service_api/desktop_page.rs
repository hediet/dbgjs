use super::*;

/// A page served as a remote desktop (RFB, framed like `linkrpc.desktop.hub.v1`), independent of
/// the service that provides it. Pages are named by provider-defined JSON references: clients
/// pass them through from links or from `list` without interpreting them, so a viewer works with
/// every provider (dbgjs, the secure browser service, ...).
#[link_rpc_interface(id = "linkrpc.desktop.page")]
pub trait DesktopPageApi {
    /// The pages the provider can show, with their references. A provider that cannot enumerate
    /// its pages fails with `METHOD_NOT_FOUND`; clients then ask for a reference instead.
    async fn list() -> Result<DesktopPageList, JsonRpcError>;

    /// The page's title and the canonical reference `target` resolved to, which keeps naming the
    /// same page (e.g. a title reference resolves to the page's IDs).
    async fn info(target: serde_json::Value) -> Result<DesktopPageInfo, JsonRpcError>;

    /// Serves the page as an RFB 3.8 desktop, with the same stream protocol as
    /// `dev.dbgjs.desktop.attach`: `ready` before data, base64 data messages of at most 16384
    /// bytes, 262144 bytes of initial credit per direction, the client's viewport over the
    /// stream, and `visibility` when the browser hides or shows the page. Ends when the caller
    /// cancels or ends its input stream.
    #[input_stream(DesktopClientMessage)]
    #[output_stream(DesktopServerMessage)]
    async fn attach(
        target: serde_json::Value,
        options: DesktopOptions,
    ) -> Result<DesktopAttachResult, JsonRpcError>;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPageList {
    pub pages: Vec<DesktopPageEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPageEntry {
    pub title: String,
    /// The page's reference, to pass to `info` and `attach` as it is.
    pub target: serde_json::Value,
    /// Where the page belongs, for grouping in a picker (e.g. an app or a browser window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// More about the page, e.g. its URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPageInfo {
    pub title: String,
    pub available: bool,
    pub protocol: DesktopProtocol,
    /// The canonical reference of the page `target` resolved to.
    pub target: serde_json::Value,
}

/// The references dbgjs accepts in `linkrpc.desktop.page`: a machine target or window title
/// (as in `dev.dbgjs.desktop`), or a target of one of the service's contexts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum DbgjsDesktopPageRef {
    Machine(MachineTargetRef),
    Context(TargetRef),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbgjs_page_refs_name_machine_targets_windows_and_context_targets() {
        let parse = |json: serde_json::Value| serde_json::from_value::<DbgjsDesktopPageRef>(json);
        assert_eq!(
            parse(serde_json::json!({ "rootPid": 42, "targetId": "renderer-1" })).unwrap(),
            DbgjsDesktopPageRef::Machine(MachineTargetRef::Target(MachineTarget {
                root_pid: 42,
                target_id: "renderer-1".into(),
            })),
        );
        assert_eq!(
            parse(serde_json::json!({ "window": "Agents" })).unwrap(),
            DbgjsDesktopPageRef::Machine(MachineTargetRef::Window(MachineWindowRef { window: "Agents".into() })),
        );
        assert_eq!(
            parse(serde_json::json!({
                "connection": { "contextId": "bank", "connectionId": "win" },
                "targetId": "7E7B",
            }))
            .unwrap(),
            DbgjsDesktopPageRef::Context(TargetRef {
                connection: ConnectionRef { context_id: "bank".into(), connection_id: "win".into() },
                target_id: "7E7B".into(),
            }),
        );
        assert!(parse(serde_json::json!({ "targetId": "7E7B" })).is_err());
        assert!(parse(serde_json::json!("Agents")).is_err());
    }
}
