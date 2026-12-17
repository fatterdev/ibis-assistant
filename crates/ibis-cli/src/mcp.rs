//! MCP client glue.
//!
//! The CLI drives MCP over **Streamable HTTP only**
//! (`mcpclient.NewStreamableHttpClient(mcpEndpoint)`) with:
//!
//! - endpoint = `http://127.0.0.1:<port>/mcp`, port read from a minimal
//!   decode of `config.json` in the process CWD, default 3030 ;
//! - `Meta.ProgressToken = payload.Name` on every `tools/call`
//!   so the server's throttled progress notifications are subscribed;
//! - a notification handler printing `notifications/progress` lines to
//!   stderr ;
//! - Ctrl+C/SIGTERM cancellation of the in-flight call ;
//! - tool content printed to stdout (or stderr for error results), with
//!   JSON-looking text re-printed through a 2-space `MarshalIndent`
//!
//!
//! The rmcp client performs the initialize handshake inside `serve`
//! (equivalent of the `Start` + `Initialize`); this crate adds no timeout,
//! likewise. There is no stdio transport in the CLI client — stdio is a
//! server-side binding.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ibis_core::config::McpBridgeEndpoint;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    NumberOrString, ProgressToken, RequestParamsMeta,
};
use rmcp::service::{NotificationContext, RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::ClientHandler;
use serde::Deserialize;
use serde_json::Value;

use crate::{CliError, ToolCallPayload};

/// Code-default port.
const DEFAULT_HTTP_PORT: i64 = 3030;

/// Minimal `config.json` decode: only the `port` key.
#[derive(Debug, Deserialize)]
struct PortOnlyConfig {
    #[serde(default)]
    port: i64,
}

/// `mcpEndpoint` — Streamable HTTP URL of a running Ibis Assistant server.
///
/// Reads `config.json` from the process CWD; a missing file or a missing/zero
/// `port` falls back to 3030. Unlike the reference behavior, a malformed `config.json` prints a
/// stderr warning instead of being swallowed silently (L-A06).
pub fn default_mcp_endpoint() -> String {
    default_mcp_endpoint_from_config("config.json")
}

fn default_mcp_endpoint_from_config(path: &str) -> String {
    let mut port = DEFAULT_HTTP_PORT;
    if let Ok(contents) = std::fs::read_to_string(path) {
        match serde_json::from_str::<PortOnlyConfig>(&contents) {
            Ok(config) if config.port > 0 => port = config.port,
            Ok(_) => {}
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: ignoring malformed {path}: {error}"
                );
            }
        }
    }
    format!("http://127.0.0.1:{port}/mcp")
}

/// One resolved MCP endpoint. `token` is the plugin child's per-process
/// bearer token; daemon and explicit `IBIS_MCP_URL` targets have none unless
/// `IBIS_MCP_TOKEN` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTarget {
    pub endpoint: String,
    pub token: Option<String>,
    pub source: &'static str,
}

/// Resolves the ordered targets for one CLI call (WQ-12 F2):
/// explicit `IBIS_MCP_URL` wins; otherwise a reachable daemon is preferred,
/// then live plugin-child bridges. A stale bridge file is skipped by the TCP
/// probe. The daemon endpoint stays last as the historical error surface when
/// nothing answers.
pub async fn resolve_mcp_targets() -> Vec<McpTarget> {
    if let Ok(raw) = std::env::var("IBIS_MCP_URL") {
        let url = raw.trim();
        if !url.is_empty() {
            let token = std::env::var("IBIS_MCP_TOKEN")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            return vec![McpTarget {
                endpoint: url.to_string(),
                token,
                source: "env",
            }];
        }
    }
    // The config-derived endpoint comes first (an explicit port in the CWD
    // config still wins); the daemon discovery record is the CWD-independent
    // fallback so a hook launched from a repo folder finds a custom port.
    let mut daemons = vec![default_mcp_endpoint()];
    if let Some(discovered) = ibis_core::config::read_daemon_endpoint() {
        let url = discovered.url.trim().to_string();
        if !url.is_empty() && !daemons.iter().any(|candidate| candidate == &url) {
            daemons.push(url);
        }
    }
    resolve_mcp_targets_from_many(&daemons, &ibis_core::config::data_dir("plugin")).await
}

/// Testable seam: resolves against an explicit daemon endpoint and bridge
/// directory. The explicit `IBIS_MCP_URL` override is handled by the caller.
pub async fn resolve_mcp_targets_from(daemon: &str, bridge_dir: &str) -> Vec<McpTarget> {
    resolve_mcp_targets_from_many(&[daemon.to_string()], bridge_dir).await
}

/// Resolves one or more daemon candidates, then the live plugin bridges. A
/// reachable daemon wins; the first candidate stays last as the historical
/// error surface when nothing answers.
async fn resolve_mcp_targets_from_many(daemons: &[String], bridge_dir: &str) -> Vec<McpTarget> {
    let mut targets = Vec::new();
    for daemon in daemons {
        if endpoint_reachable(daemon).await {
            targets.push(McpTarget {
                endpoint: daemon.clone(),
                token: None,
                source: "daemon",
            });
        }
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut bridges = ibis_core::config::read_plugin_bridge_endpoints_in(bridge_dir);
    // Prefer the bridge opened on this workspace; the rest are still valid
    // fallbacks (multi-window IDE setups).
    bridges.sort_by_key(|endpoint| !workspace_matches(endpoint, &cwd));
    for bridge in bridges {
        if endpoint_reachable(&bridge.url).await {
            targets.push(McpTarget {
                endpoint: bridge.url,
                token: Some(bridge.token),
                source: "plugin",
            });
        }
    }

    if targets.is_empty() {
        let fallback = daemons
            .first()
            .cloned()
            .unwrap_or_else(default_mcp_endpoint);
        targets.push(McpTarget {
            endpoint: fallback,
            token: None,
            source: "daemon",
        });
    }
    targets
}

/// Convenience wrapper for callers that need the first target only.
pub async fn resolve_mcp_target() -> McpTarget {
    resolve_mcp_targets()
        .await
        .into_iter()
        .next()
        .unwrap_or_else(|| McpTarget {
            endpoint: default_mcp_endpoint(),
            token: None,
            source: "daemon",
        })
}

fn workspace_matches(endpoint: &McpBridgeEndpoint, cwd: &Path) -> bool {
    if endpoint.workspace.trim().is_empty() {
        return false;
    }
    let workspace = Path::new(&endpoint.workspace);
    if workspace == cwd {
        return true;
    }
    match (std::fs::canonicalize(workspace), std::fs::canonicalize(cwd)) {
        (Ok(a), Ok(b)) => a == b,
        _ => {
            #[cfg(windows)]
            {
                endpoint
                    .workspace
                    .trim()
                    .eq_ignore_ascii_case(&cwd.display().to_string())
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

/// True when a TCP connection to the endpoint's loopback host:port succeeds
/// within 250 ms. This is a reachability gate, not an MCP handshake; the call
/// still falls back to the next target when initialize fails.
async fn endpoint_reachable(endpoint: &str) -> bool {
    let Some((host, port)) = endpoint_host_port(endpoint) else {
        return false;
    };
    matches!(
        tokio::time::timeout(
            Duration::from_millis(250),
            tokio::net::TcpStream::connect((host.as_str(), port))
        )
        .await,
        Ok(Ok(_))
    )
}

/// Parses `http(s)://host[:port]/...` (IPv6 brackets supported) into the
/// connect tuple. Returns `None` for a non-http scheme or an empty host.
fn endpoint_host_port(endpoint: &str) -> Option<(String, u16)> {
    let (rest, default_port) = if let Some(rest) = endpoint.strip_prefix("http://") {
        (rest, 80)
    } else {
        (endpoint.strip_prefix("https://")?, 443)
    };
    let authority = rest.split('/').next()?.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(default_port);
        return (!host.is_empty()).then(|| (host.to_string(), port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if let Ok(port) = port.parse::<u16>() {
            return (!host.is_empty()).then(|| (host.to_string(), port));
        }
    }
    Some((authority.to_string(), default_port))
}

/// Client handler: advertises the original CLI identity and renders progress
/// notifications (the `c.OnNotification` callback).
struct ProgressPrinter;

impl ClientHandler for ProgressPrinter {
    fn get_info(&self) -> ClientConfig {
        // Scenario: InitializeParams ClientInfo: name "ibis-cli", version
        // "1.1.0" ; LATEST protocol version negotiated by rmcp.
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("ibis-cli", "1.1.0"),
        )
    }

    async fn on_progress(
        &self,
        params: rmcp::model::ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        // Scenario: skips notifications without a message
        let Some(message) = params.message.as_deref().filter(|m| !m.is_empty()) else {
            return;
        };
        let rendered = match params.total {
            Some(total) => format!("[progress {}/{}] {}", params.progress, total, message),
            None => format!("[progress] {message}"),
        };
        let _ = writeln!(std::io::stderr(), "{rendered}");
    }
}

/// `callServerTool` — forward a CLI subcommand as MCP `tools/call` over
/// Streamable HTTP against the default endpoint, cancelling the in-flight
/// call on Ctrl+C/SIGTERM (the signal.NotifyContext).
///
/// The caller (wave-4 binary) is responsible for printing the returned error
/// to stderr and exiting 1; this function itself never exits the process.
pub async fn call_server_tool(payload: ToolCallPayload) -> Result<String, CliError> {
    tokio::select! {
        result = call_targets(&payload) => result,
        _ = interrupt_signal() => Err(CliError::Transport(format!(
            "MCP tools/call {} failed: context canceled",
            payload.name
        ))),
    }
}

async fn call_targets(payload: &ToolCallPayload) -> Result<String, CliError> {
    let targets = resolve_mcp_targets().await;
    let mut last_connection_error = None;
    for target in targets {
        match call_mcp_tool_with_token(&target.endpoint, target.token.as_deref(), payload).await {
            Ok(text) => return Ok(text),
            Err(error) if is_connection_error(&error) => {
                last_connection_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_connection_error.unwrap_or_else(|| {
        CliError::Transport(format!(
            "failed to start MCP client: no MCP endpoint for {}",
            payload.name
        ))
    }))
}

/// Only a failed transport/initialize attempt falls through to the next
/// target. A tool-level error (including an `isError` result) is returned as
/// is, so a daemon-side failure never silently runs the call on a second
/// database.
fn is_connection_error(error: &CliError) -> bool {
    matches!(error, CliError::Transport(message) if message.starts_with("failed to start MCP client:"))
}

/// Ctrl+C (all platforms) and SIGTERM (unix) — the os.Interrupt + SIGTERM set.
async fn interrupt_signal() {
    #[cfg(unix)]
    {
        let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match term {
                    Ok(mut sig) => { sig.recv().await; }
                    Err(_) => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// `callMCPTool` — connect, initialize, call the tool, return the rendered
/// content (`printToolContent` into a `String` instead of stdout).
///
/// Errors carry the original messages: "failed to start MCP client: …\nMake sure
/// the server is running (ibis start or ibis run)." and
/// "MCP tools/call <tool> failed: …"; an `isError` result becomes
/// `"Tool returned an error:\n<text>"`.
pub async fn call_mcp_tool(endpoint: &str, payload: &ToolCallPayload) -> Result<String, CliError> {
    call_mcp_tool_with_token(endpoint, None, payload).await
}

/// [`call_mcp_tool`] with the plugin child's bearer token. The daemon and
/// explicit `IBIS_MCP_URL` targets pass `None`; a plugin bridge target passes
/// its per-process token. The token is sent as `Authorization: Bearer …`.
pub async fn call_mcp_tool_with_token(
    endpoint: &str,
    token: Option<&str>,
    payload: &ToolCallPayload,
) -> Result<String, CliError> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(endpoint);
    config.auth_header = token.map(str::to_string);
    let transport = StreamableHttpClientTransport::from_config(config);
    // the NewStreamableHttpClient + Start + Initialize map to rmcp's
    // initialize-performing serve.
    let service = ProgressPrinter
        .serve(transport)
        .await
        .map_err(|error| {
            CliError::Transport(format!(
                "failed to start MCP client: {error}\nMake sure the server is running (ibis start or ibis run) or the plugin child is active."
            ))
        })?;
    let result = match call_tool(&service, payload).await {
        Ok(result) => result,
        Err(error) => {
            // the `defer c.Close`.
            let _ = service.cancel().await;
            return Err(error);
        }
    };
    // the `defer c.Close`.
    let _ = service.cancel().await;
    let text = render_tool_content(&result);
    if result.is_error.unwrap_or(false) {
        return Err(CliError::Transport(format!(
            "Tool returned an error:\n{text}"
        )));
    }
    Ok(text)
}

async fn call_tool(
    service: &RunningService<RoleClient, ProgressPrinter>,
    payload: &ToolCallPayload,
) -> Result<CallToolResult, CliError> {
    let mut params =
        CallToolRequestParams::new(payload.name.clone()).with_arguments(payload.arguments.clone());
    // Meta{ProgressToken: payload.Name} — the tool name doubles as the
    // progress token . Single call per process, so the token
    // cannot collide (L-A08, parity kept).
    params.set_progress_token(ProgressToken(NumberOrString::String(Arc::from(
        payload.name.as_str(),
    ))));
    service.call_tool(params).await.map_err(|error| {
        CliError::Transport(format!("MCP tools/call {} failed: {error}", payload.name))
    })
}

/// `printToolContent` into a `String`: the CLI prints the result for normal
/// commands and the renderer consumes it for `memory project`.
fn render_tool_content(result: &CallToolResult) -> String {
    let mut buffer = Vec::new();
    print_tool_content(&mut buffer, result);
    String::from_utf8_lossy(&buffer).into_owned()
}

/// `printToolContent` — text blocks pass through `printMaybeJSON`; other
/// content blocks are pretty-printed as JSON
fn print_tool_content<W: Write>(w: &mut W, result: &CallToolResult) {
    for item in &result.content {
        match item {
            rmcp::model::ContentBlock::Text(text) => print_maybe_json(w, &text.text),
            other => match serde_json::to_value(other)
                .ok()
                .and_then(|value| serde_json::to_string_pretty(&value).ok())
            {
                Some(pretty) => {
                    let _ = writeln!(w, "{pretty}");
                }
                // the fallback prints the value with %v.
                None => {
                    let _ = writeln!(w, "{other:?}");
                }
            },
        }
    }
}

/// `printMaybeJSON` — re-print JSON-looking text through a 2-space indent
/// pretty-printer; anything else is written verbatim
///
/// Note: the `json.MarshalIndent` HTML-escapes `<`, `>`, `&`; serde_json
/// does not (cosmetic drift, L-A09).
fn print_maybe_json<W: Write>(w: &mut W, text: &str) {
    let trimmed = text.trim();
    let looks_like_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if looks_like_json {
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if let Ok(pretty) = serde_json::to_string_pretty(&value) {
                let _ = writeln!(w, "{pretty}");
                return;
            }
        }
    }
    let _ = writeln!(w, "{text}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::extract::{Request, State};
    use axum::http::{header, StatusCode};
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, ContentBlock, ErrorCode, ServerCapabilities,
        ServerConfig,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::tower::{
        StreamableHttpServerConfig, StreamableHttpService,
    };
    use rmcp::ServerHandler;
    use serde_json::json;

    /// Stub MCP server mirroring : one `echo_tool` that asserts
    /// the CLI sent a progress token and echoes `msg` as a JSON text result.
    #[derive(Clone)]
    struct EchoServer {
        saw_progress_token: Arc<AtomicBool>,
    }

    impl ServerHandler for EchoServer {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(Implementation::new("t", "1"))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, rmcp::model::ErrorData> {
            if request.name != "echo_tool" {
                if request.name == "error_tool" {
                    return Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                        ContentBlock::text("boom"),
                    ])));
                }
                // Same shape as rmcp's own router for unknown tools.
                return Err(rmcp::model::ErrorData::invalid_params(
                    "tool not found",
                    None,
                ));
            }
            if context.meta.get_progress_token().is_some() {
                self.saw_progress_token.store(true, Ordering::SeqCst);
            }
            let msg = request
                .arguments
                .as_ref()
                .and_then(|args| args.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                ContentBlock::text(format!(r#"{{"ok":true,"msg":"{msg}"}}"#)),
            ])))
        }
    }

    fn arguments(pairs: serde_json::Value) -> serde_json::Map<String, Value> {
        pairs.as_object().expect("object").clone()
    }

    fn empty_arguments() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    async fn spawn_stub_server(
        saw_progress_token: Arc<AtomicBool>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp");
        let server = EchoServer { saw_progress_token };
        let service: StreamableHttpService<EchoServer, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(server.clone()),
                Arc::new(LocalSessionManager::default()),
                StreamableHttpServerConfig::default(),
            );
        let app = axum::Router::new().route_service("/mcp", service);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, handle)
    }

    async fn require_test_token(
        State(expected): State<String>,
        request: Request,
        next: Next,
    ) -> Response {
        let provided = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::trim)
            .unwrap_or_default();
        if provided == expected {
            next.run(request).await
        } else {
            (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
        }
    }

    async fn spawn_stub_server_with_token(token: &str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp");
        let server = EchoServer {
            saw_progress_token: Arc::new(AtomicBool::new(false)),
        };
        let service: StreamableHttpService<EchoServer, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(server.clone()),
                Arc::new(LocalSessionManager::default()),
                StreamableHttpServerConfig::default(),
            );
        let app = axum::Router::new().route_service("/mcp", service).layer(
            middleware::from_fn_with_state(token.to_string(), require_test_token),
        );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, handle)
    }

    /// TestCallMCPToolOverStreamableHTTP: success path + progress token sent.
    #[tokio::test]
    async fn call_mcp_tool_over_streamable_http() {
        let saw_progress_token = Arc::new(AtomicBool::new(false));
        let (url, server) = spawn_stub_server(saw_progress_token.clone()).await;

        let result = call_mcp_tool(
            &url,
            &ToolCallPayload::new("echo_tool", arguments(json!({ "msg": "hi" }))),
        )
        .await;
        assert!(result.is_ok(), "call_mcp_tool failed: {result:?}");
        let text = result.unwrap();
        assert!(
            text.contains("\"ok\": true") && text.contains("\"msg\": \"hi\""),
            "unexpected rendered text: {text:?}"
        );
        assert!(
            saw_progress_token.load(Ordering::SeqCst),
            "missing progressToken"
        );

        server.abort();
    }

    /// TestCallMCPToolUnknownTool: calling an absent tool errors.
    #[tokio::test]
    async fn call_mcp_tool_unknown_tool() {
        let (url, server) = spawn_stub_server(Arc::new(AtomicBool::new(false))).await;

        let result = call_mcp_tool(&url, &ToolCallPayload::new("nope", empty_arguments())).await;
        assert!(result.is_err(), "expected error, got {result:?}");
        assert!(matches!(result.unwrap_err(), CliError::Transport(_)));

        server.abort();
    }

    #[tokio::test]
    async fn call_mcp_tool_error_result_is_transport_error() {
        let (url, server) = spawn_stub_server(Arc::new(AtomicBool::new(false))).await;
        let err = call_mcp_tool(&url, &ToolCallPayload::new("error_tool", empty_arguments()))
            .await
            .unwrap_err();
        match err {
            CliError::Transport(message) => {
                assert!(
                    message.starts_with("Tool returned an error:\n"),
                    "{message}"
                );
                assert!(message.contains("boom"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        server.abort();
    }

    /// TestDefaultMCPEndpoint: the endpoint path is `/mcp`.
    #[test]
    fn default_mcp_endpoint_contains_mcp_path() {
        let endpoint = default_mcp_endpoint();
        assert!(endpoint.contains("/mcp"), "endpoint {endpoint}");
    }

    #[test]
    fn render_tool_content_keeps_plain_text() {
        let result = CallToolResult::success(vec![ContentBlock::text("plain line")]);
        assert_eq!(render_tool_content(&result), "plain line\n");
    }

    #[test]
    fn render_tool_content_pretty_prints_json_fixture() {
        let result = CallToolResult::success(vec![ContentBlock::text(r#"{"a":1}"#)]);
        assert_eq!(render_tool_content(&result), "{\n  \"a\": 1\n}\n");
    }

    /// Extra pin for L-A06: a valid config.json port overrides the default.
    #[tokio::test]
    async fn default_mcp_endpoint_reads_config_port() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"port": 4444}"#).unwrap();
        let endpoint = default_mcp_endpoint_from_config(path.to_str().unwrap());
        assert_eq!(endpoint, "http://127.0.0.1:4444/mcp");
    }

    /// Extra pin for L-A06: malformed config.json falls back to 3030.
    #[tokio::test]
    async fn default_mcp_endpoint_falls_back_on_malformed_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "not json").unwrap();
        let endpoint = default_mcp_endpoint_from_config(path.to_str().unwrap());
        assert_eq!(
            endpoint,
            format!("http://127.0.0.1:{DEFAULT_HTTP_PORT}/mcp")
        );
    }

    /// The progress-token wire value is the tool name, like the Meta.
    #[test]
    fn progress_token_is_the_tool_name() {
        let payload = ToolCallPayload::new("echo_tool", empty_arguments());
        let mut params = CallToolRequestParams::new(payload.name.clone());
        params.set_progress_token(ProgressToken(NumberOrString::String(Arc::from(
            payload.name.as_str(),
        ))));
        assert_eq!(
            params
                .progress_token()
                .map(|token| token.0.into_json_value()),
            Some(json!("echo_tool"))
        );
    }

    /// printMaybeJSON pretty-prints JSON-looking text and passes other text
    /// through verbatim.
    #[test]
    fn print_maybe_json_formatting() {
        // Keys sort alphabetically, exactly like the map[string]interface{}
        // re-marshal through MarshalIndent
        let mut out: Vec<u8> = Vec::new();
        print_maybe_json(&mut out, "{\"ok\":true,\"msg\":\"hi\"}");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\n  \"msg\": \"hi\",\n  \"ok\": true\n}\n"
        );

        let mut out: Vec<u8> = Vec::new();
        print_maybe_json(&mut out, "plain analysis text\nwith two lines");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "plain analysis text\nwith two lines\n"
        );

        // Braces that do not parse as JSON stay verbatim.
        let mut out: Vec<u8> = Vec::new();
        print_maybe_json(&mut out, "{not json}");
        assert_eq!(String::from_utf8(out).unwrap(), "{not json}\n");
    }

    /// Silence the unused-variant lint for ErrorCode in test builds: kept as
    /// documentation of the wire error class the stub returns.
    #[test]
    fn unknown_tool_error_class() {
        let error = rmcp::model::ErrorData::invalid_params("tool not found", None);
        assert_eq!(error.code.0, ErrorCode::INVALID_PARAMS.0);
    }

    /// WQ-12 F2: the endpoint parser handles loopback, explicit ports and
    /// bracketed IPv6; a non-http scheme is rejected.
    #[test]
    fn endpoint_host_port_parses_loopback_forms() {
        assert_eq!(
            endpoint_host_port("http://127.0.0.1:3030/mcp"),
            Some(("127.0.0.1".to_string(), 3030))
        );
        assert_eq!(
            endpoint_host_port("http://localhost/mcp"),
            Some(("localhost".to_string(), 80))
        );
        assert_eq!(
            endpoint_host_port("https://[::1]:4444/mcp"),
            Some(("::1".to_string(), 4444))
        );
        assert_eq!(endpoint_host_port("ftp://127.0.0.1/mcp"), None);
        assert_eq!(endpoint_host_port("http:///mcp"), None);
    }

    #[tokio::test]
    async fn endpoint_reachable_detects_a_listening_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}/mcp");
        assert!(endpoint_reachable(&endpoint).await);
        drop(listener);
        assert!(!endpoint_reachable(&endpoint).await);
    }

    /// WQ-12 F2: the plugin bridge token is sent as a bearer header; without
    /// it (or with the wrong token) initialize fails before any tool runs.
    #[tokio::test]
    async fn plugin_bridge_token_is_required_and_sent() {
        let (url, server) = spawn_stub_server_with_token("secret-token").await;
        let payload = ToolCallPayload::new("echo_tool", arguments(json!({ "msg": "hi" })));

        let missing = call_mcp_tool(&url, &payload).await;
        assert!(missing.is_err(), "missing token must fail: {missing:?}");

        let wrong = call_mcp_tool_with_token(&url, Some("wrong"), &payload).await;
        assert!(wrong.is_err(), "wrong token must fail: {wrong:?}");

        let ok = call_mcp_tool_with_token(&url, Some("secret-token"), &payload).await;
        assert!(ok.is_ok(), "valid token must pass: {ok:?}");
        assert!(ok.unwrap().contains("\"ok\": true"));

        server.abort();
    }

    /// WQ-12 F2: with no daemon listening, the CLI discovers the plugin
    /// child's bridge file, probes it, and carries its token to the call.
    #[tokio::test]
    async fn plugin_bridge_is_discovered_when_the_daemon_is_down() {
        let (url, server) = spawn_stub_server_with_token("bridge-token").await;
        let dir = tempfile::tempdir().unwrap();
        let record = serde_json::json!({
            "version": ibis_core::config::MCP_BRIDGE_VERSION,
            "url": url,
            "token": "bridge-token",
            "pid": std::process::id(),
            "workspace": std::env::current_dir().unwrap().display().to_string(),
            "started_at": "2026-11-23T12:00:00Z"
        });
        std::fs::write(
            dir.path().join("mcp-bridge-1.json"),
            serde_json::to_string(&record).unwrap(),
        )
        .unwrap();

        // A bound-then-dropped port gives a deterministic dead daemon.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);

        let targets = resolve_mcp_targets_from(
            &format!("http://127.0.0.1:{dead_port}/mcp"),
            dir.path().to_str().unwrap(),
        )
        .await;
        assert_eq!(targets.len(), 1, "only the plugin bridge is live");
        assert_eq!(targets[0].source, "plugin");
        assert_eq!(targets[0].token.as_deref(), Some("bridge-token"));

        let payload = ToolCallPayload::new("echo_tool", arguments(json!({ "msg": "bridge" })));
        let ok =
            call_mcp_tool_with_token(&targets[0].endpoint, targets[0].token.as_deref(), &payload)
                .await
                .expect("bridge call");
        assert!(ok.contains("\"msg\": \"bridge\""));

        server.abort();
    }
}
