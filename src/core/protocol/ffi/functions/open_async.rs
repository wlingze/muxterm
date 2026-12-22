//! 非阻塞产品打开：后台只拥有待打开 Workspace，现有池与 FFI 缓冲仍归主线程。
use std::ffi::{c_char, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::catalog::ResolvedTarget;
use crate::muxterm::Muxterm;
use crate::protocol::candidate::{CandidateRef, OpenRequest};
use crate::transport::ConnectionRegistry;
use crate::workspace::Workspace;

use super::support::{json_error, json_open_error, json_string, MuxtermHandle};

enum Opened {
    Existing(Box<ResolvedTarget>),
    New(Box<Workspace>),
}

/// 一次打开请求最多占住 `pending_open` 多久。
///
/// 前端 30s 就放弃（`OPEN_TIMEOUT`），Core 不能永远留着它：一次挂住的
/// SSH channel open 会让之后**所有**打开都返回「already pending」，
/// 用户只能重启应用（2026-11-30 真机就是这样）。
const OPEN_PENDING_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct PendingOpen {
    receiver: Receiver<(ConnectionRegistry, anyhow::Result<Opened>)>,
    request: Option<OpenRequest>,
    started_at: Instant,
}

impl PendingOpen {
    /// worker 超过 `OPEN_PENDING_TIMEOUT` 没回结果：这次打开已经死了。
    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.started_at) >= OPEN_PENDING_TIMEOUT
    }
}

/// Start one asynchronous open without moving or borrowing the live pool.
/// # Safety
/// `h` is a live exclusively accessed handle; `request` is a valid C string.
#[no_mangle]
pub unsafe extern "C" fn muxterm_open_start_json(
    h: *mut MuxtermHandle,
    request: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() || request.is_null() {
            return json_error("handle or request is null");
        }
        let handle = &mut *h;
        if let Some(pending) = handle.pending_open.as_ref() {
            if !pending.expired(Instant::now()) {
                return json_error("a workspace open is already pending");
            }
            // 挂住的旧打开已经不可能再被采纳：丢点它，让新请求继续。
            tracing::warn!(
                target = "muxterm::open",
                "上一个打开请求超时未完成，丢弃后重试"
            );
            handle.pending_open = None;
        }
        let value: serde_json::Value = match CStr::from_ptr(request)
            .to_str()
            .ok()
            .and_then(|text| serde_json::from_str(text).ok())
        {
            Some(request) => request,
            None => return json_error("invalid open request"),
        };
        let target = value
            .get("target")
            .and_then(super::catalog::target_config_from_json);
        let request: Option<OpenRequest> = serde_json::from_value(value.clone()).ok();
        if target.is_none() && request.is_none() {
            return json_error("invalid open request or target");
        }
        let intent =
            if value.get("intent").and_then(|value| value.as_str()) == Some("create_if_missing") {
                crate::protocol::candidate::ResolveIntent::CreateIfMissing
            } else {
                crate::protocol::candidate::ResolveIntent::AttachOnly
            };
        let runtimes = handle.runtime_registry.clone();
        let transports = handle.transport_registry.clone();
        let catalog =
            crate::catalog::Catalog::from_registries(runtimes.clone(), transports.clone());
        let mut connections = handle.connections.clone();
        let projects = handle.projects.list_projects().to_vec();
        let recent: Vec<_> = handle
            .pool
            .list()
            .into_iter()
            .filter_map(|workspace| workspace.resolved_target().cloned())
            .collect();
        let templates = handle.templates.clone();
        let executor = handle.rt.handle().clone();
        let worker_request = request.clone();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("muxterm-open".into())
            .spawn(move || {
                let _runtime_context = executor.enter();
                let result = catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<Opened> {
                    let resolved = if let Some(target) = &target {
                        catalog.resolve_target(&mut connections, target, intent)?
                    } else {
                        catalog.resolve_open_request_with_recent(
                            &mut connections,
                            worker_request
                                .as_ref()
                                .expect("validated candidate request"),
                            &projects,
                            &recent,
                        )?
                    };
                    if recent
                        .iter()
                        .any(|old| old.workspace_id() == resolved.workspace_id())
                    {
                        return Ok(Opened::Existing(Box::new(resolved)));
                    }
                    let spec = &resolved.spec;
                    let runtime =
                        Muxterm::new_runtime_parts(&runtimes, &transports, &mut connections, spec)?;
                    let mut workspace = Workspace::new_with_scrollback(
                        spec.id(),
                        spec.name(),
                        runtime,
                        spec.scrollback_lines as usize,
                    );
                    executor.block_on(workspace.connect())?;
                    if spec.create {
                        if let Some(template) = spec
                            .template
                            .as_ref()
                            .and_then(|name| templates.get(name))
                            .cloned()
                        {
                            workspace.start_template(template)?;
                        }
                    }
                    workspace.set_resolved_target(resolved);
                    Ok(Opened::New(Box::new(workspace)))
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("workspace open panicked")));
                let _ = sender.send((connections, result));
            });
        if let Err(error) = spawned {
            return json_error(error);
        }
        handle.pending_open = Some(PendingOpen {
            receiver,
            request,
            started_at: Instant::now(),
        });
        json_string(serde_json::json!({"ok": true}))
    }))
    .unwrap_or_else(|_| json_error("open start panic"))
}

/// Poll and adopt the completed workspace on the FFI owner thread.
/// `activate` is decided at completion so navigation during loading is preserved.
/// # Safety
/// `h` is a live exclusively accessed handle.
#[no_mangle]
pub unsafe extern "C" fn muxterm_open_poll_json(
    h: *mut MuxtermHandle,
    activate: bool,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() { return json_error("handle is null"); }
        let handle = &mut *h;
        let Some(pending) = handle.pending_open.as_ref() else {
            return json_error("no workspace open pending");
        };
        let expired = pending.expired(Instant::now());
        let received = match pending.receiver.try_recv() {
            Ok(received) => received,
            Err(TryRecvError::Empty) if expired => {
                // 先把 pending 清掉再报错：否则前端重试还是被拒。
                handle.pending_open = None;
                return json_error(
                    "workspace open timed out after 30s (the remote channel never answered)",
                );
            }
            Err(TryRecvError::Empty) => {
                return json_string(serde_json::json!({"ok": true, "pending": true}))
            }
            Err(TryRecvError::Disconnected) => {
                handle.pending_open = None;
                return json_error("workspace open worker disconnected");
            }
        };
        let pending = handle.pending_open.take().expect("pending open");
        handle.connections.merge(received.0);
        let opened = match received.1 {
            Ok(opened) => opened,
            // Resolver 失败（namespace 选择 / 没有运行中的 Herdr / 同名歧义）
            // 保留结构化错误信封：前端要按 code 与 namespaces 渲染选择列表。
            Err(error) => return json_open_error(&error),
        };
        let resolved = match &opened {
            Opened::Existing(resolved) => resolved.as_ref(),
            Opened::New(workspace) => workspace.resolved_target().expect("resolved workspace"),
        };
        let id = resolved.workspace_id();
        if let Some(existing) = handle.pool.get(&id) {
            if existing.resolved_target().map(|old| &old.spec) != Some(&resolved.spec) {
                return json_error("workspace identity conflicts with existing specification");
            }
        } else {
            let Opened::New(workspace) = opened else {
                return json_error("workspace was closed while opening; retry to open it again");
            };
            let previous = handle.pool.active_id().cloned();
            handle.pool.insert_connected(*workspace);
            if !activate {
                if let Some(previous) = previous { handle.pool.activate(&previous); }
            }
        }
        if activate {
            handle.pool.activate(&id);
            handle.record_attach(&id);
        }
        if let Some(OpenRequest { candidate: CandidateRef::Worktree { project_id, worktree_id }, .. }) = pending.request {
            if let Some(worktree) = handle.projects.store_mut()
                .get_mut(&crate::projects::ProjectId::from(project_id.as_str()))
                .and_then(|project| project.worktree_mut(&crate::projects::WorktreeId::from(worktree_id.as_str()))) {
                worktree.open_workspace = Some(id.clone());
            }
        }
        let workspace = handle.pool.get(&id).expect("adopted workspace");
        json_string(serde_json::json!({"ok": true, "pending": false,
            "id": id.as_str(), "name": workspace.name(),
            "resolved_target": workspace.resolved_target().map(super::catalog::resolved_target_json),
        }))
    })).unwrap_or_else(|_| json_error("open completion panic"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ffi::{muxterm_catalog_new, muxterm_free, muxterm_free_string};
    use std::ffi::CString;
    use std::time::{Duration, Instant};

    fn value(ptr: *mut c_char) -> serde_json::Value {
        assert!(!ptr.is_null());
        let text = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { muxterm_free_string(ptr) };
        serde_json::from_str(&text).expect("open json")
    }

    /// 一个永远不回结果的 pending open，开始时间拨到超时之前。
    fn stalled_pending(h: *mut MuxtermHandle) {
        let (sender, receiver) = mpsc::channel();
        std::mem::forget(sender); // 通道不 Disconnect，模拟 worker 挂住
        unsafe {
            (*h).pending_open = Some(PendingOpen {
                receiver,
                request: None,
                started_at: Instant::now() - OPEN_PENDING_TIMEOUT - Duration::from_secs(1),
            });
        }
    }

    /// 一次挂住的打开不能把之后**所有**打开都堵死。
    ///
    /// 真机：SSH channel open 挂住 → 前端 30s 放弃 → Core 的 `pending_open`
    /// 永远留着 → 之后每次打开都返回「a workspace open is already pending」，
    /// 用户只能重启应用（截图里的红字就是这个）。
    #[test]
    fn expired_pending_open_does_not_block_the_next_open() {
        let h = muxterm_catalog_new();
        assert!(!h.is_null());
        stalled_pending(h);
        let request = CString::new("{}").expect("request");
        let result = value(unsafe { muxterm_open_start_json(h, request.as_ptr()) });
        assert_eq!(result["ok"], false, "空请求必须被拒绝: {result}");
        let message = result["error"].as_str().unwrap_or_default().to_string();
        assert!(
            !message.contains("already pending"),
            "stale pending 必须先丢掉再处理新请求：{message}"
        );
        unsafe { muxterm_free(h) };
    }

    /// Resolver 的 namespace 选择错误必须带结构化候选，不能只剩一句
    /// 拼出来的文案：GPUI 靠 `namespaces` 渲染选择列表，再把选中的 name
    /// 放进 OpenRequest 重试。
    #[test]
    fn open_poll_preserves_structured_namespace_choices() {
        let h = muxterm_catalog_new();
        assert!(!h.is_null());
        let (sender, receiver) = mpsc::channel::<(ConnectionRegistry, anyhow::Result<Opened>)>();
        let error = anyhow::Error::new(crate::catalog::ResolveError::NamespaceChoiceRequired {
            identity: "17:herdr-provisional|3:ssh|5:ryzen".into(),
            candidates: vec![
                crate::catalog::NamespaceChoice {
                    name: "default".into(),
                    socket: Some("/home/wlz/.config/herdr/herdr.sock".into()),
                },
                crate::catalog::NamespaceChoice {
                    name: "dsh-ga-main-compare".into(),
                    socket: Some(
                        "/home/wlz/.config/herdr/sessions/dsh-ga-main-compare/herdr.sock".into(),
                    ),
                },
            ],
        });
        sender
            .send((ConnectionRegistry::new(), Err(error)))
            .expect("pending open result");
        unsafe {
            (*h).pending_open = Some(PendingOpen {
                receiver,
                request: None,
                started_at: Instant::now(),
            });
        }

        let result = value(unsafe { muxterm_open_poll_json(h, false) });
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "namespace_choice_required");
        assert_eq!(result["error"]["namespaces"][0]["name"], "default");
        assert_eq!(
            result["error"]["namespaces"][0]["socket"],
            "/home/wlz/.config/herdr/herdr.sock"
        );
        assert_eq!(
            result["error"]["namespaces"][1]["name"],
            "dsh-ga-main-compare"
        );
        unsafe { muxterm_free(h) };
    }

    /// 超时的 pending 由 poll 报可读错误并清掉，前端能显示原因、还能重试。
    #[test]
    fn polling_an_expired_open_reports_timeout_and_clears() {
        let h = muxterm_catalog_new();
        assert!(!h.is_null());
        stalled_pending(h);
        let result = value(unsafe { muxterm_open_poll_json(h, false) });
        assert_eq!(result["ok"], false, "{result}");
        let message = result["error"].as_str().unwrap_or_default();
        assert!(
            message.contains("timed out"),
            "错误要说明是打开超时：{message}"
        );
        unsafe {
            assert!(
                (*h).pending_open.is_none(),
                "报错后必须清掉 pending，否则下一次打开还是被拒"
            );
            muxterm_free(h);
        }
    }
}
