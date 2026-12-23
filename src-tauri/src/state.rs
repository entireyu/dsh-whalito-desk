use std::{
    collections::{HashSet, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::menu::MenuItem;
use tauri::tray::TrayIcon;
use tauri::{AppHandle, Emitter, Manager};

pub const LOG_CAP: usize = 2000;

/// Node.js 最低可用版本（含）：< 22.19.0 视为不可用。
pub const MIN_NODE_VERSION: (u64, u64, u64) = (22, 19, 0);

/// 测试构建开关（编译期）：build.rs 在 WHALITO_TEST_BUILD=1 时发出
/// cfg(whalito_test)；生产构建无此 cfg，测试分支被编译器直接剔除（零残留）。
pub const TEST_BUILD: bool = cfg!(whalito_test);

/// DSH 服务器默认端口：生产 3080，测试构建 30080。
pub const DEFAULT_PORT: u16 = if TEST_BUILD { 30080 } else { 3080 };

#[derive(Default)]
pub struct AppState {
    pub pid: Arc<Mutex<Option<u32>>>,
    pub stop_requested: Arc<AtomicBool>,
    pub server_url: Arc<Mutex<Option<String>>>,
    /// DSH ≥ 0.1.2 浏览器信任握手换来的会话 cookie（`dsh-auth-*`，原生
    /// HTTP/WS 客户端访问 /api 时携带；0.1.1 及更早无认证，保持 None）。
    pub auth_cookie: Arc<Mutex<Option<String>>>,
    pub logs: Arc<Mutex<VecDeque<String>>>,
    pub settings: Arc<Mutex<Settings>>,
    pub quitting: Arc<AtomicBool>,
    pub tray: Mutex<Option<TrayIcon>>,
    pub tray_start: Mutex<Option<MenuItem<tauri::Wry>>>,
    pub tray_stop: Mutex<Option<MenuItem<tauri::Wry>>>,
    /// 桌宠读取器：true 表示请求停止（应用退出时置位）。
    pub pet_stop: Arc<AtomicBool>,
    /// 最近一次桌宠状态快照（JSON），供 pet_status 命令即时返回。
    pub pet_snapshot: Arc<Mutex<Option<serde_json::Value>>>,
    /// 桌宠待查看通知（任务完成 / 被阻塞 / 被中断 / 失败）；打开主界面后清除。
    pub pet_notice: Arc<Mutex<Option<crate::pet::PetNotice>>>,
    /// 流侧（turn/end error）已通知失败的会话 id：轮询据此不重复发「已完成」。
    pub pet_failed_sessions: Arc<Mutex<HashSet<String>>>,
    /// 主窗口是否处于聚焦状态：聚焦视为用户正在查看，抑制桌宠"任务完成"通知。
    pub main_open: Arc<AtomicBool>,
    /// 已装 DSH 的 `web` 命令是否支持 `--no-open`（启动服务器时抑制自动开浏览器）。
    /// `None` = 尚未探测；进程级缓存，`install_dsh`/`update_dsh` 成功后置回 None 重探。
    pub no_open_supported: Arc<Mutex<Option<bool>>>,
    /// 安装/更新互斥锁：`install_dsh`/`update_dsh` 在阻塞线程全程持有；
    /// `start_server` 尝试获取（try_lock），失败即返回「正在安装/更新，请稍候」，
    /// 杜绝安装中途启动服务器导致的文件竞争/半装。
    pub install_lock: Arc<Mutex<()>>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub port: u16,
    pub registry: String,
    /// DSH 版本偏好（npm 发布标签）："latest"（稳定版，默认）/ "next"（预发布版）。
    /// 只影响「检查更新」与「更新到新版本」；首次安装固定稳定版。
    #[serde(default = "default_dsh_channel")]
    pub dsh_channel: String,
    pub autostart: bool,
    pub auto_restart: bool,
    pub workspace_dir: Option<String>,
    /// 用户自定义的 Node.js 安装目录（便携版），检测时优先使用该目录下的 node.exe。
    pub node_dir: Option<String>,
    /// 是否显示桌宠（托盘可切换）。
    #[serde(default = "default_pet_enabled")]
    pub pet_enabled: bool,
    /// DSH 会话导出等下载的保存目录；留空回退系统下载目录。
    pub download_dir: Option<String>,
    /// 服务跟随鲸仔程序停止（默认关）：开启后，用户退出鲸仔时同时停止
    /// 由鲸仔启动的 DSH 服务（外部启动的服务不受影响；鲸仔自更新重启除外）。
    #[serde(default = "default_dsh_stop_with_whalito")]
    pub dsh_stop_with_whalito: bool,
    /// 是否自动检查 DSH 更新（默认开）：关闭后后台每小时检查不再查询 DSH，
    /// 手动「检查更新」不受影响；鲸仔自身的自动检查不受此项控制。
    #[serde(default = "default_true")]
    pub dsh_auto_check_update: bool,
    /// 是否自动检查鲸仔更新（默认开）：关闭后后台每小时检查不再查询鲸仔，
    /// 手动「检查更新」不受影响；DSH 的自动检查不受此项控制。
    #[serde(default = "default_true")]
    pub whalito_auto_check_update: bool,
}

fn default_pet_enabled() -> bool {
    true
}

fn default_dsh_stop_with_whalito() -> bool {
    false
}

fn default_true() -> bool {
    true
}

fn default_dsh_channel() -> String {
    "latest".to_string()
}

/// DSH 版本偏好归一化：识别 npm 上实际存在的三条通道，其余（含空串/脏值）一律 latest。
///
/// 注意 `latest` 在 DSH 上是「最新发布」而非「稳定版」——npm 实测 `latest` 与
/// `next` 可以同时指向同一个预发布版本（如 0.1.5-rc.1），因此默认通道也会拿到 rc。
pub fn normalize_dsh_channel(v: &str) -> &'static str {
    match v.trim() {
        "next" => "next",
        "alpha" => "alpha",
        _ => "latest",
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            registry: "https://registry.npmjs.org".to_string(),
            dsh_channel: "latest".to_string(),
            autostart: false,
            auto_restart: true,
            workspace_dir: None,
            node_dir: None,
            pet_enabled: true,
            download_dir: None,
            dsh_stop_with_whalito: false,
            dsh_auto_check_update: true,
            whalito_auto_check_update: true,
        }
    }
}

/// 解析下载目录：设置里的自定义目录（非空）优先，否则系统下载目录，
/// 再否则用户主目录。目录会按需创建，创建失败时返回错误。
pub fn resolve_downloads_dir(settings: &Settings) -> Result<std::path::PathBuf, String> {
    let dir = settings
        .download_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(dirs::download_dir)
        .or_else(dirs::home_dir)
        .ok_or_else(|| "无法确定下载目录".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建下载目录 {}：{e}", dir.display()))?;
    Ok(dir)
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EnvInfo {
    pub found: bool,
    pub version: Option<String>,
    pub node_path: Option<String>,
    pub npm_prefix: Option<String>,
    pub install_prefix: Option<String>,
    pub dsh_installed: bool,
    pub dsh_version: Option<String>,
    pub dsh_bin: Option<String>,
    /// DSH 版本兼容状态（含桌宠应使用的事件流协议），供面板给出明确提示。
    pub dsh_compat: DshCompatInfo,
    /// 是否已安装且版本 >= MIN_NODE_VERSION。
    pub node_version_ok: bool,
    /// 是否已安装但版本不可用（缺失 / 解析失败 / 低于最低版本）。
    pub node_too_old: bool,
    pub nvm_found: bool,
    pub nvm_path: Option<String>,
    /// 当前 Node 不可用（缺失 / 版本过低）时，nvm 中已安装、可直接切换到的
    /// 最高合格版本（如 "22.19.0"）。有值时前端应优先提示「切换版本」而非安装。
    pub nvm_switch_version: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub phase: String,
    pub url: Option<String>,
    pub pid: Option<u32>,
}

impl Default for EnvInfo {
    fn default() -> Self {
        Self {
            found: false,
            version: None,
            node_path: None,
            npm_prefix: None,
            install_prefix: None,
            dsh_installed: false,
            dsh_version: None,
            dsh_bin: None,
            dsh_compat: dsh_compat(None),
            node_version_ok: false,
            node_too_old: false,
            nvm_found: false,
            nvm_path: None,
            nvm_switch_version: None,
        }
    }
}

impl Default for ServerStatus {
    fn default() -> Self {
        Self {
            phase: "stopped".to_string(),
            url: None,
            pid: None,
        }
    }
}

/// 解析 `v22.19.0` / `22.19.0` 这类版本号；非法输入返回 None。
pub fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let s = v.trim().trim_start_matches('v');
    let mut parts = s.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts
        .next()
        .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
        .filter(|p| !p.is_empty())
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

// ==================== DSH 版本比较与兼容门槛 ====================
//
// DSH 长期只用预发布版本号发布（0.1.0-rc.8 / 0.1.5-rc.1 …），而上面的
// `parse_semver` 会**丢弃预发布段**（0.1.5-rc.1 与 0.1.5-alpha.2 都得到 (0,1,5)），
// 无法支撑兼容性判断。这里按 semver 2.0.0 的预发布比较规则单独实现一份：
//   1. 主版本相同时，有预发布段者更小（0.1.5-rc.1 < 0.1.5）；
//   2. 预发布段按 `.` 逐段比较：数字段按数值、字母数字段按字典序；
//   3. 数字段 < 字母数字段（0.1.5-1 < 0.1.5-alpha）；
//   4. 前缀全同则段数少者更小（0.1.5-alpha < 0.1.5-alpha.1）。

/// 预发布标识符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreId {
    Num(u64),
    Alpha(String),
}

/// 可比较的 DSH 版本号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// 预发布标识符；空表示正式版本。
    pub pre: Vec<PreId>,
}

impl std::fmt::Display for DshVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            let segs: Vec<String> = self
                .pre
                .iter()
                .map(|p| match p {
                    PreId::Num(n) => n.to_string(),
                    PreId::Alpha(s) => s.clone(),
                })
                .collect();
            write!(f, "-{}", segs.join("."))?;
        }
        Ok(())
    }
}

fn cmp_pre(a: &PreId, b: &PreId) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (PreId::Num(x), PreId::Num(y)) => x.cmp(y),
        (PreId::Alpha(x), PreId::Alpha(y)) => x.cmp(y),
        // 数字标识符恒小于字母数字标识符。
        (PreId::Num(_), PreId::Alpha(_)) => Ordering::Less,
        (PreId::Alpha(_), PreId::Num(_)) => Ordering::Greater,
    }
}

impl Ord for DshVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                // 正式版本 > 同主版本的预发布。
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let ord = cmp_pre(a, b);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    // 前缀全同：段数少者更小。
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for DshVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 解析 DSH 版本号（`v0.1.5-rc.1` / `0.1.5` / `0.1.2-alpha.1`）。
/// 忽略 `+build` 元数据；无法解析（含 `latest` 之类的 dist-tag）时返回 None。
pub fn parse_dsh_version(v: &str) -> Option<DshVersion> {
    let s = v.trim().trim_start_matches('v');
    // build 元数据不参与比较。
    let s = s.split('+').next().unwrap_or(s);
    if s.is_empty() {
        return None;
    }
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre {
        None => Vec::new(),
        // 尾随 '-'（`0.1.5-`）不是合法 semver：拒绝而不是当成正式版本。
        Some("") => return None,
        Some(p) => {
            let mut ids = Vec::new();
            for seg in p.split('.') {
                if seg.is_empty() || !seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    return None;
                }
                // 全数字段按数值比较；注意前导零在 semver 中是非法数字段。
                match seg.parse::<u64>() {
                    Ok(n) if !(seg.len() > 1 && seg.starts_with('0')) => ids.push(PreId::Num(n)),
                    _ => ids.push(PreId::Alpha(seg.to_string())),
                }
            }
            ids
        }
    };
    Some(DshVersion {
        major,
        minor,
        patch,
        pre,
    })
}

/// 桌宠「旧事件流」协议可用上限：DSH ≤ 此版本才有
/// `/api/events.mux` + `/api/events.host`（`0.1.2-alpha.1` 起被 `/api/remote.mux` 取代）。
pub const DSH_LEGACY_EVENTS_MAX: &str = "0.1.1-rc.2";
/// 鲸仔本次验证过的 DSH 版本下限（含）。
pub const DSH_MIN_SUPPORTED: &str = "0.1.1-rc.2";
/// 鲸仔本次验证过的 DSH 版本上限（含）；高于此值属未验证区间。
pub const DSH_VERIFIED_MAX: &str = "0.3.0-rc.4";

/// 桌宠应使用的事件流协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshEventProtocol {
    /// `/api/remote.mux` 单条多路复用 WebSocket + `$events` 逻辑流。
    RemoteMux,
    /// `/api/events.mux` + `/api/events.host` 两条旧下行流。
    LegacyEvents,
}

impl DshEventProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            DshEventProtocol::RemoteMux => "remote-mux",
            DshEventProtocol::LegacyEvents => "legacy-events",
        }
    }
}

/// DSH 版本兼容状态（随 EnvInfo 下发到面板）。
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DshCompatInfo {
    /// ok / below-min / unverified-newer / unknown
    pub status: String,
    pub min: String,
    pub verified_max: String,
    /// remote-mux / legacy-events / unknown —— 桌宠使用的事件流协议。
    pub protocol: String,
}

/// 依据已安装的 DSH 版本推导兼容状态与事件流协议。
pub fn dsh_compat(version: Option<&str>) -> DshCompatInfo {
    let min = DSH_MIN_SUPPORTED.to_string();
    let verified_max = DSH_VERIFIED_MAX.to_string();
    let unknown = |protocol: DshEventProtocol| DshCompatInfo {
        status: "unknown".to_string(),
        min: min.clone(),
        verified_max: verified_max.clone(),
        protocol: protocol.as_str().to_string(),
    };

    let Some(raw) = version else {
        // 未安装 / 未检测到版本：协议交回给运行时兜底（先试新协议）。
        return unknown(DshEventProtocol::RemoteMux);
    };
    let Some(v) = parse_dsh_version(raw) else {
        return unknown(DshEventProtocol::RemoteMux);
    };
    let (Some(lo), Some(hi)) = (
        parse_dsh_version(DSH_MIN_SUPPORTED),
        parse_dsh_version(DSH_VERIFIED_MAX),
    ) else {
        return unknown(DshEventProtocol::RemoteMux);
    };
    DshCompatInfo {
        status: if v < lo {
            "below-min"
        } else if v > hi {
            "unverified-newer"
        } else {
            "ok"
        }
        .to_string(),
        min,
        verified_max,
        protocol: dsh_event_protocol(raw).as_str().to_string(),
    }
}

/// 依据 DSH 版本选择桌宠事件流协议；版本不可解析时默认新协议（握手失败再回退旧协议）。
pub fn dsh_event_protocol(version: &str) -> DshEventProtocol {
    match (parse_dsh_version(version), parse_dsh_version(DSH_LEGACY_EVENTS_MAX)) {
        (Some(v), Some(max)) if v > max => DshEventProtocol::RemoteMux,
        (Some(_), Some(_)) => DshEventProtocol::LegacyEvents,
        // 解析失败：先试新协议，由连接结果兜底。
        _ => DshEventProtocol::RemoteMux,
    }
}

pub fn run_output(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // macOS：GUI 进程 PATH 极简，子进程（npm 生命周期脚本、git 等）找不到工具
    if let Some(p) = child_path() {
        cmd.env("PATH", p);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!("无法运行 {program}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if stdout.is_empty() {
            stderr
        } else if stderr.is_empty() {
            stdout
        } else {
            format!("{stdout}\n{stderr}")
        };
        Err(if msg.is_empty() {
            format!("{program} 退出码 {}", out.status.code().unwrap_or(-1))
        } else {
            msg
        })
    }
}

pub fn run_streaming(app: &AppHandle, program: &str, args: &[&str]) -> Result<String, String> {
    run_streaming_with_path(app, program, args, None)
}

/// 流式执行，可额外把某个目录置于子进程 PATH 最前。
/// macOS 安装 npm 包时用 node 所在目录做前缀：koffi 等原生依赖的
/// 生命周期脚本执行 `node ./cnoke.cjs`，即使 shell PATH 捕获失败 /
/// npm flag 未生效，也一定能找到 node。
pub fn run_streaming_with_path(
    app: &AppHandle,
    program: &str,
    args: &[&str],
    prepend_path: Option<&str>,
) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut parts: Vec<String> = Vec::new();
    if let Some(p) = prepend_path {
        parts.push(p.to_string());
    }
    if let Some(p) = child_path() {
        parts.push(p);
    }
    if !parts.is_empty() {
        cmd.env("PATH", parts.join(":"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 {program}: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let collected = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut handles = Vec::new();
    let mut streams: Vec<Box<dyn std::io::Read + Send>> = Vec::new();
    if let Some(s) = stdout {
        streams.push(Box::new(s));
    }
    if let Some(s) = stderr {
        streams.push(Box::new(s));
    }
    for stream in streams {
        let app = app.clone();
        let collected = Arc::clone(&collected);
        handles.push(std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            for line in BufReader::new(stream).lines() {
                match line {
                    Ok(line) => {
                        collected.lock().unwrap().push(line.clone());
                        let _ = app.emit("log", &line);
                    }
                    Err(_) => break,
                }
            }
        }));
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    for h in handles {
        let _ = h.join();
    }
    let combined = collected.lock().unwrap().join("\n");
    if status.success() {
        Ok(combined)
    } else {
        Err(format!(
            "{program} 退出码 {}:\n{combined}",
            status.code().unwrap_or(-1)
        ))
    }
}

pub fn push_log(logs: &Mutex<VecDeque<String>>, line: &str) {
    let mut q = logs.lock().unwrap();
    q.push_back(line.to_string());
    while q.len() > LOG_CAP {
        q.pop_front();
    }
}

pub fn extract_url(line: &str) -> Option<String> {
    let idx = line.find("http")?;
    let rest = &line[idx..];
    let url: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ',')
        .collect();
    let url = url.trim_end_matches('.').trim_end_matches(')').to_string();
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url)
    } else {
        None
    }
}

/// 服务器是否可达：任一 HTTP 应答（200 / 303 / 401 / 403 …）都视为活着。
/// DSH ≥ 0.1.2 对未认证请求统一回 401（token 只换一次 cookie），若仍按
/// “只有 2xx 才算健康” 会把活着的服务器误判为未就绪，导致启动轮询超时。
pub fn health(url: &str) -> bool {
    match ureq::get(url)
        .timeout(std::time::Duration::from_millis(800))
        .call()
    {
        Ok(_) => true,
        Err(ureq::Error::Status(_, _)) => true,
        Err(_) => false,
    }
}

/// 去掉 URL 的 query/hash，得到干净的基地址。
/// 原生 HTTP/WS 客户端用它拼 `/api/...` 路径：带 `?token=` 的地址直接拼会
/// 把路径塞进 query，请求全部打到根路径上。
pub fn clean_url(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    url[..end].trim_end_matches('/').to_string()
}

/// 从一条 Set-Cookie 头里取出 `name=value` 对（忽略 Max-Age/Path 等属性）。
pub(crate) fn cookie_pair(header: &str) -> Option<String> {
    let pair = header.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    if name.is_empty() || value.is_empty() || !name.starts_with("dsh-auth-") {
        return None;
    }
    Some(pair.to_string())
}

/// 用进程启动 URL 完成一次浏览器信任握手：GET `/` + `?token=`，
/// 服务端回 303 并签发绑定 authority 的会话 cookie（不跟随重定向，
/// 否则会错过这条 Set-Cookie）。失败返回 None，调用方稍后重试即可。
pub fn capture_auth_cookie(token_url: &str) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_millis(2000))
        .build();
    // 握手应答是 303 See Other：ureq 把非 2xx 状态归为 `Err(Status)`，但该
    // 错误仍携带完整响应（含 Set-Cookie）。只取 Ok 会把 303 当成失败吞掉，
    // cookie 永远抓不到——必须从 Status 错误里取出 Response 再读响应头。
    let resp = match agent.get(token_url).call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(_, resp)) => resp,
        Err(_) => return None,
    };
    for value in resp.all("set-cookie") {
        if let Some(pair) = cookie_pair(value) {
            return Some(pair);
        }
    }
    None
}

pub fn status_from(
    pid: &Mutex<Option<u32>>,
    url: &Mutex<Option<String>>,
    port: u16,
) -> ServerStatus {
    let pid_val = *pid.lock().unwrap();
    let url_val = url.lock().unwrap().clone();
    let (phase, url_val) = match (pid_val, url_val) {
        (Some(_), None) => ("starting".to_string(), None),
        (Some(_), Some(u)) => {
            if health(&u) {
                ("running".to_string(), Some(u))
            } else {
                ("error".to_string(), Some(u))
            }
        }
        (None, _) => {
            // 应用未启动服务器：探测配置端口上是否已有外部运行的实例
            let probe = format!("http://127.0.0.1:{port}");
            if health(&probe) {
                ("external".to_string(), Some(probe))
            } else {
                ("stopped".to_string(), None)
            }
        }
    };
    ServerStatus {
        phase,
        url: url_val,
        pid: pid_val,
    }
}

#[cfg(windows)]
pub fn find_pid_on_port(port: u16) -> Option<u32> {
    let out = run_output("netstat", &["-ano", "-p", "tcp"]).ok()?;
    let suffix = format!(":{port}");
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 5
            && parts[0].eq_ignore_ascii_case("tcp")
            && parts[3].eq_ignore_ascii_case("listening")
            && parts[1].ends_with(&suffix)
        {
            if let Ok(pid) = parts[4].parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
pub fn find_pid_on_port(port: u16) -> Option<u32> {
    let port_arg = format!("-iTCP:{port}");
    let out = run_output("lsof", &["-nP", &port_arg, "-sTCP:LISTEN", "-t"]).ok()?;
    out.lines().next()?.trim().parse::<u32>().ok()
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub fn find_pid_on_port(_port: u16) -> Option<u32> {
    None
}

/// 收集 node 候选路径（按平台与优先级排序，供 detect_env 逐个探测）。
pub fn node_candidates(node_dir: Option<&str>) -> Vec<String> {
    #[cfg(windows)]
    {
        windows_node_candidates(node_dir)
    }
    #[cfg(target_os = "macos")]
    {
        macos_node_candidates(node_dir)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        unix_node_candidates(node_dir)
    }
}

/// Windows：用户目录 → where.exe → Program Files 兜底。
#[cfg(windows)]
fn windows_node_candidates(node_dir: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(dir) = node_dir {
        let p = Path::new(dir).join("node.exe");
        if p.exists() {
            out.push(p.to_string_lossy().to_string());
        }
    }
    if let Ok(o) = run_output("where.exe", &["node"]) {
        if let Some(first) = o
            .lines()
            .next()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            out.push(first);
        }
    }
    for p in [
        "C:\\Program Files\\nodejs\\node.exe",
        "C:\\Program Files (x86)\\nodejs\\node.exe",
    ] {
        if Path::new(p).exists() {
            out.push(p.to_string());
        }
    }
    out
}

/// macOS：GUI 应用从 Finder/Dock 启动时 PATH 极简（/usr/bin:/bin:/usr/sbin:/sbin），
/// 因此必须靠绝对路径前缀链探测，PATH 只作最后兜底。
#[cfg(target_os = "macos")]
fn macos_node_candidates(node_dir: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    // 1. 用户自定义 / 便携 / 鲸仔 tar 包安装目录（安装后回写，重启后依然可靠）
    if let Some(dir) = node_dir {
        let p = Path::new(dir).join("node");
        if p.exists() {
            out.push(p.to_string_lossy().to_string());
        }
    }
    // 2. nvm：current 软链优先，然后 versions 目录按版本降序
    let nvm_base = std::env::var("NVM_DIR")
        .map(PathBuf::from)
        .ok()
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".nvm")));
    if let Some(base) = nvm_base {
        let cur = base.join("current").join("bin").join("node");
        if cur.exists() {
            out.push(cur.to_string_lossy().to_string());
        }
        let versions = base.join("versions").join("node");
        if let Ok(rd) = std::fs::read_dir(&versions) {
            let mut found: Vec<(String, (u64, u64, u64))> = rd
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let ver = parse_semver(&name)?;
                    Some((name, ver))
                })
                .collect();
            found.sort_by(|a, b| b.1.cmp(&a.1));
            for (name, _) in found {
                let p = versions.join(&name).join("bin").join("node");
                if p.exists() {
                    out.push(p.to_string_lossy().to_string());
                }
            }
        }
    }
    // 3. fnm / volta（尽力检测）
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(&home);
        for base in [
            h.join(".local").join("share").join("fnm").join("node-versions"),
            h.join("Library")
                .join("Application Support")
                .join("fnm")
                .join("node-versions"),
        ] {
            if let Ok(rd) = std::fs::read_dir(&base) {
                for e in rd.flatten() {
                    let p = e.path().join("installation").join("bin").join("node");
                    if p.exists() {
                        out.push(p.to_string_lossy().to_string());
                    }
                }
            }
        }
        let volta = h.join(".volta").join("bin").join("node");
        if volta.exists() {
            out.push(volta.to_string_lossy().to_string());
        }
    }
    // 4. Homebrew 前缀（Apple Silicon / Intel）
    for p in ["/opt/homebrew/bin/node", "/usr/local/bin/node"] {
        if Path::new(p).exists() {
            out.push(p.to_string());
        }
    }
    // 5. Xcode 命令行工具自带 node（通常过旧，由 pick_best_node 的版本判断降级）
    if Path::new("/usr/bin/node").exists() {
        out.push("/usr/bin/node".to_string());
    }
    // 6. PATH 兜底
    if let Some(p) = find_in_path("node") {
        out.push(p);
    }
    out
}

/// Linux：用户目录 → PATH。
#[cfg(all(not(windows), not(target_os = "macos")))]
fn unix_node_candidates(node_dir: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(dir) = node_dir {
        let p = Path::new(dir).join("node");
        if p.exists() {
            out.push(p.to_string_lossy().to_string());
        }
    }
    if let Some(p) = find_in_path("node") {
        out.push(p);
    }
    out
}

/// 在 PATH 中查找可执行文件（校验可执行位；仅 unix 使用）。
#[cfg(not(windows))]
pub fn find_in_path(exe: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(exe);
        let executable = std::fs::metadata(&candidate)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if executable {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

/// 从 (路径, 版本) 候选中选择最优节点：按传入顺序，取第一个版本满足最低要求的；
/// 否则第一个能跑出任意版本的；再否则第一个候选。
pub fn pick_best_node(cands: &[(String, Option<String>)]) -> Option<String> {
    let mut any_version: Option<&str> = None;
    let mut first: Option<&str> = None;
    for (p, v) in cands {
        if first.is_none() {
            first = Some(p.as_str());
        }
        let Some(vs) = v else { continue };
        if any_version.is_none() {
            any_version = Some(p.as_str());
        }
        if parse_semver(vs).is_some_and(|t| t >= MIN_NODE_VERSION) {
            return Some(p.clone());
        }
    }
    any_version.or(first).map(|s| s.to_string())
}

pub fn npm_cli(node_path: &str) -> Option<PathBuf> {
    let dir = Path::new(node_path).parent()?;
    // 布局一：与 node 同级的 node_modules/npm（Windows 安装器 / 便携 zip）
    let portable = dir.join("node_modules").join("npm").join("bin").join("npm-cli.js");
    if portable.exists() {
        return Some(portable);
    }
    // 布局二：符号链接解析后的真实路径，沿祖先目录逐级向上探测两种挂载点：
    //   <ancestor>/node_modules/npm（nvm-windows 的 versions/vX/node_modules）
    //   <ancestor>/lib/node_modules/npm（POSIX 全局模块目录）
    // 各级安装方式的离地高度（从真实 node 所在目录向上）：
    //   - nvm / fnm / volta / 便携 tar 包：1 级（<prefix>/lib/node_modules/npm）
    //   - macOS 官方 pkg：2 级（node 在 lib/node_modules/node/bin，
    //     npm 在 lib/node_modules/npm）
    //   - Homebrew（Cellar）：4 级（node 在 Cellar/node/<ver>/bin，
    //     npm 挂在 prefix 层 /opt/homebrew|/usr/local/lib/node_modules/npm）
    // 取 6 级覆盖全部并留余量；每级只做两次 exists() 探测，开销可忽略。
    let real = std::fs::canonicalize(node_path).ok()?;
    let mut ancestor = real.parent()?.to_path_buf();
    for _ in 0..6 {
        for candidate in [
            ancestor
                .join("node_modules")
                .join("npm")
                .join("bin")
                .join("npm-cli.js"),
            ancestor
                .join("lib")
                .join("node_modules")
                .join("npm")
                .join("bin")
                .join("npm-cli.js"),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
        if !ancestor.pop() {
            break;
        }
    }
    None
}

pub fn dsh_bin(npm_prefix: &str) -> Option<PathBuf> {
    // npm 全局安装布局因平台而异：Windows 是 <prefix>/node_modules，
    // POSIX（macOS/Linux）是 <prefix>/lib/node_modules——两种都探测。
    let root = Path::new(npm_prefix);
    for candidate in [
        root.join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js"),
        root.join("lib")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js"),
    ] {
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// 应用专用 npm 安装前缀（用户目录内，隔离且免管理员权限）。
/// **测试构建使用独立前缀**：此前测试版与生产版共用 `dsh-launcher/npm`，
/// 测试版安装/更新 DSH 时会把生产 DSH 的包目录 rename 走并重装（不同版本），
/// 导致运行中的生产 DSH 文件丢失崩溃、版本错乱——这是「测试版动生产」的根因。
/// 现在测试版 DSH 装在独立前缀，安装/更新/备份/市场操作全部隔离。
pub fn app_prefix_dir() -> PathBuf {
    app_prefix_dir_at(TEST_BUILD)
}

fn app_prefix_dir_at(test_build: bool) -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var("LOCALAPPDATA")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string());
        Path::new(&base)
            .join(if test_build { "dsh-launcher-test" } else { "dsh-launcher" })
            .join("npm")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        Path::new(&home)
            .join("Library")
            .join("Application Support")
            .join(if test_build {
                "com.deepseek.dsh-launcher.test"
            } else {
                "com.deepseek.dsh-launcher"
            })
            .join("npm")
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        Path::new(&home)
            .join(".local")
            .join("share")
            .join(if test_build {
                "dsh-launcher-test"
            } else {
                "dsh-launcher"
            })
            .join("npm")
    }
}

pub fn resolve_dsh_bin(env: &EnvInfo) -> Option<PathBuf> {
    env.dsh_bin.as_ref().map(PathBuf::from)
}

/// 探测 nvm：Windows 找 nvm-windows 可执行文件；macOS 找 nvm.sh
/// （nvm 是 shell 函数，`which` 找不到，必须按目录探测）。
pub fn detect_nvm() -> Option<String> {
    #[cfg(windows)]
    {
        if let Ok(out) = run_output("where.exe", &["nvm"]) {
            if let Some(first) = out.lines().next() {
                let s = first.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        if let Ok(home) = std::env::var("NVM_HOME") {
            let p = Path::new(&home).join("nvm.exe");
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let p = Path::new(&appdata).join("nvm").join("nvm.exe");
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(dir) = std::env::var("NVM_DIR") {
            let p = Path::new(&dir).join("nvm.sh");
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let p = Path::new(&home).join(".nvm").join("nvm.sh");
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
        None
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        None
    }
}

/// 从 nvm 版本目录（目录名形如 `v22.19.0`，忽略其他文件/目录）解析已安装版本，
/// 按版本降序返回。
fn nvm_versions_in_dir(base: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if parse_semver(&name).is_some() {
                out.push(name);
            }
        }
    }
    out.sort_by(|a, b| parse_semver(b).cmp(&parse_semver(a)));
    out
}

/// 扫描 nvm 已安装的 Node 版本（按目录名 `v<semver>` 识别），按版本降序返回。
/// Windows：nvm-windows 版本目录 `<NVM_HOME>\v<version>`；
/// macOS：nvm 版本目录 `~/.nvm/versions/node/v<version>`。
pub fn nvm_installed_versions() -> Vec<String> {
    #[cfg(windows)]
    {
        let base = std::env::var("NVM_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("APPDATA")
                    .ok()
                    .map(|a| Path::new(&a).join("nvm"))
            });
        base.as_deref().map(nvm_versions_in_dir).unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        let base = std::env::var("NVM_DIR")
            .map(PathBuf::from)
            .ok()
            .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".nvm")));
        base.map(|b| nvm_versions_in_dir(&b.join("versions").join("node")))
            .unwrap_or_default()
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        Vec::new()
    }
}

/// nvm 中已安装且满足最低版本要求的最高版本（无需下载，直接 `nvm use` 即可）。
pub fn nvm_switch_version() -> Option<String> {
    nvm_installed_versions()
        .into_iter()
        .find(|v| parse_semver(v).is_some_and(|t| t >= MIN_NODE_VERSION))
}

/// 从 nodejs.org 的 index.json 解析最新的 22.x 版本号（如 "22.19.0"）。失败返回 None。
pub fn latest_node_lts_major22() -> Option<String> {
    let resp = ureq::get("https://nodejs.org/dist/index.json")
        .timeout(Duration::from_secs(20))
        .call()
        .ok()?;
    let mut reader = resp.into_reader();
    let mut body = String::new();
    reader.read_to_string(&mut body).ok()?;
    let arr: serde_json::Value = serde_json::from_str(&body).ok()?;
    for item in arr.as_array()? {
        let v = item.get("version")?.as_str()?;
        if v.starts_with("v22.") {
            return Some(v.trim_start_matches('v').to_string());
        }
    }
    None
}

/// 依据 npm 镜像源推断 Node 分发下载基地址（国内 npmmirror 自动切换）。
pub fn node_dist_base(registry: &str) -> String {
    if registry.contains("npmmirror") {
        "https://npmmirror.com/mirrors/node".to_string()
    } else {
        "https://nodejs.org/dist".to_string()
    }
}

pub fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    let resp = ureq::get(url)
        .timeout(Duration::from_secs(600))
        .call()
        .map_err(|e| format!("下载失败：{e}"))?;
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| format!("创建文件失败：{e}"))?;
    std::io::copy(&mut reader, &mut file).map_err(|e| format!("写入失败：{e}"))?;
    Ok(())
}

pub fn extract_zip(zip_path: &Path, dest: &Path) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("打开压缩包失败：{e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("解析压缩包失败：{e}"))?;
    std::fs::create_dir_all(dest).map_err(|e| format!("创建目录失败：{e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("读取压缩包条目失败：{e}"))?;
        // enclosed_name 防止 zip-slip 路径穿越
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out).ok();
        } else {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            let mut o = std::fs::File::create(&out).map_err(|e| format!("创建文件失败：{e}"))?;
            std::io::copy(&mut entry, &mut o).map_err(|e| format!("解压失败：{e}"))?;
        }
    }
    Ok(())
}

pub fn refresh_tray(app: &AppHandle, running: bool) {
    let st = app.state::<AppState>();
    let start_item = st.tray_start.lock().unwrap().clone();
    let stop_item = st.tray_stop.lock().unwrap().clone();
    if let Some(item) = start_item {
        let _ = item.set_enabled(!running);
        let _ = item.set_text(if running { "服务器运行中" } else { "启动服务器" });
    }
    if let Some(item) = stop_item {
        let _ = item.set_enabled(running);
    }
}

/// 检测环境。`node_dir` 为用户自定义的 Node 目录（优先于 PATH / 系统安装）。
pub fn detect_env(node_dir: Option<&str>) -> EnvInfo {
    // 预热：首次检测时捕获一次用户 shell PATH（macOS 约 0.3–0.5s，之后走缓存）。
    // 之后 npm 安装（koffi 等生命周期脚本需要 node）与 dsh 子进程才能找到工具。
    #[cfg(target_os = "macos")]
    {
        let _ = shell_path();
    }

    let version_on_path = run_output("node", &["--version"]).ok();

    let candidates = node_candidates(node_dir);
    let probed: Vec<(String, Option<String>)> = candidates
        .iter()
        .map(|p| (p.clone(), run_output(p, &["--version"]).ok()))
        .collect();
    let node_path = pick_best_node(&probed);

    let node = node_path.clone().unwrap_or_else(|| "node".to_string());

    let version = node_path
        .as_ref()
        .and_then(|p| {
            probed
                .iter()
                .find(|(c, _)| c == p)
                .and_then(|(_, v)| v.clone())
        })
        .or(version_on_path);

    let npm_prefix = npm_cli(&node)
        .and_then(|cli| run_output(&node, &[cli.to_str().unwrap_or(""), "prefix", "-g"]).ok())
        .filter(|s| !s.is_empty());

    // 应用专用安装目录（始终使用，隔离且免管理员权限）
    let install_prefix = {
        let dir = app_prefix_dir();
        let _ = std::fs::create_dir_all(&dir);
        Some(dir.to_string_lossy().to_string())
    };

    // 依次尝试：应用目录 → 全局前缀；以 `dsh --version` 能否成功为准（排除残缺安装）
    let mut dsh_bin_path: Option<PathBuf> = None;
    let mut dsh_version: Option<String> = None;
    for prefix in [install_prefix.as_deref(), npm_prefix.as_deref()]
        .into_iter()
        .flatten()
    {
        if let Some(bin) = dsh_bin(prefix) {
            if let Ok(v) = run_output(&node, &[bin.to_str().unwrap_or(""), "--version"]) {
                dsh_bin_path = Some(bin);
                dsh_version = Some(v);
                break;
            }
        }
    }

    let found = node_path.is_some() && version.is_some();
    let version_tuple = version.as_deref().and_then(parse_semver);
    let node_version_ok = found && version_tuple.is_some_and(|v| v >= MIN_NODE_VERSION);
    let node_too_old = found && !node_version_ok;

    let nvm_path = detect_nvm();

    // 当前 Node 不可用（缺失 / 版本过低）时，探测 nvm 里能否直接切换：
    // 有则前端优先提示「切换到 Node X」而不是让用户重新安装。
    let nvm_switch_version = if !node_version_ok {
        nvm_switch_version()
    } else {
        None
    };

    EnvInfo {
        found,
        version,
        node_path,
        npm_prefix,
        install_prefix,
        dsh_installed: dsh_bin_path.is_some(),
        dsh_compat: dsh_compat(dsh_version.as_deref()),
        dsh_version,
        dsh_bin: dsh_bin_path.map(|p| p.to_string_lossy().to_string()),
        node_version_ok,
        node_too_old,
        nvm_found: nvm_path.is_some(),
        nvm_path,
        nvm_switch_version,
    }
}

pub fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("config.json"))
}

pub fn load_settings(app: &AppHandle) -> Settings {
    if let Ok(path) = config_path(app) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(s) = serde_json::from_str::<Settings>(&text) {
                return s;
            }
        }
    }
    Settings::default()
}

pub fn save_settings(app: &AppHandle, s: &Settings) -> Result<(), String> {
    let path = config_path(app)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

/// 更新弹窗静默状态：各目标「暂不更新」到的时间戳（epoch 毫秒）。
/// 独立于 Settings 持久化（save_settings 是整体替换、内嵌设置分区的字段集
/// 不含这两项，放 Settings 里会被设置保存清掉）。
/// 持久化的 dsh 会话 cookie（重进免重启的关键）：DSH 的签名密钥在用户家目录
/// 常驻（跨进程不变），cookie 按「127.0.0.1:port」命名、30 天有效。鲸仔退出
/// 后服务器若继续运行（「服务跟随鲸仔停止」关闭），下次启动把上次握手得到
/// 的 cookie 直接注入 WebView2 即可恢复内嵌页，无需重启服务器/重打 token。
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct SessionCookieFile {
    /// cookie 对应的端口（authority 的一部分；换端口不匹配则不可复用）。
    #[serde(default)]
    pub port: u16,
    /// `dsh-auth-<authority>=v1.<payload>.<sig>` 原样对。
    #[serde(default)]
    pub pair: String,
    /// 捕获时间（epoch 秒，诊断用）。
    #[serde(default)]
    pub saved_at: i64,
}

fn session_cookie_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("dsh_session_cookie.json"))
}

/// 写入会话 cookie（先写 .tmp 再改名，避免半截文件）。
pub fn save_session_cookie_file(
    app: &AppHandle,
    port: u16,
    pair: &str,
) -> Result<(), String> {
    let path = session_cookie_path(app)?;
    let saved = SessionCookieFile {
        port,
        pair: pair.to_string(),
        saved_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    };
    write_session_cookie_file(&path, &saved)
}

/// 读取会话 cookie；缺失/损坏返回 None。
pub fn load_session_cookie_file(app: &AppHandle) -> Option<SessionCookieFile> {
    session_cookie_path(app)
        .ok()
        .and_then(|p| read_session_cookie_file(&p))
}

fn read_session_cookie_file(path: &Path) -> Option<SessionCookieFile> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<SessionCookieFile>(&t).ok())
        .filter(|s| !s.pair.is_empty())
}

fn write_session_cookie_file(path: &Path, s: &SessionCookieFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct UpdateSnooze {
    #[serde(default)]
    pub dsh: Option<u64>,
    #[serde(default)]
    pub whalito: Option<u64>,
}

fn update_snooze_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("update_snooze.json"))
}

/// 从指定路径读取（纯函数，便于单测）；文件缺失 / 损坏一律回退「未静默」。
fn read_update_snooze_file(path: &Path) -> UpdateSnooze {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<UpdateSnooze>(&t).ok())
        .unwrap_or_default()
}

/// 原子写（先写临时文件再 rename，避免半写损坏旧数据）；纯函数，便于单测。
fn write_update_snooze_file(path: &Path, s: &UpdateSnooze) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// 读取静默状态（应用配置目录）；文件缺失 / 损坏一律回退「未静默」。
pub fn load_update_snooze(app: &AppHandle) -> UpdateSnooze {
    update_snooze_path(app)
        .map(|p| read_update_snooze_file(&p))
        .unwrap_or_default()
}

/// 原子写静默状态到应用配置目录。
pub fn save_update_snooze(app: &AppHandle, s: &UpdateSnooze) -> Result<(), String> {
    write_update_snooze_file(&update_snooze_path(app)?, s)
}

#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
        .map_err(|e| e.to_string())?;
    if enabled {
        key.set_value(
            "DshLauncher",
            &format!("\"{}\" --autostart", exe.display()),
        )
        .map_err(|e| e.to_string())?;
    } else {
        let _ = key.delete_value("DshLauncher");
    }
    Ok(())
}

/// macOS：写 / 删用户级 LaunchAgents plist（无需管理员权限）。
#[cfg(target_os = "macos")]
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|e| format!("无法确定用户目录：{e}"))?;
    let agents = Path::new(&home).join("Library").join("LaunchAgents");
    let plist = agents.join("com.deepseek.dsh-launcher.plist");
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&agents)
            .map_err(|e| format!("创建 LaunchAgents 目录失败：{e}"))?;
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>com.deepseek.dsh-launcher</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t\t<string>--autostart</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n</dict>\n</plist>\n",
            exe.display()
        );
        std::fs::write(&plist, xml).map_err(|e| format!("写入自启配置失败：{e}"))
    } else {
        let _ = std::fs::remove_file(&plist);
        Ok(())
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub fn set_autostart(_enabled: bool) -> Result<(), String> {
    Err("当前平台不支持开机自启".to_string())
}

/// macOS：缓存一次用户 shell 的完整 PATH。
#[cfg(target_os = "macos")]
static SHELL_PATH: std::sync::OnceLock<Mutex<Option<String>>> = std::sync::OnceLock::new();

/// 捕获用户 shell 的 PATH（Finder 启动的 GUI 应用环境极简，需主动读取）。
#[cfg(target_os = "macos")]
fn capture_shell_path() -> Option<String> {
    for shell in ["zsh", "bash"] {
        if let Ok(out) = run_output(shell, &["-lc", "printf %s \"$PATH\""]) {
            let s = out.trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

/// 进程内只捕获一次（首次约 0.3–0.5s，之后即时返回）。
/// 注意：捕获期间【不能持有锁】——capture_shell_path 会经 run_output → child_path
/// 再次访问本缓存，持锁会导致同线程重入死锁。
#[cfg(target_os = "macos")]
pub fn shell_path() -> Option<String> {
    let slot = SHELL_PATH.get_or_init(|| Mutex::new(None));
    // 快速路径：缓存已就绪
    if let Some(cached) = slot.lock().ok().and_then(|g| g.clone()) {
        return Some(cached);
    }
    // 慢路径：无锁捕获，完成后回填（并发重复捕获无害，内容一致）
    let captured = capture_shell_path();
    if let Some(s) = captured.clone() {
        if let Ok(mut g) = slot.lock() {
            *g = Some(s);
        }
    }
    captured
}

/// 启动子进程时应注入的 PATH：macOS 合并 GUI 环境 PATH 与 shell PATH
/// （dsh 的技能/子进程需要能找到 git 等工具）；其他平台返回 None（保持默认继承）。
pub fn effective_path() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut parts: Vec<String> = Vec::new();
        if let Ok(p) = std::env::var("PATH") {
            parts.push(p);
        }
        if let Some(s) = shell_path() {
            parts.push(s);
        }
        Some(parts.join(":"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 所有子进程共用的 PATH：macOS 合并 GUI 进程 PATH 与「已捕获」的用户 shell PATH
/// （未捕获时仅返回当前 PATH——捕获流程自身也会走 run_output，必须避免递归/死锁）。
/// 用 try_lock：缓存正在被写入（捕获中）时退回当前 PATH，绝不阻塞。
/// 供 run_output / run_streaming 统一注入；其他平台返回 None。
pub fn child_path() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let cached = SHELL_PATH
            .get()
            .and_then(|slot| slot.try_lock().ok())
            .and_then(|g| g.clone());
        let mut parts: Vec<String> = Vec::new();
        if let Ok(p) = std::env::var("PATH") {
            parts.push(p);
        }
        if let Some(s) = cached {
            parts.push(s);
        }
        Some(parts.join(":"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[allow(dead_code)]
fn _unused_order() -> Ordering {
    Ordering::SeqCst
}

/// 自重启接管时端口探测的重试次数与间隔。
/// 第三方插件热挂载自重启的 detached helper 在旧进程退出、端口释放后才拉起新进程
/// （Windows 还带 300ms TIME_WAIT 缓冲），从退出到新进程可服务通常 1~3 秒；
/// 500ms × 20 = 10 秒窗口覆盖慢启动，超时按普通退出处理（external 兜底）。
pub const TAKEOVER_RETRIES: usize = 20;
pub const TAKEOVER_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// 自重启接管判定（纯函数）：旧进程退出且**非用户停止**时，端口仍有服务且
/// 能找到监听进程 → 接管该 pid；否则不接管（正常退出/external 兜底由调用方处理）。
pub fn decide_takeover(was_stopped: bool, port_alive: bool, pid_on_port: Option<u32>) -> Option<u32> {
    if was_stopped || !port_alive {
        return None;
    }
    pid_on_port
}

/// 组合式探测：端口健康 + 按端口定位新进程（供 wait 线程调用）。
/// health 探测通过说明端口上已有 HTTP 服务（新 DSH 已起来），find_pid_on_port
/// 给出其 pid；两处竞态窗口由调用方的重试循环覆盖。
pub fn takeover_pid(port: u16, was_stopped: bool) -> Option<u32> {
    let probe = format!("http://127.0.0.1:{port}");
    decide_takeover(was_stopped, health(&probe), find_pid_on_port(port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_url_keeps_token_query() {
        let line = "dsh web: http://127.0.0.1:3080/?token=3AqXZ7E_gxGExol-lb0FYPTFmc8ngFkrP3_OPwqxpAss";
        assert_eq!(
            extract_url(line).as_deref(),
            Some("http://127.0.0.1:3080/?token=3AqXZ7E_gxGExol-lb0FYPTFmc8ngFkrP3_OPwqxpAss")
        );
    }

    #[test]
    fn clean_url_strips_token_query() {
        assert_eq!(
            clean_url("http://127.0.0.1:3080/?token=abc"),
            "http://127.0.0.1:3080"
        );
        assert_eq!(clean_url("http://127.0.0.1:3080"), "http://127.0.0.1:3080");
        assert_eq!(
            clean_url("http://127.0.0.1:3080/?token=a#frag"),
            "http://127.0.0.1:3080"
        );
    }

    #[test]
    fn cookie_pair_parses_dsh_session_cookie() {
        let header =
            "dsh-auth-abc=v1.e30.signature; Max-Age=2592000; Path=/; HttpOnly; SameSite=Strict";
        assert_eq!(
            cookie_pair(header).as_deref(),
            Some("dsh-auth-abc=v1.e30.signature")
        );
        // 非 dsh 会话 cookie 一律忽略，避免把别的 Set-Cookie 当会话用。
        assert_eq!(cookie_pair("session=1; Path=/"), None);
        assert_eq!(cookie_pair("dsh-auth-="), None);
        assert_eq!(cookie_pair("dsh-auth-x"), None);
    }

    #[test]
    fn capture_auth_cookie_reads_303_handshake_cookie() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        // DSH ≥ 0.1.2 的信任握手回 303 See Other + Set-Cookie；ureq 把 303
        // 归为 Err(Status)，回归验证必须从错误里取出 Response 读响应头。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = "HTTP/1.1 303 See Other\r\nlocation: /\r\nset-cookie: dsh-auth-t=v1.sig; Max-Age=2592000; Path=/; HttpOnly; SameSite=Strict\r\ncontent-length: 0\r\n\r\n";
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });
        let url = format!("http://{addr}/?token=abc");
        assert_eq!(
            capture_auth_cookie(&url).as_deref(),
            Some("dsh-auth-t=v1.sig")
        );
    }

    #[test]
    fn normalizes_dsh_channel() {
        assert_eq!(normalize_dsh_channel("next"), "next");
        assert_eq!(normalize_dsh_channel(" next "), "next");
        assert_eq!(normalize_dsh_channel("alpha"), "alpha");
        assert_eq!(normalize_dsh_channel(" alpha "), "alpha");
        assert_eq!(normalize_dsh_channel("latest"), "latest");
        assert_eq!(normalize_dsh_channel(""), "latest");
        assert_eq!(normalize_dsh_channel("beta"), "latest");
        assert_eq!(normalize_dsh_channel("NEXT"), "latest");
        assert_eq!(normalize_dsh_channel("ALPHA"), "latest");
    }

    // ---------- DSH 版本比较与兼容门槛 ----------

    fn v(s: &str) -> DshVersion {
        parse_dsh_version(s).unwrap_or_else(|| panic!("应能解析 {s}"))
    }

    #[test]
    fn parses_plain_and_prerelease_versions() {
        assert_eq!(v("0.1.5").to_string(), "0.1.5");
        assert_eq!(v("v0.1.5-rc.1").to_string(), "0.1.5-rc.1");
        assert_eq!(v(" 0.1.2-alpha.1 ").to_string(), "0.1.2-alpha.1");
        // build 元数据不参与比较，但仍可解析。
        assert_eq!(v("0.1.5-rc.1+build.7").to_string(), "0.1.5-rc.1");
        assert!(parse_dsh_version("latest").is_none());
        assert!(parse_dsh_version("").is_none());
        assert!(parse_dsh_version("0.1").is_some());
        assert!(parse_dsh_version("0.1.2.3").is_none());
        // 尾随 '-' 不是合法 semver。
        assert!(parse_dsh_version("0.1.5-").is_none());
        assert!(parse_dsh_version("0.1.5-rc..1").is_none());
    }

    #[test]
    fn orders_prereleases_per_semver() {
        // 主要版本决定大小。
        assert!(v("0.1.1-rc.2") < v("0.1.2-alpha.1"));
        assert!(v("0.1.2-alpha.1") < v("0.1.3-alpha.2"));
        // 预发布段字典序：alpha < rc；数字段 < 字母段。
        assert!(v("0.1.5-alpha.2") < v("0.1.5-rc.1"));
        assert!(v("0.1.5-1") < v("0.1.5-alpha"));
        // 段数少者更小。
        assert!(v("0.1.5-alpha") < v("0.1.5-alpha.1"));
        // 正式版本大于同主版本的预发布。
        assert!(v("0.1.5-rc.1") < v("0.1.5"));
        // 等值。
        assert_eq!(v("0.1.5-rc.1"), v("v0.1.5-rc.1"));
    }

    #[test]
    fn picks_event_protocol_by_version() {
        // 0.1.1-rc.2 及以前：旧的两条下行流。
        assert_eq!(dsh_event_protocol("0.1.0-rc.7"), DshEventProtocol::LegacyEvents);
        assert_eq!(dsh_event_protocol("0.1.1-rc.1"), DshEventProtocol::LegacyEvents);
        assert_eq!(dsh_event_protocol("0.1.1-rc.2"), DshEventProtocol::LegacyEvents);
        // 0.1.2-alpha.1 起：统一的 remote.mux。
        assert_eq!(dsh_event_protocol("0.1.2-alpha.1"), DshEventProtocol::RemoteMux);
        assert_eq!(dsh_event_protocol("0.1.3-alpha.2"), DshEventProtocol::RemoteMux);
        assert_eq!(dsh_event_protocol("0.1.5-rc.1"), DshEventProtocol::RemoteMux);
        // 不可解析：默认新协议，靠握手失败兜底。
        assert_eq!(dsh_event_protocol("latest"), DshEventProtocol::RemoteMux);
    }

    #[test]
    fn derives_compat_status() {
        assert_eq!(dsh_compat(Some("0.1.5-rc.1")).status, "ok");
        assert_eq!(dsh_compat(Some("0.1.1-rc.2")).status, "ok");
        assert_eq!(dsh_compat(Some("0.1.0-rc.8")).status, "below-min");
        assert_eq!(dsh_compat(Some("0.1.5-alpha.2")).status, "ok");
        assert_eq!(dsh_compat(Some("0.2.0")).status, "ok");
        assert_eq!(dsh_compat(Some("0.1.6")).status, "ok");
        assert_eq!(dsh_compat(Some("0.3.0-rc.4")).status, "ok");
        assert_eq!(dsh_compat(Some("0.3.1")).status, "unverified-newer");
        assert_eq!(dsh_compat(Some("0.4.0")).status, "unverified-newer");
        assert_eq!(dsh_compat(None).status, "unknown");
        assert_eq!(dsh_compat(Some("latest")).status, "unknown");
        // compat 里同时带出协议，便于面板/排查。
        assert_eq!(dsh_compat(Some("0.3.0-rc.4")).protocol, "remote-mux");
        assert_eq!(dsh_compat(Some("0.1.5-rc.1")).protocol, "remote-mux");
        assert_eq!(dsh_compat(Some("0.1.1-rc.2")).protocol, "legacy-events");
    }

    #[test]
    fn settings_deserialize_defaults_missing_dsh_channel_to_latest() {
        // 旧版 config.json 没有 dshChannel 字段：必须回退 latest，保持旧行为。
        let old = r#"{"port":3080,"registry":"https://registry.npmjs.org","autostart":false,"autoRestart":true,"petEnabled":true}"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.dsh_channel, "latest");

        // 显式 next 必须保留。
        let with_next = r#"{"port":3080,"registry":"https://registry.npmjs.org","dshChannel":"next","autostart":false,"autoRestart":true,"petEnabled":true}"#;
        let s2: Settings = serde_json::from_str(with_next).unwrap();
        assert_eq!(s2.dsh_channel, "next");
    }

    #[test]
    fn settings_deserialize_defaults_missing_051_fields() {
        // 0.5.1 新增三个配置项；旧版 config.json（无这些字段）必须回落
        // 「服务跟随停止=关、DSH 自动检查=开、鲸仔自动检查=开」，保持旧行为。
        let old = r#"{"port":3080,"registry":"https://registry.npmjs.org","autostart":false,"autoRestart":true,"petEnabled":true}"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert!(!s.dsh_stop_with_whalito);
        assert!(s.dsh_auto_check_update);
        assert!(s.whalito_auto_check_update);

        // 显式写入的值往返保留（关闭自动检查、开启跟随停止）。
        let explicit = r#"{"port":3080,"registry":"https://registry.npmjs.org","autostart":false,"autoRestart":true,"petEnabled":true,"dshStopWithWhalito":true,"dshAutoCheckUpdate":false,"whalitoAutoCheckUpdate":false}"#;
        let s2: Settings = serde_json::from_str(explicit).unwrap();
        assert!(s2.dsh_stop_with_whalito);
        assert!(!s2.dsh_auto_check_update);
        assert!(!s2.whalito_auto_check_update);

        // Settings::default() 与序列化往返一致。
        let rt: Settings = serde_json::from_str(&serde_json::to_string(&Settings::default()).unwrap())
            .unwrap();
        assert!(!rt.dsh_stop_with_whalito);
        assert!(rt.dsh_auto_check_update);
        assert!(rt.whalito_auto_check_update);
    }

    #[test]
    fn parses_semver() {
        assert_eq!(parse_semver("v22.19.0"), Some((22, 19, 0)));
        assert_eq!(parse_semver("22.19.0"), Some((22, 19, 0)));
        assert_eq!(parse_semver("20.0.0"), Some((20, 0, 0)));
        assert_eq!(parse_semver("22.19"), Some((22, 19, 0)));
        assert_eq!(parse_semver("abc"), None);
        assert_eq!(parse_semver(""), None);
    }

    #[test]
    fn app_prefix_isolated_for_test_build() {
        // 测试构建必须使用独立 DSH 安装前缀：共用前缀时测试版安装/更新 DSH
        // 会 rename 并重装生产 DSH 的文件（运行中的生产 DSH 崩溃、版本错乱）。
        let prod = app_prefix_dir_at(false);
        let test = app_prefix_dir_at(true);
        assert_ne!(prod, test, "测试前缀必须与生产前缀不同");
        let prod_s = prod.to_string_lossy().to_lowercase();
        let test_s = test.to_string_lossy().to_lowercase();
        assert!(!prod_s.contains("test"), "生产前缀不应含 test 标识：{prod_s}");
        assert!(test_s.contains("test"), "测试前缀应含 test 标识：{test_s}");
    }

    #[test]
    fn nvm_versions_in_dir_lists_only_version_dirs_sorted_desc() {
        let base = std::env::temp_dir().join(format!("whalito-nvm-versions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        for d in ["v22.19.0", "v18.20.4", "v24.1.0", "notes.txt", ".git"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        assert_eq!(
            nvm_versions_in_dir(&base),
            vec!["v24.1.0", "v22.19.0", "v18.20.4"]
        );
        // 空 / 不存在目录：空列表
        assert!(nvm_versions_in_dir(&base.join("nope")).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn nvm_switch_version_picks_highest_qualified() {
        // 直接验证筛选逻辑（目录扫描本身由 nvm_versions_in_dir 测试覆盖）：
        // 只对合格版本（>= MIN_NODE_VERSION）生效，且取最高。
        let versions = vec!["v18.20.4", "v22.19.0", "v24.1.0"];
        let picked = versions
            .into_iter()
            .find(|v| parse_semver(v).is_some_and(|t| t >= MIN_NODE_VERSION));
        assert_eq!(picked, Some("v22.19.0"));
        // 全部低于要求时无可切换版本
        let too_old = vec!["v18.20.4", "v16.0.0"];
        assert!(too_old
            .into_iter()
            .find(|v| parse_semver(v).is_some_and(|t| t >= MIN_NODE_VERSION))
            .is_none());
    }

    #[test]
    fn session_cookie_file_roundtrip_and_empty_filter() {
        let path = std::env::temp_dir().join(format!("whalito-cookie-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
        // 缺失 → None。
        assert!(read_session_cookie_file(&path).is_none());
        // 写入 → 读回一致。
        let saved = SessionCookieFile {
            port: 30080,
            pair: "dsh-auth-x=v1.sig".to_string(),
            saved_at: 123,
        };
        write_session_cookie_file(&path, &saved).unwrap();
        let back = read_session_cookie_file(&path).expect("应能读回");
        assert_eq!(back.port, 30080);
        assert_eq!(back.pair, "dsh-auth-x=v1.sig");
        // 空 pair（清空/损坏）→ None，调用方走重新握手/清理。
        write_session_cookie_file(&path, &SessionCookieFile { port: 30080, pair: String::new(), saved_at: 0 }).unwrap();
        assert!(read_session_cookie_file(&path).is_none());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    #[test]
    fn update_snooze_roundtrip_and_corruption_fallback() {
        let path = std::env::temp_dir().join(format!("whalito-snooze-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
        // 缺失 → 未静默
        assert_eq!(read_update_snooze_file(&path).dsh, None);
        let s = UpdateSnooze {
            dsh: Some(123),
            whalito: None,
        };
        write_update_snooze_file(&path, &s).unwrap();
        let loaded = read_update_snooze_file(&path);
        assert_eq!(loaded.dsh, Some(123));
        assert_eq!(loaded.whalito, None);
        // 损坏 → 回退未静默，不 panic
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(read_update_snooze_file(&path).dsh, None);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    #[test]
    fn compares_against_min() {
        assert!(parse_semver("v22.19.0").unwrap() >= MIN_NODE_VERSION);
        assert!(parse_semver("v22.20.1").unwrap() >= MIN_NODE_VERSION);
        assert!(parse_semver("v20.0.0").unwrap() < MIN_NODE_VERSION);
    }

    #[test]
    fn picks_first_candidate_with_ok_version() {
        let cands = vec![
            ("old-node".to_string(), Some("v20.0.0".to_string())),
            ("good-node".to_string(), Some("v22.19.0".to_string())),
            ("best-node".to_string(), Some("v24.1.0".to_string())),
        ];
        assert_eq!(pick_best_node(&cands).as_deref(), Some("good-node"));
    }

    #[test]
    fn picks_any_version_when_none_ok() {
        let cands = vec![
            ("old-node".to_string(), Some("v20.0.0".to_string())),
            ("broken-node".to_string(), None),
        ];
        assert_eq!(pick_best_node(&cands).as_deref(), Some("old-node"));
    }

    #[test]
    fn picks_first_when_no_version_at_all() {
        let cands = vec![
            ("a-node".to_string(), None),
            ("b-node".to_string(), None),
        ];
        assert_eq!(pick_best_node(&cands).as_deref(), Some("a-node"));
    }

    #[test]
    fn picks_none_for_empty_candidates() {
        assert!(pick_best_node(&[]).is_none());
    }

    #[test]
    fn npm_cli_finds_nearby_layouts() {
        let base = std::env::temp_dir().join(format!("whalito-npmcli-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // POSIX 常规布局：<prefix>/bin/node + <prefix>/lib/node_modules/npm（Homebrew / nvm / tar 包）
        let posix = base.join("posix");
        let node = posix.join("bin").join("node");
        let npm_cli_path = posix
            .join("lib")
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        std::fs::create_dir_all(node.parent().unwrap()).unwrap();
        std::fs::create_dir_all(npm_cli_path.parent().unwrap()).unwrap();
        std::fs::write(&node, "x").unwrap();
        std::fs::write(&npm_cli_path, "x").unwrap();
        // macOS 上 /var → /private/var 等符号链接会让 canonicalize 结果带前缀，
        // 期望值同样解析后再比较。
        let expected = std::fs::canonicalize(&npm_cli_path).unwrap();
        assert_eq!(
            npm_cli(node.to_str().unwrap())
                .map(|p| std::fs::canonicalize(&p).unwrap().to_string_lossy().to_string()),
            Some(expected.to_string_lossy().to_string())
        );

        // Windows 便携布局：node 同目录 node_modules/npm
        let win = base.join("win");
        let win_node = win.join("node.exe");
        let win_cli = win
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        std::fs::create_dir_all(win_cli.parent().unwrap()).unwrap();
        std::fs::write(&win_node, "x").unwrap();
        std::fs::write(&win_cli, "x").unwrap();
        let expected_win = std::fs::canonicalize(&win_cli).unwrap();
        assert_eq!(
            npm_cli(win_node.to_str().unwrap())
                .map(|p| std::fs::canonicalize(&p).unwrap().to_string_lossy().to_string()),
            Some(expected_win.to_string_lossy().to_string())
        );

        // 空目录：找不到
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(npm_cli(empty.join("node").to_str().unwrap()).is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// macOS 官方 nodejs.org pkg 布局：/usr/local/bin/node 是符号链接，
    /// 真实路径在 lib/node_modules/node/bin/node，npm-cli.js 在
    /// lib/node_modules/npm/bin（node 上两级前缀的 lib 下）。
    #[cfg(unix)]
    #[test]
    fn npm_cli_finds_macos_official_pkg_layout() {
        let base = std::env::temp_dir().join(format!("whalito-npmcli-pkg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("usr").join("local");
        let bin_link = root.join("bin").join("node");
        let real_node = root
            .join("lib")
            .join("node_modules")
            .join("node")
            .join("bin")
            .join("node");
        let npm_cli_path = root
            .join("lib")
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        std::fs::create_dir_all(bin_link.parent().unwrap()).unwrap();
        std::fs::create_dir_all(real_node.parent().unwrap()).unwrap();
        std::fs::create_dir_all(npm_cli_path.parent().unwrap()).unwrap();
        std::fs::write(&real_node, "x").unwrap();
        std::fs::write(&npm_cli_path, "x").unwrap();
        std::os::unix::fs::symlink(&real_node, &bin_link).unwrap();
        let expected = std::fs::canonicalize(&npm_cli_path).unwrap();
        assert_eq!(
            npm_cli(bin_link.to_str().unwrap())
                .map(|p| std::fs::canonicalize(&p).unwrap().to_string_lossy().to_string()),
            Some(expected.to_string_lossy().to_string())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Homebrew 布局：/opt/homebrew/bin/node 是符号链接，真实二进制在
    /// Cellar/node/<ver>/bin/node，npm 却挂在 prefix 层 lib/node_modules/npm
    /// （离真实 node 4 级）——旧实现只查 Cellar 内部导致「未找到 npm」。
    #[cfg(unix)]
    #[test]
    fn npm_cli_finds_homebrew_prefix_layout() {
        let base = std::env::temp_dir().join(format!("whalito-npmcli-brew-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let prefix = base.join("opt").join("homebrew");
        let bin_link = prefix.join("bin").join("node");
        let real_node = prefix
            .join("Cellar")
            .join("node")
            .join("25.3.0")
            .join("bin")
            .join("node");
        let npm_cli_path = prefix
            .join("lib")
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        std::fs::create_dir_all(bin_link.parent().unwrap()).unwrap();
        std::fs::create_dir_all(real_node.parent().unwrap()).unwrap();
        std::fs::create_dir_all(npm_cli_path.parent().unwrap()).unwrap();
        std::fs::write(&real_node, "x").unwrap();
        std::fs::write(&npm_cli_path, "x").unwrap();
        std::os::unix::fs::symlink(&real_node, &bin_link).unwrap();
        let expected = std::fs::canonicalize(&npm_cli_path).unwrap();
        assert_eq!(
            npm_cli(bin_link.to_str().unwrap())
                .map(|p| std::fs::canonicalize(&p).unwrap().to_string_lossy().to_string()),
            Some(expected.to_string_lossy().to_string())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dsh_bin_finds_both_npm_layouts() {
        let base = std::env::temp_dir().join(format!("whalito-dshbin-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // Windows 布局：<prefix>/node_modules/...
        let win = base.join("win");
        let win_bin = win
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js");
        std::fs::create_dir_all(win_bin.parent().unwrap()).unwrap();
        std::fs::write(&win_bin, "x").unwrap();
        assert_eq!(
            dsh_bin(win.to_str().unwrap()).map(|p| p.to_string_lossy().to_string()),
            Some(win_bin.to_string_lossy().to_string())
        );
        // POSIX 布局：<prefix>/lib/node_modules/...
        let posix = base.join("posix");
        let posix_bin = posix
            .join("lib")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js");
        std::fs::create_dir_all(posix_bin.parent().unwrap()).unwrap();
        std::fs::write(&posix_bin, "x").unwrap();
        assert_eq!(
            dsh_bin(posix.to_str().unwrap()).map(|p| p.to_string_lossy().to_string()),
            Some(posix_bin.to_string_lossy().to_string())
        );
        // 空目录：找不到
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(dsh_bin(empty.to_str().unwrap()).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn decide_takeover_rules() {
        // 用户主动停止 → 不接管。
        assert_eq!(decide_takeover(true, true, Some(42)), None);
        // 端口已死 → 不接管。
        assert_eq!(decide_takeover(false, false, Some(42)), None);
        // 端口活但找不到进程 → 不接管（external 兜底）。
        assert_eq!(decide_takeover(false, true, None), None);
        // 端口活 + 找到新进程 → 接管。
        assert_eq!(decide_takeover(false, true, Some(99)), Some(99));
    }
}
