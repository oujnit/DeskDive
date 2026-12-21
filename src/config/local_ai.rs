//! Local AI discovery and unified switching across native API providers and
//! installed local CLI agents (Codex, Antigravity, ZCode, Claude, OpenCode, Gemini, etc.).
use std::{
    collections::BTreeSet,
    env, fs, io,
    path::{Path, PathBuf},
};

use serde::Serialize;
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::{
    config::{AppConfig, ProviderConfig, UplinkConfig, UplinkKind, credentials},
    connect::{self, HostKind},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalAiMode {
    NativeApi,
    LocalCli,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocalAiEntry {
    pub id: String,
    pub label: String,
    pub mode: LocalAiMode,
    pub detail: String,
    pub active: bool,
    pub mcp_host: Option<String>,
    pub mcp_connected: bool,
}

#[derive(Clone)]
enum EntrySpec {
    Provider {
        id: String,
        label: String,
        detail: String,
        provider: Option<ProviderConfig>,
    },
    Uplink {
        id: String,
        label: String,
        detail: String,
        uplink: UplinkConfig,
        mcp_host: Option<HostKind>,
    },
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let name = format!("{binary}{}", env::consts::EXE_SUFFIX);
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
}

fn has_env(var: &str) -> bool {
    env::var(var).is_ok_and(|v| !v.trim().is_empty())
}

pub fn active_uplink(config: &AppConfig) -> Option<(&str, &UplinkConfig)> {
    config
        .uplinks
        .iter()
        .find(|(_, cfg)| cfg.enabled)
        .map(|(name, cfg)| (name.as_str(), cfg))
}

pub fn host_kind_for_id(id: &str) -> Option<HostKind> {
    match id {
        "codex" => Some(HostKind::Codex),
        "antigravity" | "agy" => Some(HostKind::Antigravity),
        "claude" | "claude-code" => Some(HostKind::ClaudeCode),
        "opencode" => Some(HostKind::OpenCode),
        "cursor" => Some(HostKind::Cursor),
        _ => None,
    }
}

fn host_name(host: HostKind) -> &'static str {
    match host {
        HostKind::ClaudeCode => "claude-code",
        HostKind::Codex => "codex",
        HostKind::OpenCode => "opencode",
        HostKind::Cursor => "cursor",
        HostKind::Antigravity => "antigravity",
    }
}

fn discover_specs(config: &AppConfig) -> Vec<EntrySpec> {
    let mut specs = Vec::new();
    let mut seen_ids = BTreeSet::new();

    // 1. Existing configured native API providers in deskdive.toml.
    for (name, provider) in &config.providers {
        if matches!(
            name.as_str(),
            "disabled" | "local" | "direct" | "os" | "passthrough"
        ) {
            continue;
        }
        let model = provider
            .model
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(&provider.kind);
        seen_ids.insert(name.clone());
        specs.push(EntrySpec::Provider {
            id: name.clone(),
            label: format!("{} (API)", name),
            detail: format!("{} / {}", provider.kind, model),
            provider: None,
        });
    }

    // 2. Auto-detected API credentials from environment (not yet saved in deskdive.toml).
    let env_presets: &[(&str, &str, &str, &str, &str, &str)] = &[
        (
            "deepseek",
            "DeepSeek (API)",
            "DEEPSEEK_API_KEY",
            "deepseek-chat",
            "https://api.deepseek.com",
            "deepseek-flash",
        ),
        (
            "openai",
            "OpenAI (API)",
            "OPENAI_API_KEY",
            "openai-compat",
            "https://api.openai.com/v1",
            "gpt-5",
        ),
        (
            "anthropic",
            "Anthropic (API)",
            "ANTHROPIC_API_KEY",
            "anthropic",
            "https://api.anthropic.com",
            "claude-sonnet-4-5",
        ),
        (
            "gemini-api",
            "Gemini (API)",
            "GEMINI_API_KEY",
            "gemini-http",
            "https://generativelanguage.googleapis.com",
            "gemini-2.5-pro",
        ),
    ];
    for &(id, label, env_var, kind, endpoint, model) in env_presets {
        if !seen_ids.contains(id) && has_env(env_var) {
            seen_ids.insert(id.into());
            specs.push(EntrySpec::Provider {
                id: id.into(),
                label: label.into(),
                detail: format!("{model} via {env_var}"),
                provider: Some(ProviderConfig {
                    kind: kind.into(),
                    endpoint: Some(endpoint.into()),
                    model: Some(model.into()),
                    api_key_env: Some(env_var.into()),
                    thinking: (kind == "deepseek-chat").then_some(false),
                    ..Default::default()
                }),
            });
        }
    }

    // 3. Auto-detected installed local CLI agents (reuse their own login/config).
    let cli_candidates: &[(&str, &str, &str, UplinkKind, &[&str], Option<HostKind>)] = &[
        (
            "codex",
            "Codex (CLI)",
            "codex",
            UplinkKind::CodexAppServer,
            &["app-server"],
            Some(HostKind::Codex),
        ),
        (
            "antigravity",
            "Antigravity (CLI)",
            "agy",
            UplinkKind::CliPrompt,
            &["-p"],
            Some(HostKind::Antigravity),
        ),
        (
            "zcode",
            "ZCode (CLI)",
            "zcode",
            UplinkKind::CliPrompt,
            &["-p"],
            None,
        ),
        (
            "claude",
            "Claude Code (CLI)",
            "claude-agent-acp",
            UplinkKind::Acp,
            &[],
            Some(HostKind::ClaudeCode),
        ),
        (
            "claude",
            "Claude Code (CLI)",
            "claude",
            UplinkKind::CliPrompt,
            &["-p"],
            Some(HostKind::ClaudeCode),
        ),
        (
            "opencode",
            "OpenCode (CLI)",
            "opencode",
            UplinkKind::Acp,
            &["acp"],
            Some(HostKind::OpenCode),
        ),
        (
            "gemini",
            "Gemini CLI",
            "gemini",
            UplinkKind::Acp,
            &["--acp"],
            None,
        ),
        (
            "qwen",
            "Qwen CLI",
            "qwen",
            UplinkKind::Acp,
            &["--acp"],
            None,
        ),
        (
            "qodercli",
            "Qoder CLI",
            "qodercli",
            UplinkKind::Acp,
            &["--acp"],
            None,
        ),
    ];

    for &(id, label, bin, kind, argv, mcp_host) in cli_candidates {
        if seen_ids.contains(id) {
            continue;
        }
        if let Some(existing) = config.uplinks.get(id) {
            seen_ids.insert(id.into());
            let detail = if existing.argv.is_empty() {
                existing.executable.clone()
            } else {
                format!("{} {}", existing.executable, existing.argv.join(" "))
            };
            specs.push(EntrySpec::Uplink {
                id: id.into(),
                label: label.into(),
                detail,
                uplink: existing.clone(),
                mcp_host,
            });
        } else if let Some(path) = find_in_path(bin) {
            seen_ids.insert(id.into());
            let executable = path.to_string_lossy().into_owned();
            let argv_vec: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            let detail = if argv_vec.is_empty() {
                bin.into()
            } else {
                format!("{bin} {}", argv_vec.join(" "))
            };
            specs.push(EntrySpec::Uplink {
                id: id.into(),
                label: label.into(),
                detail,
                uplink: UplinkConfig {
                    enabled: true,
                    kind,
                    executable,
                    argv: argv_vec,
                },
                mcp_host,
            });
        }
    }

    // 4. Any user-defined uplinks already present in deskdive.toml.
    for (name, uplink) in &config.uplinks {
        if seen_ids.contains(name) {
            continue;
        }
        seen_ids.insert(name.clone());
        let detail = if uplink.argv.is_empty() {
            uplink.executable.clone()
        } else {
            format!("{} {}", uplink.executable, uplink.argv.join(" "))
        };
        specs.push(EntrySpec::Uplink {
            id: name.clone(),
            label: format!("{name} (CLI)"),
            detail,
            uplink: uplink.clone(),
            mcp_host: host_kind_for_id(name),
        });
    }

    specs
}

pub fn detect_local_ais(config: &AppConfig) -> Vec<LocalAiEntry> {
    let active_uplink_name = active_uplink(config).map(|(name, _)| name.to_owned());
    let active_brain = config.routing.brain.provider().to_owned();
    let current_exe = env::current_exe().ok();

    discover_specs(config)
        .into_iter()
        .map(|spec| match spec {
            EntrySpec::Provider {
                id, label, detail, ..
            } => {
                let active = active_uplink_name.is_none() && active_brain == id;
                LocalAiEntry {
                    id,
                    label,
                    mode: LocalAiMode::NativeApi,
                    detail,
                    active,
                    mcp_host: None,
                    mcp_connected: false,
                }
            }
            EntrySpec::Uplink {
                id,
                label,
                detail,
                mcp_host,
                ..
            } => {
                let active = active_uplink_name.as_deref() == Some(id.as_str());
                let mcp_connected = mcp_host
                    .zip(current_exe.as_deref())
                    .is_some_and(|(host, bin)| connect::is_connected(host, bin));
                LocalAiEntry {
                    id,
                    label,
                    mode: LocalAiMode::LocalCli,
                    detail,
                    active,
                    mcp_host: mcp_host.map(|h| host_name(h).into()),
                    mcp_connected,
                }
            }
        })
        .collect()
}

fn kind_str(kind: UplinkKind) -> &'static str {
    match kind {
        UplinkKind::Acp => "acp",
        UplinkKind::LocalStream => "local-stream",
        UplinkKind::CodexAppServer => "codex-app-server",
        UplinkKind::CliPrompt => "cli-prompt",
    }
}

fn write_uplink_table(table: &mut Table, cfg: &UplinkConfig) {
    table["enabled"] = value(cfg.enabled);
    table["kind"] = value(kind_str(cfg.kind));
    table["executable"] = value(cfg.executable.as_str());
    let mut argv = Array::new();
    for arg in &cfg.argv {
        argv.push(arg.as_str());
    }
    table["argv"] = value(argv);
}

fn write_provider_table(table: &mut Table, p: &ProviderConfig) {
    table["kind"] = value(p.kind.as_str());
    if let Some(ep) = &p.endpoint {
        table["endpoint"] = value(ep.as_str());
    }
    if let Some(model) = &p.model {
        table["model"] = value(model.as_str());
    }
    if let Some(env_var) = &p.api_key_env {
        table["api_key_env"] = value(env_var.as_str());
    }
    if let Some(thinking) = p.thinking {
        table["thinking"] = value(thinking);
    }
}

/// Atomically switch the active local AI in `deskdive.toml` while preserving
/// comments, HUD settings, and existing providers.
pub fn select_local_ai(path: &Path, id: &str) -> io::Result<(AppConfig, LocalAiEntry)> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _guard = credentials::lock(path)?;
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "version = 1\n[routing]\n".into(),
        other => other?,
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if !super::is_v1(&doc) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Run `deskdive config migrate --apply` before switching local AI",
        ));
    }
    let current = AppConfig::from_toml_str(&source)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    let specs = discover_specs(&current);
    let chosen = specs
        .into_iter()
        .find(|spec| match spec {
            EntrySpec::Provider { id: candidate, .. } | EntrySpec::Uplink { id: candidate, .. } => {
                candidate == id
            }
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Local AI '{id}' was not detected on this machine"),
            )
        })?;

    // First disable all existing uplinks so only one local AI is active at a time.
    if let Some(uplinks) = doc.get_mut("uplinks").and_then(Item::as_table_like_mut) {
        for (_, item) in uplinks.iter_mut() {
            if let Some(tbl) = item.as_table_like_mut() {
                tbl.insert("enabled", value(false));
            }
        }
    }

    match chosen {
        EntrySpec::Provider {
            ref id,
            ref provider,
            ..
        } => {
            if let Some(new_provider) = provider
                && !current.providers.contains_key(id)
            {
                let providers = doc
                    .entry("providers")
                    .or_insert(Item::Table(Table::new()))
                    .as_table_like_mut()
                    .ok_or(io::ErrorKind::InvalidData)?;
                let mut tbl = Table::new();
                write_provider_table(&mut tbl, new_provider);
                providers.insert(id, Item::Table(tbl));
            }
            let routing = doc
                .entry("routing")
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or(io::ErrorKind::InvalidData)?;
            routing.insert("brain", value(id.as_str()));
        }
        EntrySpec::Uplink {
            ref id,
            ref uplink,
            ..
        } => {
            let uplinks = doc
                .entry("uplinks")
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or(io::ErrorKind::InvalidData)?;
            let mut next = uplink.clone();
            next.enabled = true;
            let mut tbl = Table::new();
            write_uplink_table(&mut tbl, &next);
            uplinks.insert(id, Item::Table(tbl));
        }
    }

    let rendered = doc.to_string();
    let validated = AppConfig::from_toml_str(&rendered)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    credentials::replace(path, rendered.as_bytes())?;

    let entry = detect_local_ais(&validated)
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(|| io::Error::other("Selected local AI disappeared after save"))?;
    Ok((validated, entry))
}
