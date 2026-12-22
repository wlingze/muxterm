//! Catalog 单测。内置 Driver 未登记时 `with_builtins_*` 为红；mock 路径应绿。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::{
    Catalog, OpenRequest, Reach, ResolveError, ResolveIntent, ResolvedTarget,
    ResolvedTargetDescriptor,
};
use crate::muxterm::Muxterm;
use crate::projects::{Project, TargetConfig, TargetRuntime, TargetTransport, Worktree};
use crate::protocol::candidate::{CandidateRef, ExistingCandidate, ExistingCandidateRef};
use crate::runtime::MockRuntime;
use crate::runtime::RuntimeProvider;
use crate::runtime::{Runtime, RuntimeCapability, RuntimeNamespace, RuntimeResult, RuntimeSpec};
use crate::transport::provider::{TargetInfo, TransportProvider};
use crate::transport::registry::ConnectionRegistry;
use crate::transport::Connect;
use crate::transport::{ChannelKind, TargetConnection, TransportResult};
use crate::workspace::WorkspacePool;
use crate::workspace::WorkspaceSpec;
use crate::workspace::{
    PaneTemplate, TabTemplate, TemplateLayout, TemplateName, TemplateRegistry, WorkspaceTemplate,
};

/// 同名 Herdr workspace：身份靠 workspace_id，绝不退回「同名的那一个」。
///
/// 用户报障：herdr 里两个 yaklang worktree，muxterm 只认得其中一个。
#[test]
fn resolve_existing_candidate_matches_herdr_workspace_id_not_name() {
    let mut catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    catalog.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    let candidate = |workspace_id: &str| ExistingCandidate {
        runtime_id: "herdr".into(),
        transport_id: "local".into(),
        target: String::new(),
        namespace: Some("default".into()),
        name: "yaklang".into(),
        extra: workspace_id.into(),
        session: Some("default".into()),
        socket: Some("/tmp/herdr.sock".into()),
        workspace_id: Some(workspace_id.into()),
        ..Default::default()
    };
    catalog.register_runtime(Box::new(MockDriver {
        id: "herdr",
        name: "herdr",
        accepted: &["local"],
        support: &[],
        listed: vec![candidate("wT"), candidate("wD")],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));

    let request = |workspace_id: &str| OpenRequest {
        candidate: CandidateRef::Existing {
            identity: ExistingCandidateRef {
                runtime_id: "herdr".into(),
                transport_id: "local".into(),
                target: String::new(),
                session: Some("default".into()),
                socket: Some("/tmp/herdr.sock".into()),
                workspace_id: Some(workspace_id.into()),
                worktree_path: None,
            },
        },
        intent: ResolveIntent::AttachOnly,
        template: None,
        namespace: None,
        activate: true,
    };

    let resolved = catalog
        .resolve_open_request(&mut connections, &request("wD"), &[])
        .expect("wD 必须能解析");
    assert_eq!(
        resolved.canonical.workspace_id.as_deref(),
        Some("wD"),
        "同名两候选时不能挂到 wT"
    );

    let error = catalog
        .resolve_open_request(&mut connections, &request("wZ"), &[])
        .expect_err("已消失的 workspace_id 不能退回同名候选");
    assert!(
        matches!(error, ResolveError::ExistingCandidateNotFound { .. }),
        "必须是明确的 NoMatch：{error:?}"
    );
}

#[test]
fn existing_herdr_descriptor_does_not_use_workspace_id_as_project_path() {
    let candidate = ExistingCandidate {
        runtime_id: "herdr".into(),
        transport_id: "ssh".into(),
        target: "ryzen".into(),
        namespace: Some("default".into()),
        name: "legion".into(),
        extra: "w8".into(),
        session: Some("default".into()),
        socket: Some("/tmp/herdr.sock".into()),
        workspace_id: Some("w8".into()),
        ..Default::default()
    };
    let descriptor = super::descriptor_from_existing(&candidate).unwrap();
    assert!(descriptor.path.is_empty());
    assert_eq!(descriptor.workspace_id.as_deref(), Some("w8"));
    assert_eq!(super::descriptor_to_spec(&descriptor).path, "w8");
}

/// 未打开的 worktree 才有真实 checkout 路径；它不能顶替 workspace id。
#[test]
fn existing_herdr_worktree_descriptor_keeps_the_checkout_path() {
    let candidate = ExistingCandidate {
        runtime_id: "herdr".into(),
        transport_id: "local".into(),
        target: String::new(),
        namespace: Some("default".into()),
        name: "yaklang".into(),
        extra: String::new(),
        session: Some("default".into()),
        socket: Some("/tmp/herdr.sock".into()),
        workspace_id: None,
        worktree_path: Some("/Yak/yaklang-worktrees/mitm".into()),
        branch: "fix/mitm".into(),
    };
    let descriptor = super::descriptor_from_existing(&candidate).unwrap();
    assert_eq!(descriptor.path, "/Yak/yaklang-worktrees/mitm");
    assert!(descriptor.workspace_id.is_none());
}

struct MockDriver {
    id: &'static str,
    name: &'static str,
    accepted: &'static [&'static str],
    support: &'static [RuntimeCapability],
    listed: Vec<ExistingCandidate>,
    list_err: bool,
    opened: Arc<AtomicUsize>,
}

impl RuntimeProvider for MockDriver {
    fn id(&self) -> &'static str {
        self.id
    }
    fn name(&self) -> &'static str {
        self.name
    }
    fn support(&self) -> &'static [RuntimeCapability] {
        self.support
    }
    fn discover(
        &self,
        connect: &dyn TargetConnection,
        _namespace: Option<&str>,
    ) -> RuntimeResult<Vec<ExistingCandidate>> {
        if !self.accepted.contains(&connect.transport_id()) {
            return Ok(Vec::new());
        }
        if self.list_err {
            return Err(crate::runtime::RuntimeError::message("mock list failed"));
        }
        Ok(self
            .listed
            .iter()
            .cloned()
            .map(|mut row| {
                row.transport_id = connect.transport_id().to_string();
                row.target = connect.target().to_string();
                row
            })
            .collect())
    }
    fn new_instance(
        &self,
        _connect: Arc<dyn TargetConnection>,
        spec: &crate::runtime::RuntimeSpec,
    ) -> RuntimeResult<Box<dyn Runtime>> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let mut rt = MockRuntime::with_single_pane();
        rt.workspace_runtime = spec.runtime.clone();
        Ok(Box::new(rt))
    }
}

struct MockTransport {
    id: &'static str,
    name: &'static str,
    connects: Arc<AtomicUsize>,
    fail: bool,
    targets: Vec<TargetInfo>,
}

impl TransportProvider for MockTransport {
    fn id(&self) -> &'static str {
        self.id
    }
    fn name(&self) -> &'static str {
        self.name
    }
    fn list_targets(&self) -> TransportResult<Vec<TargetInfo>> {
        Ok(self.targets.clone())
    }
    fn connect(&self, target: &str) -> TransportResult<Arc<dyn TargetConnection>> {
        if self.fail {
            return Err(crate::transport::TransportError::message(
                "mock connect failed",
            ));
        }
        self.connects.fetch_add(1, Ordering::SeqCst);
        Ok(Connect::new(self.id, target))
    }
}

struct UnixSocketOnlyDriver;

impl RuntimeProvider for UnixSocketOnlyDriver {
    fn id(&self) -> &'static str {
        "unix-only"
    }

    fn name(&self) -> &'static str {
        "Unix only"
    }

    fn support(&self) -> &'static [RuntimeCapability] {
        &[]
    }

    fn channel_requirements(&self) -> &'static [ChannelKind] {
        &[ChannelKind::UnixSocket]
    }

    fn discover(
        &self,
        _connect: &dyn TargetConnection,
        _namespace: Option<&str>,
    ) -> RuntimeResult<Vec<ExistingCandidate>> {
        Ok(Vec::new())
    }

    fn new_instance(
        &self,
        _connect: Arc<dyn TargetConnection>,
        _spec: &crate::runtime::RuntimeSpec,
    ) -> RuntimeResult<Box<dyn Runtime>> {
        Ok(Box::new(MockRuntime::with_single_pane()))
    }
}

struct HerdrResolverDriver {
    namespaces: Vec<RuntimeNamespace>,
    candidates: Vec<ExistingCandidate>,
    create_calls: Arc<AtomicUsize>,
    created_specs: Arc<Mutex<Vec<RuntimeSpec>>>,
}

impl RuntimeProvider for HerdrResolverDriver {
    fn id(&self) -> &'static str {
        "herdr"
    }

    fn name(&self) -> &'static str {
        "Herdr"
    }

    fn support(&self) -> &'static [RuntimeCapability] {
        &[RuntimeCapability::Discover]
    }

    fn namespaces(
        &self,
        _connection: &dyn TargetConnection,
    ) -> RuntimeResult<Vec<RuntimeNamespace>> {
        Ok(self.namespaces.clone())
    }

    fn discover(
        &self,
        _connection: &dyn TargetConnection,
        _namespace: Option<&str>,
    ) -> RuntimeResult<Vec<ExistingCandidate>> {
        Ok(self.candidates.clone())
    }

    fn new_instance(
        &self,
        _connection: Arc<dyn TargetConnection>,
        _spec: &RuntimeSpec,
    ) -> RuntimeResult<Box<dyn Runtime>> {
        Ok(Box::new(MockRuntime::with_single_pane()))
    }

    fn create_identity(
        &self,
        _connection: &dyn TargetConnection,
        spec: &RuntimeSpec,
        _label: Option<&str>,
    ) -> RuntimeResult<RuntimeSpec> {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        self.created_specs.lock().unwrap().push(spec.clone());
        let mut created = spec.clone();
        created.path = "w-created".into();
        Ok(created)
    }
}

fn herdr_resolver_catalog(
    namespaces: Vec<RuntimeNamespace>,
    candidates: Vec<ExistingCandidate>,
) -> (Catalog, Arc<AtomicUsize>, Arc<Mutex<Vec<RuntimeSpec>>>) {
    let create_calls = Arc::new(AtomicUsize::new(0));
    let created_specs = Arc::new(Mutex::new(Vec::new()));
    let mut catalog = Catalog::new();
    catalog.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("ryzen", "ryzen")],
    }));
    catalog.register_runtime(Box::new(HerdrResolverDriver {
        namespaces,
        candidates,
        create_calls: Arc::clone(&create_calls),
        created_specs: Arc::clone(&created_specs),
    }));
    (catalog, create_calls, created_specs)
}

fn provisional_ssh_herdr_target() -> TargetConfig {
    TargetConfig::new(
        "yaklang-workspace",
        TargetRuntime::Herdr,
        TargetTransport::Ssh {
            name: "ryzen".into(),
        },
        "~/Developer/yaklang-workspace",
    )
}

fn herdr_candidate(session: &str, socket: &str, workspace_id: &str) -> ExistingCandidate {
    ExistingCandidate {
        runtime_id: "herdr".into(),
        transport_id: "ssh".into(),
        target: "ryzen".into(),
        namespace: Some(session.into()),
        name: "different-label".into(),
        extra: workspace_id.into(),
        session: Some(session.into()),
        socket: Some(socket.into()),
        workspace_id: Some(workspace_id.into()),
        ..Default::default()
    }
}

#[test]
fn provisional_herdr_project_attaches_matching_label_without_creating() {
    let mut candidate = herdr_candidate("default", "/run/herdr.sock", "w8");
    candidate.name = "legion".into();
    let (catalog, create_calls, _) = herdr_resolver_catalog(Vec::new(), vec![candidate]);
    let target = TargetConfig::new(
        "legion",
        TargetRuntime::Herdr,
        TargetTransport::Ssh {
            name: "ryzen".into(),
        },
        "~/Developer/work/legion",
    );
    let resolved = catalog
        .resolve_target(
            &mut ConnectionRegistry::new(),
            &target,
            ResolveIntent::CreateIfMissing,
        )
        .unwrap();
    assert_eq!(resolved.canonical.workspace_id.as_deref(), Some("w8"));
    assert_eq!(resolved.canonical.path, target.path);
    assert_eq!(resolved.spec.path, "w8");
    assert!(!resolved.spec.create);
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn provisional_herdr_project_without_running_namespace_says_herdr_is_not_running() {
    let (catalog, create_calls, _) = herdr_resolver_catalog(Vec::new(), Vec::new());
    let mut connections = ConnectionRegistry::new();

    let error = catalog
        .resolve_target(
            &mut connections,
            &provisional_ssh_herdr_target(),
            ResolveIntent::CreateIfMissing,
        )
        .expect_err("没有运行中的 namespace 时不能静默选择 default");

    // 空候选不是「需要选择」：`candidates: []` 对用户毫无信息量。
    let message = error.to_string();
    match &error {
        ResolveError::NoRunningNamespace { identity } => {
            assert!(identity.contains("herdr-provisional"), "{identity}");
        }
        other => panic!("expected NoRunningNamespace, got {other:?}"),
    }
    assert!(message.contains("没有运行中的 Herdr"), "{message}");
    assert!(message.contains("tmux"), "{message}");
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn provisional_herdr_project_uses_the_only_running_namespace() {
    let (catalog, create_calls, created_specs) = herdr_resolver_catalog(
        vec![RuntimeNamespace {
            name: "work".into(),
            socket: Some("/run/herdr-work.sock".into()),
        }],
        Vec::new(),
    );
    let mut connections = ConnectionRegistry::new();

    let resolved = catalog
        .resolve_target(
            &mut connections,
            &provisional_ssh_herdr_target(),
            ResolveIntent::CreateIfMissing,
        )
        .unwrap();

    assert_eq!(create_calls.load(Ordering::SeqCst), 1);
    let created_specs = created_specs.lock().unwrap();
    assert_eq!(created_specs.len(), 1);
    assert_eq!(created_specs[0].session, "work");
    assert_eq!(
        created_specs[0].socket.as_deref(),
        Some("/run/herdr-work.sock")
    );
    assert_eq!(created_specs[0].path, "~/Developer/yaklang-workspace");
    assert_eq!(resolved.canonical.session.as_deref(), Some("work"));
    assert_eq!(
        resolved.canonical.socket.as_deref(),
        Some("/run/herdr-work.sock")
    );
    assert_eq!(
        resolved.canonical.workspace_id.as_deref(),
        Some("w-created")
    );
    assert_eq!(resolved.spec.path, "w-created");
}

#[test]
fn provisional_herdr_project_with_multiple_namespaces_requires_a_choice() {
    let (catalog, create_calls, _) = herdr_resolver_catalog(
        vec![
            RuntimeNamespace {
                name: "beta".into(),
                socket: Some("/run/beta.sock".into()),
            },
            RuntimeNamespace {
                name: "alpha".into(),
                socket: Some("/run/alpha.sock".into()),
            },
        ],
        Vec::new(),
    );
    let mut connections = ConnectionRegistry::new();

    let error = catalog
        .resolve_target(
            &mut connections,
            &provisional_ssh_herdr_target(),
            ResolveIntent::CreateIfMissing,
        )
        .expect_err("多个 namespace 时必须让用户选择");

    assert!(matches!(
        error,
        ResolveError::NamespaceChoiceRequired { candidates, .. }
            if candidates.iter().map(|candidate| candidate.summary()).collect::<Vec<_>>()
                == ["alpha (/run/alpha.sock)", "beta (/run/beta.sock)"]
    ));
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn open_request_namespace_choice_resolves_project_in_the_selected_namespace() {
    use crate::projects::{ProjectTarget, TargetRuntime, TargetTransport};

    let (catalog, create_calls, created_specs) = herdr_resolver_catalog(
        vec![
            RuntimeNamespace {
                name: "beta".into(),
                socket: Some("/run/beta.sock".into()),
            },
            RuntimeNamespace {
                name: "alpha".into(),
                socket: Some("/run/alpha.sock".into()),
            },
        ],
        Vec::new(),
    );
    let mut connections = ConnectionRegistry::new();
    let project = Project::new(
        "ga-ssa-scan",
        "ga-ssa-scan",
        ProjectTarget::new(
            TargetRuntime::Herdr,
            TargetTransport::Ssh {
                name: "ryzen".into(),
            },
            "~/Developer/yaklang-workspace/ga-ssa-scan",
        ),
    );
    let request = OpenRequest {
        candidate: CandidateRef::Project {
            project_id: "ga-ssa-scan".into(),
        },
        intent: ResolveIntent::CreateIfMissing,
        template: None,
        namespace: Some("beta".into()),
        activate: true,
    };

    let resolved = catalog
        .resolve_open_request(&mut connections, &request, &[project])
        .unwrap();

    assert_eq!(create_calls.load(Ordering::SeqCst), 1);
    let created_specs = created_specs.lock().unwrap();
    assert_eq!(created_specs[0].session, "beta");
    assert_eq!(resolved.canonical.session.as_deref(), Some("beta"));
}

#[test]
fn explicitly_selected_default_herdr_namespace_can_create() {
    let (catalog, create_calls, created_specs) = herdr_resolver_catalog(Vec::new(), Vec::new());
    let mut connections = ConnectionRegistry::new();
    let mut target = provisional_ssh_herdr_target();
    target.session = Some("default".into());
    target.socket = Some("/run/herdr.sock".into());

    let resolved = catalog
        .resolve_target(&mut connections, &target, ResolveIntent::CreateIfMissing)
        .unwrap();

    assert_eq!(create_calls.load(Ordering::SeqCst), 1);
    let created_specs = created_specs.lock().unwrap();
    assert_eq!(created_specs[0].session, "default");
    assert_eq!(created_specs[0].socket.as_deref(), Some("/run/herdr.sock"));
    assert_eq!(resolved.canonical.session.as_deref(), Some("default"));
}

#[test]
fn herdr_workspace_id_shared_by_namespaces_is_ambiguous() {
    let (catalog, create_calls, _) = herdr_resolver_catalog(
        Vec::new(),
        vec![
            herdr_candidate("alpha", "/run/alpha.sock", "w7"),
            herdr_candidate("beta", "/run/beta.sock", "w7"),
        ],
    );
    let mut connections = ConnectionRegistry::new();
    let mut target = provisional_ssh_herdr_target();
    target.workspace_id = Some("w7".into());

    let error = catalog
        .resolve_target(&mut connections, &target, ResolveIntent::CreateIfMissing)
        .expect_err("跨 namespace 的同一 workspace id 不能任意选择");

    assert!(matches!(
        error,
        ResolveError::AmbiguousCandidate { candidates, .. }
            if candidates == ["alpha:w7", "beta:w7"]
    ));
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn missing_explicit_herdr_workspace_is_recreated() {
    let (catalog, create_calls, created_specs) = herdr_resolver_catalog(
        Vec::new(),
        vec![herdr_candidate(
            "default",
            "/home/wlz/.config/herdr/herdr.sock",
            "w1",
        )],
    );
    let mut connections = ConnectionRegistry::new();
    let mut target = provisional_ssh_herdr_target();
    target.session = Some("default".into());
    target.socket = Some("/home/wlz/.config/herdr/herdr.sock".into());
    target.workspace_id = Some("w8".into());

    let resolved = catalog
        .resolve_target(&mut connections, &target, ResolveIntent::CreateIfMissing)
        .expect("失效的 workspace id 应按 CreateIfMissing 新建");

    assert_eq!(create_calls.load(Ordering::SeqCst), 1);
    let created = created_specs.lock().unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].path, "~/Developer/yaklang-workspace");
    assert_eq!(created[0].session, "default");
    assert_eq!(
        created[0].socket.as_deref(),
        Some("/home/wlz/.config/herdr/herdr.sock")
    );
    assert_ne!(created[0].path, "w8");
    assert_eq!(
        resolved.canonical.workspace_id.as_deref(),
        Some("w-created")
    );
    assert_ne!(resolved.canonical.workspace_id.as_deref(), Some("w1"));
    assert_eq!(resolved.spec.path, "w-created");
    assert!(resolved.spec.create);
    assert_eq!(resolved.canonical.path, target.path);
}

#[test]
fn missing_explicit_herdr_workspace_stays_unmatched_for_attach_only() {
    let (catalog, create_calls, _) = herdr_resolver_catalog(
        Vec::new(),
        vec![herdr_candidate(
            "default",
            "/home/wlz/.config/herdr/herdr.sock",
            "w1",
        )],
    );
    let mut connections = ConnectionRegistry::new();
    let mut target = provisional_ssh_herdr_target();
    target.session = Some("default".into());
    target.socket = Some("/home/wlz/.config/herdr/herdr.sock".into());
    target.workspace_id = Some("w8".into());

    let error = catalog
        .resolve_target(&mut connections, &target, ResolveIntent::AttachOnly)
        .expect_err("AttachOnly 不能把失效身份建成新 workspace");

    assert!(matches!(error, ResolveError::NoMatch { .. }));
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn herdr_exact_workspace_requires_the_configured_socket() {
    let (catalog, create_calls, _) = herdr_resolver_catalog(
        Vec::new(),
        vec![herdr_candidate("alpha", "/run/alpha.sock", "w7")],
    );
    let mut connections = ConnectionRegistry::new();
    let mut target = provisional_ssh_herdr_target();
    target.session = Some("alpha".into());
    target.socket = Some("/run/stale.sock".into());
    target.workspace_id = Some("w7".into());

    let error = catalog
        .resolve_target(&mut connections, &target, ResolveIntent::AttachOnly)
        .expect_err("workspace id 相同但 socket 不同不能视为同一身份");

    assert!(matches!(error, ResolveError::NoMatch { .. }));
    assert_eq!(create_calls.load(Ordering::SeqCst), 0);
}

fn mock_spec(runtime: &str, transport: &str, alias: Option<&str>, session: &str) -> WorkspaceSpec {
    WorkspaceSpec {
        transport: transport.into(),
        alias: alias.map(str::to_string),
        session: session.into(),
        runtime: runtime.into(),
        path: String::new(),
        socket: None,
        create: false,
        scrollback_lines: 10_000,
        provenance: None,
        template: None,
    }
}

async fn open_in_pool<'a>(
    catalog: &Catalog,
    connections: &'a mut ConnectionRegistry,
    templates: &TemplateRegistry,
    pool: &'a mut WorkspacePool,
    spec: &WorkspaceSpec,
) -> anyhow::Result<&'a mut crate::workspace::Workspace> {
    let runtime_registry = catalog.runtime_registry();
    let transport_registry = catalog.transport_registry();
    Muxterm::open_spec_parts(
        runtime_registry.as_ref(),
        transport_registry.as_ref(),
        connections,
        templates,
        pool,
        spec,
    )
    .await
}

fn new_runtime(
    catalog: &Catalog,
    connections: &mut ConnectionRegistry,
    spec: &WorkspaceSpec,
) -> anyhow::Result<Box<dyn Runtime>> {
    let runtime_registry = catalog.runtime_registry();
    let transport_registry = catalog.transport_registry();
    Muxterm::new_runtime_parts(
        runtime_registry.as_ref(),
        transport_registry.as_ref(),
        connections,
        spec,
    )
}

#[test]
fn list_order_follows_registration() {
    let mut cat = Catalog::new();
    cat.register_runtime(Box::new(MockDriver {
        id: "shell",
        name: "Shell",
        accepted: &["local"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "tmux",
        name: "tmux",
        accepted: &["local"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    let ids: Vec<_> = cat.runtime_list().into_iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        ["shell", "tmux"],
        "不要按名字重排，登记顺序就是列表顺序"
    );
}

#[test]
fn with_builtins_runtime_list_is_tmux_herdr_shell() {
    let cat = Catalog::with_builtins();
    let ids: Vec<_> = cat.runtime_list().into_iter().map(|r| r.id).collect();
    assert_eq!(ids, ["tmux", "herdr", "shell"]);
    assert!(!ids.iter().any(|id| id == "daemon"));
}

#[test]
fn with_builtins_transport_list_is_local_ssh() {
    let cat = Catalog::with_builtins();
    let ids: Vec<_> = cat.transport_list().into_iter().map(|t| t.id).collect();
    assert_eq!(ids, ["local", "ssh"]);
}

#[test]
fn with_builtins_herdr_reports_worktree_caps() {
    let cat = Catalog::with_builtins();
    let herdr = cat
        .runtime_list()
        .into_iter()
        .find(|r| r.id == "herdr")
        .expect("with_builtins 必须登记 herdr");
    assert!(
        herdr.support.contains(&RuntimeCapability::WorktreeList),
        "Herdr 卡必须带 WorktreeList: {:?}",
        herdr.support
    );
    assert!(herdr.support.contains(&RuntimeCapability::WorktreeCreate));
}

#[test]
fn with_builtins_shell_accepts_local_and_ssh() {
    let cat = Catalog::with_builtins();
    let shell = cat
        .runtime_list()
        .into_iter()
        .find(|runtime| runtime.id == "shell")
        .expect("with_builtins 必须登记 shell");
    assert_eq!(shell.accepted_transports, ["local", "ssh"]);
}

#[test]
fn discover_sessions_fans_out_and_skips_driver_error() {
    let mut cat = Catalog::new();
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "tmux",
        name: "tmux",
        accepted: &["local"],
        support: &[RuntimeCapability::Discover],
        listed: vec![ExistingCandidate {
            runtime_id: "tmux".into(),
            transport_id: String::new(),
            target: String::new(),
            namespace: None,
            name: "mux".into(),
            extra: String::new(),
            ..Default::default()
        }],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "herdr",
        name: "Herdr",
        accepted: &["local"],
        support: &[RuntimeCapability::Discover],
        listed: vec![],
        list_err: true,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    let mut connections = ConnectionRegistry::new();
    let rows = cat
        .discover_sessions(&mut connections, "local", "")
        .expect("扇出不应因单个 Driver 失败");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "mux");
    assert_eq!(rows[0].runtime_id, "tmux");
}

#[test]
fn connect_reuses_arc_for_same_target() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    let n = Arc::new(AtomicUsize::new(0));
    cat.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::clone(&n),
        fail: false,
        targets: vec![TargetInfo::new("ryzen", "ryzen")],
    }));
    let a = cat.connect(&mut connections, "ssh", "ryzen").unwrap();
    let b = cat.connect(&mut connections, "ssh", "ryzen").unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    assert_eq!(n.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn two_opens_same_target_share_one_connect() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    let n = Arc::new(AtomicUsize::new(0));
    cat.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::clone(&n),
        fail: false,
        targets: vec![],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "tmux",
        name: "tmux",
        accepted: &["local", "ssh"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    let templates = TemplateRegistry::default();
    let mut pool = WorkspacePool::default();
    open_in_pool(
        &cat,
        &mut connections,
        &templates,
        &mut pool,
        &mock_spec("tmux", "ssh", Some("ryzen"), "a"),
    )
    .await
    .unwrap();
    open_in_pool(
        &cat,
        &mut connections,
        &templates,
        &mut pool,
        &mock_spec("tmux", "ssh", Some("ryzen"), "b"),
    )
    .await
    .unwrap();
    assert_eq!(
        n.load(Ordering::SeqCst),
        1,
        "同一 SSH target 只 connect 一次"
    );
    assert_eq!(pool.len(), 2);
}

#[tokio::test]
async fn external_connection_registry_reuses_target_across_runtime_builds() {
    let mut cat = Catalog::new();
    let connects = Arc::new(AtomicUsize::new(0));
    cat.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::clone(&connects),
        fail: false,
        targets: vec![],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "mockrt",
        name: "mock",
        accepted: &["ssh"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    let mut connections = ConnectionRegistry::new();

    new_runtime(
        &cat,
        &mut connections,
        &mock_spec("mockrt", "ssh", Some("ryzen"), "first"),
    )
    .unwrap();
    new_runtime(
        &cat,
        &mut connections,
        &mock_spec("mockrt", "ssh", Some("ryzen"), "second"),
    )
    .unwrap();

    assert_eq!(connects.load(Ordering::SeqCst), 1);
    assert_eq!(connections.len(), 1);
}

#[tokio::test]
async fn open_rejects_unknown_runtime() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![],
    }));
    let err = new_runtime(
        &cat,
        &mut connections,
        &mock_spec("unknown", "local", None, "x"),
    )
    .map(|_| ())
    .expect_err("未知 runtime 必须 Err");
    assert!(
        err.to_string().contains("unknown runtime"),
        "禁止悄悄变成 shell: {err}"
    );
}

#[tokio::test]
async fn open_uses_provider_not_spec_factory() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    let opened = Arc::new(AtomicUsize::new(0));
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "mockrt",
        name: "mock",
        accepted: &["local"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::clone(&opened),
    }));
    let templates = TemplateRegistry::default();
    let mut pool = WorkspacePool::default();
    let ws = open_in_pool(
        &cat,
        &mut connections,
        &templates,
        &mut pool,
        &mock_spec("mockrt", "local", None, "demo"),
    )
    .await
    .unwrap();
    assert_eq!(ws.runtime().workspace_runtime(), "mockrt");
    assert_eq!(opened.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn open_resolved_uses_canonical_workspace_name() {
    let mut cat = Catalog::new();
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "herdr",
        name: "Herdr",
        accepted: &["local"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));

    let spec = WorkspaceSpec::herdr("default", "w2", "/tmp/herdr.sock");
    let canonical = ResolvedTargetDescriptor {
        name: "muxterm".into(),
        runtime: crate::projects::TargetRuntime::Herdr,
        transport: crate::projects::TargetTransport::Local,
        path: "/home/example/muxterm".into(),
        socket: Some("/tmp/herdr.sock".into()),
        session: Some("default".into()),
        workspace_id: Some("w2".into()),
    };
    let mut pool = WorkspacePool::default();
    let mut connections = ConnectionRegistry::new();
    let templates = TemplateRegistry::default();
    let runtime_registry = cat.runtime_registry();
    let transport_registry = cat.transport_registry();
    let ws = Muxterm::open_resolved_parts(
        runtime_registry.as_ref(),
        transport_registry.as_ref(),
        &mut connections,
        &templates,
        &mut pool,
        ResolvedTarget { canonical, spec },
    )
    .await
    .unwrap();

    assert_eq!(ws.name(), "muxterm");
}

#[test]
fn refresh_inventory_marks_unreachable_without_opening() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    cat.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: true,
        targets: vec![TargetInfo::new("dead", "dead")],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "tmux",
        name: "tmux",
        accepted: &["ssh"],
        support: &[RuntimeCapability::Discover],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    cat.refresh_inventory(&mut connections)
        .expect("探活失败不应 panic");
    assert_eq!(
        cat.inventory_snapshot().reach("ssh", "dead"),
        Some(Reach::Err)
    );
}

#[test]
fn pool_must_not_special_case_herdr_runtime_string() {
    let src = include_str!("../workspace/pool.rs");
    assert!(
        !src.contains("if spec.runtime == \"herdr\""),
        "open_spec 禁止按 runtime 字符串走 Herdr 旁路；共享连接走 Catalog.connects"
    );
}

#[test]
fn pool_must_not_hold_herdr_sessions_sidecar() {
    let src = include_str!("../workspace/pool.rs");
    assert!(
        !src.contains("herdr_sessions"),
        "WorkspacePool 不再持有 herdr_sessions；Connect 表由调用方持有"
    );
}

/// C7：测试隔离远端 tmux 必须能通过 env 传给 TmuxDriver.list。
#[test]
fn tmux_driver_list_honors_test_remote_socket_env() {
    let src = include_str!("../runtime/tmux/provider.rs");
    assert!(
        src.contains("MUXTERM_TEST_REMOTE_TMUX_SOCKET"),
        "TmuxDriver::list SSH 分支必须读 MUXTERM_TEST_REMOTE_TMUX_SOCKET 传给 list_ssh_tmux_sessions，否则 Host local 测会打到用户默认 server"
    );
}

/// C9：本地 list 也必须能指到隔离 `-L`，才能和 ssh-self 对同一 session 出双份。
#[test]
fn tmux_driver_list_honors_test_local_socket_env() {
    let src = include_str!("../runtime/tmux/provider.rs");
    assert!(
        src.contains("MUXTERM_TEST_LOCAL_TMUX_SOCKET"),
        "TmuxDriver::list 本地分支必须读 MUXTERM_TEST_LOCAL_TMUX_SOCKET 传给 list_local_tmux_sessions，否则 all 的 local 半边会打到用户默认 server"
    );
}

/// C9：`all` 扇出 local 单例 + 每个 SSH target，同名 session 保留两行。
#[test]
fn discover_sessions_all_fans_out_local_and_ssh_targets() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    cat.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("self", "self")],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "tmux",
        name: "tmux",
        accepted: &["local", "ssh"],
        support: &[RuntimeCapability::Discover],
        listed: vec![ExistingCandidate {
            runtime_id: "tmux".into(),
            transport_id: String::new(),
            target: String::new(),
            namespace: None,
            name: "mux-dup".into(),
            extra: String::new(),
            ..Default::default()
        }],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    let rows = cat
        .discover_sessions(&mut connections, "all", "")
        .expect("all 不应 Err");
    assert!(
        rows.iter().any(|s| {
            s.runtime_id == "tmux" && s.transport_id == "local" && s.name == "mux-dup"
        }),
        "all 必须含 local 行 mux-dup: {rows:?}"
    );
    assert!(
        rows.iter().any(|s| {
            s.runtime_id == "tmux"
                && s.transport_id == "ssh"
                && s.target == "self"
                && s.name == "mux-dup"
        }),
        "all 必须含 ssh-self 行 mux-dup（双份，禁止去重）: {rows:?}"
    );
}

/// C9：`all` 禁止串行等每个 SSH host；慢 host 不能把整表拖成超时之和。
#[test]
fn discover_sessions_all_must_fan_out_in_parallel() {
    struct SlowListDriver {
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    impl RuntimeProvider for SlowListDriver {
        fn id(&self) -> &'static str {
            "slow"
        }

        fn name(&self) -> &'static str {
            "slow"
        }

        fn support(&self) -> &'static [RuntimeCapability] {
            &[RuntimeCapability::Discover]
        }

        fn discover(
            &self,
            connect: &dyn TargetConnection,
            _namespace: Option<&str>,
        ) -> RuntimeResult<Vec<ExistingCandidate>> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(100));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(vec![ExistingCandidate {
                runtime_id: "slow".into(),
                transport_id: connect.transport_id().into(),
                target: connect.target().into(),
                namespace: None,
                name: "candidate".into(),
                extra: String::new(),
                ..Default::default()
            }])
        }

        fn new_instance(
            &self,
            _connect: Arc<dyn TargetConnection>,
            _spec: &crate::runtime::RuntimeSpec,
        ) -> RuntimeResult<Box<dyn Runtime>> {
            Ok(Box::new(MockRuntime::with_single_pane()))
        }
    }

    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut cat = Catalog::new();
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    cat.register_transport(Box::new(MockTransport {
        id: "ssh",
        name: "SSH",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: (0..4)
            .map(|n| TargetInfo::new(format!("host-{n}"), format!("host-{n}")))
            .collect(),
    }));
    cat.register_runtime(Box::new(SlowListDriver {
        active,
        max_active: max_active.clone(),
    }));

    let mut connections = ConnectionRegistry::new();
    let rows = cat
        .discover_sessions(&mut connections, "all", "")
        .expect("all 不应 Err");
    assert_eq!(rows.len(), 5, "local + 4 SSH host 都必须返回: {rows:?}");
    assert!(
        max_active.load(Ordering::SeqCst) >= 2,
        "必须观察到多个 connect 同时 list；源码里出现 thread/scope 不算行为证据"
    );
}

#[tokio::test]
async fn incompatible_channel_requirements_are_rejected_without_fallback() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    cat.register_transport(Box::new(MockTransport {
        id: "exec-only",
        name: "Exec only",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "exec-only")],
    }));
    cat.register_runtime(Box::new(UnixSocketOnlyDriver));

    let result = new_runtime(
        &cat,
        &mut connections,
        &mock_spec("unix-only", "exec-only", None, ""),
    );
    assert!(
        result.is_err(),
        "UnixSocket runtime must not silently fall back to Exec"
    );
    let error = result.err().unwrap();
    assert!(error.to_string().contains("requires channels"));
}

#[test]
fn candidate_resolver_maps_project_and_worktree_provenance() {
    use crate::projects::{ProjectTarget, TargetRuntime, TargetTransport};
    use crate::workspace::TemplateName;

    let mut project = Project::new(
        "project-a",
        "Project A",
        ProjectTarget::new(TargetRuntime::Shell, TargetTransport::Local, "/repo"),
    );
    project.template = Some(TemplateName::try_from("default").unwrap());
    project
        .add_worktree(Worktree::new(
            "wt-a",
            "/repo-wt",
            "feature/a",
            "/repo",
            true,
        ))
        .unwrap();
    let projects = vec![project];
    let catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();

    let project_request = OpenRequest {
        candidate: CandidateRef::Project {
            project_id: "project-a".into(),
        },
        intent: ResolveIntent::CreateIfMissing,
        template: None,
        namespace: None,
        activate: true,
    };
    let resolved_project = catalog
        .resolve_open_request(&mut connections, &project_request, &projects)
        .unwrap();
    assert_eq!(
        resolved_project
            .spec
            .provenance
            .as_ref()
            .and_then(|provenance| provenance.project_id.as_ref())
            .map(ToString::to_string),
        Some("project-a".into())
    );
    assert_eq!(
        resolved_project
            .spec
            .template
            .as_ref()
            .map(ToString::to_string),
        Some("default".into())
    );
    assert!(resolved_project.spec.create);

    let worktree_request = OpenRequest {
        candidate: CandidateRef::Worktree {
            project_id: "project-a".into(),
            worktree_id: "wt-a".into(),
        },
        intent: ResolveIntent::AttachOnly,
        template: Some("override".into()),
        namespace: None,
        activate: true,
    };
    let resolved_worktree = catalog
        .resolve_open_request(&mut connections, &worktree_request, &projects)
        .unwrap();
    let provenance = resolved_worktree.spec.provenance.as_ref().unwrap();
    assert_eq!(
        provenance.worktree_id.as_ref().map(ToString::to_string),
        Some("wt-a".into())
    );
    assert_eq!(resolved_worktree.spec.path, "/repo-wt");
    assert_eq!(
        resolved_worktree
            .spec
            .template
            .as_ref()
            .map(ToString::to_string),
        Some("override".into())
    );
}

#[test]
fn tmux_generic_worktree_session_is_project_slash_worktree() {
    use crate::projects::{ProjectTarget, TargetRuntime, TargetTransport};

    assert_eq!(
        Catalog::with_builtins()
            .runtime("tmux")
            .and_then(|provider| provider.worktree_session_name("muxterm", "feature/a"))
            .as_deref(),
        Some("muxterm/feature-a")
    );

    let mut project = Project::new(
        "muxterm",
        "Muxterm",
        ProjectTarget::new(TargetRuntime::Tmux, TargetTransport::Local, "/repo"),
    );
    project
        .add_worktree(Worktree::new(
            "feature/a",
            "/repo-wt",
            "feature/a",
            "/repo",
            true,
        ))
        .unwrap();
    let catalog = Catalog::with_builtins();
    let mut connections = ConnectionRegistry::new();
    let resolved = catalog
        .resolve_open_request(
            &mut connections,
            &OpenRequest {
                candidate: CandidateRef::Worktree {
                    project_id: "muxterm".into(),
                    worktree_id: "feature/a".into(),
                },
                intent: ResolveIntent::CreateIfMissing,
                template: None,
                namespace: None,
                activate: true,
            },
            &[project],
        )
        .unwrap();
    assert_eq!(resolved.spec.session, "muxterm/feature-a");
    assert!(resolved.spec.create);
}

#[test]
fn candidate_resolver_rehydrates_existing_identity_without_display_fields() {
    let mut catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    catalog.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![],
    }));
    catalog.register_runtime(Box::new(MockDriver {
        id: "tmux",
        name: "tmux",
        accepted: &["local"],
        support: &[],
        listed: vec![ExistingCandidate {
            runtime_id: "tmux".into(),
            transport_id: "local".into(),
            target: String::new(),
            namespace: None,
            name: "display-name".into(),
            extra: "wire-detail".into(),
            session: Some("demo".into()),
            socket: Some("muxterm-test-candidate".into()),
            workspace_id: None,
            ..Default::default()
        }],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));

    let request = OpenRequest {
        candidate: CandidateRef::Existing {
            identity: ExistingCandidateRef {
                runtime_id: "tmux".into(),
                transport_id: "local".into(),
                target: String::new(),
                session: Some("demo".into()),
                socket: Some("muxterm-test-candidate".into()),
                workspace_id: None,
                worktree_path: None,
            },
        },
        intent: ResolveIntent::AttachOnly,
        template: None,
        namespace: None,
        activate: true,
    };
    let resolved = catalog
        .resolve_open_request(&mut connections, &request, &[])
        .unwrap();
    assert_eq!(resolved.canonical.name, "display-name");
    assert_eq!(resolved.spec.session, "demo");
    assert_eq!(
        resolved.spec.socket.as_deref(),
        Some("muxterm-test-candidate")
    );
    assert!(!resolved.spec.create);

    let all_view_request = OpenRequest {
        candidate: CandidateRef::Existing {
            identity: ExistingCandidateRef {
                runtime_id: "tmux".into(),
                transport_id: "local".into(),
                target: "local".into(),
                session: Some("demo".into()),
                socket: Some("muxterm-test-candidate".into()),
                workspace_id: None,
                worktree_path: None,
            },
        },
        intent: ResolveIntent::AttachOnly,
        template: None,
        namespace: None,
        activate: true,
    };
    let resolved_all_view = catalog
        .resolve_open_request(&mut connections, &all_view_request, &[])
        .unwrap();
    assert_eq!(resolved_all_view.canonical.name, "display-name");
}

fn single_pane_template() -> WorkspaceTemplate {
    WorkspaceTemplate {
        name: TemplateName::try_from("single").unwrap(),
        tabs: vec![TabTemplate {
            name: Some("templated".into()),
            active: true,
            layout: TemplateLayout::Pane(PaneTemplate {
                command: None,
                cwd: None,
                env: Default::default(),
                focus: false,
            }),
        }],
    }
}

#[tokio::test]
async fn catalog_applies_templates_only_to_create_specs() {
    let mut cat = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    cat.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    cat.register_runtime(Box::new(MockDriver {
        id: "mock",
        name: "Mock",
        accepted: &["local"],
        support: &[],
        listed: vec![],
        list_err: false,
        opened: Arc::new(AtomicUsize::new(0)),
    }));
    let templates = TemplateRegistry::new(vec![single_pane_template()]).unwrap();

    let template_name = TemplateName::try_from("single").unwrap();
    let mut attach = mock_spec("mock", "local", None, "attach");
    attach.template = Some(template_name.clone());
    let attach_id = attach.id();
    let mut pool = WorkspacePool::default();
    open_in_pool(&cat, &mut connections, &templates, &mut pool, &attach)
        .await
        .unwrap();
    assert!(
        pool.get(&attach_id)
            .unwrap()
            .template_apply_report()
            .is_none(),
        "attach must not apply a template"
    );

    let mut create = mock_spec("mock", "local", None, "create");
    create.create = true;
    create.template = Some(template_name);
    let create_id = create.id();
    open_in_pool(&cat, &mut connections, &templates, &mut pool, &create)
        .await
        .unwrap();
    let report = pool
        .get(&create_id)
        .unwrap()
        .template_apply_report()
        .expect("create must finish the single-pane template");
    assert!(report.completed);
    assert_eq!(report.applied_tabs, 1);
    assert_eq!(report.applied_panes, 1);
}

#[tokio::test]
async fn candidate_resolver_rehydrates_recent_from_core_descriptor() {
    use crate::projects::{TargetRuntime, TargetTransport};

    let catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    let spec = WorkspaceSpec::local_shell("/repo");
    let workspace_id = spec.id();
    let mut pool = WorkspacePool::default();
    pool.open(workspace_id.clone(), "recent".into(), |_| {
        Box::new(MockRuntime::with_single_pane())
    })
    .await
    .unwrap();
    let canonical = ResolvedTargetDescriptor::new(
        "Recent Project",
        TargetRuntime::Shell,
        TargetTransport::Local,
        "/repo",
    );
    let key = canonical.identity_key();
    pool.get_mut(&workspace_id)
        .unwrap()
        .set_resolved_target(ResolvedTarget {
            canonical,
            spec: spec.clone(),
        });

    let request = OpenRequest {
        candidate: CandidateRef::Recent { key },
        intent: ResolveIntent::AttachOnly,
        template: None,
        namespace: None,
        activate: true,
    };
    let recent = pool
        .get(&workspace_id)
        .and_then(|workspace| workspace.resolved_target().cloned())
        .into_iter()
        .collect::<Vec<_>>();
    let resolved = catalog
        .resolve_open_request_with_recent(&mut connections, &request, &[], &recent)
        .unwrap();
    assert_eq!(resolved.spec, spec);
    assert_eq!(resolved.canonical.name, "Recent Project");
}

#[tokio::test]
async fn catalog_candidates_aggregates_four_kinds_and_marks_pool_membership() {
    use crate::projects::{ProjectTarget, TargetRuntime, TargetTransport};
    use crate::workspace::WorkspaceProvenance;

    let mut project = Project::new(
        "project-a",
        "Project A",
        ProjectTarget::new(TargetRuntime::Tmux, TargetTransport::Local, "/repo"),
    );
    project.target.set_session(Some("demo".into()));
    project
        .target
        .set_socket(Some("muxterm-test-candidates".into()));
    project
        .add_worktree(Worktree::new(
            "wt-a",
            "/repo-wt",
            "feature/a",
            "/repo",
            true,
        ))
        .unwrap();

    let existing = ExistingCandidate {
        runtime_id: "tmux".into(),
        transport_id: "local".into(),
        target: String::new(),
        namespace: None,
        name: "demo".into(),
        extra: "wire-detail".into(),
        session: Some("demo".into()),
        socket: Some("muxterm-test-candidates".into()),
        workspace_id: None,
        ..Default::default()
    };
    let spec =
        WorkspaceSpec::local_tmux(Some("demo".into()), Some("muxterm-test-candidates".into()));
    let workspace_id = spec.id();
    let catalog = Catalog::new();
    let mut pool = WorkspacePool::default();
    pool.open(workspace_id.clone(), "demo".into(), |_| {
        Box::new(MockRuntime::with_single_pane())
    })
    .await
    .unwrap();
    pool.get_mut(&workspace_id)
        .unwrap()
        .set_resolved_target(ResolvedTarget {
            canonical: ResolvedTargetDescriptor::from_project_target(
                &project.name,
                &project.target,
            ),
            spec,
        });
    pool.get_mut(&workspace_id)
        .unwrap()
        .set_provenance(Some(WorkspaceProvenance::project("project-a")));

    let rows = catalog.candidates(&[project], &[existing], 1, &pool);
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter().map(|row| row.kind).collect::<Vec<_>>(),
        vec![
            crate::protocol::candidate::CandidateKind::Project,
            crate::protocol::candidate::CandidateKind::Worktree,
            crate::protocol::candidate::CandidateKind::Existing,
            crate::protocol::candidate::CandidateKind::Recent,
        ]
    );
    assert!(
        rows[0].in_pool.is_some(),
        "project provenance should be indexed"
    );
    assert!(
        rows[2].in_pool.is_some(),
        "existing identity should be indexed"
    );
    assert_eq!(rows[3].in_pool, Some(workspace_id));
}

/// 未打开的 Herdr worktree：按 checkout 路径在同一个 session 上打开，
/// 打开后返回新 workspace id；同名 workspace 绝不参与。
struct WorktreeDriver {
    listed: Vec<ExistingCandidate>,
    created: Arc<AtomicUsize>,
}

impl RuntimeProvider for WorktreeDriver {
    fn id(&self) -> &'static str {
        "herdr"
    }
    fn name(&self) -> &'static str {
        "herdr"
    }
    fn support(&self) -> &'static [RuntimeCapability] {
        &[]
    }
    fn discover(
        &self,
        connect: &dyn TargetConnection,
        _namespace: Option<&str>,
    ) -> RuntimeResult<Vec<ExistingCandidate>> {
        Ok(self
            .listed
            .clone()
            .into_iter()
            .map(|mut row| {
                row.transport_id = connect.transport_id().to_string();
                row.target = connect.target().to_string();
                row
            })
            .collect())
    }
    fn new_instance(
        &self,
        _connect: Arc<dyn TargetConnection>,
        _spec: &crate::runtime::RuntimeSpec,
    ) -> RuntimeResult<Box<dyn Runtime>> {
        Err(crate::runtime::RuntimeError::Unsupported {
            operation: "NewInstance",
        })
    }
    fn create_identity(
        &self,
        _connect: &dyn TargetConnection,
        spec: &crate::runtime::RuntimeSpec,
        label: Option<&str>,
    ) -> RuntimeResult<crate::runtime::RuntimeSpec> {
        assert_eq!(spec.path, "/Yak/yaklang-worktrees/mitm");
        assert_eq!(label, Some("yaklang"));
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(crate::runtime::RuntimeSpec {
            path: "wNEW".into(),
            ..spec.clone()
        })
    }
}

#[test]
fn resolve_existing_candidate_opens_an_unopened_herdr_worktree() {
    let worktree = ExistingCandidate {
        runtime_id: "herdr".into(),
        transport_id: "local".into(),
        target: String::new(),
        namespace: Some("default".into()),
        name: "yaklang".into(),
        extra: String::new(),
        session: Some("default".into()),
        socket: Some("/tmp/herdr.sock".into()),
        workspace_id: None,
        worktree_path: Some("/Yak/yaklang-worktrees/mitm".into()),
        branch: "fix/mitm".into(),
    };
    let created = Arc::new(AtomicUsize::new(0));
    let mut catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    catalog.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    catalog.register_runtime(Box::new(WorktreeDriver {
        listed: vec![worktree.clone()],
        created: created.clone(),
    }));
    let request = OpenRequest {
        candidate: CandidateRef::Existing {
            identity: ExistingCandidateRef {
                runtime_id: "herdr".into(),
                transport_id: "local".into(),
                target: String::new(),
                session: Some("default".into()),
                socket: Some("/tmp/herdr.sock".into()),
                workspace_id: None,
                worktree_path: Some("/Yak/yaklang-worktrees/mitm".into()),
            },
        },
        intent: ResolveIntent::CreateIfMissing,
        template: None,
        namespace: None,
        activate: true,
    };
    let resolved = catalog
        .resolve_open_request(&mut connections, &request, &[])
        .expect("未打开的 worktree 必须能按路径打开");
    assert_eq!(created.load(Ordering::SeqCst), 1, "必须走 create");
    assert_eq!(resolved.canonical.workspace_id.as_deref(), Some("wNEW"));
    assert_eq!(resolved.canonical.path, "/Yak/yaklang-worktrees/mitm");
    assert_eq!(resolved.spec.path, "wNEW", "product id 用新 workspace id");
    assert_eq!(resolved.spec.session, "default");
    assert_eq!(resolved.spec.socket.as_deref(), Some("/tmp/herdr.sock"));

    // 别人已经把它打开了：直接 attach，不能再 create 一次。
    let opened = ExistingCandidate {
        workspace_id: Some("wELSE".into()),
        ..worktree
    };
    let mut catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    catalog.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    catalog.register_runtime(Box::new(WorktreeDriver {
        listed: vec![opened],
        created: created.clone(),
    }));
    let attached = catalog
        .resolve_open_request(&mut connections, &request, &[])
        .expect("已经打开的 worktree 必须 attach");
    assert_eq!(created.load(Ordering::SeqCst), 1, "attach 不能再 create");
    assert_eq!(attached.canonical.workspace_id.as_deref(), Some("wELSE"));
}

#[test]
fn resolve_existing_candidate_rejects_a_removed_herdr_worktree() {
    let mut catalog = Catalog::new();
    let mut connections = ConnectionRegistry::new();
    catalog.register_transport(Box::new(MockTransport {
        id: "local",
        name: "Local",
        connects: Arc::new(AtomicUsize::new(0)),
        fail: false,
        targets: vec![TargetInfo::new("", "local")],
    }));
    catalog.register_runtime(Box::new(WorktreeDriver {
        listed: Vec::new(),
        created: Arc::new(AtomicUsize::new(0)),
    }));
    let request = OpenRequest {
        candidate: CandidateRef::Existing {
            identity: ExistingCandidateRef {
                runtime_id: "herdr".into(),
                transport_id: "local".into(),
                target: String::new(),
                session: Some("default".into()),
                socket: Some("/tmp/herdr.sock".into()),
                workspace_id: None,
                worktree_path: Some("/gone".into()),
            },
        },
        intent: ResolveIntent::CreateIfMissing,
        template: None,
        namespace: None,
        activate: true,
    };
    let error = catalog
        .resolve_open_request(&mut connections, &request, &[])
        .expect_err("worktree 没了必须明确失败");
    assert!(
        matches!(error, ResolveError::ExistingCandidateNotFound { .. }),
        "{error:?}"
    );
}
