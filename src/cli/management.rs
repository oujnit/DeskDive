use super::*;
use crate::config::{
    CredentialsStore, EnvFileStore, ModelEdit, ProviderConfig, RoleRoute, SecretValue,
    local_ai,
    migrate::{apply_migration, preview_legacy_toml},
    persist::save_model_edit,
};
use crate::models::ModelError;
use serde_json::{Value, json, to_value};

impl crate::daemon::SteerDelivery {
    pub(crate) fn message(self) -> MsgKey {
        match self {
            Self::Queued => MsgKey::UplinkSteerQueued,
            Self::Forwarded => MsgKey::UplinkSteerForwarded,
        }
    }
}

pub(super) fn print_uplink(
    out: &mut impl Write,
    response: IpcResponse,
    catalog: I18nCatalog,
) -> io::Result<()> {
    use MsgKey::*;
    let t = |key| catalog.text(key);
    match response {
        IpcResponse::Steered(receipt) => {
            writeln!(out, "{}  {}", t(CliLabelJob), receipt.job_ref.0)?;
            writeln!(out, "{}", t(receipt.delivery.message()))
        }
        IpcResponse::UplinkProgress(page) => {
            writeln!(out, "{}  {}", t(CliLabelJob), page.job_ref.0)?;
            let state = if page.finished {
                StatusStopped
            } else {
                StatusRunning
            };
            writeln!(
                out,
                "{}  {}  #{}",
                t(UplinkProgress),
                t(state),
                page.next_cursor
            )?;
            for entry in page.entries {
                writeln!(
                    out,
                    "  #{}  {}",
                    entry.seq,
                    entry.message.replace(char::is_control, " ")
                )?;
            }
            Ok(())
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementError {
    pub code: ExitStatusCode,
    pub json: Option<Value>,
    pub detail: Option<String>,
}

impl From<ExitStatusCode> for ManagementError {
    fn from(code: ExitStatusCode) -> Self {
        Self {
            code,
            json: None,
            detail: None,
        }
    }
}

impl From<serde_json::Error> for ManagementError {
    fn from(_: serde_json::Error) -> Self {
        Self::from(ExitStatusCode::Runtime)
    }
}

/// Process ownership and logging belong to the executable, outside the IPC protocol.
pub trait DaemonProcess {
    fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>>;
    fn start(&self) -> io::Result<u32>;
    fn logs(&self) -> io::Result<Vec<String>>;
}
pub fn ipc_output(result: io::Result<IpcResponse>) -> Result<Value, ExitStatusCode> {
    match result.map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => ExitStatusCode::Config,
        io::ErrorKind::AlreadyExists => ExitStatusCode::Blocked,
        _ => ExitStatusCode::Unavailable,
    })? {
        IpcResponse::Busy { .. } => Err(ExitStatusCode::Blocked),
        IpcResponse::Reset(
            crate::control::SessionResetOutcome::ReviewActive
            | crate::control::SessionResetOutcome::AgentPermissionActive,
        ) => Err(ExitStatusCode::Blocked),
        IpcResponse::Error { code, message } => {
            if code == "steer_timeout" {
                eprintln!("{}", message.replace(char::is_control, " "));
            }
            Err(ipc_error_exit(&code))
        }
        response => to_value(response).map_err(|_| ExitStatusCode::Runtime),
    }
}

pub fn ipc_error_exit(code: &str) -> ExitStatusCode {
    match code {
        // State conflicts, capacity and permissions block the requested transition.
        "blocked" | "busy" | "session_busy" | "revision_conflict" | "already_active"
        | "not_active" | "disk_full" | "permission_denied" => ExitStatusCode::Blocked,
        "config" | "invalid_data" | "invalid_request" => ExitStatusCode::Config,
        "unavailable" | "control_unavailable" | "no_ffmpeg" | "clean_unsupported" => {
            ExitStatusCode::Unavailable
        }
        "usage" => ExitStatusCode::Usage,
        // Encoder and filesystem failures are runtime errors.
        _ => ExitStatusCode::Runtime,
    }
}

pub async fn dispatch_daemon(
    ipc: &dyn DaemonIpc,
    process: &dyn DaemonProcess,
    action: DaemonCommand,
) -> Result<Value, ExitStatusCode> {
    match action {
        DaemonCommand::Status => ipc_output(ipc.status().await),
        DaemonCommand::Stop => ipc_output(ipc.request(IpcRequest::Shutdown).await),
        DaemonCommand::Start => process
            .start()
            .map(|pid| json!({"pid":pid}))
            .map_err(|_| ExitStatusCode::Runtime),
        DaemonCommand::Run => process
            .run()
            .await
            .map(|()| json!({"state":"stopped"}))
            .map_err(|_| ExitStatusCode::Runtime),
        DaemonCommand::Logs => process
            .logs()
            .map(|logs| json!({"logs":logs}))
            .map_err(|_| ExitStatusCode::Runtime),
    }
}

/// Handle management before any model initialization. Leave UI, legacy commands
/// and platform-specific startup to the executable.
pub async fn dispatch_management(
    cli: &mut Cli,
    config: &AppConfig,
    ipc: &dyn DaemonIpc,
    process: &dyn DaemonProcess,
    ledger: &JsonlLedger,
    store: &MemoryStore,
) -> Result<Option<Value>, ManagementError> {
    let cmd = match cli.command.take() {
        Some(cmd) => cmd,
        None => bare_command()?,
    };
    let output = match cmd {
        Command::Daemon(action) => dispatch_daemon(ipc, process, action).await?,
        Command::Memory { action } => {
            ipc_output(dispatch_memory(ipc, store, action.unwrap_or_default()).await)?
        }
        Command::Uplink { action } => {
            ipc_output(dispatch_uplink(ipc, action.unwrap_or_default()).await)?
        }
        Command::Session(action) => ipc_output(dispatch_session(ipc, action).await)?,
        Command::Record { action } => ipc_output(dispatch_record(ipc, action).await)?,
        Command::Usage { days } => {
            to_value(dispatch_usage(ledger, days).map_err(|_| ExitStatusCode::Runtime)?)?
        }
        Command::History { days } => {
            to_value(dispatch_history(ledger, days).map_err(|_| ExitStatusCode::Runtime)?)?
        }
        Command::SelfCheck => {
            match diagnostics::run_local_self_check(config, cli.hud_options(config)).await {
                Ok(check) => to_value(check)?,
                Err(error) => {
                    let detail = error.to_string();
                    return Err(ManagementError {
                        code: ExitStatusCode::Unavailable,
                        json: cli.json.then(|| {
                            serde_json::json!({
                                "ok": false,
                                "error": "unavailable",
                                "detail": detail,
                            })
                        }),
                        detail: Some(detail),
                    });
                }
            }
        }
        Command::Connect { host, host_config } => to_value(
            dispatch_connect(
                host,
                Some(&std::env::current_exe().map_err(|_| ExitStatusCode::Runtime)?),
                host_config.as_deref(),
            )
            .map_err(|_| ExitStatusCode::Config)?,
        )?,
        Command::Disconnect { host, host_config } => to_value(
            dispatch_connect(host, None, host_config.as_deref())
                .map_err(|_| ExitStatusCode::Config)?,
        )?,
        other => {
            cli.command = Some(other);
            return Ok(None);
        }
    };
    Ok(Some(output))
}

pub fn dispatch_local_ai(path: &Path, action: LocalAiCommand) -> Result<Value, ModelError> {
    let config = match AppConfig::from_file(path) {
        Ok(cfg) => cfg,
        Err(_) => AppConfig::default(),
    };
    match action {
        LocalAiCommand::List => {
            let entries = local_ai::detect_local_ais(&config);
            let active = entries.iter().find(|e| e.active).map(|e| e.id.clone());
            Ok(json!({
                "active": active,
                "local_ais": entries,
            }))
        }
        LocalAiCommand::Use { id, connect_mcp } => {
            let (_, mut entry) = local_ai::select_local_ai(path, &id)
                .map_err(|e| ModelError::Config(e.to_string()))?;
            let mut mcp_outcome = None;
            if connect_mcp
                && let Some(host) = local_ai::host_kind_for_id(&entry.id)
                && let Ok(exe) = std::env::current_exe()
            {
                let outcome = dispatch_connect(host, Some(&exe), None)
                    .map_err(|e| ModelError::Config(e.to_string()))?;
                entry.mcp_connected = true;
                mcp_outcome = Some(outcome);
            }
            Ok(json!({
                "selected": entry,
                "mcp": mcp_outcome,
                "restart_required": true,
            }))
        }
    }
}

pub fn format_local_ai_human(value: &Value, zh: bool) -> String {
    let mut out = String::new();
    if let Some(items) = value["local_ais"].as_array() {
        out.push_str(if zh {
            "本机已探测到的 AI\n"
        } else {
            "Detected Local AIs\n"
        });
        if items.is_empty() {
            out.push_str(if zh {
                "  未检测到已配置的 API 密钥或本地 AI CLI。\n"
            } else {
                "  No configured API credentials or local AI CLIs detected.\n"
            });
            return out;
        }
        for item in items {
            let mark = if item["active"].as_bool() == Some(true) {
                "*"
            } else {
                " "
            };
            let id = item["id"].as_str().unwrap_or("");
            let label = item["label"].as_str().unwrap_or(id);
            let detail = item["detail"].as_str().unwrap_or("");
            let mode = match item["mode"].as_str() {
                Some("native_api") => {
                    if zh { "原生直连" } else { "native-api" }
                }
                _ => {
                    if zh { "本地CLI" } else { "local-cli" }
                }
            };
            let mcp = match (item["mcp_host"].as_str(), item["mcp_connected"].as_bool()) {
                (Some(_), Some(true)) => {
                    if zh { " · MCP已挂载" } else { " · MCP connected" }
                }
                (Some(_), _) => {
                    if zh { " · 支持MCP" } else { " · MCP ready" }
                }
                _ => "",
            };
            out.push_str(&format!(
                "  [{mark}] {id:<12} {label:<18} {mode} · {detail}{mcp}\n"
            ));
        }
        out.push_str(if zh {
            "\n切换方式：deskdive local-ai use <id>（加 --connect-mcp 可同步挂载桌面 MCP 工具）\n"
        } else {
            "\nSwitch with: deskdive local-ai use <id> (add --connect-mcp to register DeskDive MCP)\n"
        });
    } else if let Some(selected) = value.get("selected") {
        let id = selected["id"].as_str().unwrap_or("");
        let label = selected["label"].as_str().unwrap_or(id);
        let detail = selected["detail"].as_str().unwrap_or("");
        let mode = if selected["mode"].as_str() == Some("native_api") {
            if zh { "原生 API 直连" } else { "Native API" }
        } else if zh {
            "本地 CLI 代理"
        } else {
            "Local CLI"
        };
        if zh {
            out.push_str(&format!("已切换默认本地 AI 为：{id} ({label})\n"));
            out.push_str(&format!("模式：{mode}\n详情：{detail}\n"));
            if let Some(mcp) = value.get("mcp").and_then(Value::as_str) {
                out.push_str(&format!("MCP 状态：{mcp}\n"));
            }
            out.push_str(
                "提示：如后台服务正在运行，请执行 deskdive daemon stop && deskdive daemon start 使其生效。\n",
            );
        } else {
            out.push_str(&format!("Switched active local AI to: {id} ({label})\n"));
            out.push_str(&format!("Mode: {mode}\nDetail: {detail}\n"));
            if let Some(mcp) = value.get("mcp").and_then(Value::as_str) {
                out.push_str(&format!("MCP: {mcp}\n"));
            }
            out.push_str(
                "Tip: restart a running daemon with `deskdive daemon stop && deskdive daemon start`.\n",
            );
        }
    }
    out
}

pub fn dispatch_config(path: &Path, action: ConfigCommand) -> Result<Value, ModelError> {
    match action {
        ConfigCommand::Show => Ok(json!(AppConfig::from_file(path)?)),
        ConfigCommand::Migrate { apply, .. } => {
            let source =
                std::fs::read_to_string(path).map_err(|e| ModelError::Config(e.to_string()))?;
            let preview = preview_legacy_toml(&source)?;
            if apply {
                let backup = apply_migration(path, &preview)?;
                Ok(json!({ "changed": backup.is_some(), "backup": backup }))
            } else {
                Ok(json!({ "changed": !preview.diff.is_empty(), "diff": preview.diff }))
            }
        }
    }
}

impl ProviderFields {
    fn apply(self, mut provider: ProviderConfig) -> ProviderConfig {
        if let Some(kind) = self.kind {
            provider.kind = kind;
        }
        provider.endpoint = self.endpoint.or(provider.endpoint);
        provider.model = self.model.or(provider.model);
        provider.protocol = self.protocol.or(provider.protocol);
        provider.api_key_env = self.api_key_env.or(provider.api_key_env);
        provider.credential_name = self.credential_name.or(provider.credential_name);
        provider.thinking = self.thinking.or(provider.thinking);
        provider
    }
}

pub async fn dispatch_provider(path: &Path, action: ProviderCommand) -> Result<Value, ModelError> {
    use ProviderCommand::*;
    let edit = match action {
        List => {
            let app = if path.exists() {
                AppConfig::from_file(path)?
            } else {
                AppConfig::default()
            };
            return Ok(json!({"providers":app.providers, "routing":app.routing}));
        }
        Add { name, fields } => ModelEdit::Add {
            name,
            provider: fields.apply(ProviderConfig::default()),
        },
        Edit {
            name,
            rename,
            fields,
        } => {
            let mut app = AppConfig::from_file(path)?;
            let provider = app
                .providers
                .remove(&name)
                .ok_or_else(|| ModelError::Config("Provider does not exist".into()))?;
            ModelEdit::Edit {
                name: rename.unwrap_or_else(|| name.clone()),
                original: name,
                provider: fields.apply(provider),
            }
        }
        Remove { name } => ModelEdit::Remove { name },
        Route {
            role,
            provider,
            model,
        } => ModelEdit::Bind {
            role,
            route: match model {
                Some(model) => RoleRoute::WithModel { provider, model },
                None => RoleRoute::Named(provider),
            },
        },
        Test { name, role } => {
            use crate::config::{ProbeStage, ProbeStatus, ProviderProbeResult};
            use crate::diagnostics::ProbeFailure;

            let app = AppConfig::from_file(path)?;
            let provider = if let Some(role) = role.as_deref() {
                let named = RoleRoute::Named(name.clone());
                let route = app
                    .routing
                    .iter()
                    .find(|(key, route)| *key == role && route.provider() == name)
                    .map_or(&named, |(_, route)| route);
                app.active_provider(role, route)?
            } else {
                app.providers.get(&name).cloned()
            }
            .ok_or_else(|| ModelError::Config("Provider does not exist".into()))?;
            let mut url = provider.profile().probe_url()?;
            url.set_query(None);
            let ws = matches!(url.scheme(), "ws" | "wss");
            let start = std::time::Instant::now();
            let outcome = diagnostics::probe(&url).await;
            let ms = start.elapsed().as_millis() as u64;
            let probe = match outcome {
                Ok(()) => ProviderProbeResult {
                    status: ProbeStatus::Ok,
                    latency_ms: Some(ms),
                    stage: if ws {
                        ProbeStage::Websocket
                    } else {
                        ProbeStage::Http
                    },
                    http_status: None,
                },
                Err(ProbeFailure::Endpoint) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: None,
                    stage: ProbeStage::Endpoint,
                    http_status: None,
                },
                Err(ProbeFailure::Dns) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Dns,
                    http_status: None,
                },
                Err(ProbeFailure::Tcp) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Tcp,
                    http_status: None,
                },
                Err(ProbeFailure::Tls) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Tls,
                    http_status: None,
                },
                Err(ProbeFailure::Http) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Http,
                    http_status: None,
                },
                Err(ProbeFailure::WebSocket) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Websocket,
                    http_status: None,
                },
                Err(ProbeFailure::Status(code)) => ProviderProbeResult {
                    status: if matches!(code, 401 | 403) {
                        ProbeStatus::AuthRequired
                    } else {
                        ProbeStatus::Failed
                    },
                    latency_ms: Some(ms),
                    stage: ProbeStage::Http,
                    http_status: Some(code),
                },
                Err(ProbeFailure::WebSocketStatus(code)) => ProviderProbeResult {
                    status: if matches!(code, 401 | 403) {
                        ProbeStatus::AuthRequired
                    } else {
                        ProbeStatus::Failed
                    },
                    latency_ms: Some(ms),
                    stage: ProbeStage::Websocket,
                    http_status: Some(code),
                },
            };
            return to_value(probe).map_err(|e| ModelError::Config(e.to_string()));
        }
    };
    let saved = save_model_edit(path, edit).map_err(|e| ModelError::Config(e.to_string()))?;
    Ok(json!({"providers": saved.providers, "routing": saved.routing}))
}

pub fn dispatch_credentials(
    store: &EnvFileStore,
    action: CredentialCommand,
) -> Result<Value, ModelError> {
    match action {
        CredentialCommand::List => Ok(json!({"credentials":store.names()?})),
        CredentialCommand::Set { name, stdin } => {
            use std::io::IsTerminal;
            if !stdin && io::stdin().is_terminal() {
                return Err(ModelError::Config(
                    "Pipe a credential to DeskDive or use --stdin".into(),
                ));
            }
            let mut input = String::new();
            io::stdin()
                .read_line(&mut input)
                .map_err(|e| ModelError::Unavailable(e.to_string()))?;
            store.store(
                &name,
                &SecretValue::new(input.trim_end_matches(['\r', '\n'])),
            )?;
            Ok(json!({"name":name, "stored":true}))
        }
        CredentialCommand::Remove { name } => {
            store.remove(&name)?;
            Ok(json!({"name":name, "removed":true}))
        }
    }
}
