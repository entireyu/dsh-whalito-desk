//! 桌宠（Whalito Desktop Pet）：读取 Harness 会话状态并在需要用户确认时提醒。
//!
//! 会话清单走 Harness 的 `/api` unary RPC（`session/list`）。事件下行按 DSH 版本
//! 使用**两套协议之一**：
//!
//! - `DSH > 0.1.1-rc.2`（含 0.1.5-rc.1）：单条 WebSocket `/api/remote.mux`，
//!   在其中打开 `$events` 逻辑流；审批/提问以 `waterfall` 帧下发，应答走
//!   `POST /api/$events/result`。
//! - `DSH <= 0.1.1-rc.2`：旧的两条 WebSocket `/api/events.mux` + `/api/events.host`，
//!   应答走 `POST /api/respond`。
//!
//! 版本不可解析时先用新协议，握手拿不到 `ready` 再回退旧协议（见
//! [`PetProtocol`]）。协议选择依据 `state::dsh_event_protocol`。
//!
//! 网络路径全部走本机 loopback（`127.0.0.1`），满足 Harness 的 `/api` 信任栅栏。
//! 注意 DSH 自 0.1.2 起 `/api` 一律要求浏览器会话 cookie（未认证回 401），
//! 因此握手与 WS 升级都要带上鲸仔捕获的 `dsh-auth-*` cookie。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{self, AppState, DshEventProtocol};

/// 轮询间隔（秒）。
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 生成一个本地唯一的请求关联 id（无需 UUID 依赖；只需在进程内唯一且宿主原样回显）。
fn next_rpc_id() -> String {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("pet-{}-{}-{}", std::process::id(), ts, n)
}

/// 单条会话的摘要（映射 `session.list` 的 `SessionSummary`）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PetSessionInfo {
    pub session_id: String,
    pub running: bool,
    pub blank: bool,
    pub title: Option<String>,
    /// `projections.values.goal`（当前目标，可能为 null）。
    pub goal: Option<Value>,
    /// `projections.values.todos`（待办列表，可能为 null）。
    pub todos: Option<Value>,
    /// `origin == "subagent"`：后台子代理会话。
    pub is_subagent: bool,
}

/// 桌宠状态快照（每 2s 推送一次）。
/// phase: running / stopped（服务器未运行）/ error（API 不可达，见 error 字段）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PetState {
    pub phase: String,
    pub sessions: Vec<PetSessionInfo>,
    pub running_count: usize,
    pub subagent_count: usize,
    pub error: Option<String>,
}

impl PetState {
    fn stopped() -> Self {
        Self {
            phase: "stopped".to_string(),
            sessions: Vec::new(),
            running_count: 0,
            subagent_count: 0,
            error: None,
        }
    }

    fn failed(reason: String) -> Self {
        Self {
            phase: "error".to_string(),
            sessions: Vec::new(),
            running_count: 0,
            subagent_count: 0,
            error: Some(reason),
        }
    }
}

/// 桌宠待查看通知：任务完成 / 被阻塞 / 被中断 / 失败。
/// 设置后持续展示，直到用户打开主界面（show_main → clear_notice）才清除。
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PetNotice {
    /// completed / blocked / interrupted / failed。
    pub kind: String,
    /// 关联会话的标题（projections.title），可能为空。
    pub title: Option<String>,
    /// 关联会话的目标（projections.goal.objective），可能为空。
    pub goal: Option<String>,
}

/// 运行中的主会话集合：session_id → (标题, 目标文本, 目标是否 blocked)。
/// 排除空白会话与子代理（与 Pet.vue 的 runningSessions 过滤一致）。
type RunningMap = HashMap<String, (Option<String>, Option<String>, bool)>;

/// 从会话 projections 的 goal 值中取出 objective 文本。
fn goal_objective(goal: &Value) -> Option<String> {
    goal.get("objective")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
}

/// 计算一次轮询后的完成类通知：上一轮有运行中的主会话、这一轮全部结束
/// （结束 / 被阻塞 / 从列表消失）。任一结束会话的目标为 blocked 时报告
/// "blocked"，否则 "completed"；文案取最有信息量的会话（有目标者优先）。
fn detect_completion(prev: &RunningMap, current: &RunningMap) -> Option<PetNotice> {
    if prev.is_empty() || !current.is_empty() {
        return None;
    }
    let blocked = prev.values().any(|v| v.2);
    let best = prev
        .values()
        .find(|v| v.1.is_some())
        .or_else(|| prev.values().find(|v| v.0.is_some()))
        .or_else(|| prev.values().next());
    let (title, goal, _) = best?;
    Some(PetNotice {
        kind: if blocked { "blocked" } else { "completed" }.to_string(),
        title: title.clone(),
        goal: goal.clone(),
    })
}

/// 服务器不可达（stopped 阶段）时上一阶段仍有任务在跑 → 任务被中断。
/// running / error 阶段都可能仍有在跑的任务（error 仅表示 session.list 拉取失败）。
fn detect_interruption(last_phase: Option<&str>, had_running: bool) -> Option<PetNotice> {
    if matches!(last_phase, Some("running" | "error")) && had_running {
        Some(PetNotice {
            kind: "interrupted".to_string(),
            title: None,
            goal: None,
        })
    } else {
        None
    }
}

/// 解析当前服务器 URL：健康优先的兜底链——
/// 记录中的 server_url（健康）→ 配置端口探测（健康，覆盖外部实例/端口变更/
/// url 未提取成功的情况）→ None。
fn current_base(st: &AppState) -> Option<String> {
    let port = st.settings.lock().unwrap().port;
    let recorded = st.server_url.lock().unwrap().clone();
    if let Some(url) = recorded.as_deref() {
        if state::health(url) {
            // 记录值可能是带 ?token= 的嵌入地址；原生客户端拼接 /api 路径
            // 需要干净的基地址（token 只用于握手，cookie 单独携带）。
            return Some(state::clean_url(url));
        }
    }
    let probe = format!("http://127.0.0.1:{port}");
    if state::health(&probe) {
        return Some(probe);
    }
    None
}

/// 桌宠诊断日志：写 %TEMP%\whalito-pet.log（排障直接读文件）。
fn pet_log(line: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("whalito-pet.log");
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{secs}] {line}");
    }
}

/// 把 http(s) 基地址转成 ws(s) 基地址。
fn ws_base(base: &str) -> String {
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{base}")
    }
}

/// 拼一条 `/api` WebSocket 地址。
///
/// `base` 来自 `state::clean_url`（它 `trim_end_matches('/')`，因此**没有**尾斜杠），
/// 这里统一补上路径分隔符。直接写 `format!("{}api/...", ws_base(base))` 会拼出
/// `ws://127.0.0.1:3080api/remote.mux` 这种非法地址：`3080api` 既不是端口也不是主机名，
/// tungstenite 的握手请求构造/连接必然失败，而失败是静默的（只有退避重连）。
fn api_ws_url(base: &str, api_path: &str) -> String {
    format!(
        "{}/{}",
        ws_base(base).trim_end_matches('/'),
        api_path.trim_start_matches('/')
    )
}

/// 向 Harness 发送一次 unary RPC（POST 指定的 `/api` 路径），返回解析后的响应 JSON。
/// DSH ≥ 0.1.2 的 /api 需要会话 cookie，握手成功后由调用方随 base 一并传入。
fn rpc_call(
    base: &str,
    cookie: Option<&str>,
    method: &str,
    url: &str,
    payload: Value,
) -> Result<Value, String> {
    let body = json!({
        "type": "client-request",
        "rpcId": next_rpc_id(),
        "method": method,
        "payload": payload,
    });
    let mut request = ureq::post(url).set("Content-Type", "application/json");
    if let Some(cookie) = cookie {
        request = request.set("Cookie", cookie);
    }
    let resp = request
        .send_string(&body.to_string())
        .map_err(|e| format!("{method}: {e}"))?;
    let text = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str::<Value>(&text).map_err(|e| format!("{method}: 解析响应失败 {e}"))
}

/// 拉取一次 `session.list` 并折叠为 `PetState`。
///
/// DSH 0.1.2 把 unary RPC 改为斜杠方法名并引入 typert 网关：路径 /api/session/list、
/// 信封 payload 必须是 `{args:{_request:{}}}`，且全程要求浏览器会话 cookie；
/// 0.1.1 及更早用点号名（/api/session.list）+ 空 payload、无认证。有无会话
/// cookie 恰好区分两者（0.1.2+ 必带 cookie，旧版没有认证概念），据此选择协议。
fn poll_state(base: &str, cookie: Option<&str>) -> Result<PetState, String> {
    let (method, url, payload) = if cookie.is_some() {
        (
            "session/list",
            format!("{base}/api/session/list"),
            json!({ "args": { "_request": {} } }),
        )
    } else {
        (
            "session.list",
            format!("{base}/api/session.list"),
            json!({}),
        )
    };
    let v = rpc_call(base, cookie, method, &url, payload)?;
    let result = v.get("result").ok_or(format!("{method}: 缺少 result"))?;
    if result.get("ok").and_then(|x| x.as_bool()) != Some(true) {
        return Err(format!("{method}: ok=false"));
    }
    let items = result
        .get("value")
        .and_then(|x| x.get("items"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();

    let mut sessions = Vec::with_capacity(items.len());
    for item in items {
        let projections = item
            .get("projections")
            .and_then(|p| p.get("values"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        sessions.push(PetSessionInfo {
            session_id: item
                .get("sessionId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            running: item.get("running").and_then(|x| x.as_bool()).unwrap_or(false),
            blank: item.get("blank").and_then(|x| x.as_bool()).unwrap_or(false),
            title: projections
                .get("title")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            goal: projections.get("goal").cloned(),
            todos: projections.get("todos").cloned(),
            is_subagent: item.get("origin").and_then(|x| x.as_str()) == Some("subagent"),
        });
    }

    let running_count = sessions.iter().filter(|s| s.running).count();
    let subagent_count = sessions.iter().filter(|s| s.running && s.is_subagent).count();
    Ok(PetState {
        phase: "running".to_string(),
        sessions,
        running_count,
        subagent_count,
        error: None,
    })
}

/// 推送一次状态快照到 pet 窗口，并缓存供 `pet_status` 即时返回。
/// 快照附带当前待查看通知（AppState.pet_notice）。
fn emit_state(app: &AppHandle, state: PetState) {
    if let Ok(mut snapshot) = serde_json::to_value(&state) {
        let st = app.state::<AppState>();
        let notice = st.pet_notice.lock().unwrap().clone();
        if let Ok(nv) = serde_json::to_value(notice) {
            snapshot["notice"] = nv;
        }
        *st.pet_snapshot.lock().unwrap() = Some(snapshot.clone());
        let _ = app.emit("pet-state", snapshot);
    }
}

/// 设置待查看通知（覆盖旧通知）；下一次 emit_state 会随快照广播到 pet 窗口。
pub fn set_notice(app: &AppHandle, notice: PetNotice) {
    let st = app.state::<AppState>();
    *st.pet_notice.lock().unwrap() = Some(notice);
}

/// 用户打开主界面后清除待查看通知，并立即重发一份去掉 notice 的快照，
/// 让 pet 马上回到"空闲中"，无需等待下一次轮询。
pub fn clear_notice(app: &AppHandle) {
    let st = app.state::<AppState>();
    *st.pet_notice.lock().unwrap() = None;
    let snapshot = st.pet_snapshot.lock().unwrap().clone();
    if let Some(mut s) = snapshot {
        s["notice"] = Value::Null;
        *st.pet_snapshot.lock().unwrap() = Some(s.clone());
        let _ = app.emit("pet-state", s);
    }
}

/// 处理一条**旧协议**（`/api/events.mux` / `/api/events.host`）流帧：
/// 审批 / 提问 → 告警；其余忽略（状态由轮询覆盖）。
/// 仅 `DSH <= 0.1.1-rc.2` 会走到这里。
fn handle_legacy_stream_frame(app: &AppHandle, text: &str) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let rpc_id = v
        .get("rpcId")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let Some(payload) = v.get("payload") else {
        return;
    };
    let Some(ptype) = payload.get("type").and_then(|x| x.as_str()) else {
        return;
    };

    match ptype {
        "approval/requested" => {
            let key = payload
                .get("approvalId")
                .and_then(|x| x.as_str())
                .unwrap_or(&rpc_id)
                .to_string();
            let alert = json!({
                "kind": "approval",
                "key": key,
                "rpcId": rpc_id,
                "sessionId": payload.get("sessionId"),
                "approvalId": payload.get("approvalId"),
                "toolName": payload.get("toolName"),
                "reason": payload.get("reason"),
            });
            let _ = app.emit("pet-alert", &alert);
        }
        "question/requested" => {
            let alert = json!({
                "kind": "question",
                "key": rpc_id,
                "rpcId": rpc_id,
                "sessionId": payload.get("sessionId"),
                "questions": payload.get("questions"),
            });
            let _ = app.emit("pet-alert", &alert);
        }
        "approval/resolved" => {
            let key = payload
                .get("approvalId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if !key.is_empty() {
                let _ = app.emit("pet-alert-clear", &key);
            }
        }
        "question/resolved" => {
            let key = payload
                .get("questionRpcId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if !key.is_empty() {
                let _ = app.emit("pet-alert-clear", &key);
            }
        }
        // 会话事件透传（mux 流 `session/event`）：turn/end 携带本轮结束原因。
        // 模型调用失败（重试耗尽等 reason=error）→ 立即发「任务失败」通知，
        // 并记录失败会话，轮询检测完成时不再误报「已完成」。
        "session/event" => {
            let session_id = payload
                .get("sessionId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let event = payload.get("event");
            if event
                .and_then(|e| e.get("type"))
                .and_then(|t| t.as_str())
                == Some("turn/end")
            {
                let reason = event
                    .and_then(|e| e.get("data"))
                    .and_then(|d| d.get("reason"))
                    .and_then(|r| r.get("kind"))
                    .and_then(|k| k.as_str());
                match reason {
                    Some("error") => {
                        app.state::<AppState>()
                            .pet_failed_sessions
                            .lock()
                            .unwrap()
                            .insert(session_id.clone());
                        let (title, goal) = session_title_goal(app, &session_id);
                        let notice = PetNotice {
                            kind: "failed".to_string(),
                            title,
                            goal,
                        };
                        pet_log("pet notice: failed (turn/end error)");
                        set_notice(app, notice);
                    }
                    Some("completed") | Some("blocked") => {
                        // 正常结束：清除该会话的失败标记（若有），完成通知交给轮询。
                        app.state::<AppState>()
                            .pet_failed_sessions
                            .lock()
                            .unwrap()
                            .remove(&session_id);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// 处理一条**新协议**（`/api/remote.mux` 的 `$events` 逻辑流）业务帧。
///
/// `value` 是解包后的下行帧（`packages/api/gateway/src/stream-protocol.ts`）：
/// - `{type:"emit", event, args}` —— 普通通知，`args` 是数组。
/// - `{type:"waterfall", event, eventId, agentId, request}` —— 可应答请求。
/// - `{type:"cancel", eventId}` —— 其他客户端已抢先应答，撤回本机告警。
///
/// `ready` 帧在 [`spawn_remote_mux_stream`] 里处理（只为取 clientId）。
fn handle_remote_mux_frame(app: &AppHandle, client_id: &str, value: &Value) {
    let Some(frame_type) = value.get("type").and_then(|x| x.as_str()) else {
        return;
    };
    match frame_type {
        "waterfall" => {
            let Some(event) = value.get("event").and_then(|x| x.as_str()) else {
                return;
            };
            let Some(event_id) = value
                .get("eventId")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            // 新帧没有 sessionId，只有 agentId；DSH 里 agent id 即 session id
            // （`ctx.agents.get(session.id)`），因此直接当会话 id 用。
            let session_id = value
                .get("agentId")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let request = value.get("request").cloned().unwrap_or_else(|| json!({}));
            match event {
                "approval/request" => {
                    let alert = json!({
                        "kind": "approval",
                        "key": event_id,
                        "eventId": event_id,
                        "clientId": client_id,
                        "sessionId": session_id,
                        "toolName": request.get("toolName"),
                        "reason": request.get("reason"),
                    });
                    pet_log("pet alert: approval/request (remote.mux)");
                    let _ = app.emit("pet-alert", &alert);
                }
                "user-questions/request" => {
                    let alert = json!({
                        "kind": "question",
                        "key": event_id,
                        "eventId": event_id,
                        "clientId": client_id,
                        "sessionId": session_id,
                        "questions": request.get("questions"),
                    });
                    pet_log("pet alert: user-questions/request (remote.mux)");
                    let _ = app.emit("pet-alert", &alert);
                }
                _ => {}
            }
        }
        // 别的客户端（通常是内嵌的 DSH 页面）抢先应答 → 撤回本机告警。
        // 等价于旧协议的 `approval/resolved` / `question/resolved`。
        "cancel" => {
            if let Some(event_id) = value
                .get("eventId")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                let _ = app.emit("pet-alert-clear", event_id);
            }
        }
        "emit" => {
            let Some(event) = value.get("event").and_then(|x| x.as_str()) else {
                return;
            };
            if event != "api-session/error" {
                return;
            }
            // 替代旧协议里 `session/event` 的 turn/end reason=error：
            // Agent 出错（含模型调用失败）时的即时「任务失败」通知。
            let session_id = value
                .get("args")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if session_id.is_empty() {
                return;
            }
            app.state::<AppState>()
                .pet_failed_sessions
                .lock()
                .unwrap()
                .insert(session_id.to_string());
            let (title, goal) = session_title_goal(app, session_id);
            pet_log("pet notice: failed (api-session/error)");
            set_notice(
                app,
                PetNotice {
                    kind: "failed".to_string(),
                    title,
                    goal,
                },
            );
        }
        _ => {}
    }
}

/// 从最近一次桌宠快照里取会话的标题与目标（失败通知的上下文文案）。
fn session_title_goal(app: &AppHandle, session_id: &str) -> (Option<String>, Option<String>) {
    let snapshot = app.state::<AppState>().pet_snapshot.lock().unwrap().clone();
    let Some(snap) = snapshot else {
        return (None, None);
    };
    let Some(sessions) = snap.get("sessions").and_then(|s| s.as_array()) else {
        return (None, None);
    };
    for s in sessions {
        if s.get("sessionId").and_then(|x| x.as_str()) == Some(session_id) {
            let title = s.get("title").and_then(|t| t.as_str()).map(String::from);
            let goal = s.get("goal").and_then(goal_objective);
            return (title, goal);
        }
    }
    (None, None)
}

/// 新协议 `$events` 逻辑流的 streamId（本机自定义，仅需在这条物理连接内唯一）。
const REMOTE_MUX_STREAM_ID: &str = "whalito-events";

/// 新协议的开流消息：在 `/api/remote.mux` 上打开 `$events` 逻辑流。
///
/// 网关要求 payload **恰好**是一个空的 `args` 对象（多个字段或非空对象会被
/// `gateway/arguments-invalid` 拒绝），因此这里写死成常量。
const REMOTE_MUX_OPEN: &str = r#"{"type":"open","streamId":"whalito-events","endpoint":"$events","payload":{"args":{}}}"#;

/// 新协议流的健康反馈（版本不可解析时用于兜底切换协议）。
#[derive(Default)]
struct RemoteMuxFeedback {
    /// 是否收到过 `ready` 帧（证明 `$events` 逻辑流已建立）。
    ready: AtomicBool,
    /// 「已连接但始终拿不到 ready」的次数——旧版 DSH 上的典型表现。
    failures: AtomicU32,
}

/// 建立一条带可选会话 cookie 的 WebSocket，连接存活期间把文本帧交给 `on_text`
/// （返回 `false` 表示要求主动断流以便重连）。
///
/// `open_message` 非空时在连接成功后立刻发出（新协议的开流信封）。
/// 返回是否成功建立过连接。**不具名 WebSocket 类型**，避免绑定 tungstenite 具体形态。
fn ws_session<F>(
    url: &str,
    cookie: Option<&str>,
    stop: &Arc<AtomicBool>,
    open_message: Option<&str>,
    mut on_text: F,
) -> bool
where
    F: FnMut(&str) -> bool,
{
    use tungstenite::Message;
    // 握手请求：有会话 cookie 就注入 Cookie 头（无 cookie 时保持原样，
    // 兼容 0.1.1 及更早的无认证 dsh）。
    let connect_result = match cookie {
        Some(c) => {
            use tungstenite::client::IntoClientRequest;
            use tungstenite::http::HeaderValue;
            match url.into_client_request() {
                Ok(mut request) => match HeaderValue::from_str(c) {
                    Ok(value) => {
                        request
                            .headers_mut()
                            .insert(tungstenite::http::header::COOKIE, value);
                        tungstenite::connect(request)
                    }
                    Err(_) => tungstenite::connect(url),
                },
                Err(_) => tungstenite::connect(url),
            }
        }
        None => tungstenite::connect(url),
    };
    let Ok((mut socket, _)) = connect_result else {
        return false;
    };
    if let Some(message) = open_message {
        if socket.send(Message::Text(message.to_string().into())).is_err() {
            // 已连上但开流失败：交给上层按退避重连。
            return true;
        }
    }
    while !stop.load(Ordering::SeqCst) {
        match socket.read() {
            Ok(Message::Text(t)) => {
                if !on_text(t.as_str()) {
                    break;
                }
            }
            // Ping/Pong 等控制帧由 tungstenite 在 read 内处理，这里忽略业务无关消息。
            Ok(_) => {}
            Err(_) => break,
        }
    }
    true
}

/// 指数退避睡眠（分片睡眠以及时响应停止请求）。
fn backoff_sleep(stop: &Arc<AtomicBool>, backoff_ms: u64) {
    let mut waited_ms: u64 = 0;
    while waited_ms < backoff_ms && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
        waited_ms += 100;
    }
}

/// 旧协议（DSH ≤ 0.1.1-rc.2）：一条 `/api/events.mux` 或 `/api/events.host` 下行流。
/// 断线后指数退避重连。
fn spawn_legacy_stream(
    app: AppHandle,
    base: String,
    cookie: Option<String>,
    stop: Arc<AtomicBool>,
    mux: bool,
) {
    std::thread::spawn(move || {
        let path = if mux {
            "/api/events.mux"
        } else {
            "/api/events.host"
        };
        let url = api_ws_url(&base, path);
        let mut backoff_ms: u64 = 500;
        while !stop.load(Ordering::SeqCst) {
            if ws_session(&url, cookie.as_deref(), &stop, None, |text| {
                handle_legacy_stream_frame(&app, text);
                true
            }) {
                backoff_ms = 500;
            }
            backoff_sleep(&stop, backoff_ms);
            if backoff_ms < 15_000 {
                backoff_ms = (backoff_ms * 2).min(15_000);
            }
        }
    });
}

/// 新协议（DSH > 0.1.1-rc.2）：单条 `/api/remote.mux`，在其上打开 `$events` 逻辑流。
///
/// 物理帧信封 `{type:'item'|'error'|'end', streamId, value?}`；业务帧在 `value` 里，
/// 由 [`handle_remote_mux_frame`] 处理。审批/提问以 `waterfall` 帧到达，本机应答走
/// `POST /api/$events/result`（见 [`respond_remote_event`]）。
///
/// DSH 上的 Host 会每 2s 发一次 WebSocket Ping 保活；tungstenite 在 `read()` 里自动
/// 回 Pong，因此这里无需额外心跳逻辑。
fn spawn_remote_mux_stream(
    app: AppHandle,
    base: String,
    cookie: Option<String>,
    stop: Arc<AtomicBool>,
    feedback: Arc<RemoteMuxFeedback>,
) {
    std::thread::spawn(move || {
        let url = api_ws_url(&base, "/api/remote.mux");
        let mut backoff_ms: u64 = 500;
        while !stop.load(Ordering::SeqCst) {
            // clientId 由 ready 帧下发，且只在这条物理连接内有效 → 每轮重新 open。
            let mut client_id: Option<String> = None;
            let mut ready_this_connection = false;
            ws_session(&url, cookie.as_deref(), &stop, Some(REMOTE_MUX_OPEN), |text| {
                let Ok(v) = serde_json::from_str::<Value>(text) else {
                    return true;
                };
                match v.get("type").and_then(|x| x.as_str()) {
                    Some("item") => {
                        // 只处理本机开的逻辑流（同一 mux 上可能有别的流）。
                        if v.get("streamId").and_then(|x| x.as_str()) != Some(REMOTE_MUX_STREAM_ID) {
                            return true;
                        }
                        let Some(value) = v.get("value") else {
                            return true;
                        };
                        if value.get("type").and_then(|x| x.as_str()) == Some("ready") {
                            ready_this_connection = true;
                            feedback.ready.store(true, Ordering::SeqCst);
                            client_id = value
                                .get("clientId")
                                .and_then(|x| x.as_str())
                                .map(String::from);
                            pet_log("pet stream: remote.mux $events ready");
                            return true;
                        }
                        let cid = client_id.as_deref().unwrap_or("");
                        handle_remote_mux_frame(&app, cid, value);
                        true
                    }
                    // 逻辑流被 Host 结束或报错：断流重连（由外层退避）。
                    Some("end") | Some("error") => false,
                    // 其他物理消息与本机无关。
                    _ => true,
                }
            });
            if ready_this_connection {
                backoff_ms = 500;
            } else {
                // 连上了却始终没有 ready，或压根连不上——都计入失败次数，
                // 供「版本不可解析」时兜底切回旧协议。
                feedback.failures.fetch_add(1, Ordering::SeqCst);
            }
            backoff_sleep(&stop, backoff_ms);
            if backoff_ms < 15_000 {
                backoff_ms = (backoff_ms * 2).min(15_000);
            }
        }
    });
}

/// 停掉一批下行流线程（置停止位；线程自行退出）。
fn stop_streams(stops: &mut Vec<Arc<AtomicBool>>) {
    for s in stops.drain(..) {
        s.store(true, Ordering::SeqCst);
    }
}

/// 按选定协议启动下行流，返回停止开关与（新协议时的）健康反馈。
fn start_event_streams(
    app: &AppHandle,
    base: &str,
    cookie: Option<String>,
    protocol: DshEventProtocol,
) -> (Vec<Arc<AtomicBool>>, Option<Arc<RemoteMuxFeedback>>) {
    let mut stops: Vec<Arc<AtomicBool>> = Vec::new();
    match protocol {
        DshEventProtocol::RemoteMux => {
            let stop = Arc::new(AtomicBool::new(false));
            let feedback = Arc::new(RemoteMuxFeedback::default());
            spawn_remote_mux_stream(
                app.clone(),
                base.to_string(),
                cookie,
                Arc::clone(&stop),
                Arc::clone(&feedback),
            );
            stops.push(stop);
            (stops, Some(feedback))
        }
        DshEventProtocol::LegacyEvents => {
            for mux in [true, false] {
                let stop = Arc::new(AtomicBool::new(false));
                spawn_legacy_stream(
                    app.clone(),
                    base.to_string(),
                    cookie.clone(),
                    Arc::clone(&stop),
                    mux,
                );
                stops.push(stop);
            }
            (stops, None)
        }
    }
}

/// 主循环：每 2s 探测服务器状态、维护下行事件流、拉取并推送会话状态。
///
/// 事件流用哪套协议由已安装的 DSH 版本决定（见 [`state::dsh_event_protocol`]）：
/// 新协议一条 `/api/remote.mux`，旧协议两条 `events.mux` / `events.host`。
/// 版本**不可解析**时先用新协议；连续拿不到 `ready` 再兜底切回旧协议。
fn orchestrator(app: AppHandle) {
    // 当前所有的下行流停止开关（1 条或 2 条，取决于协议）。
    let mut stream_stops: Vec<Arc<AtomicBool>> = Vec::new();
    // 新协议流的健康反馈（仅新协议阶段为 Some）。
    let mut feedback: Option<Arc<RemoteMuxFeedback>> = None;
    // 兜底切换后的协议覆盖（None 表示按版本判定）。
    let mut protocol_override: Option<DshEventProtocol> = None;
    // 本次连接使用的 DSH 版本（base 变化时重读）。
    let mut dsh_version: Option<String> = None;
    let mut last_url: Option<String> = None;
    let mut last_phase: Option<String> = None;
    let mut last_style_text: Option<String> = None;
    // 上一轮轮询仍在运行的主会话（排除空白会话与子代理），用于完成/中断检测。
    let mut prev_running: RunningMap = RunningMap::new();

    loop {
        let st = app.state::<AppState>();
        if st.pet_stop.load(Ordering::SeqCst) {
            break;
        }
        let base = current_base(&st);
        let cookie = st.auth_cookie.lock().unwrap().clone();
        let node_dir = st.settings.lock().unwrap().node_dir.clone();
        drop(st);

        // 桌宠样式契约热更新：文件内容变化 → 广播并应用位置。
        let style_text = std::fs::read_to_string(crate::pet_style::style_path()).ok();
        if style_text != last_style_text {
            last_style_text = style_text;
            let style = crate::pet_style::load();
            crate::pet_style::apply_position(&app, style.position.as_ref());
            crate::pet_style::broadcast_style(&app, &style);
        }

        match base {
            Some(u) => {
                // 服务器 (重)启动：全部重来——停旧流、重读版本、清兜底状态。
                if last_url.as_deref() != Some(u.as_str()) {
                    stop_streams(&mut stream_stops);
                    feedback = None;
                    protocol_override = None;
                    dsh_version = state::detect_env(node_dir.as_deref()).dsh_version;
                    last_url = Some(u.clone());
                }

                // 版本不可解析时的兜底：新协议流已启动但连续拿不到 ready
                // → 判定为旧版 DSH（`/api/remote.mux` 在那时不存在），切回旧协议。
                if protocol_override.is_none() {
                    let version_known = dsh_version
                        .as_deref()
                        .is_some_and(|v| state::parse_dsh_version(v).is_some());
                    if !version_known {
                        if let Some(fb) = feedback.as_ref() {
                            if !fb.ready.load(Ordering::SeqCst)
                                && fb.failures.load(Ordering::SeqCst) >= 2
                            {
                                pet_log(
                                    "pet protocol fallback: remote.mux 未就绪 → 切回 legacy-events",
                                );
                                protocol_override = Some(DshEventProtocol::LegacyEvents);
                                stop_streams(&mut stream_stops);
                                feedback = None;
                            }
                        }
                    }
                }

                // 尚无存活的下行流：按选定协议启动。
                if stream_stops.is_empty() {
                    let version = dsh_version.clone().unwrap_or_default();
                    let protocol = protocol_override
                        .unwrap_or_else(|| state::dsh_event_protocol(&version));
                    pet_log(&format!(
                        "pet stream start: protocol={} dsh_version={}",
                        protocol.as_str(),
                        if version.is_empty() { "<unknown>" } else { &version }
                    ));
                    let (stops, fb) = start_event_streams(&app, &u, cookie.clone(), protocol);
                    stream_stops = stops;
                    feedback = fb;
                }

                match poll_state(&u, cookie.as_deref()) {
                    Ok(state) => {
                        // 完成检测：上一轮在跑的主会话全部结束（结束 / 被阻塞 /
                        // 从列表消失）→ 生成待查看通知，用户打开主界面后清除。
                        let current_running: RunningMap = state
                            .sessions
                            .iter()
                            .filter(|s| s.running && !s.blank && !s.is_subagent)
                            .map(|s| {
                                (
                                    s.session_id.clone(),
                                    (
                                        s.title.clone(),
                                        s.goal.as_ref().and_then(goal_objective),
                                        s.goal
                                            .as_ref()
                                            .and_then(|g| g.get("phase"))
                                            .and_then(|p| p.as_str())
                                            == Some("blocked"),
                                    ),
                                )
                            })
                            .collect();
                        if let Some(notice) = detect_completion(&prev_running, &current_running) {
                            // 流侧已通过 turn/end error 通知「任务失败」的会话，
                            // 轮询不再重复发「已完成」（避免失败被报成完成）。
                            let st = app.state::<AppState>();
                            let mut failed = st.pet_failed_sessions.lock().unwrap();
                            let had_failed = prev_running.keys().any(|k| failed.contains(k));
                            if had_failed {
                                for k in prev_running.keys() {
                                    failed.remove(k);
                                }
                                pet_log("pet notice suppressed: failed sent via turn/end");
                            } else {
                                // 主窗口聚焦时用户正看着 DSH，「任务完成」通知冗余 → 抑制；
                                // 被阻塞 / 被中断仍需提醒（可能不在场或需要处理）。
                                let main_open = app
                                    .state::<AppState>()
                                    .main_open
                                    .load(Ordering::SeqCst);
                                if notice.kind == "completed" && main_open {
                                    pet_log("pet notice suppressed: main window focused");
                                } else {
                                    pet_log(&format!("pet notice: {}", notice.kind));
                                    set_notice(&app, notice);
                                }
                            }
                        }
                        prev_running = current_running;
                        if last_phase.as_deref() != Some("running") {
                            pet_log(&format!("poll ok, base={u}"));
                            last_phase = Some("running".into());
                        }
                        emit_state(&app, state);
                    }
                    Err(e) => {
                        if last_phase.as_deref() != Some("error") {
                            pet_log(&format!("poll failed, base={u}, reason={e}"));
                            last_phase = Some("error".into());
                        }
                        emit_state(&app, PetState::failed(e));
                    }
                }
            }
            None => {
                stop_streams(&mut stream_stops);
                feedback = None;
                protocol_override = None;
                dsh_version = None;
                last_url = None;
                // 中断检测：服务器不可达，且中断前仍有主会话在跑。
                if let Some(notice) = detect_interruption(last_phase.as_deref(), !prev_running.is_empty()) {
                    pet_log(&format!("pet notice: {}", notice.kind));
                    set_notice(&app, notice);
                    prev_running.clear();
                    // 服务器断开：失败会话标记一并失效。
                    app.state::<AppState>().pet_failed_sessions.lock().unwrap().clear();
                }
                if last_phase.as_deref() != Some("stopped") {
                    pet_log("no reachable server (recorded url and configured port both unhealthy)");
                    last_phase = Some("stopped".into());
                }
                emit_state(&app, PetState::stopped());
            }
        }

        // 分片睡眠，及时响应退出。
        for _ in 0..(POLL_INTERVAL.as_millis() / 100) {
            let st = app.state::<AppState>();
            if st.pet_stop.load(Ordering::SeqCst) {
                break;
            }
            drop(st);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    stop_streams(&mut stream_stops);
}

/// 启动桌宠读取器（应用生命周期内调用一次）。
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || orchestrator(app));
}

/// 显示 / 隐藏 pet 窗口。
pub fn apply_visibility(app: &AppHandle, enabled: bool) {
    if let Some(w) = app.get_webview_window("pet") {
        if enabled {
            let _ = w.show();
        } else {
            let _ = w.hide();
        }
    }
}

/// 持久化 `pet_enabled` 并应用窗口可见性。
pub fn set_enabled(app: &AppHandle, enabled: bool) -> Result<bool, String> {
    {
        let st = app.state::<AppState>();
        st.settings.lock().unwrap().pet_enabled = enabled;
    }
    let st = app.state::<AppState>();
    let s = st.settings.lock().unwrap().clone();
    state::save_settings(app, &s)?;
    apply_visibility(app, enabled);
    Ok(enabled)
}

/// 回答一条审批（允许一次 / 拒绝）。`rpc_id` 是 `approval/requested` 帧的 rpcId。
fn respond_approval(
    base: &str,
    cookie: Option<&str>,
    rpc_id: &str,
    session_id: &str,
    approval_id: &str,
    outcome: &str,
) -> Result<bool, String> {
    let outcome = if outcome == "rejected" {
        "rejected"
    } else {
        "allowed-once"
    };
    let body = json!({
        "type": "client-response",
        "rpcId": rpc_id,
        "result": {
            "ok": true,
            "value": {
                "sessionId": session_id,
                "approvalId": approval_id,
                "outcome": outcome,
            }
        }
    });
    let url = format!("{base}/api/respond");
    let mut request = ureq::post(&url).set("Content-Type", "application/json");
    if let Some(cookie) = cookie {
        request = request.set("Cookie", cookie);
    }
    let resp = request
        .send_string(&body.to_string())
        .map_err(|e| format!("respond: {e}"))?;
    let text = resp.into_string().map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(v.get("accepted").and_then(|x| x.as_bool()).unwrap_or(false))
}

#[tauri::command]
pub fn pet_status(st: State<'_, AppState>) -> Option<Value> {
    st.pet_snapshot.lock().unwrap().clone()
}

#[tauri::command]
pub fn pet_open_session(app: AppHandle, session_id: Option<String>) {
    crate::show_main(&app);
    let _ = app.emit_to("main", "pet-open-session", session_id);
}

/// 应答一条**新协议**的 `$events` waterfall（`approval/request`）。
///
/// 走 unary RPC `POST /api/$events/result`，payload 形如
/// `{args:{clientId, eventId, outcome:{kind:"result", value:<业务结果>}}}`。
/// 审批结果的词汇由 DSH 定义：`allowed-once` / `rejected` / `cancelled` / `unavailable`；
/// 桌宠只提供「允许一次 / 拒绝」两个按钮。
///
/// 注意应答纪律：第一个回包的 client 完成 Host 调用，其余 client 会收到 `cancel`。
/// 因此**只有在用户点了桌宠上的按钮时**才调用本函数；忽略提醒时不要回 `next`，
/// 否则会顶替内嵌 DSH 页面的应答权。
fn respond_remote_event(
    base: &str,
    cookie: Option<&str>,
    client_id: &str,
    event_id: &str,
    outcome: &str,
) -> Result<bool, String> {
    let decision = if outcome == "rejected" {
        "rejected"
    } else {
        "allowed-once"
    };
    let payload = json!({
        "args": {
            "clientId": client_id,
            "eventId": event_id,
            "outcome": { "kind": "result", "value": decision },
        }
    });
    let url = format!("{base}/api/$events/result");
    let v = rpc_call(base, cookie, "$events/result", &url, payload)?;
    Ok(v.get("result")
        .and_then(|r| r.get("ok"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false))
}

/// 应答一次桌宠提醒（允许一次 / 拒绝），同时兼容新旧两套协议凭据：
/// - 新协议（DSH > 0.1.1-rc.2）：`client_id` + `event_id` → `POST /api/$events/result`
/// - 旧协议（DSH ≤ 0.1.1-rc.2）：`rpc_id` + `approval_id` → `POST /api/respond`
///
/// `client_id` / `event_id` 由新协议的告警经前端原样回传；`session_id` 仅旧协议需要。
#[tauri::command]
pub fn pet_respond(
    st: State<'_, AppState>,
    session_id: String,
    outcome: String,
    client_id: Option<String>,
    event_id: Option<String>,
    rpc_id: Option<String>,
    approval_id: Option<String>,
) -> Result<bool, String> {
    let base = current_base(&st).ok_or("服务器未运行")?;
    let cookie = st.auth_cookie.lock().unwrap().clone();
    // 新协议优先：clientId + eventId 齐全时走 $events/result。
    if let (Some(client_id), Some(event_id)) = (client_id.as_deref(), event_id.as_deref()) {
        if !client_id.is_empty() && !event_id.is_empty() {
            return respond_remote_event(&base, cookie.as_deref(), client_id, event_id, &outcome);
        }
    }
    // 旧协议：rpcId + approvalId 走 /api/respond。
    let rpc_id = rpc_id.as_deref().unwrap_or("");
    let approval_id = approval_id.as_deref().unwrap_or("");
    if rpc_id.is_empty() || approval_id.is_empty() {
        return Err("pet_respond: 缺少应答凭据（需要 clientId+eventId 或 rpcId+approvalId）".to_string());
    }
    respond_approval(
        &base,
        cookie.as_deref(),
        rpc_id,
        &session_id,
        approval_id,
        &outcome,
    )
}

#[tauri::command]
pub fn pet_set_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    set_enabled(&app, enabled)
}

/// 切换桌宠可见性（与托盘菜单一致）：按 Rust 当前状态翻转并返回新值。
/// 前端用它做右键菜单切换，避免依赖可能与后端错位的前端缓存值。
#[tauri::command]
pub fn pet_toggle(app: AppHandle) -> Result<bool, String> {
    let st = app.state::<AppState>();
    let enabled = !st.settings.lock().unwrap().pet_enabled;
    set_enabled(&app, enabled)
}

/// 桌宠右键菜单：显示并聚焦主窗口（与托盘"打开面板"一致）。
#[tauri::command]
pub fn show_main_window(app: AppHandle) {
    crate::show_main(&app);
}

/// 桌宠右键菜单：退出应用（与托盘"退出"一致；按「服务跟随鲸仔程序停止」
/// 设置决定是否先停服，见 commands::quit_app）。
#[tauri::command]
pub fn quit_app(app: AppHandle) {
    crate::commands::quit_app(&app);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(
        id: &str,
        title: Option<&str>,
        goal: Option<&str>,
        blocked: bool,
    ) -> (String, (Option<String>, Option<String>, bool)) {
        (
            id.to_string(),
            (
                title.map(String::from),
                goal.map(String::from),
                blocked,
            ),
        )
    }

    #[test]
    fn no_completion_when_nothing_was_running() {
        assert_eq!(detect_completion(&RunningMap::new(), &RunningMap::new()), None);
    }

    #[test]
    fn no_completion_while_a_session_still_runs() {
        let prev = RunningMap::from([running("a", None, None, false)]);
        let cur = RunningMap::from([running("a", None, None, false)]);
        assert_eq!(detect_completion(&prev, &cur), None);
    }

    #[test]
    fn completion_prefers_goal_text() {
        let prev = RunningMap::from([
            running("a", Some("会话A"), None, false),
            running("b", None, Some("目标B"), false),
        ]);
        let n = detect_completion(&prev, &RunningMap::new()).unwrap();
        assert_eq!(n.kind, "completed");
        assert_eq!(n.goal.as_deref(), Some("目标B"));
    }

    #[test]
    fn completion_falls_back_to_title() {
        let prev = RunningMap::from([running("a", Some("会话A"), None, false)]);
        let n = detect_completion(&prev, &RunningMap::new()).unwrap();
        assert_eq!(n.kind, "completed");
        assert_eq!(n.title.as_deref(), Some("会话A"));
    }

    #[test]
    fn blocked_beats_completed() {
        let prev = RunningMap::from([
            running("a", None, Some("目标A"), false),
            running("b", None, Some("目标B"), true),
        ]);
        let n = detect_completion(&prev, &RunningMap::new()).unwrap();
        assert_eq!(n.kind, "blocked");
    }

    #[test]
    fn interruption_only_on_running_to_stopped_transition() {
        let n = detect_interruption(Some("running"), true).unwrap();
        assert_eq!(n.kind, "interrupted");
        // error 阶段（服务器在但列表拉取失败）同样可能有任务在跑。
        assert_eq!(
            detect_interruption(Some("error"), true).unwrap().kind,
            "interrupted"
        );
        assert_eq!(detect_interruption(Some("running"), false), None);
        assert_eq!(detect_interruption(Some("error"), false), None);
        assert_eq!(detect_interruption(Some("stopped"), true), None);
        assert_eq!(detect_interruption(None, true), None);
    }

    /// `base` 永远不带尾斜杠（`state::clean_url` 保证），因此拼接必须自己补分隔符。
    /// 回归：`format!("{}api/remote.mux", ws_base(base))` 会得到
    /// `ws://127.0.0.1:3080api/remote.mux`，静默连不上任何端口。
    #[test]
    fn api_ws_url_keeps_the_path_separator() {
        assert_eq!(
            api_ws_url("http://127.0.0.1:3080", "/api/remote.mux"),
            "ws://127.0.0.1:3080/api/remote.mux"
        );
        // 带尾斜杠 / 路径不带前导斜杠的写法都要归一化。
        assert_eq!(
            api_ws_url("http://127.0.0.1:3080/", "/api/remote.mux"),
            "ws://127.0.0.1:3080/api/remote.mux"
        );
        assert_eq!(
            api_ws_url("http://127.0.0.1:3080", "api/remote.mux"),
            "ws://127.0.0.1:3080/api/remote.mux"
        );
        assert_eq!(
            api_ws_url("https://harness.example", "/api/events.mux"),
            "wss://harness.example/api/events.mux"
        );
    }

    /// 拼出来的地址必须真的能被 WebSocket 客户端解析成「主机 + 端口 + 路径」，
    /// 而不只是字符串长得对。
    #[test]
    fn api_ws_url_parses_as_a_client_request() {
        use tungstenite::client::IntoClientRequest;

        let url = api_ws_url("http://127.0.0.1:3080", "/api/remote.mux");
        let request = url
            .as_str()
            .into_client_request()
            .expect("remote.mux 地址必须能被解析成握手请求");
        assert_eq!(request.uri().host(), Some("127.0.0.1"));
        assert_eq!(request.uri().port_u16(), Some(3080));
        assert_eq!(request.uri().path(), "/api/remote.mux");

        // 旧的直接拼接写法（漏掉分隔符）产出的地址绝不可能指向本机 3080 的
        // `/api/remote.mux`：要么根本解析不了，要么端口/路径已经变形。
        let broken = format!("{}api/remote.mux", ws_base("http://127.0.0.1:3080"));
        assert_ne!(broken, url);
        if let Ok(r) = broken.as_str().into_client_request() {
            assert_ne!(
                (r.uri().port_u16(), r.uri().path().to_string()),
                (Some(3080), "/api/remote.mux".to_string())
            );
        }
    }
}
