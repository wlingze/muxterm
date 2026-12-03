//! Muxterm product composition root.
//!
//! `Muxterm` owns the cross-domain state needed by one product session.  The
//! C ABI keeps a raw pointer to this value for compatibility, but the handle
//! is no longer the owner of a single runtime: it owns Catalog, Projects,
//! WorkspacePool and Activity-facing attention state together.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::{c_char, CString};
use std::ptr;
use std::sync::Arc;

use crate::activity::attention::signal::AttentionSignal;
use crate::activity::{ActivityContext, ActivityState};
use crate::catalog::{ResolveError, ResolvedTarget};
use crate::config::SettingsService;
use crate::projects::ProjectsService;
use crate::protocol::candidate::{OpenRequest, ResolveIntent};
use crate::protocol::state::{PaneAgentInfo, StateChange};
use crate::runtime::registry::RuntimeRegistry;
use crate::runtime::{
    runtime_supports_channels, ControlEvent, RenderEvent, Runtime, RuntimeBatch, RuntimeSignal,
};
use crate::workspace::TemplateRegistry;
use crate::workspace::Workspace;
use crate::workspace::WorkspacePool;
use crate::workspace::WorkspaceSpec;

use crate::activity::record::ActivityEvent;
use crate::protocol::ffi::callbacks::FfiCallbacks;
use crate::protocol::ffi::types::CLayoutNode;
use crate::transport::registry::{ConnectionRegistry, TransportRegistry};
use crate::transport::TcpPortForward;

type PendingAttentionUpdate = (
    u32,
    Vec<AttentionSignal>,
    String,
    u64,
    Option<String>,
    Option<crate::activity::attention::screen::ScreenSnapshot>,
);

#[derive(Debug, Clone, Copy)]
enum CommandActivityPhase {
    Start,
    Done(Option<u8>),
}

type PendingCommandActivity = (u32, Option<String>, CommandActivityPhase);

/// One product session composed from Core domains.
///
/// The fields remain crate-visible while the FFI function modules are being
/// migrated to service methods.  Frontends never receive this Rust object;
/// they use the public FFI facade and its safe client wrapper.
type PendingSshPortForward = std::sync::mpsc::Receiver<Result<Box<dyn TcpPortForward>, String>>;

pub(crate) enum SshPortScanEvent {
    BrowserHost(Result<String, String>),
    Ports(Result<Vec<u16>, String>),
}

pub struct Muxterm {
    /// Catalog: provider/discovery/resolution services.
    pub(crate) catalog: crate::catalog::Catalog,
    /// Runtime provider registry owned by this product session.
    pub(crate) runtime_registry: Arc<RuntimeRegistry>,
    /// Transport provider registry owned by this product session.
    pub(crate) transport_registry: Arc<TransportRegistry>,
    /// Reusable target connections owned by the product session.
    pub(crate) connections: ConnectionRegistry,
    /// Create-time workspace templates projected from Config.
    pub(crate) templates: TemplateRegistry,
    /// The single live WorkspacePool owned by the product session.
    ///
    /// The product root owns the live runtime instances and the reusable
    /// target connections used to construct them.
    pub(crate) pool: WorkspacePool,
    /// User-requested SSH forwards, scoped to the Workspace that started them.
    pub(crate) ssh_port_forwards:
        HashMap<(crate::protocol::WorkspaceId, u16), Box<dyn TcpPortForward>>,
    /// SSH process startup runs away from the UI/FFI owner thread.
    pub(crate) pending_ssh_port_forwards:
        HashMap<(crate::protocol::WorkspaceId, u16), PendingSshPortForward>,
    pub(crate) ssh_port_forward_errors: HashMap<(crate::protocol::WorkspaceId, u16), String>,
    /// Remote listening ports loaded on demand for the SSH port picker.
    pub(crate) ssh_machine_ports: HashMap<crate::protocol::WorkspaceId, BTreeSet<u16>>,
    pub(crate) ssh_browser_hosts: HashMap<crate::protocol::WorkspaceId, Result<String, String>>,
    pub(crate) pending_ssh_port_scans:
        HashMap<crate::protocol::WorkspaceId, std::sync::mpsc::Receiver<SshPortScanEvent>>,
    pub(crate) ssh_port_scan_errors: HashMap<crate::protocol::WorkspaceId, String>,
    /// 本机 TCP 监听端口 → pane/tab 归属（进程树）+ 其余本机端口。
    pub(crate) workspace_ports: HashMap<crate::protocol::WorkspaceId, crate::ports::PortScan>,
    /// 端口扫描在后台线程跑（lsof/ps 不能占 UI 线程）。
    pub(crate) pending_port_scans: HashMap<
        crate::protocol::WorkspaceId,
        std::sync::mpsc::Receiver<Result<crate::ports::PortScan, String>>,
    >,
    /// 用户手动添加的端口转发（会话级）：listener 在本机，目标 127.0.0.1:port。
    pub(crate) manual_port_forwards:
        HashMap<(crate::protocol::WorkspaceId, u16), crate::forward::ManualForward>,
    /// 上次扫描起点，节流用（lsof 在 macOS 上约 50ms）。
    pub(crate) port_scan_at: HashMap<crate::protocol::WorkspaceId, std::time::Instant>,
    pub(crate) port_scan_errors: HashMap<crate::protocol::WorkspaceId, String>,
    /// Core-owned Project records projected from the same SettingsService.
    pub(crate) projects: ProjectsService,
    /// Synchronous executor used by the C ABI boundary.
    pub(crate) rt: tokio::runtime::Runtime,
    pub(crate) callbacks: FfiCallbacks,
    /// Cross-workspace attention aggregation; Activity will own this later.
    pub(crate) activity: ActivityState,
    /// Core-owned configuration service shared by adapters.
    pub(crate) settings: SettingsService,
    /// 工作区 attach 频率：面板排序的唯一数据源（所有前端共享）。
    pub(crate) usage: crate::projects::AttachHistory,
    /// 使用历史的落盘位置；`None` = 只保留在内存（测试 / 无配置目录）。
    pub(crate) usage_path: Option<std::path::PathBuf>,
    /// C buffers whose pointers remain valid until the next poll/query.
    pub(crate) event_data: Vec<Vec<u8>>,
    pub(crate) event_names: Vec<CString>,
    pub(crate) tab_names: Vec<CString>,
    pub(crate) pane_names: Vec<CString>,
    pub(crate) layout_nodes: Vec<CLayoutNode>,
    /// Lane-separated batches waiting for the legacy C ABI conversion.
    pub(crate) deferred_batches: VecDeque<(crate::protocol::WorkspaceId, RuntimeBatch)>,
    /// Product Activity lane events waiting for the Activity FFI poll.
    pub(crate) deferred_activity_events: VecDeque<(crate::protocol::WorkspaceId, ActivityEvent)>,
    pub(crate) workspace_ids: Vec<CString>,
    pub(crate) pending_open: Option<crate::protocol::ffi::functions::open_async::PendingOpen>,
    pub(crate) pending_image_paste: Option<crate::clipboard::PendingImagePaste>,
    /// 客户端自更新：检查发布、下载校验、一键安装。
    pub(crate) updater: crate::update::UpdateService,
    /// 设置页版本切换：列表、指定版本安装、重启。
    pub(crate) version_switcher: crate::update::VersionService,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SshPortSnapshot {
    pub remote_port: u16,
    pub local_port: Option<u16>,
    pub lan_access_enabled: bool,
    pub pending: bool,
    pub error: Option<String>,
    pub discovered: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SshPortListing {
    pub ports: Vec<SshPortSnapshot>,
    pub scan_pending: bool,
    pub scan_error: Option<String>,
    pub remote_host: Option<String>,
    pub remote_host_error: Option<String>,
}

/// 一条手动端口转发的前端视图。
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ManualForwardView {
    pub target_port: u16,
    /// 真实监听端口（永远是临时端口，转发到 `target_port`）。
    pub local_port: u16,
    pub bind: &'static str,
    pub url: String,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkspacePortListing {
    pub ports: Vec<crate::ports::PanePort>,
    /// 归属不到本 workspace 的本机监听端口（面板的「本机」区）。
    pub machine: Vec<crate::ports::MachinePort>,
    pub forwards: Vec<ManualForwardView>,
    pub pending: bool,
    pub error: Option<String>,
}

impl Muxterm {
    /// Construct a Runtime through the product composition root.
    ///
    /// Catalog provides only the registered provider view; this entry point
    /// owns the provider lookup and connection-backed Runtime construction.
    pub fn new_runtime(
        catalog: &crate::catalog::Catalog,
        connections: &mut ConnectionRegistry,
        spec: &WorkspaceSpec,
    ) -> anyhow::Result<Box<dyn Runtime>> {
        let runtime_registry = catalog.runtime_registry();
        let transport_registry = catalog.transport_registry();
        Self::new_runtime_parts(
            runtime_registry.as_ref(),
            transport_registry.as_ref(),
            connections,
            spec,
        )
    }

    pub(crate) fn pool(&self) -> &WorkspacePool {
        &self.pool
    }

    pub(crate) fn pool_mut(&mut self) -> &mut WorkspacePool {
        &mut self.pool
    }

    /// 记一次 attach：面板「最近使用」排序由 Core 统一记账。
    ///
    /// 身份键与 Quick Panel 去重同源（`ResolvedTargetDescriptor::identity_key`），
    /// 同时存产品 id / canonical id / project id，前端不需要重算身份。
    pub(crate) fn record_attach(&mut self, id: &crate::protocol::WorkspaceId) {
        let Some(workspace) = self.pool.get(id) else {
            return;
        };
        let Some(resolved) = workspace.resolved_target() else {
            return;
        };
        let identity = resolved.canonical.identity_key();
        let project_id = resolved
            .spec
            .provenance
            .as_ref()
            .and_then(|provenance| provenance.project_id.as_ref())
            .map(|project_id| project_id.as_str().to_string());
        let target_workspace_id = resolved.canonical.workspace_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        // 保留天数来自 `[quick_panel].attach_history_days`（Core 配置的唯一来源）。
        let retain_days = self
            .settings
            .document()
            .config
            .quick_panel
            .attach_history_days;
        self.usage.record(
            &identity,
            Some(&id.as_str()),
            target_workspace_id.as_deref(),
            project_id.as_deref(),
            now,
        );
        self.usage.prune(retain_days, now);
        if let Some(path) = &self.usage_path {
            if let Err(error) = self.usage.save(path) {
                tracing::warn!(
                    target = "muxterm::usage",
                    "写 attach 历史失败（不影响使用）: {error}"
                );
            }
        }
    }

    /// FFI 快照：排序后的 attach 历史。
    pub(crate) fn workspace_usage_json(&self) -> serde_json::Value {
        self.usage.json()
    }

    pub(crate) fn projects(&self) -> &ProjectsService {
        &self.projects
    }

    pub(crate) fn projects_mut(&mut self) -> &mut ProjectsService {
        &mut self.projects
    }

    /// Resolve and open a product workspace through the single live pool.
    ///
    /// The provider lookup stays in Catalog, while pool insertion and
    /// template application belong to the composition root that owns the
    /// runtime instances.
    pub(crate) async fn open_spec(
        &mut self,
        spec: &WorkspaceSpec,
    ) -> anyhow::Result<&mut Workspace> {
        Self::open_spec_parts(
            &self.runtime_registry,
            &self.transport_registry,
            &mut self.connections,
            &self.templates,
            &mut self.pool,
            spec,
        )
        .await
    }

    /// Open using explicitly split owner fields. The FFI boundary uses this
    /// form so its Tokio runtime can be borrowed independently from Catalog
    /// and the live pool.
    pub(crate) async fn open_spec_parts<'a>(
        runtime_registry: &RuntimeRegistry,
        transport_registry: &TransportRegistry,
        connections: &'a mut ConnectionRegistry,
        templates: &TemplateRegistry,
        pool: &'a mut WorkspacePool,
        spec: &WorkspaceSpec,
    ) -> anyhow::Result<&'a mut Workspace> {
        let workspace_id = spec.id();
        let should_apply_template = pool.get(&workspace_id).is_none() && spec.create;
        let template = spec
            .template
            .as_ref()
            .and_then(|name| templates.get(name))
            .cloned();
        let runtime =
            Self::new_runtime_parts(runtime_registry, transport_registry, connections, spec)?;
        let workspace = pool
            .open_spec_with_runtime(spec, runtime)
            .await
            .map_err(|error| runtime_open_error(spec, error))?;
        if should_apply_template {
            if let Some(template) = template {
                workspace.start_template(template)?;
            }
        }
        Ok(workspace)
    }

    /// Construct a Runtime from Catalog's provider view. The live Runtime is
    /// owned by the product pool, while the reusable target connection stays
    /// owned by this composition root.
    pub(crate) fn new_runtime_parts(
        runtime_registry: &RuntimeRegistry,
        transport_registry: &TransportRegistry,
        connections: &mut ConnectionRegistry,
        spec: &WorkspaceSpec,
    ) -> anyhow::Result<Box<dyn Runtime>> {
        let runtime_id = spec.runtime.as_str();
        let transport_id = spec.transport.as_str();
        let provider =
            runtime_registry
                .get(runtime_id)
                .ok_or_else(|| ResolveError::UnknownRuntime {
                    id: runtime_id.to_string(),
                })?;
        let transport =
            transport_registry
                .get(transport_id)
                .ok_or_else(|| ResolveError::UnknownTransport {
                    id: transport_id.to_string(),
                })?;
        let required = provider.channel_requirements().to_vec();
        let supported = transport.supported_channels().to_vec();
        if !runtime_supports_channels(provider, &supported) {
            return Err(ResolveError::IncompatibleChannels {
                runtime_id: runtime_id.to_string(),
                transport_id: transport_id.to_string(),
                required,
                supported,
            }
            .into());
        }
        let target = spec.alias.as_deref().unwrap_or("");
        let connection = if let Some(existing) = connections.get(transport_id, target) {
            existing
        } else {
            connections
                .acquire(transport_id, target, || transport.connect(target))
                .map_err(|error| ResolveError::TargetConnection {
                    transport_id: transport_id.to_string(),
                    target: target.to_string(),
                    message: format!("{error:#}"),
                })?
        };
        provider
            .new_instance(Arc::clone(&connection), &spec.runtime_spec())
            .map_err(|error| ResolveError::RuntimeOpen {
                runtime_id: runtime_id.to_string(),
                transport_id: transport_id.to_string(),
                target: target.to_string(),
                message: format!("{error:#}"),
            })
            .map_err(Into::into)
    }

    /// Open a resolver result and retain its canonical descriptor in Core.
    pub(crate) async fn open_resolved(
        &mut self,
        resolved: ResolvedTarget,
    ) -> anyhow::Result<&mut Workspace> {
        Self::open_resolved_parts(
            &self.runtime_registry,
            &self.transport_registry,
            &mut self.connections,
            &self.templates,
            &mut self.pool,
            resolved,
        )
        .await
    }

    /// Open a resolved target using explicitly split owner fields.
    pub(crate) async fn open_resolved_parts<'a>(
        runtime_registry: &RuntimeRegistry,
        transport_registry: &TransportRegistry,
        connections: &'a mut ConnectionRegistry,
        templates: &TemplateRegistry,
        pool: &'a mut WorkspacePool,
        resolved: ResolvedTarget,
    ) -> anyhow::Result<&'a mut Workspace> {
        let workspace_id = resolved.workspace_id();
        if let Some(existing) = pool.get(&workspace_id) {
            if existing.resolved_target().map(|r| &r.spec) == Some(&resolved.spec) {
                return Ok(pool.get_mut(&workspace_id).expect("刚查过必须存在"));
            }
            anyhow::bail!(
                "identity key 撞到已打开 WorkspaceId {}（spec 不一致）",
                workspace_id
            );
        }
        let spec = resolved.spec.clone();
        let canonical = resolved.canonical.clone();
        let workspace = Self::open_spec_parts(
            runtime_registry,
            transport_registry,
            connections,
            templates,
            pool,
            &spec,
        )
        .await?;
        workspace.set_resolved_target(ResolvedTarget { canonical, spec });
        Ok(workspace)
    }

    /// Create a native Runtime worktree and open the resulting Workspace in
    /// the product-owned pool. This keeps live-workspace orchestration on the
    /// composition root's product path.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_native_worktree_with_pool(
        runtime_registry: &RuntimeRegistry,
        transport_registry: &TransportRegistry,
        connections: &mut ConnectionRegistry,
        templates: &TemplateRegistry,
        pool: &mut WorkspacePool,
        source: &crate::protocol::WorkspaceId,
        worktree: &crate::runtime::WorktreeCreateSpec,
        provenance: Option<crate::workspace::WorkspaceProvenance>,
        template: Option<crate::workspace::TemplateName>,
    ) -> anyhow::Result<crate::protocol::WorkspaceId> {
        let mut spec = {
            let workspace = pool
                .get(source)
                .ok_or_else(|| anyhow::anyhow!("workspace {source} 不在池里"))?;
            if !workspace
                .runtime()
                .support()
                .contains(&crate::runtime::RuntimeCapability::WorktreeCreate)
            {
                anyhow::bail!("runtime 不支持 native WorktreeCreate");
            }
            WorkspaceSpec::from_runtime_spec(workspace.runtime().create_worktree_spec(worktree)?)
        };
        spec.provenance = provenance.clone();
        spec.template = template;
        let workspace_id = spec.id();
        let should_apply_template = pool.get(&workspace_id).is_none() && spec.create;
        let template_record = spec
            .template
            .as_ref()
            .and_then(|name| templates.get(name))
            .cloned();
        let runtime =
            Self::new_runtime_parts(runtime_registry, transport_registry, connections, &spec)?;
        let workspace = pool.open_spec_with_runtime(&spec, runtime).await?;
        workspace.set_provenance(provenance);
        if should_apply_template {
            if let Some(template) = template_record {
                workspace.start_template(template)?;
            }
        }
        Ok(workspace_id)
    }

    /// Resolve a product open request using recent descriptors from the live
    /// pool, without making Catalog own or borrow that pool.
    pub(crate) fn resolve_open_request(
        &mut self,
        request: &OpenRequest,
    ) -> Result<ResolvedTarget, crate::catalog::ResolveError> {
        let recent: Vec<ResolvedTarget> = self
            .pool
            .list()
            .into_iter()
            .filter_map(|workspace| workspace.resolved_target().cloned())
            .collect();
        self.catalog.resolve_open_request_with_recent(
            &mut self.connections,
            request,
            self.projects.list_projects(),
            &recent,
        )
    }

    /// Resolve and open a compatibility TargetConfig without exposing a spec
    /// to the frontend caller.
    pub(crate) async fn open_target(
        &mut self,
        config: &crate::projects::TargetConfig,
        intent: ResolveIntent,
    ) -> anyhow::Result<&mut Workspace> {
        let resolved = self
            .catalog
            .resolve_target(&mut self.connections, config, intent)?;
        self.open_resolved(resolved).await
    }

    pub(crate) fn active_workspace(&self) -> Option<&Workspace> {
        self.pool().active()
    }

    pub(crate) fn active_workspace_mut(&mut self) -> Option<&mut Workspace> {
        self.pool_mut().active_mut()
    }

    /// Start a forward for a port previously detected in this SSH Workspace.
    /// The OpenSSH process is started on a worker thread so the frontend event
    /// pump never waits for authentication or local bind retries.
    pub(crate) fn forward_ssh_port(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        remote_port: u16,
        allow_lan: bool,
    ) -> anyhow::Result<()> {
        self.start_ssh_forward(workspace_id, remote_port, allow_lan, true)
    }

    /// Start a forward for a port the user typed. Unlike [`Self::forward_ssh_port`]
    /// the port does not have to appear in the pane output or the remote
    /// listener scan first: a manual `ssh -L` works for any remote service.
    pub(crate) fn forward_ssh_manual_port(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        remote_port: u16,
        allow_lan: bool,
    ) -> anyhow::Result<()> {
        self.start_ssh_forward(workspace_id, remote_port, allow_lan, false)
    }

    fn start_ssh_forward(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        remote_port: u16,
        allow_lan: bool,
        require_discovered: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(remote_port != 0, "port must be between 1 and 65535");
        let key = (workspace_id.clone(), remote_port);
        self.poll_ssh_port_forwards(workspace_id);
        if self
            .ssh_port_forwards
            .get(&key)
            .is_some_and(|forward| forward.lan_access_enabled() == allow_lan)
            || self.pending_ssh_port_forwards.contains_key(&key)
        {
            return Ok(());
        }
        // Changing the bind scope replaces the old listener before starting
        // the new SSH process, so a port is never exposed in both modes.
        self.ssh_port_forwards.remove(&key);

        let (alias, discovered_in_workspace) = {
            let workspace = self
                .pool
                .get(workspace_id)
                .ok_or_else(|| anyhow::anyhow!("workspace does not exist"))?;
            if workspace_id.transport != "ssh" {
                anyhow::bail!("SSH application port forwarding is unavailable for this workspace");
            }
            let alias = workspace
                .resolved_target()
                .and_then(|resolved| resolved.spec.alias.clone())
                .or_else(|| workspace_id.alias.clone())
                .ok_or_else(|| anyhow::anyhow!("SSH workspace has no host alias"))?;
            (alias, workspace.ssh_ports().contains(&remote_port))
        };
        if require_discovered {
            let machine_port = self
                .ssh_machine_ports
                .get(workspace_id)
                .is_some_and(|ports| ports.contains(&remote_port));
            anyhow::ensure!(
                discovered_in_workspace || machine_port,
                "remote port {remote_port} was not found on this SSH target"
            );
        }
        let connection = self
            .connections
            .get("ssh", &alias)
            .ok_or_else(|| anyhow::anyhow!("SSH target connection is unavailable"))?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name(format!("muxterm-ssh-forward-{remote_port}"))
            .spawn(move || {
                let result = connection
                    .open_tcp_forward_with_access(remote_port, allow_lan)
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            })?;
        self.ssh_port_forward_errors.remove(&key);
        self.pending_ssh_port_forwards.insert(key, receiver);
        Ok(())
    }

    /// Refresh the SSH target's TCP listeners away from the frontend thread.
    pub(crate) fn refresh_ssh_ports(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
    ) -> anyhow::Result<()> {
        self.poll_ssh_port_scans(workspace_id);
        if self.pending_ssh_port_scans.contains_key(workspace_id)
            || self.ssh_machine_ports.contains_key(workspace_id)
            || self.ssh_port_scan_errors.contains_key(workspace_id)
        {
            return Ok(());
        }

        let alias = {
            let workspace = self
                .pool
                .get(workspace_id)
                .ok_or_else(|| anyhow::anyhow!("workspace does not exist"))?;
            if workspace_id.transport != "ssh" {
                anyhow::bail!("SSH port listing is unavailable for this workspace");
            }
            workspace
                .resolved_target()
                .and_then(|resolved| resolved.spec.alias.clone())
                .or_else(|| workspace_id.alias.clone())
                .ok_or_else(|| anyhow::anyhow!("SSH workspace has no host alias"))?
        };
        let connection = self
            .connections
            .get("ssh", &alias)
            .ok_or_else(|| anyhow::anyhow!("SSH target connection is unavailable"))?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("muxterm-ssh-port-scan".into())
            .spawn(move || {
                let host = connection
                    .tcp_browser_host()
                    .map_err(|error| error.to_string());
                if sender.send(SshPortScanEvent::BrowserHost(host)).is_err() {
                    return;
                }
                let result = connection
                    .list_tcp_listener_ports()
                    .map_err(|error| error.to_string());
                let _ = sender.send(SshPortScanEvent::Ports(result));
            })?;
        self.ssh_port_scan_errors.remove(workspace_id);
        self.pending_ssh_port_scans
            .insert(workspace_id.clone(), receiver);
        Ok(())
    }

    /// Return workspace-advertised and machine-listened ports with forwarding state.
    pub(crate) fn ssh_port_snapshot(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
    ) -> anyhow::Result<SshPortListing> {
        self.poll_ssh_port_scans(workspace_id);
        self.poll_ssh_port_forwards(workspace_id);
        let (discovered, ignored) = {
            let workspace = self
                .pool
                .get(workspace_id)
                .ok_or_else(|| anyhow::anyhow!("workspace does not exist"))?;
            let discovered: BTreeSet<_> = workspace.ssh_ports().into_iter().collect();
            let ignored = self
                .ssh_machine_ports
                .get(workspace_id)
                .into_iter()
                .flatten()
                .filter(|port| workspace.is_ssh_port_ignored(**port))
                .copied()
                .collect::<BTreeSet<_>>();
            (discovered, ignored)
        };
        let mut ports = discovered.clone();
        if let Some(machine_ports) = self.ssh_machine_ports.get(workspace_id) {
            ports.extend(machine_ports.difference(&ignored).copied());
        }
        for (id, remote_port) in self
            .ssh_port_forwards
            .keys()
            .chain(self.pending_ssh_port_forwards.keys())
        {
            if id == workspace_id {
                ports.insert(*remote_port);
            }
        }
        let ports = ports
            .into_iter()
            .map(|remote_port| {
                let key = (workspace_id.clone(), remote_port);
                SshPortSnapshot {
                    remote_port,
                    local_port: self
                        .ssh_port_forwards
                        .get(&key)
                        .map(|forward| forward.local_port()),
                    lan_access_enabled: self
                        .ssh_port_forwards
                        .get(&key)
                        .is_some_and(|forward| forward.lan_access_enabled()),
                    pending: self.pending_ssh_port_forwards.contains_key(&key),
                    error: self.ssh_port_forward_errors.get(&key).cloned(),
                    discovered: discovered.contains(&remote_port),
                }
            })
            .collect();
        Ok(SshPortListing {
            ports,
            scan_pending: self.pending_ssh_port_scans.contains_key(workspace_id),
            scan_error: self.ssh_port_scan_errors.get(workspace_id).cloned(),
            remote_host: self
                .ssh_browser_hosts
                .get(workspace_id)
                .and_then(|host| host.as_ref().ok())
                .cloned(),
            remote_host_error: self
                .ssh_browser_hosts
                .get(workspace_id)
                .and_then(|host| host.as_ref().err())
                .cloned(),
        })
    }

    pub(crate) fn ignore_ssh_port(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        remote_port: u16,
    ) -> bool {
        let ignored = self
            .pool
            .get_mut(workspace_id)
            .is_some_and(|workspace| workspace.ignore_ssh_port(remote_port));
        if ignored {
            self.stop_ssh_port_forward(workspace_id, remote_port);
        }
        ignored
    }

    pub(crate) fn stop_ssh_port_forward(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        remote_port: u16,
    ) -> bool {
        let key = (workspace_id.clone(), remote_port);
        self.ssh_port_forward_errors.remove(&key);
        self.pending_ssh_port_forwards.remove(&key);
        self.ssh_port_forwards.remove(&key).is_some()
    }

    pub(crate) fn close_workspace(&mut self, workspace_id: &crate::protocol::WorkspaceId) -> bool {
        self.ssh_port_forwards
            .retain(|(id, _), _| id != workspace_id);
        self.pending_ssh_port_forwards
            .retain(|(id, _), _| id != workspace_id);
        self.ssh_port_forward_errors
            .retain(|(id, _), _| id != workspace_id);
        self.ssh_machine_ports.remove(workspace_id);
        self.ssh_browser_hosts.remove(workspace_id);
        self.pending_ssh_port_scans.remove(workspace_id);
        self.ssh_port_scan_errors.remove(workspace_id);
        self.workspace_ports.remove(workspace_id);
        self.pending_port_scans.remove(workspace_id);
        self.port_scan_at.remove(workspace_id);
        self.port_scan_errors.remove(workspace_id);
        self.manual_port_forwards
            .retain(|(id, _), _| id != workspace_id);
        self.pool.close(workspace_id)
    }

    fn poll_ssh_port_scans(&mut self, workspace_id: &crate::protocol::WorkspaceId) {
        loop {
            let result = match self.pending_ssh_port_scans.get(workspace_id) {
                Some(receiver) => match receiver.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(SshPortScanEvent::Ports(Err(
                            "SSH port scan worker stopped unexpectedly".to_string(),
                        )))
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                },
                None => None,
            };
            let Some(result) = result else { return };
            let result = match result {
                SshPortScanEvent::BrowserHost(host) => {
                    self.ssh_browser_hosts.insert(workspace_id.clone(), host);
                    continue;
                }
                SshPortScanEvent::Ports(result) => result,
            };
            self.pending_ssh_port_scans.remove(workspace_id);
            match result {
                Ok(ports) => {
                    self.ssh_machine_ports
                        .insert(workspace_id.clone(), ports.into_iter().collect());
                    self.ssh_port_scan_errors.remove(workspace_id);
                }
                Err(error) => {
                    self.ssh_port_scan_errors
                        .insert(workspace_id.clone(), error);
                }
            }
            return;
        }
    }

    fn poll_ssh_port_forwards(&mut self, workspace_id: &crate::protocol::WorkspaceId) {
        let keys: Vec<_> = self
            .pending_ssh_port_forwards
            .keys()
            .filter(|(id, _)| id == workspace_id)
            .cloned()
            .collect();
        for key in keys {
            let result = match self.pending_ssh_port_forwards.get(&key) {
                Some(receiver) => match receiver.try_recv() {
                    Ok(result) => Some(result),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(Err("SSH forwarding worker stopped unexpectedly".to_string()))
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                },
                None => None,
            };
            let Some(result) = result else { continue };
            self.pending_ssh_port_forwards.remove(&key);
            match result {
                Ok(forward) => {
                    self.ssh_port_forward_errors.remove(&key);
                    self.ssh_port_forwards.insert(key, forward);
                }
                Err(error) => {
                    self.ssh_port_forward_errors.insert(key, error);
                }
            }
        }
    }

    /// 刷新 workspace 的端口快照（进程树归属）。
    ///
    /// 扫描在后台线程跑（`lsof`/`ps` 各一条命令），UI 线程只取缓存。
    /// 2s 节流：短时间内重复调用不会重复 fork。
    pub(crate) fn refresh_workspace_ports(&mut self, workspace_id: &crate::protocol::WorkspaceId) {
        self.poll_port_scan(workspace_id);
        if self.pending_port_scans.contains_key(workspace_id) {
            return;
        }
        if self
            .port_scan_at
            .get(workspace_id)
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2))
        {
            return;
        }
        let Some(workspace) = self.pool.get(workspace_id) else {
            return;
        };
        // 端口归属靠本机进程树：SSH workspace 的 pid 是远端进程，这里没有可扫描的东西。
        if workspace_id.transport == "ssh" {
            self.workspace_ports.remove(workspace_id);
            self.port_scan_errors.remove(workspace_id);
            return;
        }
        // 归属靠 pane 根进程；归属不到不代表没有端口 —— 面板还有「本机」区，
        // 所以 roots 为空也照扫，只是 attributed 会是空的。
        let roots = workspace.runtime().pane_process_roots();
        let (sender, receiver) = std::sync::mpsc::channel();
        self.port_scan_at
            .insert(workspace_id.clone(), std::time::Instant::now());
        self.pending_port_scans
            .insert(workspace_id.clone(), receiver);
        std::thread::Builder::new()
            .name("muxterm-port-scan".into())
            .spawn(move || {
                let result = crate::os::local_port_snapshot()
                    .map(|snapshot| {
                        crate::ports::scan_ports(&snapshot.listeners, &snapshot.parents, &roots)
                    })
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            })
            .ok();
    }

    fn poll_port_scan(&mut self, workspace_id: &crate::protocol::WorkspaceId) {
        let result = match self.pending_port_scans.get(workspace_id) {
            Some(receiver) => match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("port scan worker stopped unexpectedly".to_string()))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            },
            None => None,
        };
        let Some(result) = result else { return };
        self.pending_port_scans.remove(workspace_id);
        match result {
            Ok(ports) => {
                self.workspace_ports.insert(workspace_id.clone(), ports);
                self.port_scan_errors.remove(workspace_id);
            }
            Err(error) => {
                self.port_scan_errors.insert(workspace_id.clone(), error);
            }
        }
    }

    /// 当前缓存的端口（不做扫描）。`pending` 表示后台扫描还在跑。
    pub(crate) fn workspace_port_snapshot(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
    ) -> WorkspacePortListing {
        self.poll_port_scan(workspace_id);
        let scan = self
            .workspace_ports
            .get(workspace_id)
            .cloned()
            .unwrap_or_default();
        let mut forwards: Vec<ManualForwardView> = self
            .manual_port_forwards
            .iter()
            .filter(|((id, _), _)| id == workspace_id)
            .map(|((_, target_port), forward)| ManualForwardView {
                target_port: *target_port,
                local_port: forward.local_port(),
                bind: forward.scope().as_str(),
                url: forward.url(),
            })
            .collect();
        forwards.sort_by_key(|forward| forward.target_port);
        // 转发自己的 listener 不要在本机区再列一遍：那一条属于上面的「转发」段，
        // 混进「本机」会让用户以为机器上还有一个叫 muxterm 的服务。
        let forward_ports: std::collections::HashSet<u16> =
            forwards.iter().map(|forward| forward.local_port).collect();
        WorkspacePortListing {
            pending: self.pending_port_scans.contains_key(workspace_id),
            error: self.port_scan_errors.get(workspace_id).cloned(),
            ports: scan.attributed,
            machine: scan
                .machine
                .into_iter()
                .filter(|port| !forward_ports.contains(&port.port))
                .collect(),
            forwards,
        }
    }

    /// 手动端口转发（会话级）：本机 listener → `127.0.0.1:target_port`。
    ///
    /// 只做本机：SSH workspace 的端口在远端，本机 listener 转发不到，
    /// 那是 `forward_ssh_port` 的职责（它走 SSH 通道）。这里明确拒绝，
    /// 免得用户在面板里以为自己「绑出来了」。
    pub(crate) fn start_manual_port_forward(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        target_port: u16,
        allow_lan: bool,
    ) -> anyhow::Result<u16> {
        anyhow::ensure!(target_port != 0, "port must be between 1 and 65535");
        self.pool
            .get(workspace_id)
            .ok_or_else(|| anyhow::anyhow!("workspace does not exist"))?;
        anyhow::ensure!(
            workspace_id.transport != "ssh",
            "manual port forwarding is not available for SSH workspaces yet"
        );
        let scope = crate::forward::BindScope::from_lan(allow_lan);
        let key = (workspace_id.clone(), target_port);
        if let Some(existing) = self.manual_port_forwards.get(&key) {
            if existing.scope() == scope {
                return Ok(existing.local_port());
            }
            // 换绑定范围要换 listener：先关掉旧的，端口不会同时在两种范围暴露。
            self.manual_port_forwards.remove(&key);
        }
        let forward = crate::forward::ManualForward::start(target_port, scope)?;
        let local_port = forward.local_port();
        self.manual_port_forwards.insert(key, forward);
        Ok(local_port)
    }

    /// 关掉一条手动转发；没有这条时返回 false。
    pub(crate) fn stop_manual_port_forward(
        &mut self,
        workspace_id: &crate::protocol::WorkspaceId,
        target_port: u16,
    ) -> bool {
        self.manual_port_forwards
            .remove(&(workspace_id.clone(), target_port))
            .is_some()
    }

    pub(crate) fn clear_event_bufs(&mut self) {
        self.event_data.clear();
        self.event_names.clear();
    }

    pub(crate) fn push_name(&mut self, value: &str) -> *const c_char {
        match CString::new(value) {
            Ok(value) => {
                self.event_names.push(value);
                self.event_names.last().unwrap().as_ptr()
            }
            Err(_) => ptr::null(),
        }
    }

    pub(crate) fn push_data(&mut self, data: &[u8]) -> (*const u8, usize) {
        self.event_data.push(data.to_vec());
        let value = self.event_data.last().unwrap();
        (value.as_ptr(), value.len())
    }

    pub(crate) fn push_workspace_id(&mut self, value: &str) -> *const c_char {
        match CString::new(value) {
            Ok(value) => {
                self.workspace_ids.push(value);
                self.workspace_ids.last().unwrap().as_ptr()
            }
            Err(_) => ptr::null(),
        }
    }

    #[cfg(test)]
    pub(crate) fn defer_event(
        &mut self,
        workspace_id: crate::protocol::WorkspaceId,
        event: StateChange,
    ) {
        if should_export_state_change(&event) {
            self.defer_batch(workspace_id, RuntimeBatch::from(event));
        }
    }

    pub(crate) fn defer_batch(
        &mut self,
        workspace_id: crate::protocol::WorkspaceId,
        mut batch: RuntimeBatch,
    ) {
        // PaneIndexSnapshot is consumed by Core's Index and must never cross
        // the frontend Surface/FFI boundary. Keep the other lanes intact
        // until the C ABI adapter serializes one legacy event at a time.
        batch
            .render
            .retain(|event| !matches!(event, RenderEvent::PaneIndexSnapshot { .. }));
        if !batch.is_empty() {
            self.deferred_batches.push_back((workspace_id, batch));
        }
    }

    /// Convert only the batches selected for one legacy C ABI poll.
    ///
    /// The public C ABI remains a mixed `StateChange` stream so Swift and
    /// existing `ffi_client` callers stay source-compatible. Core production
    /// paths keep `RuntimeBatch` until a later ABI revision. Product order is
    /// still topology → activity → frame → output via `into_state_changes`.
    ///
    /// `workspace_id = Some(id)` selects the active workspace for
    /// `muxterm_poll_events`; `None` drains all workspaces for the
    /// workspace-tagged poll. A partially consumed batch is requeued at the
    /// same position so `max_count` never drops the remaining lane events.
    pub(crate) fn take_deferred_events(
        &mut self,
        workspace_id: Option<&crate::protocol::WorkspaceId>,
        max_count: usize,
    ) -> Vec<(crate::protocol::WorkspaceId, StateChange)> {
        if max_count == 0 {
            return Vec::new();
        }

        let mut ready = Vec::new();
        let mut kept = VecDeque::new();
        for (id, batch) in self.deferred_batches.drain(..) {
            let selected = workspace_id.is_none_or(|wanted| wanted == &id);
            if !selected || ready.len() >= max_count {
                kept.push_back((id, batch));
                continue;
            }

            let events = batch.into_state_changes();
            let remaining = max_count - ready.len();
            let split = remaining.min(events.len());
            ready.extend(
                events[..split]
                    .iter()
                    .cloned()
                    .map(|event| (id.clone(), event)),
            );
            if split < events.len() {
                kept.push_back((
                    id,
                    RuntimeBatch::from_state_changes(events[split..].iter().cloned()),
                ));
            }
        }
        self.deferred_batches = kept;
        ready
    }

    /// Apply one lane-separated runtime batch to the cross-workspace Activity projection.
    pub(crate) fn apply_attention_for_batch(
        &mut self,
        ws_id: &crate::protocol::WorkspaceId,
        batch: &RuntimeBatch,
    ) {
        let _timing = crate::performance::ATTENTION.enter();
        let indexed_panes = self
            .pool_mut()
            .get_mut(ws_id)
            .map(Workspace::take_indexed_panes)
            .unwrap_or_default();
        let mut pending: Vec<PendingAttentionUpdate> = Vec::new();
        let mut pending_agents: Vec<(u32, Option<PaneAgentInfo>)> = Vec::new();
        let mut pending_commands: Vec<PendingCommandActivity> = Vec::new();
        let mut pending_program_status = Vec::new();
        let mut removed_panes = Vec::new();
        let mut attention_panes = Vec::new();
        let ws_name = ws_id.replica_id();
        // 先应用进程事实，再决定哪些 pane 要分类。进程事件自身也必须触发
        // 分类：attach 首屏可能早于订阅，不能等下一条终端输出才发现 working。
        let mut candidate_panes = Vec::new();
        for event in &batch.signals {
            let (pane, name, authoritative) = match event {
                RuntimeSignal::PaneAgentChanged { pane, agent, .. } => {
                    let name = agent.as_deref().and_then(|agent| {
                        [
                            agent.name.as_deref(),
                            agent.kind.as_deref(),
                            agent.display_name.as_deref(),
                        ]
                        .into_iter()
                        .flatten()
                        .find(|name| !name.trim().is_empty())
                        .map(str::to_string)
                    });
                    (*pane, name, true)
                }
                RuntimeSignal::StatusBarSubscription {
                    name,
                    value,
                    pane: Some(pane),
                } if name == "muxterm.pane-cmd" => {
                    (*pane, (!value.is_empty()).then(|| value.clone()), false)
                }
                _ => continue,
            };
            if !self
                .pool()
                .get(ws_id)
                .is_some_and(|ws| ws.state().pane(&pane).is_some())
            {
                continue;
            }
            candidate_panes.push(pane);
            let previous_agent = self.activity.attention.is_tracked_agent(&ws_name, pane.0);
            let observed_executable = name
                .as_deref()
                .and_then(|value| value.split_whitespace().next())
                .unwrap_or("")
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_string();
            if authoritative {
                self.activity
                    .attention
                    .set_agent_process_name(&ws_name, pane.0, name);
            } else {
                self.activity
                    .attention
                    .set_process_name(&ws_name, pane.0, name);
            }
            let current_agent = self.activity.attention.is_tracked_agent(&ws_name, pane.0);
            if previous_agent != current_agent {
                // 只记录身份边沿与可执行名，不记录 argv 中的提示词/用户输入。
                tracing::debug!(target: "muxterm::attention", workspace = %ws_name,
                    pane = pane.0, previous_agent, current_agent, authoritative,
                    executable = %observed_executable, "activity agent identity changed");
            }
        }
        for event in &batch.control {
            if let ControlEvent::PaneTitleChanged { pane, .. } = event {
                candidate_panes.push(*pane);
            }
        }
        candidate_panes.extend(indexed_panes.iter().copied());
        attention_panes.extend(candidate_panes.iter().copied());
        let need_screen: std::collections::HashSet<u32> = candidate_panes
            .iter()
            .map(|pane| pane.0)
            .filter(|pane| self.activity.attention.is_tracked_agent(&ws_name, *pane))
            .collect();
        {
            let Some(ws) = self.pool_mut().get_mut(ws_id) else {
                return;
            };
            for event in &batch.control {
                if let ControlEvent::PaneClosed { pane } = event {
                    removed_panes.push(pane.0);
                }
            }
            for event in &batch.signals {
                match event {
                    RuntimeSignal::PaneAgentChanged { pane, agent, .. } => {
                        pending_agents.push((pane.0, agent.as_deref().cloned()));
                    }
                    RuntimeSignal::StatusBarSubscription { .. } => {}
                }
            }
            attention_panes.sort_unstable_by_key(|pane| pane.0);
            attention_panes.dedup();
            for pane in attention_panes {
                if ws.state().pane(&pane).is_none() {
                    continue;
                }
                let signals = ws.take_attention_signals(pane);
                if let Some(program) = ws.pane_program_status_snapshot(pane) {
                    pending_program_status.push((pane.0, program));
                }
                let (last_line, seq) = ws.pane_last_line_seq(pane);
                // 屏幕快照只给已跟踪的 agent：给每个 PaneOutput 都跑
                // visible_snapshot 会在 Cursor 洪峰时把 EventPump（常在主线程）
                // 打满。普通命令不需要屏幕规则。
                let screen = if need_screen.contains(&pane.0) {
                    Some(ws.pane_screen_snapshot(pane))
                } else {
                    None
                };
                let command_name = ws
                    .pane_command_marks(pane)
                    .last()
                    .map(|mark| mark.command.clone());
                let command_started = signals
                    .iter()
                    .any(|signal| matches!(signal, AttentionSignal::CommandStart));
                if command_started {
                    pending_commands.push((
                        pane.0,
                        command_name.clone(),
                        CommandActivityPhase::Start,
                    ));
                }
                for exit_code in signals.iter().filter_map(|signal| match signal {
                    AttentionSignal::CommandDone { exit_code } => Some(*exit_code),
                    _ => None,
                }) {
                    pending_commands.push((
                        pane.0,
                        command_name.clone(),
                        CommandActivityPhase::Done(exit_code),
                    ));
                }
                let command_hint = (command_started
                    && !signals
                        .iter()
                        .any(|signal| matches!(signal, AttentionSignal::CommandDone { .. })))
                .then_some(command_name)
                .flatten();
                pending.push((pane.0, signals, last_line, seq, command_hint, screen));
            }
        }
        for (pane, agent) in pending_agents {
            if let Some(context) = self.activity_context(ws_id, pane) {
                let event = self.activity.apply_agent_signal(context, agent.as_ref());
                self.push_activity_event(ws_id.clone(), event);
            }
        }
        for (pane, name, phase) in pending_commands {
            if let Some(context) = self.activity_context(ws_id, pane) {
                let event = match phase {
                    CommandActivityPhase::Start => self.activity.apply_command_start(context, name),
                    CommandActivityPhase::Done(exit_code) => {
                        self.activity.apply_command_done(context, name, exit_code)
                    }
                };
                self.push_activity_event(ws_id.clone(), event);
            }
        }
        for (pane, signals, last_line, seq, command, screen) in pending {
            if let Some(command) = command {
                self.activity
                    .attention
                    .set_command_name(&ws_name, pane, command);
            }
            self.activity.attention.apply_with_screen(
                &ws_name,
                pane,
                &signals,
                &last_line,
                seq,
                screen.as_ref(),
            );
        }
        let now = std::time::Instant::now();
        for (pane, program) in pending_program_status {
            let error = self
                .activity
                .attention
                .apply_program_status(&ws_name, pane, &program, now);
            if error {
                let events = self
                    .activity
                    .fail_program_records(ws_id, crate::protocol::PaneId(pane));
                for event in events {
                    self.push_activity_event(ws_id.clone(), event);
                }
            }
        }
        for pane in removed_panes {
            self.activity.attention.remove_pane(&ws_name, pane);
            if let Some(event) = self
                .activity
                .remove_agent(ws_id, crate::protocol::PaneId(pane))
            {
                self.deferred_activity_events
                    .push_back((ws_id.clone(), event));
            }
        }
    }

    fn push_activity_event(
        &mut self,
        workspace_id: crate::protocol::WorkspaceId,
        event: ActivityEvent,
    ) {
        self.deferred_activity_events
            .push_back((workspace_id, event));
        for eviction in self.activity.records.evict_terminal_overflow() {
            self.deferred_activity_events.push_back(eviction);
        }
    }

    /// Compatibility adapter for callers that still provide the mixed event enum.
    #[cfg(test)]
    pub(crate) fn apply_attention_for_events(
        &mut self,
        ws_id: &crate::protocol::WorkspaceId,
        events: &[StateChange],
    ) {
        let batch = RuntimeBatch::from_state_changes(events.iter().cloned());
        self.apply_attention_for_batch(ws_id, &batch);
    }

    fn activity_context(
        &self,
        ws_id: &crate::protocol::WorkspaceId,
        pane: u32,
    ) -> Option<ActivityContext> {
        let workspace = self.pool().get(ws_id)?;
        let pane_id = crate::protocol::PaneId(pane);
        let tab = workspace
            .state()
            .pane(&pane_id)
            .map(|info| info.tab)
            .unwrap_or(crate::protocol::TabId(0));
        Some(ActivityContext {
            workspace: ws_id.clone(),
            pane: pane_id,
            tab,
            workspace_name: workspace.name().to_string(),
            runtime_name: workspace.state().workspace_runtime().to_string(),
            transport_name: ws_id.transport.clone(),
        })
    }

    pub(crate) fn take_activity_events(
        &mut self,
    ) -> Vec<(crate::protocol::WorkspaceId, ActivityEvent)> {
        self.deferred_activity_events.drain(..).collect()
    }
}

fn runtime_open_error(spec: &WorkspaceSpec, error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(ResolveError::RuntimeOpen {
        runtime_id: spec.runtime.clone(),
        transport_id: spec.transport.clone(),
        target: spec.alias.clone().unwrap_or_default(),
        message: format!("{error:#}"),
    })
}

#[cfg(test)]
pub(crate) fn should_export_state_change(event: &StateChange) -> bool {
    !matches!(event, StateChange::PaneIndexSnapshot { .. })
}
