//! Declarative TOML and JSON configuration schema for MCP server registration and supervision.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{McpError, McpResult};
use crate::secrets::CredentialSource;

const fn default_startup_timeout_ms() -> u64 {
    10_000
}

const fn default_call_timeout_ms() -> u64 {
    60_000
}

const fn default_health_check_timeout_ms() -> u64 {
    3_000
}

const fn default_shutdown_grace_ms() -> u64 {
    1_500
}

const fn default_auto_start() -> bool {
    true
}

/// Top-level `[mcp]` host configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    #[serde(default = "default_startup_timeout_ms")]
    pub default_startup_timeout_ms: u64,
    #[serde(default = "default_call_timeout_ms")]
    pub default_call_timeout_ms: u64,
    #[serde(default = "default_health_check_timeout_ms")]
    pub health_check_timeout_ms: u64,
    #[serde(default = "default_shutdown_grace_ms")]
    pub shutdown_grace_ms: u64,
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            default_startup_timeout_ms: default_startup_timeout_ms(),
            default_call_timeout_ms: default_call_timeout_ms(),
            health_check_timeout_ms: default_health_check_timeout_ms(),
            shutdown_grace_ms: default_shutdown_grace_ms(),
            servers: BTreeMap::new(),
        }
    }
}

impl McpConfig {
    /// Builds default WP6 `cad`, `eda`, and `sw` stdio MCP server definitions resolved relative
    /// to `workspace_root` using each server's pre-synced `.venv/bin/python` (zero hardcoded
    /// user paths and zero runtime network sync).
    #[must_use]
    pub fn default_wp6_servers(workspace_root: impl AsRef<Path>) -> Self {
        Self::default().with_wp6_servers(workspace_root)
    }

    /// Inserts default WP6 `cad`, `eda`, and `sw` stdio MCP server configurations if not already set.
    #[must_use]
    pub fn with_wp6_servers(mut self, workspace_root: impl AsRef<Path>) -> Self {
        let root = workspace_root.as_ref();
        let specs = [
            ("cad", "mcp-servers/cad", "vedix_mcp_cad.server", 60_000),
            ("eda", "mcp-servers/eda", "vedix_mcp_eda.server", 60_000),
            ("sw", "mcp-servers/sw", "vedix_mcp_sw.server", 30_000),
        ];

        for (name, rel_dir, module, timeout_ms) in specs {
            if self.servers.contains_key(name) {
                continue;
            }
            let server_dir = root.join(rel_dir);
            let python_bin = server_dir.join(".venv").join("bin").join("python");
            self.servers.insert(
                name.to_owned(),
                McpServerConfig {
                    auto_start: true,
                    startup_timeout_ms: Some(15_000),
                    call_timeout_ms: Some(timeout_ms),
                    kill_on_timeout: true,
                    kill_on_cancel: false,
                    transport: TransportConfig::Stdio {
                        command: python_bin.to_string_lossy().into_owned(),
                        args: vec!["-m".to_owned(), module.to_owned()],
                        cwd: Some(server_dir),
                        env: BTreeMap::new(),
                        env_secrets: BTreeMap::new(),
                    },
                },
            );
        }
        self
    }

    /// Inserts the WP7 Tier 2 `solver` stdio MCP server configuration if not already set.
    ///
    /// Registers `mcp-servers/solver/.venv/bin/python -m vedix_mcp_solver.server` with
    /// `kill_on_timeout = true` and `kill_on_cancel = true` so that heavy Gmsh/CalculiX/ngspice
    /// process groups are torn down when a Tier 2 job times out or is cancelled.
    #[must_use]
    pub fn with_wp7_solver_server(mut self, workspace_root: impl AsRef<Path>) -> Self {
        if self.servers.contains_key("solver") {
            return self;
        }
        let server_dir = workspace_root.as_ref().join("mcp-servers/solver");
        let python_bin = server_dir.join(".venv").join("bin").join("python");
        self.servers.insert(
            "solver".to_owned(),
            McpServerConfig {
                auto_start: true,
                startup_timeout_ms: Some(15_000),
                call_timeout_ms: Some(300_000),
                kill_on_timeout: true,
                kill_on_cancel: true,
                transport: TransportConfig::Stdio {
                    command: python_bin.to_string_lossy().into_owned(),
                    args: vec!["-m".to_owned(), "vedix_mcp_solver.server".to_owned()],
                    cwd: Some(server_dir),
                    env: BTreeMap::new(),
                    env_secrets: BTreeMap::new(),
                },
            },
        );
        self
    }

    /// Parses `[mcp]` from either a full harness TOML document or a standalone MCP TOML document.
    pub fn from_toml_str(input: &str) -> McpResult<Self> {
        #[derive(Deserialize)]
        struct RootWrapper {
            mcp: McpConfig,
        }

        let cfg = match toml::from_str::<RootWrapper>(input) {
            Ok(wrapper) => wrapper.mcp,
            Err(wrapper_err) => toml::from_str::<McpConfig>(input).map_err(|direct_err| {
                McpError::Config(format!(
                    "failed to parse MCP TOML config (root `[mcp]` error: {wrapper_err}; direct error: {direct_err})"
                ))
            })?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parses either native [`McpConfig`] JSON or standard `{"mcpServers": { ... }}` JSON.
    pub fn from_json_str(input: &str) -> McpResult<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct StandardMcpJson {
            mcp_servers: BTreeMap<String, StandardMcpServerEntry>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StandardMcpServerEntry {
            Stdio {
                command: String,
                #[serde(default)]
                args: Vec<String>,
                #[serde(default)]
                cwd: Option<PathBuf>,
                #[serde(default)]
                env: BTreeMap<String, String>,
                #[serde(default = "default_auto_start")]
                auto_start: bool,
                #[serde(default)]
                call_timeout_ms: Option<u64>,
                #[serde(default)]
                kill_on_timeout: bool,
                #[serde(default)]
                kill_on_cancel: bool,
            },
            HttpSse {
                url: String,
                #[serde(default)]
                headers: BTreeMap<String, String>,
                #[serde(default)]
                bearer_secret: CredentialSource,
                #[serde(default)]
                header_secrets: BTreeMap<String, CredentialSource>,
                #[serde(default = "default_auto_start")]
                auto_start: bool,
                #[serde(default)]
                call_timeout_ms: Option<u64>,
            },
        }

        let cfg = if let Ok(std_json) = serde_json::from_str::<StandardMcpJson>(input) {
            let mut servers = BTreeMap::new();
            for (name, entry) in std_json.mcp_servers {
                let server_cfg = match entry {
                    StandardMcpServerEntry::Stdio {
                        command,
                        args,
                        cwd,
                        env,
                        auto_start,
                        call_timeout_ms,
                        kill_on_timeout,
                        kill_on_cancel,
                    } => McpServerConfig {
                        auto_start,
                        startup_timeout_ms: None,
                        call_timeout_ms,
                        kill_on_timeout,
                        kill_on_cancel,
                        transport: TransportConfig::Stdio {
                            command,
                            args,
                            cwd,
                            env,
                            env_secrets: BTreeMap::new(),
                        },
                    },
                    StandardMcpServerEntry::HttpSse {
                        url,
                        headers,
                        bearer_secret,
                        header_secrets,
                        auto_start,
                        call_timeout_ms,
                    } => McpServerConfig {
                        auto_start,
                        startup_timeout_ms: None,
                        call_timeout_ms,
                        kill_on_timeout: false,
                        kill_on_cancel: false,
                        transport: TransportConfig::HttpSse {
                            url,
                            headers,
                            bearer_secret,
                            header_secrets,
                        },
                    },
                };
                servers.insert(name, server_cfg);
            }
            McpConfig {
                servers,
                ..McpConfig::default()
            }
        } else {
            serde_json::from_str::<McpConfig>(input).map_err(|err| {
                McpError::Config(format!("failed to parse MCP JSON config: {err}"))
            })?
        };

        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates every configured server transport and timeout.
    pub fn validate(&self) -> McpResult<()> {
        for (name, srv) in &self.servers {
            if name.trim().is_empty() {
                return Err(McpError::Config(
                    "MCP server name cannot be empty".to_owned(),
                ));
            }
            match &srv.transport {
                TransportConfig::Stdio { command, .. } => {
                    if command.trim().is_empty() {
                        return Err(McpError::Config(format!(
                            "stdio MCP server `{name}` has an empty `command`"
                        )));
                    }
                }
                TransportConfig::HttpSse { url, headers, .. } => {
                    let trimmed = url.trim();
                    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
                        return Err(McpError::Config(format!(
                            "http_sse MCP server `{name}` url `{url}` must start with http:// or https://"
                        )));
                    }
                    validate_no_url_credentials(&format!("http_sse MCP server `{name}` url"), trimmed)?;
                    for header_name in headers.keys() {
                        if is_forbidden_plaintext_auth_header(header_name) {
                            return Err(McpError::Config(format!(
                                "http_sse MCP server `{name}` must not hardcode auth header `{header_name}` in `headers`; use `bearer_secret` or `header_secrets` instead"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Configuration for a single named MCP server managed by [`crate::McpSupervisor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default = "default_auto_start")]
    pub auto_start: bool,
    #[serde(default)]
    pub startup_timeout_ms: Option<u64>,
    #[serde(default)]
    pub call_timeout_ms: Option<u64>,
    /// If `true`, a stdio server whose tool call times out is killed & stopped so stuck workers do not linger.
    #[serde(default)]
    pub kill_on_timeout: bool,
    /// If `true`, a stdio server whose tool call is cancelled is killed & stopped so heavy child
    /// processes (e.g. Tier 2 FEA/SPICE solvers) cannot outlive the cancelled request.
    #[serde(default)]
    pub kill_on_cancel: bool,
    #[serde(flatten)]
    pub transport: TransportConfig,
}

/// Transport-specific endpoint/process configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum TransportConfig {
    /// Local subprocess speaking newline-delimited JSON-RPC 2.0 over stdin/stdout.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<PathBuf>,
        /// Non-secret environment variables passed to the child process.
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// Secret environment variables resolved at spawn time via [`crate::SecretResolver`].
        #[serde(default)]
        env_secrets: BTreeMap<String, CredentialSource>,
    },
    /// Remote or local MCP server speaking JSON-RPC 2.0 over HTTP/SSE.
    HttpSse {
        /// SSE stream endpoint (e.g., `http://127.0.0.1:8787/sse`) or Streamable HTTP MCP endpoint.
        url: String,
        /// Non-secret HTTP headers attached to SSE GET and JSON-RPC POST requests.
        #[serde(default)]
        headers: BTreeMap<String, String>,
        /// Optional `Authorization: Bearer <secret>` resolved via [`crate::SecretResolver`].
        #[serde(default)]
        bearer_secret: CredentialSource,
        /// Optional custom secret headers (e.g., `X-Api-Key`) resolved via [`crate::SecretResolver`].
        #[serde(default)]
        header_secrets: BTreeMap<String, CredentialSource>,
    },
}

impl TransportConfig {
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Stdio { .. } => "stdio",
            Self::HttpSse { .. } => "http_sse",
        }
    }
}

fn is_forbidden_plaintext_auth_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "x-api-key" | "x-goog-api-key"
    )
}

fn validate_no_url_credentials(context: &str, raw_url: &str) -> McpResult<()> {
    if let Some(scheme_pos) = raw_url.find("://") {
        let after_scheme = &raw_url[scheme_pos + 3..];
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        if after_scheme[..authority_end].contains('@') {
            return Err(McpError::Config(format!(
                "{context} must not embed userinfo credentials (`user:pass@host`); use `bearer_secret` or `header_secrets` instead"
            )));
        }
    }
    if let Some(q_pos) = raw_url.find('?') {
        let query = &raw_url[q_pos + 1..];
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            let key = pair
                .split('=')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "key" | "api_key" | "apikey" | "token" | "access_token" | "secret"
            ) {
                return Err(McpError::Config(format!(
                    "{context} must not hardcode `{key}=...` query credentials; use `bearer_secret` or `header_secrets` instead"
                )));
            }
        }
    }
    Ok(())
}
