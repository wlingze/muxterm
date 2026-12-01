//! 本机监听端口 → 启动它的 pane/tab。
//!
//! 用户要的是「这个 tab 启动的 web 服务」（包括 tab 里 agent 起的那些）。
//! 归属只靠进程树：listener 的 pid 沿父链走上去，命中的第一个 pane 根进程
//! （shell / agent 的祖先）就是归属。不做输出正则、不看 cwd —— 服务不打印
//! URL 也能发现，输出换行/进度条也不会误判。
//!
//! 本模块是**纯函数**：命令行采集在 `crate::os`，这里只解析 + 归属，方便单测。
//! 平台命令由 `os.rs` 选择（macOS/Linux `lsof` 或 `ss`，Windows `netstat`）。

use std::collections::HashSet;
use std::collections::{BTreeMap, HashMap};

use crate::protocol::{PaneId, TabId};

/// 一条监听 socket（同端口多地址只保留一条）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerSocket {
    pub port: u16,
    pub pid: u32,
    /// 进程名（`lsof` 的 command / `ss` 的 users:(("name" / tasklist）。
    pub process: String,
}

/// 归属到 pane 的端口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePort {
    pub port: u16,
    pub pid: u32,
    pub process: String,
    pub pane: PaneId,
    pub tab: TabId,
}

impl PanePort {
    /// 浏览器地址：本地服务一律走 loopback。
    pub fn url(&self) -> String {
        format!("http://localhost:{}", self.port)
    }
}

/// lsof `-Fpcn` 输出 → listeners。
///
/// 格式：每条记录是若干首字母字段行（`p`=pid、`c`=command、`f`=fd、`n`=地址），
/// 同一个进程的多个 fd 会重复出现同一地址（IPv4 + IPv6、多 fd bind）。
pub fn parse_lsof_listeners(output: &str) -> Vec<ListenerSocket> {
    let mut seen = HashSet::new();
    let mut listeners = Vec::new();
    let mut pid = 0u32;
    let mut process = String::new();
    for line in output.lines() {
        let Some((tag, rest)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => pid = rest.trim().parse::<u32>().unwrap_or(0),
            "c" => process = rest.trim().to_string(),
            "n" => {
                if pid == 0 {
                    continue;
                }
                let Some(port) = address_port(rest.trim()) else {
                    continue;
                };
                if seen.insert((port, pid)) {
                    listeners.push(ListenerSocket {
                        port,
                        pid,
                        process: process.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    listeners
}

/// `ss -ltnp` 输出 → listeners。
///
/// 行形如：
/// `LISTEN 0 4096 127.0.0.1:3000 0.0.0.0:* users:(("node",pid=1234,fd=20))`
pub fn parse_ss_listeners(output: &str) -> Vec<ListenerSocket> {
    let mut seen = HashSet::new();
    let mut listeners = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() != Some(&"LISTEN") || fields.len() < 4 {
            continue;
        }
        let Some(port) = address_port(fields[3]) else {
            continue;
        };
        let Some((pid, process)) = ss_process(fields.get(5).copied().unwrap_or("")) else {
            continue;
        };
        if seen.insert((port, pid)) {
            listeners.push(ListenerSocket { port, pid, process });
        }
    }
    listeners
}

/// `ss` 的 `users:(("name",pid=123,fd=20))` → `(pid, name)`。
fn ss_process(users: &str) -> Option<(u32, String)> {
    let pid_at = users.find("pid=")? + 4;
    let digits: String = users[pid_at..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let pid = digits.parse::<u32>().ok()?;
    let name_start = users.find("((\"")? + 3;
    let name_end = users[name_start..].find('"')? + name_start;
    Some((pid, users[name_start..name_end].to_string()))
}

/// Windows `netstat -ano` 输出 → listeners（进程名后补）。
///
/// 行形如：`  TCP    0.0.0.0:3000    0.0.0.0:0    LISTENING    1234`
pub fn parse_netstat_listeners(output: &str, names: &HashMap<u32, String>) -> Vec<ListenerSocket> {
    let mut seen = HashSet::new();
    let mut listeners = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() != Some(&"TCP") || fields.len() < 5 {
            continue;
        }
        if fields[3] != "LISTENING" {
            continue;
        }
        let Some(port) = address_port(fields[1]) else {
            continue;
        };
        let Ok(pid) = fields[4].parse::<u32>() else {
            continue;
        };
        if pid == 0 || !seen.insert((port, pid)) {
            continue;
        }
        listeners.push(ListenerSocket {
            port,
            pid,
            process: names.get(&pid).cloned().unwrap_or_default(),
        });
    }
    listeners
}

/// `tasklist /FO CSV /NH` → pid → 进程名。
pub fn parse_tasklist_names(output: &str) -> HashMap<u32, String> {
    let mut names = HashMap::new();
    for line in output.lines() {
        let columns: Vec<&str> = line.split("\",\"").collect();
        if columns.len() < 2 {
            continue;
        }
        let name = columns[0].trim_matches('"').trim();
        let pid = columns[1].trim_matches('"').trim();
        if let Ok(pid) = pid.parse::<u32>() {
            if !name.is_empty() {
                names.insert(pid, name.to_string());
            }
        }
    }
    names
}

/// `ps -eo pid=,ppid=` 输出 → pid → ppid。
pub fn parse_ps_parents(output: &str) -> HashMap<u32, u32> {
    let mut parents = HashMap::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 2 {
            continue;
        }
        let (Ok(pid), Ok(ppid)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>()) else {
            continue;
        };
        parents.insert(pid, ppid);
    }
    parents
}

/// 地址尾部的端口：`*:7000`、`127.0.0.1:3000`、`[::]:8080`、`0.0.0.0:3000`。
fn address_port(address: &str) -> Option<u16> {
    let (_, port) = address.rsplit_once(':')?;
    let port = port.trim_end_matches(|ch: char| !ch.is_ascii_digit());
    let port = port.parse::<u16>().ok()?;
    (port != 0).then_some(port)
}

/// 沿父链找 pane 根进程；返回命中的 pane。
fn owning_pane(
    pid: u32,
    parents: &HashMap<u32, u32>,
    roots: &HashMap<u32, (PaneId, TabId)>,
) -> Option<(PaneId, TabId)> {
    let mut current = pid;
    // 进程树深度上限：防恶意/损坏的 ppid 环，正常不会超过 64 层。
    for _ in 0..64 {
        if let Some(owner) = roots.get(&current) {
            return Some(*owner);
        }
        let parent = *parents.get(&current)?;
        if parent == 0 || parent == current {
            return None;
        }
        current = parent;
    }
    None
}

/// 把监听端口归属到 pane。
///
/// `pane_roots` 是每个 pane 的根进程（shell pid）。一个端口只归属给**最近**的
/// 祖先 pane：agent 在 pane shell 下起的服务归该 pane，不会因为 tmux server /
/// herdr server 也是祖先而跑到别的 pane。
pub fn attribute_ports(
    listeners: &[ListenerSocket],
    parents: &HashMap<u32, u32>,
    pane_roots: &[(PaneId, TabId, u32)],
) -> Vec<PanePort> {
    let roots: HashMap<u32, (PaneId, TabId)> = pane_roots
        .iter()
        .map(|(pane, tab, pid)| (*pid, (*pane, *tab)))
        .collect();
    let mut seen = HashSet::new();
    let mut ports = Vec::new();
    for listener in listeners {
        let Some((pane, tab)) = owning_pane(listener.pid, parents, &roots) else {
            continue;
        };
        if !seen.insert((listener.port, pane)) {
            continue;
        }
        ports.push(PanePort {
            port: listener.port,
            pid: listener.pid,
            process: listener.process.clone(),
            pane,
            tab,
        });
    }
    ports.sort_by_key(|port| (port.tab.0, port.port));
    ports
}

/// 端口变化：新增 / 消失。前端据此弹 toast、更新徽标。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortsDiff {
    pub added: Vec<PanePort>,
    pub removed: Vec<PanePort>,
}

/// 比较两次快照，给出新增/消失。按 `(port, pane)` 身份比较。
pub fn diff_ports(previous: &[PanePort], current: &[PanePort]) -> PortsDiff {
    let before: HashSet<(u16, PaneId)> = previous.iter().map(|p| (p.port, p.pane)).collect();
    let after: HashSet<(u16, PaneId)> = current.iter().map(|p| (p.port, p.pane)).collect();
    PortsDiff {
        added: current
            .iter()
            .filter(|port| !before.contains(&(port.port, port.pane)))
            .cloned()
            .collect(),
        removed: previous
            .iter()
            .filter(|port| !after.contains(&(port.port, port.pane)))
            .cloned()
            .collect(),
    }
}

/// 不属于任何 pane 的本机监听端口（面板的「本机」区）。
///
/// 归属靠进程树，服务一旦被 daemonize（父进程退出、被 launchd 收养）就跟
/// pane 断链了。这类端口不能凭空消失：至少要在面板里列出来，用户自己判断。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MachinePort {
    pub port: u16,
    pub pid: u32,
    pub process: String,
}

impl MachinePort {
    /// 浏览器地址：本地服务一律走 loopback。
    pub fn url(&self) -> String {
        format!("http://localhost:{}", self.port)
    }
}

/// 一次扫描的结果：workspace 归属 + 本机其余监听端口。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortScan {
    /// 归属到本 workspace pane 的端口：徽标、toast、tab 分组只看这份。
    pub attributed: Vec<PanePort>,
    /// 本机其余监听端口（按端口排序，每个端口一条）。
    pub machine: Vec<MachinePort>,
}

impl PortScan {
    pub fn is_empty(&self) -> bool {
        self.attributed.is_empty() && self.machine.is_empty()
    }
}

/// 监听端口 → workspace 归属 + 本机其余端口。
///
/// 归属成功的端口只出现在 `attributed`（否则面板会把它列两遍）；同一个端口
/// 在「本机」区只保留一条。
pub fn scan_ports(
    listeners: &[ListenerSocket],
    parents: &HashMap<u32, u32>,
    pane_roots: &[(PaneId, TabId, u32)],
) -> PortScan {
    let attributed = attribute_ports(listeners, parents, pane_roots);
    let claimed: HashSet<u16> = attributed.iter().map(|port| port.port).collect();
    let mut seen = HashSet::new();
    let mut machine = Vec::new();
    for listener in listeners {
        if claimed.contains(&listener.port) {
            continue;
        }
        if !seen.insert(listener.port) {
            continue;
        }
        machine.push(MachinePort {
            port: listener.port,
            pid: listener.pid,
            process: listener.process.clone(),
        });
    }
    machine.sort();
    PortScan {
        attributed,
        machine,
    }
}

/// tab 分组（设置面板/端口面板展示用）：tab → 端口列表，按端口排序。
pub fn group_by_tab(ports: &[PanePort]) -> BTreeMap<TabId, Vec<&PanePort>> {
    let mut grouped: BTreeMap<TabId, Vec<&PanePort>> = BTreeMap::new();
    for port in ports {
        grouped.entry(port.tab).or_default().push(port);
    }
    for ports in grouped.values_mut() {
        ports.sort_by_key(|port| port.port);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;

    const LSOF: &str = "\
p445
cnode
f8
n*:7000
f9
n*:7000
f10
n[::1]:3000
p475
cControlCenter
f8
n127.0.0.1:49480
";

    #[test]
    fn parses_lsof_listeners_without_duplicate_addresses() {
        let listeners = parse_lsof_listeners(LSOF);
        assert_eq!(
            listeners,
            vec![
                ListenerSocket {
                    port: 7000,
                    pid: 445,
                    process: "node".into(),
                },
                ListenerSocket {
                    port: 3000,
                    pid: 445,
                    process: "node".into(),
                },
                ListenerSocket {
                    port: 49480,
                    pid: 475,
                    process: "ControlCenter".into(),
                },
            ]
        );
    }

    #[test]
    fn parses_ss_listeners() {
        let output = "\
State Recv-Q Send-Q Local Address:Port Peer Address:Port Process
LISTEN 0      4096   127.0.0.1:3000      0.0.0.0:*    users:((\"node\",pid=1234,fd=20))
LISTEN 0      4096   [::]:8080            [::]:*       users:((\"python3\",pid=99,fd=3))
LISTEN 0      4096   *:9000               *:*          users:((\"bun\",pid=7,fd=6))
";
        let listeners = parse_ss_listeners(output);
        assert_eq!(
            listeners,
            vec![
                ListenerSocket {
                    port: 3000,
                    pid: 1234,
                    process: "node".into(),
                },
                ListenerSocket {
                    port: 8080,
                    pid: 99,
                    process: "python3".into(),
                },
                ListenerSocket {
                    port: 9000,
                    pid: 7,
                    process: "bun".into(),
                },
            ]
        );
    }

    #[test]
    fn parses_netstat_listeners_with_tasklist_names() {
        let netstat = "\
  TCP    0.0.0.0:3000           0.0.0.0:0              LISTENING       1234
  TCP    127.0.0.1:5432         0.0.0.0:0              LISTENING       99
  TCP    127.0.0.1:5433         0.0.0.0:0              ESTABLISHED     99
";
        let names = parse_tasklist_names(
            "\"node.exe\",\"1234\",\"Console\",\"1\",\"120,000 K\"\n\"postgres.exe\",\"99\",\"Console\",\"1\",\"30,000 K\"\n",
        );
        assert_eq!(
            parse_netstat_listeners(netstat, &names),
            vec![
                ListenerSocket {
                    port: 3000,
                    pid: 1234,
                    process: "node.exe".into(),
                },
                ListenerSocket {
                    port: 5432,
                    pid: 99,
                    process: "postgres.exe".into(),
                },
            ]
        );
    }

    #[test]
    fn parses_ps_parents() {
        let parents = parse_ps_parents("    1     0\n  445     1\n 1234   445\n");
        assert_eq!(parents.get(&1234), Some(&445));
        assert_eq!(parents.get(&1), Some(&0));
        assert_eq!(parents.get(&9999), None);
    }

    #[test]
    fn attributes_ports_to_the_nearest_pane_ancestor() {
        // 1 → 100 (pane A shell) → 200 (agent) → 300 (dev server)
        // 1 → 400 (pane B shell) → 500 (dev server)
        let parents = parse_ps_parents("100 1\n200 100\n300 200\n400 1\n500 400\n");
        let listeners = parse_lsof_listeners(
            "p300\ncnode\nf3\nn127.0.0.1:5173\np500\ncpython3\nf3\nn*:8000\np777\ncControlCenter\nf3\nn*:7000\n",
        );
        let roots = [(PaneId(10), TabId(1), 100), (PaneId(20), TabId(2), 400)];
        let ports = attribute_ports(&listeners, &parents, &roots);
        assert_eq!(
            ports,
            vec![
                PanePort {
                    port: 5173,
                    pid: 300,
                    process: "node".into(),
                    pane: PaneId(10),
                    tab: TabId(1),
                },
                PanePort {
                    port: 8000,
                    pid: 500,
                    process: "python3".into(),
                    pane: PaneId(20),
                    tab: TabId(2),
                },
            ],
            "系统进程（不在任何 pane 树下）不能出现在工作区端口里"
        );
    }

    #[test]
    fn port_started_directly_by_the_shell_is_attributed() {
        let parents = parse_ps_parents("100 1\n");
        let listeners = parse_lsof_listeners("p100\ncbash\nf3\nn127.0.0.1:4000\n");
        let ports = attribute_ports(&listeners, &parents, &[(PaneId(1), TabId(1), 100)]);
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, 4000);
    }

    #[test]
    fn cyclical_parents_do_not_hang() {
        let mut parents = HashMap::new();
        parents.insert(10, 11);
        parents.insert(11, 10);
        let listeners = parse_lsof_listeners("p10\ncx\nf3\nn*:1234\n");
        assert!(attribute_ports(&listeners, &parents, &[]).is_empty());
    }

    /// 用户报的 bug：面板只看「归属到本 workspace 的端口」，一旦归属断链
    /// （daemonize、父进程退出）就只剩一句「没有 web 服务」，而机器上其实
    /// 跑着一堆。机器端口必须单独列出来，且不能和归属结果重复。
    #[test]
    fn scan_splits_attributed_ports_from_machine_ports() {
        // 100 = pane shell → 200 → 300 服务；777 = ControlCenter（launchd 收养）
        let parents = parse_ps_parents(
            "100 1
200 100
300 200
",
        );
        let listeners = parse_lsof_listeners(
            "p300
cnode
f3
n127.0.0.1:5173
p777
cControlCenter
f3
n*:7000
bogus\n",
        );
        let roots = [(PaneId(10), TabId(1), 100)];
        let scan = scan_ports(&listeners, &parents, &roots);
        assert_eq!(
            scan.attributed
                .iter()
                .map(|port| port.port)
                .collect::<Vec<_>>(),
            vec![5173]
        );
        assert_eq!(
            scan.machine,
            vec![MachinePort {
                port: 7000,
                pid: 777,
                process: "ControlCenter".into(),
            }],
            "归属成功的端口不能再进本机列表"
        );
        assert!(!scan.is_empty());

        // 一个都归属不上时，本机列表仍然可用 —— 面板不该是空的。
        let scan = scan_ports(&listeners, &parents, &[]);
        assert!(scan.attributed.is_empty());
        assert_eq!(scan.machine.len(), 2);
        assert_eq!(scan.machine[0].url(), "http://localhost:5173");
    }

    #[test]
    fn diffs_added_and_removed_ports_by_identity() {
        let a = PanePort {
            port: 3000,
            pid: 1,
            process: "node".into(),
            pane: PaneId(1),
            tab: TabId(1),
        };
        let b = PanePort {
            port: 4000,
            pid: 2,
            process: "bun".into(),
            pane: PaneId(1),
            tab: TabId(1),
        };
        let diff = diff_ports(&[a.clone()], &[b.clone()]);
        assert_eq!(diff.added, vec![b.clone()]);
        assert_eq!(diff.removed, vec![a]);
        assert_eq!(diff_ports(&[b.clone()], &[b]).added.len(), 0);
    }

    #[test]
    fn groups_ports_by_tab_sorted() {
        let ports = vec![
            PanePort {
                port: 9000,
                pid: 1,
                process: "a".into(),
                pane: PaneId(1),
                tab: TabId(2),
            },
            PanePort {
                port: 3000,
                pid: 2,
                process: "b".into(),
                pane: PaneId(2),
                tab: TabId(1),
            },
        ];
        let grouped = group_by_tab(&ports);
        assert_eq!(grouped[&TabId(1)][0].port, 3000);
        assert_eq!(grouped[&TabId(2)][0].port, 9000);
    }

    /// 真机验证：本机扫出来的监听端口真的能被父链归到手边的 pane root。
    ///
    /// 这条测试跑真实的 `lsof`/`ss` + `ps`，覆盖解析器和归属算法之间的缝隙
    /// （纯函数测试喂的是手写样本）。缺工具或缺 python3 就跳过，不制造噪声。
    #[test]
    #[cfg(unix)]
    fn real_scan_attributes_a_listener_to_its_process_root() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let python = Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !matches!(python, Ok(status) if status.success()) {
            return;
        }
        let Ok(probe) = crate::os::local_port_snapshot() else {
            return;
        };
        if probe.listeners.is_empty() && probe.parents.is_empty() {
            // 这台机器上 lsof / ss / ps 都拿不到东西（沙箱），别假装验证过。
            return;
        }

        let port = 45_000 + (std::process::id() % 1_000) as u16;
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "exec python3 -m http.server {port} --bind 127.0.0.1"
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn http.server");
        let root = child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut found = Vec::new();
        while Instant::now() < deadline && found.is_empty() {
            std::thread::sleep(Duration::from_millis(200));
            let Ok(snapshot) = crate::os::local_port_snapshot() else {
                continue;
            };
            found = attribute_ports(
                &snapshot.listeners,
                &snapshot.parents,
                &[(PaneId(1), TabId(1), root)],
            );
        }
        let _ = child.kill();
        let _ = child.wait();
        found.sort_by_key(|port| port.port);
        assert!(
            found.iter().any(|port| port.port == port.port),
            "没在真实快照里找到 {}：{found:?}",
            port
        );
        let owned = found
            .iter()
            .find(|listener| listener.port == port)
            .unwrap_or_else(|| panic!("端口 {port} 没归属到 pane root {root}：{found:?}"));
        assert_eq!(owned.pane, PaneId(1));
        assert_eq!(owned.tab, TabId(1));
    }
}
