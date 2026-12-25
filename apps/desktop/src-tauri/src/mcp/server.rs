//! MCP Streamable HTTP 传输层（`2025-06-18`）与优雅停服封装。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::sync::oneshot;

use super::auth::{authorize_mcp_request, constant_time_eq, AuthRejection};
use super::protocol::{handle_jsonrpc_message, ProtocolOutcome};
use super::McpContext;

/// 单个 `POST /mcp` 请求体上限（2 MiB）。
pub const MAX_MCP_BODY_BYTES: usize = 2 * 1024 * 1024;

/// 构造 MCP HTTP 路由：极简健康检查、`POST /mcp` 传输与 `GET/DELETE /mcp` 405。
pub fn build_router(ctx: Arc<McpContext>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route(
            "/mcp",
            post(handle_mcp_post)
                .get(handle_mcp_method_not_allowed)
                .delete(handle_mcp_method_not_allowed),
        )
        .layer(DefaultBodyLimit::max(MAX_MCP_BODY_BYTES))
        .with_state(ctx)
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

async fn handle_mcp_method_not_allowed() -> Response {
    let mut response = StatusCode::METHOD_NOT_ALLOWED.into_response();
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST"));
    response
}

async fn handle_mcp_post(State(ctx): State<Arc<McpContext>>, request: Request) -> Response {
    // 每个请求只克隆一次当前鉴权快照，后续校验与工具调用使用同一份不可变快照。
    let auth = ctx.current_auth();
    let (parts, body) = request.into_parts();

    // 先完成全部鉴权与安全头校验，再读取请求体与解析协议。
    if let Err(rejection) = authorize_mcp_request(&parts.headers, parts.uri.query(), &auth) {
        return auth_rejection_response(rejection);
    }
    if !is_json_content_type(&parts.headers) {
        return plain_status(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported media type");
    }
    if !accept_allows_json(&parts.headers) {
        return plain_status(StatusCode::NOT_ACCEPTABLE, "not acceptable");
    }

    let bytes = match to_bytes(body, MAX_MCP_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return plain_status(StatusCode::PAYLOAD_TOO_LARGE, "payload too large"),
    };

    #[cfg(test)]
    ctx.run_before_dispatch_hook().await;

    // 读完请求体、真正分发工具前复核接纳状态、快照代次与权限，避免停用/降权/轮换
    // 期间已通过请求头鉴权的旧请求提交尚未入队的业务操作。
    let current = match validate_dispatch_boundary(&ctx, &auth) {
        Ok(current) => current,
        Err(response) => return response,
    };

    match handle_jsonrpc_message(&bytes, &ctx, &current).await {
        ProtocolOutcome::AcceptedEmpty => StatusCode::ACCEPTED.into_response(),
        ProtocolOutcome::Response(response) => match serde_json::to_vec(&response) {
            Ok(body) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                body,
            )
                .into_response(),
            Err(_) => plain_status(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        },
    }
}

fn validate_dispatch_boundary(
    ctx: &McpContext,
    authed_snapshot: &super::McpAuthSnapshot,
) -> Result<Arc<super::McpAuthSnapshot>, Response> {
    if !ctx.is_accepting() {
        return Err(plain_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "service unavailable",
        ));
    }
    let current = ctx.current_auth();
    if current.generation != authed_snapshot.generation {
        if current.token.is_empty()
            || !constant_time_eq(current.token.as_bytes(), authed_snapshot.token.as_bytes())
        {
            return Err(auth_rejection_response(AuthRejection {
                status: StatusCode::UNAUTHORIZED,
                message: "unauthorized",
                www_authenticate: true,
            }));
        }
        return Err(auth_rejection_response(AuthRejection {
            status: StatusCode::FORBIDDEN,
            message: "forbidden",
            www_authenticate: false,
        }));
    }
    if current.token.is_empty()
        || !constant_time_eq(current.token.as_bytes(), authed_snapshot.token.as_bytes())
    {
        return Err(auth_rejection_response(AuthRejection {
            status: StatusCode::UNAUTHORIZED,
            message: "unauthorized",
            www_authenticate: true,
        }));
    }
    if current.access_mode != authed_snapshot.access_mode {
        return Err(auth_rejection_response(AuthRejection {
            status: StatusCode::FORBIDDEN,
            message: "forbidden",
            www_authenticate: false,
        }));
    }
    Ok(current)
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(text) = value.to_str() else {
        return false;
    };
    let media_type = text.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn accept_allows_json(headers: &HeaderMap) -> bool {
    let mut found_entry = false;
    let mut best_specificity: u8 = 0;
    let mut best_q: Option<f64> = None;
    for value in headers.get_all(header::ACCEPT) {
        let Ok(text) = value.to_str() else {
            return false;
        };
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            found_entry = true;
            let mut segments = part.split(';');
            let media_range = segments.next().unwrap_or("").trim();
            let specificity = if media_range.eq_ignore_ascii_case("application/json") {
                3
            } else if media_range.eq_ignore_ascii_case("application/*") {
                2
            } else if media_range == "*/*" {
                1
            } else {
                continue;
            };
            let mut q = 1.0_f64;
            let mut matches_parameterless = true;
            for param in segments {
                let param = param.trim();
                if param.is_empty() {
                    continue;
                }
                let Some((name, value)) = param.split_once('=') else {
                    matches_parameterless = false;
                    break;
                };
                if name.trim().eq_ignore_ascii_case("q") {
                    q = match value.trim().parse::<f64>() {
                        Ok(value) if value.is_finite() && (0.0..=1.0).contains(&value) => value,
                        _ => 0.0,
                    };
                } else {
                    matches_parameterless = false;
                    break;
                }
            }
            if !matches_parameterless {
                continue;
            }
            if specificity > best_specificity {
                best_specificity = specificity;
                best_q = Some(q);
            } else if specificity == best_specificity {
                best_q = Some(best_q.map_or(q, |current| current.max(q)));
            }
        }
    }
    if !found_entry {
        return true;
    }
    best_q.is_some_and(|q| q > 0.0)
}

fn auth_rejection_response(rejection: AuthRejection) -> Response {
    let mut builder = Response::builder()
        .status(rejection.status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8");
    if rejection.www_authenticate {
        builder = builder.header(header::WWW_AUTHENTICATE, "Bearer");
    }
    builder
        .body(Body::from(rejection.message))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn plain_status(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message,
    )
        .into_response()
}

/// 运行中的内嵌 MCP HTTP 服务句柄。
pub struct RunningMcpHttpServer {
    pub local_addr: SocketAddr,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    server_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RunningMcpHttpServer {
    /// 在已绑定的 `TcpListener` 上启动服务；返回实际监听地址与停服句柄。
    pub fn start_on_listener(listener: tokio::net::TcpListener, ctx: Arc<McpContext>) -> Self {
        let local_addr = listener.local_addr().expect("读取 MCP 监听地址失败");
        let router = build_router(ctx);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let shutdown_signal = async move {
                let _ = shutdown_rx.await;
            };
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown_signal)
                .await;
        });
        Self {
            local_addr,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            server_task: Mutex::new(Some(server_task)),
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 立即发送停服信号但不等待任务退出（供退出路径在持锁前快速停接纳）。
    pub fn signal_shutdown(&self) {
        if let Some(tx) = self
            .shutdown_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
    }

    /// 通知优雅停服并在 `timeout` 内等待接受循环与连接收尾完成。
    ///
    /// 在超时内正常结束返回 `true`；超时则中止后台任务并返回 `false`。
    pub async fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        self.signal_shutdown();
        let handle = self
            .server_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(mut handle) = handle else {
            return true;
        };
        match tokio::time::timeout(timeout, &mut handle).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => false,
            Err(_) => {
                handle.abort();
                let _ = handle.await;
                false
            }
        }
    }
}

impl Drop for RunningMcpHttpServer {
    fn drop(&mut self) {
        if let Some(tx) = self
            .shutdown_tx
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        if let Some(handle) = self
            .server_task
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::Settings;
    use crate::event_sink::{EventSink, NoopEventSink};
    use crate::mcp::auth::default_allowed_hosts;
    use crate::mcp::{
        sync_tool_handler, McpAccessMode, McpAuthSnapshot, McpContentBlock, McpToolAnnotations,
        McpToolCallResult, McpToolDefinition, McpToolDispatcher, ToolRegistry,
    };
    use crate::mcp_path_policy::McpPathPolicy;
    use crate::state::AppState;
    use crate::task_service::TaskService;
    use reqwest::StatusCode as ClientStatus;
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::RwLock;

    const TEST_TOKEN: &str = "mcp-test-token-0123456789abcdef";

    struct TestServer {
        server: RunningMcpHttpServer,
        ctx: Arc<McpContext>,
        client: reqwest::Client,
        base_url: String,
        token: String,
    }

    impl TestServer {
        fn url(&self, path: &str) -> String {
            format!("{}{}", self.base_url, path)
        }

        async fn post_mcp(
            &self,
            body: impl Into<reqwest::Body>,
            headers: &[(&str, &str)],
        ) -> reqwest::Response {
            let has_authorization = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
            let mut request = self
                .client
                .post(self.url("/mcp"))
                .header(header::CONTENT_TYPE.as_str(), "application/json")
                .header(
                    header::ACCEPT.as_str(),
                    "application/json, text/event-stream",
                );
            if !has_authorization {
                request = request.header(
                    header::AUTHORIZATION.as_str(),
                    format!("Bearer {}", self.token),
                );
            }
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.body(body).send().await.expect("发送 /mcp 请求失败")
        }

        async fn post_json(&self, payload: Value) -> reqwest::Response {
            let body = serde_json::to_vec(&payload).expect("序列化 JSON 失败");
            self.post_mcp(body, &[]).await
        }

        async fn shutdown(self) -> bool {
            let TestServer { server, client, .. } = self;
            drop(client);
            server.shutdown_and_wait(Duration::from_secs(3)).await
        }
    }

    fn make_context(
        snapshot: McpAuthSnapshot,
        dispatcher: Arc<dyn McpToolDispatcher>,
    ) -> McpContext {
        let config_dir = PathBuf::from("/tmp/opencode/mcp-3-1/config");
        let tasks_root = PathBuf::from("/tmp/opencode/mcp-3-1/tasks");
        let exe_dir = PathBuf::from("/tmp/opencode/mcp-3-1/exe");
        let log_dir = PathBuf::from("/tmp/opencode/mcp-3-1/logs");
        let state = Arc::new(AppState::new(
            Settings::default(),
            config_dir.clone(),
            tasks_root.clone(),
            exe_dir,
        ));
        let events: Arc<dyn EventSink> = Arc::new(NoopEventSink);
        let task_service = TaskService::new(Arc::clone(&state), events);
        let path_policy = McpPathPolicy::new(tasks_root, config_dir, log_dir);
        let auth = Arc::new(RwLock::new(Arc::new(snapshot)));
        McpContext::new(state, task_service, path_policy, auth, dispatcher)
    }

    async fn start_server<F>(
        token: &str,
        build_snapshot: F,
        dispatcher: Arc<dyn McpToolDispatcher>,
    ) -> TestServer
    where
        F: FnOnce(SocketAddr) -> McpAuthSnapshot,
    {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("绑定测试监听端口失败");
        let addr = listener.local_addr().expect("读取测试监听地址失败");
        let snapshot = build_snapshot(addr);
        let ctx = Arc::new(make_context(snapshot, dispatcher));
        let server = RunningMcpHttpServer::start_on_listener(listener, Arc::clone(&ctx));
        let base_url = format!("http://{}", server.local_addr);
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("创建测试 HTTP 客户端失败");
        TestServer {
            server,
            ctx,
            client,
            base_url,
            token: token.to_string(),
        }
    }

    async fn start_default_server(token: &str) -> TestServer {
        let dispatcher: Arc<dyn McpToolDispatcher> = Arc::new(ToolRegistry::new());
        start_server(
            token,
            |addr| {
                McpAuthSnapshot::new(
                    token,
                    McpAccessMode::ReadOnly,
                    default_allowed_hosts(addr),
                    Vec::new(),
                )
            },
            dispatcher,
        )
        .await
    }

    async fn json_body(response: reqwest::Response) -> Value {
        let text = response.text().await.expect("读取响应体失败");
        serde_json::from_str(&text)
            .unwrap_or_else(|err| panic!("响应不是合法 JSON：{err}; body={text}"))
    }

    #[tokio::test]
    async fn health_and_method_contract() {
        let env = start_default_server(TEST_TOKEN).await;
        let addr = env.server.local_addr;

        let resp = env
            .client
            .get(env.url("/health"))
            .send()
            .await
            .expect("GET /health");
        assert_eq!(resp.status(), ClientStatus::OK);
        assert_eq!(json_body(resp).await, json!({"ok": true}));

        let resp = env
            .client
            .get(env.url("/mcp"))
            .send()
            .await
            .expect("GET /mcp");
        assert_eq!(resp.status(), ClientStatus::METHOD_NOT_ALLOWED);
        assert_eq!(
            resp.headers()
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some("POST")
        );

        let resp = env
            .client
            .delete(env.url("/mcp"))
            .send()
            .await
            .expect("DELETE /mcp");
        assert_eq!(resp.status(), ClientStatus::METHOD_NOT_ALLOWED);
        assert_eq!(
            resp.headers()
                .get(header::ALLOW)
                .and_then(|value| value.to_str().ok()),
            Some("POST")
        );

        assert!(env.shutdown().await, "优雅停服应在超时前完成");
        let rebound = tokio::net::TcpListener::bind(addr).await;
        assert!(rebound.is_ok(), "停服后应释放原监听端口");
    }

    #[tokio::test]
    async fn auth_and_transport_guards() {
        let env = start_default_server(TEST_TOKEN).await;
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // 缺少 Authorization -> 401 + WWW-Authenticate: Bearer。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(header::ACCEPT.as_str(), "application/json")
            .body(ping)
            .send()
            .await
            .expect("无鉴权请求");
        assert_eq!(resp.status(), ClientStatus::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer")
        );

        // 错误 Token -> 401，响应不得回显客户端 Token。
        let wrong_token = "wrong-token-must-not-echo";
        let resp = env
            .post_mcp(ping, &[("authorization", &format!("Bearer {wrong_token}"))])
            .await;
        assert_eq!(resp.status(), ClientStatus::UNAUTHORIZED);
        let body = resp.text().await.expect("读取 401 响应体失败");
        assert!(!body.contains(wrong_token));

        // Query string 中携带凭证 -> 400。
        for query in ["token=abc", "access_token=abc", "API_KEY=abc"] {
            let resp = env
                .client
                .post(format!("{}?{}", env.url("/mcp"), query))
                .header(header::CONTENT_TYPE.as_str(), "application/json")
                .header(
                    header::AUTHORIZATION.as_str(),
                    format!("Bearer {}", env.token),
                )
                .body(ping)
                .send()
                .await
                .expect("query 凭证请求");
            assert_eq!(resp.status(), ClientStatus::BAD_REQUEST, "query={query}");
        }

        // 非法 Origin -> 403；缺省 Origin 放行。
        let resp = env
            .post_mcp(ping, &[("origin", "https://evil.example")])
            .await;
        assert_eq!(resp.status(), ClientStatus::FORBIDDEN);

        // 非法 Host -> 403。
        let resp = env.post_mcp(ping, &[("host", "evil.example:37421")]).await;
        assert_eq!(resp.status(), ClientStatus::FORBIDDEN);

        // 非法 MCP-Protocol-Version -> 400；合法版本放行。
        let resp = env
            .post_mcp(ping, &[("mcp-protocol-version", "2024-11-05")])
            .await;
        assert_eq!(resp.status(), ClientStatus::BAD_REQUEST);
        let resp = env
            .post_mcp(ping, &[("mcp-protocol-version", "2025-03-26")])
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);

        // 非法 Content-Type -> 415。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "text/plain")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", env.token),
            )
            .body(ping)
            .send()
            .await
            .expect("非法 Content-Type 请求");
        assert_eq!(resp.status(), ClientStatus::UNSUPPORTED_MEDIA_TYPE);

        // 非法 Accept -> 406。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(header::ACCEPT.as_str(), "text/event-stream")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", env.token),
            )
            .body(ping)
            .send()
            .await
            .expect("非法 Accept 请求");
        assert_eq!(resp.status(), ClientStatus::NOT_ACCEPTABLE);

        // 具体度更高的 application/json;q=0 覆盖 */*;q=1，仍拒绝 -> 406。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(header::ACCEPT.as_str(), "application/json;q=0, */*;q=1")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", env.token),
            )
            .body(ping)
            .send()
            .await
            .expect("q=0 Accept 请求");
        assert_eq!(resp.status(), ClientStatus::NOT_ACCEPTABLE);

        // 带媒体参数的 application/json;profile=example 不匹配无参数响应，由 */*;q=1 决定 -> 200。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(
                header::ACCEPT.as_str(),
                "application/json;profile=example;q=0, */*;q=1",
            )
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", env.token),
            )
            .body(ping)
            .send()
            .await
            .expect("带 profile 参数 Accept q=0 请求");
        assert_eq!(resp.status(), ClientStatus::OK);

        // 带媒体参数的 application/json;profile=example 不匹配无参数响应，由 */*;q=0 决定 -> 406。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(
                header::ACCEPT.as_str(),
                "application/json;profile=example;q=1, */*;q=0",
            )
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", env.token),
            )
            .body(ping)
            .send()
            .await
            .expect("带 profile 参数 Accept q=1 请求");
        assert_eq!(resp.status(), ClientStatus::NOT_ACCEPTABLE);

        // application/* 通配且 q>0 -> 200 application/json。
        let resp = env
            .client
            .post(env.url("/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(header::ACCEPT.as_str(), "application/*;q=0.5")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", env.token),
            )
            .body(ping)
            .send()
            .await
            .expect("application/* Accept 请求");
        assert_eq!(resp.status(), ClientStatus::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );

        // 超 2 MiB 请求体 -> 413。
        let oversized = vec![b' '; MAX_MCP_BODY_BYTES + 1];
        let resp = env.post_mcp(oversized, &[]).await;
        assert_eq!(resp.status(), ClientStatus::PAYLOAD_TOO_LARGE);

        assert!(env.shutdown().await);
    }

    #[tokio::test]
    async fn allowed_origin_passes_when_whitelisted() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("绑定测试端口失败");
        let addr = listener.local_addr().expect("读取测试地址失败");
        let dispatcher: Arc<dyn McpToolDispatcher> = Arc::new(ToolRegistry::new());
        let snapshot = McpAuthSnapshot::new(
            TEST_TOKEN,
            McpAccessMode::ReadOnly,
            default_allowed_hosts(addr),
            vec!["https://client.example".into()],
        );
        let ctx = Arc::new(make_context(snapshot, dispatcher));
        let server = RunningMcpHttpServer::start_on_listener(listener, Arc::clone(&ctx));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base_url = format!("http://{}", server.local_addr);
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        let resp = client
            .post(format!("{base_url}/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(header::ORIGIN.as_str(), "https://client.example")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {TEST_TOKEN}"),
            )
            .body(ping)
            .send()
            .await
            .expect("白名单 Origin 请求");
        assert_eq!(resp.status(), ClientStatus::OK);

        let resp = client
            .post(format!("{base_url}/mcp"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(header::ORIGIN.as_str(), "https://other.example")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {TEST_TOKEN}"),
            )
            .body(ping)
            .send()
            .await
            .expect("非白名单 Origin 请求");
        assert_eq!(resp.status(), ClientStatus::FORBIDDEN);

        drop(client);
        assert!(server.shutdown_and_wait(Duration::from_secs(3)).await);
    }

    #[tokio::test]
    async fn mcp_handshake_and_protocol_smoke() {
        let env = start_default_server(TEST_TOKEN).await;

        // initialize：2025-06-18 协商。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test-client", "version": "1.0"}
                }
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        let body = json_body(resp).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], 1);
        assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(body["result"]["capabilities"], json!({"tools": {}}));
        assert_eq!(body["result"]["serverInfo"]["name"], "hardsub-ocr-desktop");
        assert_eq!(
            body["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );

        // initialize：2025-03-26 协商。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "id": "init-legacy",
                "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["id"], "init-legacy");
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");

        // 通知：202 空体。
        for method in ["notifications/initialized", "notifications/cancelled"] {
            let resp = env
                .post_json(json!({"jsonrpc": "2.0", "method": method}))
                .await;
            assert_eq!(resp.status(), ClientStatus::ACCEPTED, "method={method}");
            assert!(
                resp.bytes().await.expect("读取 202 响应体失败").is_empty(),
                "通知应返回空体：method={method}"
            );
        }

        // ping -> 200 空对象。
        let resp = env
            .post_json(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body, json!({"jsonrpc": "2.0", "id": 2, "result": {}}));

        // tools/list -> 空注册表返回空列表。
        let resp = env
            .post_json(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["result"], json!({"tools": []}));

        // 未知工具调用 -> -32602。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "missing_tool", "arguments": {}}
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["error"]["code"], -32602);

        // 缺 name / arguments 非对象 -> -32602。
        for params in [json!({}), json!({"name": "x", "arguments": "bad"})] {
            let resp = env
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": params
                }))
                .await;
            let body = json_body(resp).await;
            assert_eq!(body["error"]["code"], -32602);
        }

        // 未知方法：带 id -> -32601；通知无 id -> 202。
        let resp = env
            .post_json(json!({"jsonrpc": "2.0", "id": 6, "method": "unknown/method"}))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["error"]["code"], -32601);
        let resp = env
            .post_json(json!({"jsonrpc": "2.0", "method": "unknown/method"}))
            .await;
        assert_eq!(resp.status(), ClientStatus::ACCEPTED);
        assert!(resp.bytes().await.unwrap().is_empty());

        // 解析失败 -> -32700；jsonrpc 非 2.0 -> -32600。
        let resp = env.post_mcp("{not-json", &[]).await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["error"]["code"], -32700);
        assert_eq!(body["id"], Value::Null);

        let resp = env
            .post_json(json!({"jsonrpc": "1.0", "id": 7, "method": "ping"}))
            .await;
        let body = json_body(resp).await;
        assert_eq!(body["error"]["code"], -32600);

        assert!(env.shutdown().await);
    }

    #[tokio::test]
    async fn mcp_handshake_envelope_and_initialize_guards() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_handler = Arc::clone(&calls);
        let mut registry = ToolRegistry::new();
        registry.register(
            McpToolDefinition {
                name: "count_tool".into(),
                description: "test counter tool".into(),
                input_schema: json!({"type": "object"}),
                annotations: McpToolAnnotations {
                    read_only_hint: true,
                    destructive_hint: false,
                },
            },
            McpAccessMode::ReadOnly,
            sync_tool_handler(move |_ctx, _args| {
                calls_for_handler.fetch_add(1, Ordering::SeqCst);
                Ok(McpToolCallResult {
                    content: vec![McpContentBlock::Text { text: "ok".into() }],
                    is_error: false,
                })
            }),
        );
        let dispatcher: Arc<dyn McpToolDispatcher> = Arc::new(registry);
        let env = start_server(
            TEST_TOKEN,
            |addr| {
                McpAuthSnapshot::new(
                    TEST_TOKEN,
                    McpAccessMode::ReadOnly,
                    default_allowed_hosts(addr),
                    Vec::new(),
                )
            },
            dispatcher,
        )
        .await;

        // 请求类方法缺少 id：-32600 且绝不执行工具。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {"name": "count_tool", "arguments": {}}
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["error"]["code"], -32600);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 显式 id: null：一律 -32600 且绝不执行工具。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "id": null,
                "method": "tools/call",
                "params": {"name": "count_tool", "arguments": {}}
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["error"]["code"], -32600);
        assert_eq!(body["id"], Value::Null);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 通知类方法携带 id：-32600，绝不返回成功结果。
        for method in ["notifications/initialized", "notifications/cancelled"] {
            let resp = env
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": method
                }))
                .await;
            assert_eq!(resp.status(), ClientStatus::OK);
            let body = json_body(resp).await;
            assert_eq!(body["error"]["code"], -32600, "method={method}");
            assert!(body.get("result").is_none(), "method={method}");
        }

        // 合法无 id 通知 -> 202 空体。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::ACCEPTED);
        assert!(resp.bytes().await.unwrap().is_empty());

        // initialize 必填字段缺失、类型错误或非对象 -> -32602。
        let invalid_params = [
            json!({"capabilities": {}, "clientInfo": {"name": "c"}}),
            json!({"protocolVersion": "2025-06-18", "clientInfo": {"name": "c"}}),
            json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
            json!({"protocolVersion": "", "capabilities": {}, "clientInfo": {"name": "c"}}),
            json!({"protocolVersion": "2025-06-18", "capabilities": [], "clientInfo": {"name": "c"}}),
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {}}),
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": ""}}),
            Value::Null,
        ];
        for params in invalid_params {
            let resp = env
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "initialize",
                    "params": params
                }))
                .await;
            assert_eq!(resp.status(), ClientStatus::OK);
            let body = json_body(resp).await;
            assert_eq!(body["error"]["code"], -32602, "params={params}");
        }

        // 未知提议版本回退 2025-06-18；2025-03-26 回显。
        for (proposed, expected) in [("2099-01-01", "2025-06-18"), ("2025-03-26", "2025-03-26")] {
            let resp = env
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": proposed,
                        "capabilities": {},
                        "clientInfo": {"name": "test", "version": "1.0"}
                    }
                }))
                .await;
            assert_eq!(resp.status(), ClientStatus::OK);
            let body = json_body(resp).await;
            assert_eq!(
                body["result"]["protocolVersion"], expected,
                "proposed={proposed}"
            );
        }

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(env.shutdown().await);
    }

    #[tokio::test]
    async fn hot_rotate_token_and_downgrade_permissions_without_restart() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_handler = Arc::clone(&calls);
        let handler = sync_tool_handler(move |_ctx, args| {
            calls_for_handler.fetch_add(1, Ordering::SeqCst);
            let value = args.get("x").and_then(Value::as_str).unwrap_or("default");
            Ok(McpToolCallResult {
                content: vec![McpContentBlock::Text {
                    text: format!("ok:{value}"),
                }],
                is_error: false,
            })
        });
        let mut registry = ToolRegistry::new();
        registry.register(
            McpToolDefinition {
                name: "write_tool".into(),
                description: "test write tool".into(),
                input_schema: json!({"type": "object"}),
                annotations: McpToolAnnotations {
                    read_only_hint: false,
                    destructive_hint: true,
                },
            },
            McpAccessMode::ReadWrite,
            handler,
        );
        let dispatcher: Arc<dyn McpToolDispatcher> = Arc::new(registry);
        let old_token = "old-token-0123456789";
        let new_token = "new-token-0123456789";
        let env = start_server(
            old_token,
            |addr| {
                McpAuthSnapshot::new(
                    old_token,
                    McpAccessMode::ReadWrite,
                    default_allowed_hosts(addr),
                    Vec::new(),
                )
            },
            dispatcher,
        )
        .await;
        let addr = env.server.local_addr;

        // 初始 ReadWrite：工具可调用。
        let resp = env
            .post_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "write_tool", "arguments": {"x": "hi"}}
            }))
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["result"]["isError"], false);
        assert_eq!(body["result"]["content"][0]["text"], "ok:hi");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // tools/list 返回注册定义与 annotations。
        let resp = env
            .post_json(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .await;
        let body = json_body(resp).await;
        assert_eq!(body["result"]["tools"][0]["name"], "write_tool");
        assert_eq!(
            body["result"]["tools"][0]["annotations"],
            json!({"readOnlyHint": false, "destructiveHint": true})
        );

        // 原子轮换 Token：旧 Token 立即 401，新 Token 立即 200，端口不变。
        env.ctx.replace_auth_snapshot(McpAuthSnapshot::new(
            new_token,
            McpAccessMode::ReadWrite,
            default_allowed_hosts(addr),
            Vec::new(),
        ));
        let old_resp = env
            .post_mcp(
                r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
                &[("authorization", &format!("Bearer {old_token}"))],
            )
            .await;
        assert_eq!(old_resp.status(), ClientStatus::UNAUTHORIZED);
        let new_resp = env
            .post_mcp(
                r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
                &[("authorization", &format!("Bearer {new_token}"))],
            )
            .await;
        assert_eq!(new_resp.status(), ClientStatus::OK);
        assert_eq!(env.server.local_addr(), addr);

        // 同 Token 热降级为 ReadOnly：写入工具返回结构化 isError 且不执行处理函数。
        env.ctx.replace_auth_snapshot(McpAuthSnapshot::new(
            new_token,
            McpAccessMode::ReadOnly,
            default_allowed_hosts(addr),
            Vec::new(),
        ));
        let resp = env
            .post_mcp(
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {"name": "write_tool", "arguments": {"x": "blocked"}}
                }))
                .unwrap(),
                &[("authorization", &format!("Bearer {new_token}"))],
            )
            .await;
        assert_eq!(resp.status(), ClientStatus::OK);
        let body = json_body(resp).await;
        assert_eq!(body["result"]["isError"], true);
        assert!(body["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("只读"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "降权后不得执行写入工具");

        assert!(env.shutdown().await);
    }
}
