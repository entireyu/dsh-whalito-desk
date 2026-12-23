//! 内嵌 DSH 文档导航的本机接管（仅 Windows）：解决 DSH ≥ 0.3.0-rc.4 跨站 iframe 403。
//!
//! ## 为什么「剥离 Sec-Fetch-Site」不可行
//!
//! DSH ≥ 0.3.0-rc.4 在 `dsh-client-connection` 的 `isTrustedApiRequest` 中新增
//! 无条件栅栏：`sec-fetch-site === "cross-site"` → 403（在 cookie 认证之前，且
//! `--trusted-host` 管不到它）。鲸仔主窗口运行在 `http://tauri.localhost`，
//! 跨站 iframe 导航到 `http://127.0.0.1:<port>` 时 WebView2 必然带上
//! `Sec-Fetch-Site: cross-site`。
//!
//! 实测验证（0.6.0 排查）：在 WebView2 `WebResourceRequested` 回调里调用
//! `headers.RemoveHeader("sec-fetch-site")` 虽然返回成功，但 Chromium 网络服务
//! 会在拦截器之后重新计算并写入 Fetch Metadata 头——线上请求仍带
//! `Sec-Fetch-Site: cross-site`，DSH 依旧回 `403 forbidden`（白屏）。
//!
//! ## 本方案（只接管文档导航，不代理子资源/接口）
//!
//! 仅对「发往本机 loopback 的 GET 文档导航请求（iframe / 顶层页面）」生效：
//! 用 Rust `ureq` 直接抓取 HTML（ureq 天然不带 Fetch Metadata 头，`Origin` 也不发），
//! 自行跟随 303 等重定向，再用 `CreateWebResourceResponse` + `args.SetResponse`
//! 把 HTML 作为 `http://127.0.0.1:<port>` 的文档响应交给 WebView2。
//!
//! 效果：
//! - iframe 最终文档源站就是 `http://127.0.0.1:<port>`（不是 tauri.localhost），
//!   后续页面内的静态资源、`/api/*` fetch、WebSocket 握手全部以 iframe 自身源站发起，
//!   `Sec-Fetch-Site` 为 `same-origin`、`Origin` 与 Host 同 authority，原生通过 DSH 栅栏；
//! - 握手得到的 `dsh-auth-*` 会话 cookie 同步写入 WebView2 CookieManager 与鲸仔
//!   `AppState.auth_cookie`（供桌宠 / 重连使用），后续请求正常带认证；
//! - WebSocket 升级不经过 `WebResourceRequested`，无需也不能由这里代理；
//! - 非本机地址、非文档请求（XHR/Fetch/静态资源）、非 GET 请求一律不拦截。

use tauri::AppHandle;
#[cfg(windows)]
use tauri::Manager;

/// 在主窗口 WebView2 上安装本机文档导航接管（幂等）。
pub fn install(app: &AppHandle) {
    #[cfg(windows)]
    install_windows(app);
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(windows)]
fn install_windows(app: &AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let auth_cookie = std::sync::Arc::clone(&app.state::<crate::state::AppState>().auth_cookie);
    let app_handle = app.clone();
    let window_for_main = window.clone();
    let _ = window.run_on_main_thread(move || {
        let _ = window_for_main.with_webview(move |platform| {
            install_into_controller(&platform, &app_handle, &auth_cookie);
        });
    });
}

#[cfg(windows)]
fn install_into_controller(
    platform: &tauri::webview::PlatformWebview,
    app: &AppHandle,
    auth_cookie: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
) {
    use std::sync::{Arc, Mutex};
    use webview2_com::{
        Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT, ICoreWebView2,
            ICoreWebView2WebResourceRequestedEventArgs,
        },
        WebResourceRequestedEventHandler,
    };
    use windows_core::{HSTRING, PWSTR, Result as WinResult};

    // 在 UI 线程取一次 Environment（CreateWebResourceResponse 是 Environment 的方法）。
    let Ok(core) = (unsafe { platform.controller().CoreWebView2() }) else {
        return;
    };
    let env = platform.environment();

    let app_cb = app.clone();
    let auth_cb: Arc<Mutex<Option<String>>> = Arc::clone(auth_cookie);
    let handler = WebResourceRequestedEventHandler::create(Box::new(
        move |sender: Option<ICoreWebView2>,
              args: Option<ICoreWebView2WebResourceRequestedEventArgs>|
         -> WinResult<()> {
            let Some(args) = args else {
                return Ok(());
            };
            let Some(sender) = sender else {
                return Ok(());
            };
            let Ok(request) = (unsafe { args.Request() }) else {
                return Ok(());
            };
            let mut raw_uri = PWSTR::null();
            if unsafe { request.Uri(&mut raw_uri) }.is_err() || raw_uri.is_null() {
                return Ok(());
            }
            let Ok(uri) = (unsafe { raw_uri.to_string() }) else {
                return Ok(());
            };
            if !(uri.starts_with("http://127.0.0.1:") || uri.starts_with("http://localhost:")) {
                return Ok(());
            }
            let mut raw_method = PWSTR::null();
            if unsafe { request.Method(&mut raw_method) }.is_err() || raw_method.is_null() {
                return Ok(());
            }
            let Ok(method) = (unsafe { raw_method.to_string() }) else {
                return Ok(());
            };
            if !method.eq_ignore_ascii_case("GET") {
                return Ok(());
            }

            // 初始 cookie 优先用内存中最新会话，缺失时回退持久化 cookie 文件。
            let mut cookie_pair: Option<String> = auth_cb.lock().ok().and_then(|g| g.clone());
            if cookie_pair.is_none() {
                cookie_pair = crate::state::load_session_cookie_file(&app_cb)
                    .filter(|s| !s.pair.is_empty())
                    .map(|s| s.pair);
            }

            fetch_document_sync(
                &env,
                &sender,
                &args,
                &uri,
                &app_cb,
                &auth_cb,
                &mut cookie_pair,
            );
            Ok(())
        },
    ));

    unsafe {
        if core
            .AddWebResourceRequestedFilter(
                &HSTRING::from("*/*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            )
            .is_err()
        {
            return;
        }
        let mut token = 0i64;
        let _ = core.add_WebResourceRequested(&handler, &mut token);
    }

}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn fetch_document_sync(
    env: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment,
    sender: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2,
    args: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebResourceRequestedEventArgs,
    uri: &str,
    app: &AppHandle,
    auth_cb: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
    cookie_pair: &mut Option<String>,
) {
    use std::io::Read;

    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_millis(2000))
        .build();
    let mut current = uri.to_string();

    for _ in 0..6 {
        let mut req = agent.get(&current);
        if let Some(pair) = cookie_pair.as_deref() {
            req = req.set("Cookie", pair);
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(_) => return, // 网络异常：不 SetResponse，回退给原请求处理
        };

        for sc in resp.all("set-cookie") {
            if let Some(pair) = crate::state::cookie_pair(sc) {
                crate::webview_cookie::inject_pair_sync(sender, &pair);
                if let Ok(mut slot) = auth_cb.lock() {
                    *slot = Some(pair.clone());
                }
                if let Some(port) = uri_port(&current) {
                    let _ = crate::state::save_session_cookie_file(app, port, &pair);
                }
                *cookie_pair = Some(pair);
            }
        }

        let status = resp.status();
        if (300..400).contains(&status) {
            let Some(loc) = resp.header("location") else {
                return;
            };
            let Some(next) = resolve_location(&current, loc) else {
                return;
            };
            current = next;
            continue;
        }

        let content_type = resp
            .header("content-type")
            .unwrap_or("text/html; charset=utf-8")
            .to_string();
        let mut body = Vec::new();
        if resp.into_reader().read_to_end(&mut body).is_err() {
            return;
        }
        let _ = serve_bytes(env, args, &body, status as i32, &content_type);
        return;
    }
}

#[cfg(windows)]
fn serve_bytes(
    env: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment,
    args: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebResourceRequestedEventArgs,
    body: &[u8],
    status: i32,
    content_type: &str,
) -> windows_core::Result<()> {
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{IStream, STREAM_SEEK_SET};
    use windows_core::HSTRING;

    unsafe {
        let stream: IStream =
            CreateStreamOnHGlobal(windows::Win32::Foundation::HGLOBAL::default(), true)?;
        if !body.is_empty() {
            stream
                .Write(body.as_ptr() as *const core::ffi::c_void, body.len() as u32, None)
                .ok()?;
        }
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        // 只回传安全响应头，不带 content-length / transfer-encoding / set-cookie
        // （长度由 WebView2 根据流计算，cookie 已直接写入 CookieManager）。
        let reason = match status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            401 => "Unauthorized",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "OK",
        };
        let headers = format!("Content-Type: {content_type}\r\nCache-Control: no-store\r\n");
        let resp = env.CreateWebResourceResponse(
            &stream,
            status,
            &HSTRING::from(reason),
            &HSTRING::from(&headers),
        )?;
        args.SetResponse(&resp)
    }
}

#[cfg(windows)]
fn uri_port(url: &str) -> Option<u16> {
    let after_scheme = url.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit_once(':')?.1.parse::<u16>().ok()
}

#[cfg(windows)]
fn resolve_location(current: &str, loc: &str) -> Option<String> {
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return Some(loc.to_string());
    }
    if loc.starts_with('/') {
        let after_scheme = current.split_once("://")?.1;
        let authority = after_scheme.split('/').next().unwrap_or("");
        return Some(format!("http://{authority}{loc}"));
    }
    // 相对路径（如 "./foo" 或 "foo"）：去掉当前路径最后一段后拼接
    let (base, _) = current.rsplit_once('/').unwrap_or((current, ""));
    Some(format!("{base}/{loc}"))
}
