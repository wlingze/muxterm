//! 本机 web 服务端口的前端状态：当前列表 + 新端口提示时间线。
//!
//! Core 每次轮询返回完整快照（`muxterm_workspace_ports_json`），前端自己
//! 按 `(port, pane)` 做 diff：新增的端口弹一条 toast，消失的直接从列表里
//! 掉。徽标数字 = 当前端口数，点状态点打开端口面板。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::frontend::gpui::model::text_input::TextInput;
use crate::frontend::utils::corebridge::{
    ClientMachinePort, ClientManualForward, ClientSshPort, ClientSshPortListing,
    ClientWorkspacePort,
};

/// 新端口提示的停留时间：够看清端口号和进程名，又不至于挡视线。
pub const PORT_TOAST_HOLD: Duration = Duration::from_secs(4);
/// 同时最多显示几条提示：一次起十个服务的场景不应该铺满屏幕。
pub const PORT_TOAST_LIMIT: usize = 3;

/// 一条「新端口已监听」提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortToast {
    pub port: u16,
    pub process: String,
    pub url: String,
    /// 到期时刻；`None` 表示用户还没关，但 UI 只按时间清理。
    pub until: Instant,
}

impl PortToast {
    pub fn is_active(&self, now: Instant) -> bool {
        now < self.until
    }
}

/// 端口面板 + 状态点徽标的共享状态。
#[derive(Debug, Default)]
pub struct PortsState {
    /// 当前端口快照（Core 返回的完整列表）。
    pub ports: Vec<ClientWorkspacePort>,
    /// 归属不到本 workspace 的本机监听端口（面板的「本机」区）。
    pub machine: Vec<ClientMachinePort>,
    /// 用户手动添加的转发（会话级，Core 持有 listener）。
    pub forwards: Vec<ClientManualForward>,
    /// SSH 工作区：远端端口 + 转发状态（Core 的 `ssh_ports_json`）。
    /// 本机工作区始终为空。
    pub ssh_ports: Vec<ClientSshPort>,
    /// 远端端口在浏览器里的主机名（`ssh -G` 解析结果）。
    pub ssh_host: Option<String>,
    pub ssh_host_error: Option<String>,
    /// 远端监听扫描还没返回。
    pub ssh_scan_pending: bool,
    pub ssh_scan_error: Option<String>,
    /// 当前面板对应的 workspace 是不是 SSH：决定列表结构与触发的 FFI。
    pub is_ssh: bool,
    /// 手动转发输入框：端口号。
    pub add_port: TextInput,
    /// 绑定范围：`true` = `0.0.0.0`（局域网可见），默认 `false` = `127.0.0.1`。
    pub add_lan: bool,
    /// 上一次转发动作的失败原因（端口非法、SSH workspace 等）。
    pub action_error: Option<String>,
    /// 上一次快照的身份集合，用来判断「新」端口。
    seen: HashSet<(u16, u32)>,
    /// 是否已经有过第一份成功快照：首帧不弹 toast，否则打开窗口就刷一屏。
    primed: bool,
    /// 新端口提示（按时间先后）。
    pub toasts: Vec<PortToast>,
    /// 扫描还没返回。
    pub pending: bool,
    /// 扫描失败原因（`lsof`/`ss` 都不可用等）。
    pub error: Option<String>,
    /// 上一次轮询时间。
    pub polled_at: Option<Instant>,
}

impl PortsState {
    /// 吃掉一份新快照，返回需要弹 toast 的新端口。
    pub fn apply(
        &mut self,
        ports: Vec<ClientWorkspacePort>,
        machine: Vec<ClientMachinePort>,
        forwards: Vec<ClientManualForward>,
        pending: bool,
        error: Option<String>,
        now: Instant,
    ) -> Vec<ClientWorkspacePort> {
        let current: HashSet<(u16, u32)> =
            ports.iter().map(|port| (port.port, port.pane_id)).collect();
        let added = if self.primed {
            ports
                .iter()
                .filter(|port| !self.seen.contains(&(port.port, port.pane_id)))
                .cloned()
                .collect::<Vec<_>>()
        } else {
            // 第一份快照只建立基线：打开窗口时已经在跑的服务不算「新启动」。
            self.primed = true;
            Vec::new()
        };
        self.seen = current;
        self.ports = ports;
        self.machine = machine;
        self.forwards = forwards;
        self.pending = pending;
        self.error = error;
        self.is_ssh = false;
        self.ssh_ports.clear();
        self.ssh_host = None;
        self.ssh_host_error = None;
        self.ssh_scan_pending = false;
        self.ssh_scan_error = None;
        self.polled_at = Some(now);
        for port in &added {
            self.push_toast(port, now);
        }
        added
    }

    /// 输入框里的端口号（1–65535）。
    pub fn pending_target_port(&self) -> Option<u16> {
        let text = self.add_port.text();
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        text.parse::<u16>().ok().filter(|port| *port != 0)
    }

    /// 切换绑定范围（`127.0.0.1` ⇄ `0.0.0.0`）。
    pub fn toggle_bind(&mut self) {
        self.add_lan = !self.add_lan;
    }

    /// 提交后清空输入框（成败都清：失败原因显示在 `action_error`）。
    pub fn clear_input(&mut self) {
        self.add_port.clear();
    }

    /// 面板是不是完全空的（转发 / 归属 / 本机 / 远端都没有）。
    pub fn is_blank(&self) -> bool {
        self.ports.is_empty()
            && self.machine.is_empty()
            && self.forwards.is_empty()
            && self.ssh_ports.is_empty()
    }

    /// 吃掉一份 SSH 远端端口快照。
    ///
    /// 有本地端口的条目同时投影成 `forwards`，复用本机转发行的渲染与停止动作；
    /// 其余条目留在 `ssh_ports` 里，面板按「转发中 / 失败 / 可转发」展示。
    pub fn apply_ssh(&mut self, listing: ClientSshPortListing, now: Instant) {
        self.is_ssh = true;
        self.ssh_host = listing.remote_host;
        self.ssh_host_error = listing.remote_host_error;
        self.ssh_scan_pending = listing.scan_pending;
        self.ssh_scan_error = listing.scan_error.clone();
        self.forwards = listing
            .ports
            .iter()
            .filter_map(|port| {
                port.local_port.map(|local_port| ClientManualForward {
                    target_port: port.remote_port,
                    local_port,
                    bind: if port.lan_access_enabled {
                        "0.0.0.0".into()
                    } else {
                        "127.0.0.1".into()
                    },
                    url: format!("http://127.0.0.1:{local_port}"),
                })
            })
            .collect();
        self.ssh_ports = listing.ports;
        self.ports.clear();
        self.machine.clear();
        self.pending = listing.scan_pending;
        self.error = listing.scan_error;
        self.polled_at = Some(now);
    }

    fn push_toast(&mut self, port: &ClientWorkspacePort, now: Instant) {
        let toast = PortToast {
            port: port.port,
            process: if port.process.is_empty() {
                "unknown".to_string()
            } else {
                port.process.clone()
            },
            url: port.url.clone(),
            until: now + PORT_TOAST_HOLD,
        };
        // 同一端口重复提示没有意义（复用同一行）。
        self.toasts.retain(|existing| existing.port != toast.port);
        self.toasts.push(toast);
        if self.toasts.len() > PORT_TOAST_LIMIT {
            let excess = self.toasts.len() - PORT_TOAST_LIMIT;
            self.toasts.drain(..excess);
        }
    }

    /// 清掉过期提示（每帧调用，返回是否有变化）。
    pub fn expire_toasts(&mut self, now: Instant) -> bool {
        let before = self.toasts.len();
        self.toasts.retain(|toast| toast.is_active(now));
        before != self.toasts.len()
    }

    /// 用户手动关掉一条提示。
    pub fn dismiss_toast(&mut self, port: u16) -> bool {
        let before = self.toasts.len();
        self.toasts.retain(|toast| toast.port != port);
        before != self.toasts.len()
    }

    /// 提交转发后立刻把行标成「转发中」：SSH 隧道要等 OpenSSH 连上，
    /// 下一次轮询（1.5s）之前不能让用户以为点击没反应。
    pub fn mark_pending_ssh(&mut self, remote_port: u16) {
        if self
            .ssh_ports
            .iter()
            .any(|port| port.remote_port == remote_port)
        {
            return;
        }
        self.ssh_ports.push(ClientSshPort {
            remote_port,
            local_port: None,
            pending: true,
            error: None,
            discovered: false,
            lan_access_enabled: false,
        });
        self.ssh_ports.sort_by_key(|port| port.remote_port);
    }

    /// 停止转发后立刻收掉行：不让停掉的转发行在轮询前继续显示成本地端口。
    pub fn mark_stopped_ssh(&mut self, remote_port: u16) {
        self.ssh_ports
            .retain(|port| port.remote_port != remote_port);
        self.forwards
            .retain(|forward| forward.target_port != remote_port);
    }

    /// 某个远端端口是否正在起隧道（按钮去重用）。
    pub fn pending_ssh_port(&self, remote_port: u16) -> bool {
        self.ssh_ports
            .iter()
            .any(|port| port.remote_port == remote_port && port.pending)
    }

    /// 状态点徽标：当前端口数（0 = 不显示徽标）。SSH 工作区数远端端口。
    pub fn badge(&self) -> Option<String> {
        let count = if self.is_ssh {
            self.ssh_ports.len()
        } else {
            self.ports.len()
        };
        (count > 0).then(|| count.to_string())
    }

    /// 是否到了下一次轮询时间。
    pub fn is_due(&self, now: Instant, interval: Duration) -> bool {
        self.polled_at
            .is_none_or(|at| now.duration_since(at) >= interval)
    }

    /// 端口按 tab 分组（tab_id → 端口），组内按端口排序。
    pub fn grouped(&self) -> Vec<(u32, String, Vec<&ClientWorkspacePort>)> {
        let mut groups: Vec<(u32, String, Vec<&ClientWorkspacePort>)> = Vec::new();
        for port in &self.ports {
            match groups.iter_mut().find(|(tab, _, _)| *tab == port.tab_id) {
                Some((_, _, list)) => list.push(port),
                None => groups.push((port.tab_id, port.tab_name.clone(), vec![port])),
            }
        }
        for (_, _, list) in groups.iter_mut() {
            list.sort_by_key(|port| port.port);
        }
        // 按 tab id 排序：面板里 tab 顺序应与 tab 条一致（tab id 单调）。
        groups.sort_by_key(|(tab, _, _)| *tab);
        groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(port: u16, pane: u32) -> ClientWorkspacePort {
        ClientWorkspacePort {
            port,
            pid: 1,
            process: "node".into(),
            tab_id: 1,
            tab_name: "dev".into(),
            pane_id: pane,
            url: format!("http://localhost:{port}"),
        }
    }

    #[test]
    fn first_snapshot_primes_without_toasts() {
        let mut state = PortsState::default();
        let added = state.apply(
            vec![port(3000, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            Instant::now(),
        );
        assert!(added.is_empty(), "打开窗口时就已在跑的服务不算新启动");
        assert_eq!(state.badge().as_deref(), Some("1"));
    }

    fn ssh_port(remote: u16, local: Option<u16>, pending: bool) -> ClientSshPort {
        ClientSshPort {
            remote_port: remote,
            local_port: local,
            pending,
            error: None,
            discovered: true,
            lan_access_enabled: false,
        }
    }

    #[test]
    fn ssh_listing_projects_forwarded_ports_and_switches_back_to_local() {
        let now = Instant::now();
        let mut state = PortsState::default();
        state.apply_ssh(
            ClientSshPortListing {
                ports: vec![
                    ssh_port(3000, None, false),
                    ssh_port(5173, Some(49001), false),
                ],
                scan_pending: false,
                scan_error: None,
                remote_host: Some("devbox".into()),
                remote_host_error: None,
            },
            now,
        );
        assert!(state.is_ssh, "SSH 快照要切到远端布局");
        assert_eq!(state.badge().as_deref(), Some("2"), "徽标数远端端口");
        assert_eq!(state.forwards.len(), 1, "有本地端口的才是转发行");
        assert_eq!(state.forwards[0].target_port, 5173);
        assert_eq!(state.forwards[0].local_port, 49001);
        assert_eq!(state.forwards[0].url, "http://127.0.0.1:49001");

        // 切回本机 workspace：远端状态必须清干净，不能把上一台的端口留着。
        state.apply(Vec::new(), Vec::new(), Vec::new(), false, None, now);
        assert!(!state.is_ssh);
        assert!(state.ssh_ports.is_empty());
        assert!(state.forwards.is_empty());
        assert!(state.badge().is_none());
    }

    #[test]
    fn new_port_creates_a_toast_and_closing_removes_it() {
        let now = Instant::now();
        let mut state = PortsState::default();
        state.apply(
            vec![port(3000, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now,
        );
        let added = state.apply(
            vec![port(3000, 1), port(5173, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now + Duration::from_secs(2),
        );
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].port, 5173);
        assert_eq!(state.toasts.len(), 1);
        assert_eq!(state.badge().as_deref(), Some("2"));

        // 服务关掉：列表里消失，徽标回到 1。
        let added = state.apply(
            vec![port(3000, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now + Duration::from_secs(4),
        );
        assert!(added.is_empty());
        assert_eq!(state.badge().as_deref(), Some("1"));
    }

    #[test]
    fn toasts_expire_and_can_be_dismissed() {
        let now = Instant::now();
        let mut state = PortsState::default();
        state.apply(
            vec![port(3000, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now,
        );
        state.apply(
            vec![port(3000, 1), port(5173, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now + Duration::from_secs(1),
        );
        assert!(!state.expire_toasts(now + Duration::from_secs(2)));
        assert!(state.expire_toasts(now + Duration::from_secs(10)));
        assert!(state.toasts.is_empty());

        state.apply(
            vec![port(3000, 1), port(5173, 1), port(8080, 2)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now + Duration::from_secs(11),
        );
        assert_eq!(state.toasts.len(), 1);
        assert!(state.dismiss_toast(8080));
        assert!(state.toasts.is_empty());
    }

    #[test]
    fn repeated_port_is_not_toasted_twice() {
        let now = Instant::now();
        let mut state = PortsState::default();
        state.apply(
            vec![port(3000, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now,
        );
        state.apply(
            vec![port(3000, 1), port(5173, 1)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now + Duration::from_secs(1),
        );
        // 同一端口号在另一个 pane 出现：列表里是两条（身份是 port+pane），
        // 但提示复用同一行——用户关心的是「5173 开了」，不是它开在哪个 pane。
        state.apply(
            vec![port(3000, 1), port(5173, 1), port(5173, 2)],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now + Duration::from_secs(2),
        );
        assert_eq!(state.ports.len(), 3);
        assert_eq!(state.toasts.len(), 1);
        assert_eq!(state.toasts[0].port, 5173);
    }

    #[test]
    fn groups_ports_by_tab_in_port_order() {
        let now = Instant::now();
        let mut state = PortsState::default();
        let mut second = port(9000, 3);
        second.tab_id = 2;
        second.tab_name = "api".into();
        state.apply(
            vec![port(8080, 1), port(3000, 2), second],
            Vec::new(),
            Vec::new(),
            false,
            None,
            now,
        );
        let groups = state.grouped();
        assert_eq!(groups.len(), 2);
        let dev = groups.iter().find(|(tab, _, _)| *tab == 1).unwrap();
        assert_eq!(dev.2[0].port, 3000);
        assert_eq!(dev.2[1].port, 8080);
    }

    #[test]
    fn empty_ports_hide_the_badge() {
        let mut state = PortsState::default();
        state.apply(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            false,
            None,
            Instant::now(),
        );
        assert_eq!(state.badge(), None);
    }

    /// 手动转发输入框：只接受 1–65535，Tab 切绑定范围，提交后清空。
    #[test]
    fn manual_forward_input_parses_and_resets() {
        let mut state = PortsState::default();
        assert_eq!(state.pending_target_port(), None, "空输入没有端口");
        state.add_port.insert("5173");
        assert_eq!(state.pending_target_port(), Some(5173));
        state.add_port.clear();
        state.add_port.insert("0");
        assert_eq!(state.pending_target_port(), None, "0 不是合法端口");
        state.add_port.clear();
        state.add_port.insert("abc");
        assert_eq!(state.pending_target_port(), None, "非数字不解析");

        assert!(!state.add_lan, "默认只绑 127.0.0.1");
        state.toggle_bind();
        assert!(state.add_lan);
        state.toggle_bind();
        assert!(!state.add_lan);

        state.add_port.clear();
        state.add_port.insert("8080");
        // 提交：清楚输入，失败原因由 action_error 单独显示。
        state.action_error = Some("busy".into());
        state.clear_input();
        assert_eq!(state.pending_target_port(), None);
    }

    /// 面板空态要区分「真的什么都没有」和「只是归属不到」。
    #[test]
    fn blank_panel_knows_about_machine_ports_and_forwards() {
        let mut state = PortsState::default();
        state.apply(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            false,
            None,
            Instant::now(),
        );
        assert!(state.is_blank());
        state.apply(
            Vec::new(),
            vec![ClientMachinePort {
                port: 7000,
                pid: 445,
                process: "ControlCenter".into(),
                url: "http://localhost:7000".into(),
            }],
            Vec::new(),
            false,
            None,
            Instant::now(),
        );
        assert!(!state.is_blank(), "有本机端口就不是空面板");
        assert_eq!(state.badge(), None, "徽标只数归属到本 workspace 的端口");
    }

    #[test]
    fn poll_is_throttled_by_interval() {
        let now = Instant::now();
        let mut state = PortsState::default();
        assert!(state.is_due(now, Duration::from_secs(2)));
        state.apply(Vec::new(), Vec::new(), Vec::new(), false, None, now);
        assert!(!state.is_due(now + Duration::from_millis(500), Duration::from_secs(2)));
        assert!(state.is_due(now + Duration::from_secs(2), Duration::from_secs(2)));
    }
}
