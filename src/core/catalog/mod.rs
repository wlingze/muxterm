//! Catalog：backend 总状态。FFI 持有这一份。
//!
//! 契约：`docs/CATALOG.md`。施工：`docs/CATALOG-PLAN.md`。
//!
//! `trait Runtime` 只表示已经 attach 的格子。Catalog 保留 provider 视图、
//! Inventory 和 resolver；可复用连接由组合根通过显式 registry 提供。

mod inventory;
mod resolver;

use std::sync::Arc;
use std::thread;

use crate::projects::Project;
use crate::protocol::candidate::{Candidate, CandidateRef, ExistingCandidateRef};
use crate::protocol::WorkspaceId;
use crate::runtime::registry::RuntimeRegistry;
use crate::runtime::runtime_supports_channels;
use crate::transport::registry::ConnectionRegistry;
use crate::transport::registry::TransportRegistry;
use crate::transport::{ChannelKind, TargetConnection};
use crate::workspace::TemplateName;
use crate::workspace::WorkspacePool;

pub use crate::protocol::candidate::ExistingCandidate;
pub use crate::protocol::candidate::{OpenRequest, ResolveIntent};
pub use crate::runtime::{RuntimeInfo, RuntimeProvider};
pub use crate::transport::provider::{TargetInfo, TransportInfo, TransportProvider};
pub use crate::transport::Connect;
#[allow(unused_imports)] // 给 FFI / 测试用的公开类型
pub use inventory::{Inventory, InventorySnapshot, Reach};
pub use resolver::{
    config_to_spec, descriptor_to_spec, NamespaceChoice, ResolveError, ResolveErrorStage,
    ResolvedTarget, ResolvedTargetDescriptor,
};

type DiscoveryJob = (String, Option<Arc<dyn TargetConnection>>, Vec<ChannelKind>);

fn request_template(request: &OpenRequest) -> Result<Option<TemplateName>, resolver::ResolveError> {
    let Some(name) = request.template.as_deref() else {
        return Ok(None);
    };
    TemplateName::try_from(name).map(Some).map_err(|error| {
        resolver::ResolveError::InvalidTemplate {
            name: name.to_owned(),
            reason: error.to_string(),
        }
    })
}

/// 进程内一份 backend 总状态。
pub struct Catalog {
    /// Read-only views of registries owned by the product composition root.
    runtimes: Arc<RuntimeRegistry>,
    transports: Arc<TransportRegistry>,
    inventory: Inventory,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Catalog {
    /// 空 Catalog（测试用）。不注册内置插件。
    pub fn new() -> Self {
        Self {
            runtimes: Arc::new(RuntimeRegistry::new()),
            transports: Arc::new(TransportRegistry::new()),
            inventory: Inventory::new(),
        }
    }

    /// 生产入口：注册内置 Driver / TransportProvider。
    ///
    /// 只注册，不 connect、不探用户默认 herdr.sock。
    pub fn with_builtins() -> Self {
        Self::from_registries(
            Arc::new(RuntimeRegistry::with_builtins()),
            Arc::new(TransportRegistry::with_builtins()),
        )
    }

    /// Build a Catalog view over registries owned by the product root.
    pub(crate) fn from_registries(
        runtimes: Arc<RuntimeRegistry>,
        transports: Arc<TransportRegistry>,
    ) -> Self {
        Self {
            runtimes,
            transports,
            inventory: Inventory::new(),
        }
    }

    /// Clone the runtime registry handle for `Muxterm` ownership.
    pub(crate) fn runtime_registry(&self) -> Arc<RuntimeRegistry> {
        Arc::clone(&self.runtimes)
    }

    /// Clone the transport registry handle for `Muxterm` ownership.
    pub(crate) fn transport_registry(&self) -> Arc<TransportRegistry> {
        Arc::clone(&self.transports)
    }

    /// 注册一个 Runtime 插件。同 id 原地覆盖（保持位置）；新 id 追加到末尾。
    pub fn register_runtime(&mut self, driver: Box<dyn RuntimeProvider>) {
        Arc::get_mut(&mut self.runtimes)
            .expect("Catalog provider registries must be configured before sharing")
            .register(driver);
    }

    /// 注册一个 TransportProvider 插件。同 id 原地覆盖；新 id 追加。
    pub fn register_transport(&mut self, transport: Box<dyn TransportProvider>) {
        Arc::get_mut(&mut self.transports)
            .expect("Catalog provider registries must be configured before sharing")
            .register(transport);
    }

    /// 已注册 Driver 的静态信息（新建项目卡的数据源）。顺序 = 注册顺序。
    pub fn runtime_list(&self) -> Vec<RuntimeInfo> {
        self.runtimes
            .providers()
            .iter()
            .map(|runtime| RuntimeInfo {
                id: runtime.id().to_string(),
                name: runtime.name().to_string(),
                support: runtime.support().to_vec(),
                // Keep this legacy DTO field as a projection for existing
                // clients; the relation itself is channel-based.
                accepted_transports: self
                    .transports
                    .providers()
                    .iter()
                    .filter(|transport| {
                        runtime_supports_channels(runtime.as_ref(), transport.supported_channels())
                    })
                    .map(|transport| transport.id().to_string())
                    .collect(),
            })
            .collect()
    }

    /// 已注册 TransportProvider 的静态信息。顺序 = 注册顺序。
    pub fn transport_list(&self) -> Vec<TransportInfo> {
        self.transports
            .providers()
            .iter()
            .map(|t| t.info())
            .collect()
    }

    pub(crate) fn runtime(&self, id: &str) -> Option<&dyn RuntimeProvider> {
        self.runtimes.get(id)
    }

    fn transport(&self, id: &str) -> Option<&dyn TransportProvider> {
        self.transports.get(id)
    }

    /// 列出某个 TransportProvider 的 target（Local 单例 / SSH hosts）。
    pub fn discover_targets(&self, transport_id: &str) -> anyhow::Result<Vec<TargetInfo>> {
        let t = self
            .transport(transport_id)
            .ok_or_else(|| anyhow::anyhow!("unknown transport '{transport_id}'"))?;
        Ok(t.list_targets()?)
    }

    /// 取出或新建一条可复用管道。同一 `(transport, target)` 返回同一 `Arc`。
    pub fn connect(
        &self,
        connections: &mut ConnectionRegistry,
        transport_id: &str,
        target: &str,
    ) -> anyhow::Result<Arc<dyn TargetConnection>> {
        if let Some(existing) = connections.get(transport_id, target) {
            return Ok(existing);
        }
        let t = self
            .transport(transport_id)
            .ok_or_else(|| anyhow::anyhow!("unknown transport '{transport_id}'"))?;
        let connect = t.connect(target)?;
        Ok(connections.acquire(transport_id, target, || Ok(connect.clone()))?)
    }

    /// 扇出到接受该 transport 的 Driver。单个 Driver 失败则跳过，不让整表失败。
    ///
    /// `transport_id == "all"` 时，对 local 单例 + 每个 SSH target 各扇出一次，
    /// 拼接成一张表（同一 session 经 local 和 ssh-self 出现两行，禁止去重）。
    /// SSH host 最多 4 路并发，慢/死 host 不能把整表拖成串行超时之和。
    pub fn discover_sessions(
        &self,
        connections: &mut ConnectionRegistry,
        transport_id: &str,
        target: &str,
    ) -> anyhow::Result<Vec<ExistingCandidate>> {
        if transport_id == "all" {
            let names = self.all_connect_names();
            let mut jobs: Vec<DiscoveryJob> = Vec::new();
            for (tid, tgt) in names {
                let supported_channels = self
                    .transport(&tid)
                    .map(|transport| transport.supported_channels().to_vec())
                    .unwrap_or_default();
                let connect = self.connect(connections, &tid, &tgt).ok();
                jobs.push((tid, connect, supported_channels));
            }
            let runtimes = self.runtimes.providers();
            let mut out = Vec::new();
            for chunk in jobs.chunks(4) {
                thread::scope(|scope| {
                    let handles: Vec<_> = chunk
                        .iter()
                        .map(|(tid, connect, supported_channels)| {
                            let transport_id = tid.as_str();
                            let connect = connect.clone();
                            let supported_channels = supported_channels.clone();
                            scope.spawn(move || {
                                let Some(connect) = connect else {
                                    return Vec::new();
                                };
                                let mut rows = list_sessions_on_connect(
                                    runtimes,
                                    &supported_channels,
                                    connect.as_ref(),
                                );
                                if transport_id == "local" {
                                    for row in &mut rows {
                                        row.target = "local".to_string();
                                    }
                                }
                                rows
                            })
                        })
                        .collect();
                    for handle in handles {
                        out.append(&mut handle.join().unwrap_or_default());
                    }
                });
            }
            return Ok(out);
        }
        let supported_channels = self
            .transport(transport_id)
            .map(|transport| transport.supported_channels().to_vec())
            .unwrap_or_default();
        let connect = match self.connect(connections, transport_id, target) {
            Ok(c) => c,
            Err(_) => return Ok(Vec::new()),
        };
        Ok(list_sessions_on_connect(
            self.runtimes.providers(),
            &supported_channels,
            connect.as_ref(),
        ))
    }

    /// C9：connect name 表 = local 单例 + 每个 SSH Host alias。
    fn all_connect_names(&self) -> Vec<(String, String)> {
        let mut names = vec![("local".to_string(), "".to_string())];
        if let Some(ssh) = self.transport("ssh") {
            if let Ok(targets) = ssh.list_targets() {
                for t in targets {
                    names.push(("ssh".to_string(), t.id));
                }
            }
        }
        names
    }

    /// Compatibility entry point for legacy TargetConfig callers.
    pub fn resolve_target(
        &self,
        connections: &mut ConnectionRegistry,
        config: &crate::projects::TargetConfig,
        intent: ResolveIntent,
    ) -> Result<ResolvedTarget, resolver::ResolveError> {
        let descriptor = ResolvedTargetDescriptor::from_target_config(config);
        self.resolve_descriptor(connections, &descriptor, intent)
    }

    /// 唯一 resolver descriptor→ResolvedTarget 入口（W6 §11.2）。
    ///
    /// Project/Recent/Existing 三路都走这里；frontend 不得复制第二套。
    /// 只做身份解析（含 Herdr workspace 存在性检查），不建 Runtime。
    fn resolve_descriptor(
        &self,
        connections: &mut ConnectionRegistry,
        descriptor: &ResolvedTargetDescriptor,
        intent: ResolveIntent,
    ) -> Result<ResolvedTarget, resolver::ResolveError> {
        use crate::projects::{TargetRuntime, TargetTransport};

        let identity = descriptor.identity_key();
        match descriptor.runtime {
            TargetRuntime::Herdr => {
                // Herdr：核对 workspace 存在（AttachOnly 无匹配不创建；
                // CreateIfMissing 可按用户请求启动缺失的 SSH server）。
                let transport = match &descriptor.transport {
                    TargetTransport::Local => "local",
                    TargetTransport::Ssh { .. } => "ssh",
                };
                let target = match &descriptor.transport {
                    TargetTransport::Ssh { name } => name.as_str(),
                    TargetTransport::Local => "",
                };
                if self.transport(transport).is_none() {
                    return Err(resolver::ResolveError::UnknownTransport {
                        id: transport.to_string(),
                    });
                }
                if self.runtime("herdr").is_none() {
                    return Err(resolver::ResolveError::UnknownRuntime {
                        id: "herdr".to_string(),
                    });
                }
                let connect = self
                    .connect(connections, transport, target)
                    .map_err(|error| resolver::ResolveError::TargetConnection {
                        transport_id: transport.to_string(),
                        target: target.to_string(),
                        message: format!("{error:#}"),
                    })?;
                let driver = self
                    .runtime("herdr")
                    .expect("刚检查过的 Herdr RuntimeProvider 必须仍在");
                let mut scoped_descriptor = descriptor.clone();
                let namespace = normalized_optional(&scoped_descriptor.session);
                let mut scoped_spec = descriptor_to_spec(&scoped_descriptor).runtime_spec();
                if intent == ResolveIntent::CreateIfMissing {
                    let prepared_socket = driver
                        .prepare_create(connect.as_ref(), &scoped_spec)
                        .map_err(|error| resolver::ResolveError::Discovery {
                            runtime_id: "herdr".to_string(),
                            transport_id: transport.to_string(),
                            target: target.to_string(),
                            message: format!("准备 Herdr session 失败: {error:#}"),
                        })?;
                    if let Some(socket) = prepared_socket {
                        scoped_spec.socket = Some(socket.clone());
                        scoped_descriptor.socket = Some(socket);
                    }
                }
                let candidates = driver
                    .discover_scoped(connect.as_ref(), &scoped_spec)
                    .map_err(|error| resolver::ResolveError::Discovery {
                        runtime_id: "herdr".to_string(),
                        transport_id: transport.to_string(),
                        target: target.to_string(),
                        message: format!("{error:#}"),
                    })?;

                let scoped: Vec<&ExistingCandidate> = candidates
                    .iter()
                    // 未打开的 worktree 不是已存在的 workspace：它只能在
                    // `resolve_existing_candidate` 里按 path 打开，绝不能参与
                    // 「同名候选」匹配。
                    .filter(|candidate| candidate.worktree_path.is_none())
                    .filter(|candidate| {
                        candidate_in_scope(
                            candidate,
                            namespace.as_deref(),
                            scoped_descriptor.socket.as_deref(),
                        )
                    })
                    .collect();

                // exact identity：workspace_id 精确命中。旧配置把 wN 放在
                // path 时也先按精确 id 迁移，禁止误命中同名 workspace。
                let requested_workspace =
                    normalized_optional(&descriptor.workspace_id).or_else(|| {
                        let path = descriptor.path.trim();
                        scoped
                            .iter()
                            .any(|candidate| {
                                candidate_workspace_id(candidate).as_deref() == Some(path)
                            })
                            .then(|| path.to_string())
                    });
                if let Some(workspace_id) = requested_workspace {
                    let exact: Vec<&ExistingCandidate> = scoped
                        .iter()
                        .copied()
                        .filter(|candidate| {
                            candidate_workspace_id(candidate).as_deref()
                                == Some(workspace_id.as_str())
                        })
                        .collect();
                    match exact.as_slice() {
                        [one] => return Ok(self.resolved_from_candidate(&scoped_descriptor, one)),
                        many if many.len() > 1 => {
                            return Err(resolver::ResolveError::AmbiguousCandidate {
                                identity,
                                candidates: many
                                    .iter()
                                    .map(|candidate| candidate_identity_summary(candidate))
                                    .collect(),
                            });
                        }
                        _ => {
                            // 显式 id 已经不在这台 Herdr 上。AttachOnly 仍失败，
                            // 且绝不挂到同名的另一个 workspace。CreateIfMissing 则
                            // 在原 session/socket 上新建，调用方用返回的 workspace id
                            // 更新保存的身份。
                            return match intent {
                                ResolveIntent::AttachOnly => Err(resolver::ResolveError::NoMatch {
                                    identity,
                                    intent: format!("{intent:?}"),
                                }),
                                ResolveIntent::CreateIfMissing => materialize_created_herdr(
                                    driver,
                                    connect.as_ref(),
                                    &scoped_descriptor,
                                    &identity,
                                ),
                            };
                        }
                    }
                }
                // name/label 命中；同名两候选 → ambiguity。
                let named: Vec<&ExistingCandidate> = scoped
                    .iter()
                    .copied()
                    .filter(|candidate| candidate.name == scoped_descriptor.name)
                    .collect();
                match named.as_slice() {
                    [] => match intent {
                        ResolveIntent::AttachOnly => Err(resolver::ResolveError::NoMatch {
                            identity,
                            intent: format!("{intent:?}"),
                        }),
                        ResolveIntent::CreateIfMissing => {
                            // 缺 session 时只允许选择唯一运行中的 namespace。
                            // `default` 也是普通显式选项，绝不能作为静默后备。
                            let mut create_descriptor = scoped_descriptor.clone();
                            if let Some(session) = namespace.clone() {
                                create_descriptor.session = Some(session);
                            } else {
                                let mut namespaces =
                                    driver.namespaces(connect.as_ref()).map_err(|error| {
                                        resolver::ResolveError::Discovery {
                                            runtime_id: "herdr".to_string(),
                                            transport_id: transport.to_string(),
                                            target: target.to_string(),
                                            message: format!("{error:#}"),
                                        }
                                    })?;
                                namespaces.extend(scoped.iter().filter_map(|candidate| {
                                    candidate_session(candidate).map(|name| {
                                        crate::runtime::RuntimeNamespace {
                                            name,
                                            socket: normalized_optional(&candidate.socket),
                                        }
                                    })
                                }));
                                normalize_namespaces(&mut namespaces);
                                if let Some(socket) = normalized_optional(&scoped_descriptor.socket)
                                {
                                    namespaces.retain(|candidate| {
                                        candidate.socket.as_deref() == Some(socket.as_str())
                                    });
                                }
                                match namespaces.as_slice() {
                                    [] => {
                                        // 空候选不是「需要选择」：直接说清楚没在跑。
                                        return Err(resolver::ResolveError::NoRunningNamespace {
                                            identity,
                                        });
                                    }
                                    [one] => {
                                        create_descriptor.session = Some(one.name.clone());
                                        if create_descriptor.socket.is_none() {
                                            create_descriptor.socket = one.socket.clone();
                                        }
                                    }
                                    choices => {
                                        return Err(
                                            resolver::ResolveError::NamespaceChoiceRequired {
                                                identity,
                                                candidates: choices
                                                    .iter()
                                                    .map(|namespace| resolver::NamespaceChoice {
                                                        name: namespace.name.clone(),
                                                        socket: namespace.socket.clone(),
                                                    })
                                                    .collect(),
                                            },
                                        );
                                    }
                                }
                            }
                            materialize_created_herdr(
                                driver,
                                connect.as_ref(),
                                &create_descriptor,
                                &identity,
                            )
                        }
                    },
                    [one] => Ok(self.resolved_from_candidate(&scoped_descriptor, one)),
                    many => Err(resolver::ResolveError::AmbiguousCandidate {
                        identity,
                        candidates: many
                            .iter()
                            .map(|candidate| candidate_identity_summary(candidate))
                            .collect(),
                    }),
                }
            }
            TargetRuntime::Tmux => {
                let mut canonical = descriptor.clone();
                let session = normalized_optional(&canonical.session)
                    .unwrap_or_else(|| canonical.name.trim().replace(['.', ':'], "-"));
                if session.is_empty() {
                    return Err(resolver::ResolveError::NoMatch {
                        identity,
                        intent: "missing tmux session or project name".into(),
                    });
                }
                canonical.session = Some(session.clone());
                if canonical.path.trim().is_empty() {
                    canonical.path = "~".into();
                }
                let mut spec = descriptor_to_spec(&canonical);
                let connect = self
                    .connect(
                        connections,
                        &spec.transport,
                        spec.alias.as_deref().unwrap_or_default(),
                    )
                    .map_err(|error| resolver::ResolveError::TargetConnection {
                        transport_id: spec.transport.clone(),
                        target: spec.alias.clone().unwrap_or_default(),
                        message: format!("{error:#}"),
                    })?;
                let driver = self
                    .runtime("tmux")
                    .ok_or_else(|| resolver::ResolveError::UnknownRuntime { id: "tmux".into() })?;
                let candidates = driver
                    .discover_scoped(connect.as_ref(), &spec.runtime_spec())
                    .map_err(|error| resolver::ResolveError::Discovery {
                        runtime_id: "tmux".into(),
                        transport_id: spec.transport.clone(),
                        target: spec.alias.clone().unwrap_or_default(),
                        message: error.to_string(),
                    })?;
                let exists = candidates.iter().any(|candidate| {
                    candidate.session.as_deref().unwrap_or(&candidate.name) == session
                });
                if !exists && intent == ResolveIntent::AttachOnly {
                    return Err(resolver::ResolveError::NoMatch {
                        identity,
                        intent: format!("{intent:?}"),
                    });
                }
                spec.create = !exists;
                Ok(ResolvedTarget { canonical, spec })
            }
            TargetRuntime::Shell => {
                let mut spec = descriptor_to_spec(descriptor);
                spec.create = intent == ResolveIntent::CreateIfMissing;
                Ok(ResolvedTarget {
                    canonical: descriptor.clone(),
                    spec,
                })
            }
        }
    }

    /// Resolve the four product Candidate kinds through one Core entry point.
    ///
    /// Project records are supplied by the Projects domain; Catalog still owns
    /// all runtime/discovery resolution and is the only producer of a spec.
    pub fn resolve_open_request(
        &self,
        connections: &mut ConnectionRegistry,
        request: &OpenRequest,
        projects: &[Project],
    ) -> Result<ResolvedTarget, resolver::ResolveError> {
        self.resolve_open_request_with_recent(connections, request, projects, &[])
    }

    /// Resolve an open request while the live pool is owned by Muxterm.
    ///
    /// The resolver still owns the only `WorkspaceSpec` construction path, but
    /// it receives the recent descriptors as an owned snapshot instead of
    /// borrowing a pool that belongs to the composition root.
    pub(crate) fn resolve_open_request_with_recent(
        &self,
        connections: &mut ConnectionRegistry,
        request: &OpenRequest,
        projects: &[Project],
        recent: &[ResolvedTarget],
    ) -> Result<ResolvedTarget, resolver::ResolveError> {
        let requested_template = request_template(request)?;
        match &request.candidate {
            CandidateRef::Project { project_id } => {
                let project = projects
                    .iter()
                    .find(|project| project.id.as_str() == project_id)
                    .ok_or_else(|| resolver::ResolveError::ProjectNotFound {
                        id: project_id.clone(),
                    })?;
                let mut project_target =
                    ResolvedTargetDescriptor::from_project_target(&project.name, &project.target);
                // 用户从 namespace 选择列表明确选中的会话：覆盖 Project 里缺失/
                // 旧的 session，再走同一条 resolver。`default` 也必须是用户选的。
                if let Some(namespace) = normalized_optional(&request.namespace) {
                    project_target.session = Some(namespace);
                }
                let mut resolved =
                    self.resolve_descriptor(connections, &project_target, request.intent)?;
                resolved.spec.provenance = Some(project.provenance());
                resolved.spec.template = requested_template
                    .clone()
                    .or_else(|| project.template.clone());
                Ok(resolved)
            }
            CandidateRef::Worktree {
                project_id,
                worktree_id,
            } => {
                let project = projects
                    .iter()
                    .find(|project| project.id.as_str() == project_id)
                    .ok_or_else(|| resolver::ResolveError::ProjectNotFound {
                        id: project_id.clone(),
                    })?;
                let worktree = project
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.id.as_str() == worktree_id)
                    .ok_or_else(|| resolver::ResolveError::WorktreeNotFound {
                        project_id: project_id.clone(),
                        worktree_id: worktree_id.clone(),
                    })?;

                let mut target =
                    ResolvedTargetDescriptor::from_project_target(&project.name, &project.target);
                target.name = if worktree.branch.trim().is_empty() {
                    worktree.id.to_string()
                } else {
                    worktree.branch.clone()
                };
                target.path = worktree.path.clone();
                target.workspace_id = None;
                if let Some(session) = self.runtime(target.runtime.as_str()).and_then(|provider| {
                    provider.worktree_session_name(project.id.as_str(), worktree.id.as_str())
                }) {
                    target.session = Some(session);
                }
                if let Some(namespace) = normalized_optional(&request.namespace) {
                    target.session = Some(namespace);
                }

                let mut resolved = self.resolve_descriptor(connections, &target, request.intent)?;
                resolved.spec.provenance = Some(project.worktree_provenance(&worktree.id));
                resolved.spec.template = requested_template
                    .clone()
                    .or_else(|| project.template.clone());
                Ok(resolved)
            }
            CandidateRef::Existing { identity } => {
                let mut resolved = self.resolve_existing_candidate(connections, identity)?;
                // A discovered Herdr workspace carries its runtime id, but
                // discovery cannot supply the user's Project directory. Keep
                // that metadata when this exact runtime identity is already
                // saved as a Project.
                let mut matching_projects = projects.iter().filter(|project| {
                    resolver::ResolvedTargetDescriptor::from_project_target(
                        project.name.clone(),
                        &project.target,
                    )
                    .identity_key()
                        == resolved.canonical.identity_key()
                });
                if let Some(project) = matching_projects.next() {
                    if matching_projects.next().is_some() {
                        return Err(resolver::ResolveError::AmbiguousCandidate {
                            identity: resolved.canonical.identity_key(),
                            candidates: projects
                                .iter()
                                .filter(|candidate| {
                                    resolver::ResolvedTargetDescriptor::from_project_target(
                                        candidate.name.clone(),
                                        &candidate.target,
                                    )
                                    .identity_key()
                                        == resolved.canonical.identity_key()
                                })
                                .map(|candidate| candidate.id.to_string())
                                .collect(),
                        });
                    }
                    resolved.canonical.name = project.name.clone();
                    resolved.canonical.path = project.target.path().to_string();
                    resolved.spec.provenance = Some(project.provenance());
                }
                resolved.spec.template = requested_template;
                // An Existing row is an attach identity even if a caller
                // accidentally supplies CreateIfMissing.
                resolved.spec.create = false;
                Ok(resolved)
            }
            CandidateRef::Recent { key } => {
                let mut resolved = recent
                    .iter()
                    .find(|resolved| resolved.canonical.identity_key() == *key)
                    .cloned()
                    .ok_or_else(|| resolver::ResolveError::RecentNotFound { key: key.clone() })?;
                resolved.spec.template = requested_template.or(resolved.spec.template);
                resolved.spec.create = false;
                Ok(resolved)
            }
        }
    }

    /// Build the unified Project/Worktree/Existing/Recent list without
    /// creating Runtime instances or performing discovery itself.
    pub fn candidates(
        &self,
        projects: &[Project],
        existing: &[ExistingCandidate],
        recent_limit: usize,
        pool: &WorkspacePool,
    ) -> Vec<Candidate> {
        self.candidates_with_pool(projects, existing, recent_limit, pool)
    }

    /// Build candidates against a live pool owned by Muxterm.
    pub(crate) fn candidates_with_pool(
        &self,
        projects: &[Project],
        existing: &[ExistingCandidate],
        recent_limit: usize,
        pool: &WorkspacePool,
    ) -> Vec<Candidate> {
        let mut rows = Vec::new();
        for project in projects {
            let mut project_row = Candidate::project(project.id.to_string(), project.name.clone());
            project_row.subtitle = project.target.path().to_string();
            project_row.badges = vec![
                project.target.runtime().as_str().into(),
                project.target.transport().label(),
            ];
            project_row.in_pool = self.workspace_for_provenance_in(pool, project.id.as_str(), None);
            rows.push(project_row);

            for worktree in &project.worktrees {
                let mut worktree_row = Candidate::worktree(
                    project.id.to_string(),
                    worktree.id.to_string(),
                    if worktree.branch.trim().is_empty() {
                        worktree.id.to_string()
                    } else {
                        worktree.branch.clone()
                    },
                );
                worktree_row.subtitle = worktree.path.clone();
                worktree_row.badges = vec!["worktree".into()];
                worktree_row.in_pool = self.workspace_for_provenance_in(
                    pool,
                    project.id.as_str(),
                    Some(worktree.id.as_str()),
                );
                rows.push(worktree_row);
            }
        }

        for candidate in existing {
            let mut row = Candidate::existing(candidate, None);
            let identity = match &row.reference {
                CandidateRef::Existing { identity } => identity,
                _ => unreachable!("Candidate::existing must retain Existing reference"),
            };
            row.in_pool = self.workspace_for_existing_in(pool, identity);
            rows.push(row);
        }

        for workspace in pool.recent_workspaces(recent_limit) {
            let Some(resolved) = workspace.resolved_target() else {
                continue;
            };
            let mut row =
                Candidate::recent(resolved.canonical.identity_key(), resolved.display_name());
            row.subtitle = resolved.spec.path.clone();
            row.badges = vec![
                resolved.spec.runtime.clone(),
                resolved.spec.transport.clone(),
            ];
            row.in_pool = Some(workspace.id().clone());
            rows.push(row);
        }
        rows
    }

    fn workspace_for_provenance_in(
        &self,
        pool: &WorkspacePool,
        project_id: &str,
        worktree_id: Option<&str>,
    ) -> Option<WorkspaceId> {
        pool.list().into_iter().find_map(|workspace| {
            let provenance = workspace.provenance()?;
            let same_project = provenance
                .project_id
                .as_ref()
                .is_some_and(|id| id.as_str() == project_id);
            let same_worktree = provenance
                .worktree_id
                .as_ref()
                .map(|id| Some(id.as_str()) == worktree_id)
                .unwrap_or(worktree_id.is_none());
            (same_project && same_worktree).then(|| workspace.id().clone())
        })
    }

    fn workspace_for_existing_in(
        &self,
        pool: &WorkspacePool,
        identity: &ExistingCandidateRef,
    ) -> Option<WorkspaceId> {
        pool.list().into_iter().find_map(|workspace| {
            let resolved = workspace.resolved_target()?;
            let canonical = &resolved.canonical;
            let target = match &canonical.transport {
                crate::projects::TargetTransport::Local => "",
                crate::projects::TargetTransport::Ssh { name } => name.as_str(),
            };
            let transport_id = match &canonical.transport {
                crate::projects::TargetTransport::Local => "local",
                crate::projects::TargetTransport::Ssh { .. } => "ssh",
            };
            let target_matches =
                identity.target == target || (target.is_empty() && identity.target == "local");
            (canonical.runtime.as_str() == identity.runtime_id
                && transport_id == identity.transport_id
                && target_matches
                && canonical.session == identity.session
                && canonical.socket == identity.socket
                && canonical.workspace_id == identity.workspace_id)
                .then(|| workspace.id().clone())
        })
    }

    /// 打开一个还没打开成 workspace 的 Herdr worktree checkout。
    ///
    /// 身份是 checkout 的绝对路径（不是显示名）：同名 worktree 很常见。
    /// 如果它已经被别的客户端打开，就直接 attach 那个 workspace。
    fn open_worktree_candidate(
        &self,
        driver: &dyn RuntimeProvider,
        connect: &dyn TargetConnection,
        identity: &ExistingCandidateRef,
        worktree: &str,
        candidates: &[ExistingCandidate],
    ) -> Result<ResolvedTarget, resolver::ResolveError> {
        use crate::projects::{TargetRuntime, TargetTransport};

        let candidate = candidates
            .iter()
            .find(|candidate| candidate.worktree_path.as_deref() == Some(worktree))
            .ok_or_else(|| {
                // worktree 被删掉/挪走了：必须明确失败，不能退回同名 workspace。
                resolver::ResolveError::ExistingCandidateNotFound {
                    key: identity.key(),
                }
            })?;
        let transport = match identity.transport_id.as_str() {
            "local" => TargetTransport::Local,
            "ssh" => TargetTransport::Ssh {
                name: identity.target.clone(),
            },
            other => {
                return Err(resolver::ResolveError::UnknownTransport {
                    id: other.to_string(),
                });
            }
        };
        let display_name = if candidate.name.trim().is_empty() {
            worktree.rsplit('/').next().unwrap_or_default().to_string()
        } else {
            candidate.name.clone()
        };
        if let Some(workspace_id) = candidate.workspace_id.clone() {
            let mut attached = candidate.clone();
            attached.workspace_id = Some(workspace_id);
            let canonical = descriptor_from_existing(&attached).map_err(|error| {
                resolver::ResolveError::InvalidIdentity {
                    identity: identity.key(),
                    reason: format!("{error:#}"),
                }
            })?;
            return Ok(self.resolved_from_candidate(&canonical, &attached));
        }
        let runtime_spec = crate::runtime::RuntimeSpec {
            transport: identity.transport_id.clone(),
            alias: match &transport {
                TargetTransport::Ssh { name } => Some(name.clone()),
                TargetTransport::Local => None,
            },
            session: candidate
                .session
                .clone()
                .or_else(|| candidate.namespace.clone())
                .unwrap_or_default(),
            runtime: identity.runtime_id.clone(),
            path: worktree.to_string(),
            socket: candidate.socket.clone(),
            create: true,
            scrollback_lines: 10_000,
        };
        let created = driver
            .create_identity(connect, &runtime_spec, Some(display_name.as_str()))
            .map_err(|error| resolver::ResolveError::CreateNotAllowed {
                identity: identity.key(),
                reason: error.to_string(),
            })?;
        let canonical = ResolvedTargetDescriptor {
            name: display_name,
            runtime: TargetRuntime::Herdr,
            transport,
            path: worktree.to_string(),
            // provider 约定：create 结果里的 path 是新的 workspace id。
            workspace_id: Some(created.path.clone()),
            socket: created.socket.clone().or_else(|| candidate.socket.clone()),
            session: (!created.session.is_empty()).then(|| created.session.clone()),
        };
        let mut resolved = self.resolved_from_candidate(&canonical, candidate);
        resolved.spec.create = true;
        Ok(resolved)
    }

    fn resolve_existing_candidate(
        &self,
        connections: &mut ConnectionRegistry,
        identity: &ExistingCandidateRef,
    ) -> Result<ResolvedTarget, resolver::ResolveError> {
        let connect_target = existing_connect_target(identity);
        if self.transport(&identity.transport_id).is_none() {
            return Err(resolver::ResolveError::UnknownTransport {
                id: identity.transport_id.clone(),
            });
        }
        if self.runtime(&identity.runtime_id).is_none() {
            return Err(resolver::ResolveError::UnknownRuntime {
                id: identity.runtime_id.clone(),
            });
        }
        let connect = self
            .connect(connections, &identity.transport_id, connect_target)
            .map_err(|error| resolver::ResolveError::TargetConnection {
                transport_id: identity.transport_id.clone(),
                target: connect_target.to_string(),
                message: format!("{error:#}"),
            })?;
        let driver = self
            .runtime(&identity.runtime_id)
            .expect("刚检查过的 RuntimeProvider 必须仍在");
        let candidates = driver
            .discover(connect.as_ref(), identity.session.as_deref())
            .map_err(|error| resolver::ResolveError::Discovery {
                runtime_id: identity.runtime_id.clone(),
                transport_id: identity.transport_id.clone(),
                target: connect_target.to_string(),
                message: format!("{error:#}"),
            })?;
        if let Some(worktree) = identity.worktree_path.as_deref() {
            return self.open_worktree_candidate(
                driver,
                connect.as_ref(),
                identity,
                worktree,
                &candidates,
            );
        }
        let candidate = candidates
            .iter()
            .find(|candidate| existing_identity_matches(candidate, identity))
            .ok_or_else(|| resolver::ResolveError::ExistingCandidateNotFound {
                key: identity.key(),
            })?;
        let config = descriptor_from_existing(candidate).map_err(|error| {
            resolver::ResolveError::InvalidIdentity {
                identity: identity.key(),
                reason: format!("{error:#}"),
            }
        })?;
        Ok(self.resolved_from_candidate(&config, candidate))
    }

    /// ExistingCandidate → ResolvedTarget（identity 字段保留；W6 §11.1 用
    /// typed session/socket/workspace_id，禁止从 extra 猜身份）。
    fn resolved_from_candidate(
        &self,
        config: &ResolvedTargetDescriptor,
        candidate: &ExistingCandidate,
    ) -> ResolvedTarget {
        let mut canonical = config.clone();
        // 缺权威 project path 时保持空；绝不回填 workspace id 当目录。
        if canonical.workspace_id.is_none() {
            canonical.workspace_id = candidate
                .workspace_id
                .clone()
                .or_else(|| (!candidate.extra.is_empty()).then(|| candidate.extra.clone()));
        }
        if canonical.session.is_none() {
            canonical.session = candidate
                .session
                .clone()
                .or_else(|| candidate.namespace.clone());
        }
        if canonical.socket.is_none() {
            canonical.socket = candidate.socket.clone();
        }
        let spec = descriptor_to_spec(&canonical);
        ResolvedTarget { canonical, spec }
    }

    /// 探活未打开的 target。禁止为此 attach Runtime。
    ///
    /// 对每个 TransportProvider 的 target：connect 失败 → Reach::Err；成功 →
    /// 各接受该 transport 的 Driver.list（短命令）成功 → Reach::Ok。
    /// 只写 Inventory，不打开 Workspace。
    pub fn refresh_inventory(
        &mut self,
        connections: &mut ConnectionRegistry,
    ) -> anyhow::Result<()> {
        let transport_ids: Vec<String> = self
            .transports
            .providers()
            .iter()
            .map(|t| t.id().to_string())
            .collect();
        for transport_id in transport_ids {
            let supported_channels = self
                .transport(&transport_id)
                .map(|transport| transport.supported_channels().to_vec())
                .unwrap_or_default();
            let targets: Vec<TargetInfo> = match self.transport(&transport_id) {
                Some(t) => t.list_targets().unwrap_or_default(),
                None => continue,
            };
            for target in targets {
                let reach = match self.connect(connections, &transport_id, &target.id) {
                    Ok(connect) => {
                        let mut ok = false;
                        for driver in self.runtimes.providers() {
                            if !runtime_supports_channels(driver.as_ref(), &supported_channels) {
                                continue;
                            }
                            if driver.discover(connect.as_ref(), None).is_ok() {
                                ok = true;
                                break;
                            }
                        }
                        if ok {
                            Reach::Ok
                        } else {
                            Reach::Err
                        }
                    }
                    Err(_) => Reach::Err,
                };
                self.inventory.mark(&transport_id, &target.id, reach);
            }
        }
        Ok(())
    }

    pub fn inventory_snapshot(&self) -> InventorySnapshot {
        self.inventory.snapshot()
    }

    pub fn inventory_mut(&mut self) -> &mut Inventory {
        &mut self.inventory
    }
}

/// 在已经选好的 session/socket 上新建 Herdr workspace。
///
/// 创建用的 path 是项目目录。显式 workspace id 失效时也走这里，
/// 旧 id 不会被当成工作目录，也不会挂到同名的另一个 workspace。
fn materialize_created_herdr(
    driver: &dyn RuntimeProvider,
    connect: &dyn TargetConnection,
    descriptor: &ResolvedTargetDescriptor,
    identity: &str,
) -> Result<ResolvedTarget, resolver::ResolveError> {
    let mut create_descriptor = descriptor.clone();
    create_descriptor.workspace_id = None;
    let runtime_spec = descriptor_to_spec(&create_descriptor).runtime_spec();
    let created = driver
        .create_identity(connect, &runtime_spec, Some(descriptor.name.as_str()))
        .map_err(|error| resolver::ResolveError::CreateNotAllowed {
            identity: identity.to_string(),
            reason: error.to_string(),
        })?;
    let mut canonical = create_descriptor;
    canonical.workspace_id = Some(created.path.clone());
    if !created.session.is_empty() {
        canonical.session = Some(created.session.clone());
    }
    canonical.socket = created.socket.clone();
    let mut spec = descriptor_to_spec(&canonical);
    spec.create = true;
    Ok(ResolvedTarget { canonical, spec })
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn candidate_session(candidate: &ExistingCandidate) -> Option<String> {
    candidate
        .session
        .as_ref()
        .or(candidate.namespace.as_ref())
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn candidate_workspace_id(candidate: &ExistingCandidate) -> Option<String> {
    candidate
        .workspace_id
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let value = candidate.extra.trim();
            (!value.is_empty()).then(|| value.to_string())
        })
}

fn candidate_in_scope(
    candidate: &ExistingCandidate,
    namespace: Option<&str>,
    socket: Option<&str>,
) -> bool {
    namespace.is_none_or(|expected| candidate_session(candidate).as_deref() == Some(expected))
        && socket.is_none_or(|expected| {
            candidate.socket.as_deref().map(str::trim) == Some(expected.trim())
        })
}

fn candidate_identity_summary(candidate: &ExistingCandidate) -> String {
    format!(
        "{}:{}",
        candidate_session(candidate).unwrap_or_else(|| "?".into()),
        candidate_workspace_id(candidate).unwrap_or_else(|| "?".into())
    )
}

fn normalize_namespaces(namespaces: &mut Vec<crate::runtime::RuntimeNamespace>) {
    for namespace in namespaces.iter_mut() {
        namespace.name = if namespace.name.trim().is_empty() {
            "default".into()
        } else {
            namespace.name.trim().to_string()
        };
        namespace.socket = normalized_optional(&namespace.socket);
    }
    namespaces.retain(|namespace| !namespace.name.is_empty());
    namespaces.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.socket.cmp(&right.socket))
    });
    namespaces.dedup();
}

fn existing_identity_matches(
    candidate: &ExistingCandidate,
    identity: &ExistingCandidateRef,
) -> bool {
    candidate.runtime_id == identity.runtime_id
        && candidate.transport_id == identity.transport_id
        && existing_target_matches(candidate, identity)
        && candidate.session == identity.session
        && candidate.socket == identity.socket
        && candidate.workspace_id == identity.workspace_id
        && candidate.worktree_path == identity.worktree_path
}

/// The all-target discovery view uses `local` as the user-facing connect name,
/// while the local provider's canonical target is the empty string. Keep that
/// display alias out of ConnectionRegistry keys and identity comparisons.
fn existing_connect_target(identity: &ExistingCandidateRef) -> &str {
    if identity.transport_id == "local" && identity.target == "local" {
        ""
    } else {
        identity.target.as_str()
    }
}

fn existing_target_matches(candidate: &ExistingCandidate, identity: &ExistingCandidateRef) -> bool {
    candidate.target == identity.target
        || (identity.transport_id == "local"
            && identity.target == "local"
            && candidate.target.is_empty())
}

fn descriptor_from_existing(
    candidate: &ExistingCandidate,
) -> anyhow::Result<ResolvedTargetDescriptor> {
    use crate::projects::{TargetRuntime, TargetTransport};

    let runtime = TargetRuntime::from_str(&candidate.runtime_id)
        .ok_or_else(|| anyhow::anyhow!("unknown runtime '{}'", candidate.runtime_id))?;
    let transport = match candidate.transport_id.as_str() {
        "local" => TargetTransport::Local,
        "ssh" => TargetTransport::Ssh {
            name: candidate.target.clone(),
        },
        other => anyhow::bail!("unknown transport '{other}'"),
    };
    // Herdr workspace_id 是身份字段；未打开的 worktree 行才有真实 checkout 路径。
    let path = candidate.worktree_path.clone().unwrap_or_default();
    let mut config =
        ResolvedTargetDescriptor::new(candidate.name.clone(), runtime, transport, path);
    config.session = candidate
        .session
        .clone()
        .or_else(|| candidate.namespace.clone());
    config.socket = candidate.socket.clone();
    config.workspace_id = candidate.workspace_id.clone();
    Ok(config)
}

/// 对一条 Connect 扇出所有接受该 transport 的 Driver。
/// tmux 与 herdr 并行，避免死 SSH host 把 2s+2s 串成 4s。
fn list_sessions_on_connect(
    runtimes: &[Box<dyn RuntimeProvider>],
    supported_channels: &[ChannelKind],
    connect: &dyn TargetConnection,
) -> Vec<ExistingCandidate> {
    thread::scope(|scope| {
        let handles: Vec<_> = runtimes
            .iter()
            .filter(|driver| runtime_supports_channels(driver.as_ref(), supported_channels))
            .map(|driver| scope.spawn(|| driver.discover(connect, None).unwrap_or_default()))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    })
}

#[cfg(test)]
mod tests;
