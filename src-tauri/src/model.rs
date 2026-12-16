use serde::{Deserialize, Serialize};

pub use crate::ssh::ConnectionRevision;

pub const MCP_SERVER_NAME: &str = "remote-ssh";
pub const MCP_SERVER_TITLE: &str = "Remote SSH Brige";
pub const MAX_TRANSFER_MIB: u64 = 8_589_934_591;
pub const MAX_INLINE_TRANSFER_MIB: u64 = 256;
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 120;
pub const MAX_COMMAND_RULES: usize = 4096;
pub const MAX_SERVER_NOTES_CHARS: usize = 500;

pub const SETTINGS_VERSION: u32 = 10;

pub const MAX_JUMP_HOPS: usize = 3;

pub const LEGACY_DIAGNOSTIC_COMMANDS: &[&str] = &[
    "pwd", "ls", "cat", "head", "tail", "stat", "file", "du", "df", "free", "uptime", "whoami",
    "id", "uname", "date", "hostname", "ps", "ss", "netstat", "wc", "readlink", "realpath", "true",
    "false", ":", "yes", "set",
];

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettings {
    pub settings_version: u32,
    pub close_to_tray: bool,
    pub mcp_auto_start: bool,
    pub mcp_auto_sync_clients: bool,
    pub mcp_token_rotation: McpTokenRotation,
    pub mcp_tool_mode: McpToolMode,
    pub mcp_host: String,
    pub mcp_port: u16,
    pub deletion_protection: bool,
    pub command_policy: Option<CommandPolicy>,
    pub ai_approval: AiApprovalSettings,
    pub remote_read_only: bool,
    pub approval_mode: bool,
    pub approval_timeout_secs: u64,
    pub upload_limit_mib: u64,
    pub download_limit_mib: u64,
    pub local_upload_roots: Vec<String>,
    pub local_download_roots: Vec<String>,
    pub connect_timeout_secs: u64,
    pub io_timeout_secs: u64,
    pub handshake_timeout_secs: u64,
    pub command_wait_secs: u64,
    pub retain_exec_session: bool,
    pub max_terminals: usize,
    pub advanced_mcp_tools: AdvancedMcpTools,
    pub transfers: crate::transfer::TransferSettings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTokenRotation {
    OnAppStart,
    #[default]
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolMode {
    #[default]
    Standard,
    Lite,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AdvancedMcpTools {
    pub terminal: bool,
    pub port_forward: bool,
    #[serde(default = "default_server_notes")]
    pub server_notes: bool,
}
fn default_server_notes() -> bool {
    true
}
impl Default for AdvancedMcpTools {
    fn default() -> Self {
        Self {
            terminal: false,
            port_forward: true,
            server_notes: default_server_notes(),
        }
    }
}
impl AdvancedMcpTools {
    pub fn enabled(&self, tool: &str) -> bool {
        match tool {
            "terminal" => self.terminal,
            "port_forward" => self.port_forward,
            "server_notes" => self.server_notes,
            _ => true,
        }
    }
}
impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            settings_version: SETTINGS_VERSION,
            close_to_tray: true,
            mcp_auto_start: true,
            mcp_auto_sync_clients: true,
            mcp_token_rotation: McpTokenRotation::Manual,
            mcp_tool_mode: McpToolMode::Standard,
            mcp_host: "127.0.0.1".into(),
            mcp_port: 18920,
            deletion_protection: true,
            command_policy: None,
            ai_approval: AiApprovalSettings::default(),
            remote_read_only: false,
            approval_mode: true,
            approval_timeout_secs: DEFAULT_APPROVAL_TIMEOUT_SECS,
            upload_limit_mib: 0,
            download_limit_mib: 0,
            local_upload_roots: vec![],
            local_download_roots: vec![],
            connect_timeout_secs: 8,
            io_timeout_secs: 15,
            handshake_timeout_secs: 15,
            command_wait_secs: 30,
            retain_exec_session: false,
            max_terminals: 32,
            advanced_mcp_tools: AdvancedMcpTools::default(),
            transfers: crate::transfer::TransferSettings::default(),
        }
    }
}
impl RuntimeSettings {
    pub fn effective_command_policy(&self) -> CommandPolicy {
        self.command_policy.clone().unwrap_or_default()
    }
    pub fn mcp_tool_registered(&self, name: &str) -> bool {
        match name {
            "read_file" | "list_files" | "stat_file" | "write_file" | "edit_file"
            | "remove_path" => self.mcp_tool_mode == McpToolMode::Standard,
            "terminal" | "port_forward" | "server_notes" => self.advanced_mcp_tools.enabled(name),
            "exec_approved" => self.approval_mode,
            _ => true,
        }
    }
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.settings_version <= SETTINGS_VERSION,
            "Runtime settings were written by a newer app version"
        );
        anyhow::ensure!(self.mcp_port > 0, "MCP port must be 1-65535");
        anyhow::ensure!(
            self.mcp_host.parse::<std::net::IpAddr>().is_ok(),
            "MCP listen address must be a valid IPv4 or IPv6 address"
        );
        self.transfers.validate()?;
        if let Some(policy) = &self.command_policy {
            policy.validate()?;
        }
        self.ai_approval.validate()?;
        anyhow::ensure!(
            (1..=120).contains(&self.approval_timeout_secs),
            "Approval timeout must be 1-120 seconds"
        );
        anyhow::ensure!(
            self.upload_limit_mib <= MAX_TRANSFER_MIB
                && self.download_limit_mib <= MAX_TRANSFER_MIB,
            "File size limit must be 0-{MAX_TRANSFER_MIB} MiB; 0 means unlimited"
        );
        for roots in [&self.local_upload_roots, &self.local_download_roots] {
            anyhow::ensure!(
                roots.len() <= 64,
                "Each transfer direction supports at most 64 local roots"
            );
            for root in roots {
                anyhow::ensure!(
                    root.len() <= 8192
                        && std::path::Path::new(root).is_absolute()
                        && !root.contains('\0')
                        && !std::path::Path::new(root)
                            .components()
                            .any(|c| matches!(c, std::path::Component::ParentDir)),
                    "Local transfer roots must be absolute paths without .."
                );
            }
        }
        anyhow::ensure!(
            (1..=120).contains(&self.connect_timeout_secs),
            "Connection timeout must be 1-120 seconds"
        );
        anyhow::ensure!(
            (1..=120).contains(&self.handshake_timeout_secs),
            "Handshake timeout must be 1-120 seconds"
        );
        anyhow::ensure!(
            (1..=300).contains(&self.io_timeout_secs)
                && (1..=300).contains(&self.command_wait_secs),
            "I/O and command timeouts must be 1-300 seconds"
        );
        anyhow::ensure!(
            (1..=64).contains(&self.max_terminals),
            "Terminal session limit must be 1-64"
        );
        Ok(())
    }
    pub fn transfer_limit(&self, kind: &str) -> u64 {
        let limit = if matches!(kind, "upload" | "upload_file" | "write_file") {
            self.upload_limit_mib
        } else {
            self.download_limit_mib
        };
        let bytes = if limit == 0 {
            u64::MAX
        } else {
            limit * 1024 * 1024
        };
        if matches!(kind, "upload_file" | "download_file") {
            bytes
        } else {
            bytes.min(MAX_INLINE_TRANSFER_MIB * 1024 * 1024)
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CommandPolicy {
    pub protected_commands: Vec<String>,
    pub disabled_builtin_rules: Vec<String>,
    pub exec_disabled: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_whitelist: Option<Vec<String>>,
}

pub const AI_APPROVAL_DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const AI_APPROVAL_MIN_TIMEOUT_SECS: u64 = 1;
pub const AI_APPROVAL_MAX_TIMEOUT_SECS: u64 = 300;
pub const AI_APPROVAL_DEFAULT_MAX_TOKENS: u64 = 512;
pub const AI_APPROVAL_MIN_MAX_TOKENS: u64 = 1;
pub const AI_APPROVAL_MAX_MAX_TOKENS: u64 = 320_000;
pub const AI_APPROVAL_MAX_EXTRA_BODY_BYTES: usize = 4096;
const AI_APPROVAL_RESERVED_BODY_FIELDS: &[&str] =
    &["model", "messages", "temperature", "stream", "max_tokens"];
pub const APPROVAL_JUSTIFICATION_MAX_CHARS: usize = 500;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AiApprovalSettings {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub timeout_secs: u64,
    pub max_tokens: u64,
    pub temperature: f64,
    pub extra_body: serde_json::Map<String, serde_json::Value>,
}

impl Default for AiApprovalSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            model: String::new(),
            timeout_secs: AI_APPROVAL_DEFAULT_TIMEOUT_SECS,
            max_tokens: AI_APPROVAL_DEFAULT_MAX_TOKENS,
            temperature: 0.0,
            extra_body: serde_json::Map::new(),
        }
    }
}

impl AiApprovalSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (AI_APPROVAL_MIN_TIMEOUT_SECS..=AI_APPROVAL_MAX_TIMEOUT_SECS)
                .contains(&self.timeout_secs),
            "AI request timeout must be between {AI_APPROVAL_MIN_TIMEOUT_SECS} and {AI_APPROVAL_MAX_TIMEOUT_SECS} seconds"
        );
        anyhow::ensure!(
            (AI_APPROVAL_MIN_MAX_TOKENS..=AI_APPROVAL_MAX_MAX_TOKENS)
                .contains(&self.max_tokens),
            "AI max output tokens must be between {AI_APPROVAL_MIN_MAX_TOKENS} and {AI_APPROVAL_MAX_MAX_TOKENS}"
        );
        anyhow::ensure!(
            self.temperature.is_finite() && (0.0..=2.0).contains(&self.temperature),
            "AI temperature must be between 0 and 2"
        );
        let extra_bytes = serde_json::to_vec(&self.extra_body)?.len();
        anyhow::ensure!(
            extra_bytes <= AI_APPROVAL_MAX_EXTRA_BODY_BYTES,
            "AI extra request parameters must be at most {AI_APPROVAL_MAX_EXTRA_BODY_BYTES} bytes"
        );
        anyhow::ensure!(
            !self
                .extra_body
                .keys()
                .any(|key| AI_APPROVAL_RESERVED_BODY_FIELDS.contains(&key.as_str())),
            "AI extra request parameters cannot override model, messages, temperature, stream or max_tokens"
        );
        anyhow::ensure!(
            self.base_url.chars().count() <= 2048 && !self.base_url.chars().any(char::is_control),
            "AI API base URL must be at most 2048 characters without control characters"
        );
        anyhow::ensure!(
            self.model.chars().count() <= 256 && !self.model.chars().any(char::is_control),
            "AI model name must be at most 256 characters without control characters"
        );
        let base_url = self.base_url.trim();
        let valid_base = base_url.starts_with("https://") || base_url.starts_with("http://");
        anyhow::ensure!(
            !self.enabled || (valid_base && !base_url.chars().any(char::is_whitespace)),
            "AI API base URL must start with http:// or https://"
        );
        anyhow::ensure!(
            !self.enabled || !self.model.trim().is_empty(),
            "AI model name is required when AI approval is enabled"
        );
        Ok(())
    }
    pub fn endpoint(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        let base = base.strip_suffix("/chat/completions").unwrap_or(base);
        format!("{base}/chat/completions")
    }
}

impl CommandPolicy {
    pub fn validate(&self) -> anyhow::Result<()> {
        for list in [&self.protected_commands, &self.disabled_builtin_rules]
            .into_iter()
            .chain(self.legacy_whitelist.as_ref())
        {
            anyhow::ensure!(
                list.len() <= MAX_COMMAND_RULES,
                "Each command list supports at most {MAX_COMMAND_RULES} entries"
            );
        }
        anyhow::ensure!(
            self.disabled_builtin_rules
                .iter()
                .all(|id| crate::security::policy::is_builtin_rule_id(id)),
            "Unknown built-in protected rule ID"
        );
        for (index, rule) in self.protected_commands.iter().enumerate() {
            let mut words = protected_rule_words(rule);
            anyhow::ensure!(
                rule.chars().count() <= 512
                    && words.next().is_some_and(valid_command_name)
                    && words.all(|arg| arg.chars().all(|c| c.is_alphanumeric() || "_.+-/:=@%".contains(c))),
                "Protected rule {} must contain a command name or absolute path followed by optional literal arguments",
                index + 1
            );
        }
        if let Some(whitelist) = &self.legacy_whitelist {
            for name in whitelist {
                anyhow::ensure!(
                    name.chars().count() <= 512 && valid_command_name(name),
                    "Legacy allowlist entries must be command names or absolute paths"
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn protected_rule_words(rule: &str) -> impl Iterator<Item = &str> {
    rule.split([' ', '\t']).filter(|word| !word.is_empty())
}

fn valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && (name == ":"
            || name
                .chars()
                .all(|c| c.is_alphanumeric() || "_.+-/".contains(c)))
        && (!name.contains('/')
            || (name.starts_with('/')
                && name
                    .split('/')
                    .skip(1)
                    .all(|part| !part.is_empty() && part != "." && part != "..")))
}

pub fn migrate_settings_value(mut value: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Runtime settings must be a JSON object"))?;
    let version = object
        .get("settings_version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    anyhow::ensure!(
        version <= SETTINGS_VERSION as u64,
        "Runtime settings were written by a newer app version"
    );
    if version >= SETTINGS_VERSION as u64 {
        return Ok(value);
    }
    let block_dangerous = object
        .remove("block_dangerous_commands")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    if object
        .get("approval_mode")
        .is_some_and(|value| !value.is_boolean())
    {
        object.remove("approval_mode");
    }
    let old_policy = object.remove("command_policy");
    object.insert(
        "command_policy".into(),
        migrate_command_policy(old_policy, block_dangerous),
    );
    if let Some(policy) = object
        .get_mut("command_policy")
        .and_then(serde_json::Value::as_object_mut)
    {
        policy
            .entry("disabled_builtin_rules")
            .or_insert_with(|| serde_json::json!([]));
        policy.remove("allow_mcp_terminal");
        for key in [
            "allow_pipes",
            "allow_redirection",
            "allow_compound",
            "allow_scripts",
            "allow_substitution",
        ] {
            policy.remove(key);
        }
    }
    object
        .entry("advanced_mcp_tools")
        .or_insert_with(|| serde_json::to_value(AdvancedMcpTools::default()).unwrap());
    object
        .entry("ai_approval")
        .or_insert_with(|| serde_json::to_value(AiApprovalSettings::default()).unwrap());
    if let Some(ai) = object
        .get_mut("ai_approval")
        .and_then(serde_json::Value::as_object_mut)
    {
        ai.entry("timeout_secs")
            .or_insert(serde_json::json!(AI_APPROVAL_DEFAULT_TIMEOUT_SECS));
        ai.entry("max_tokens")
            .or_insert(serde_json::json!(AI_APPROVAL_DEFAULT_MAX_TOKENS));
        ai.entry("temperature").or_insert(serde_json::json!(0.0));
        ai.entry("extra_body")
            .or_insert_with(|| serde_json::json!({}));
    }
    object
        .entry("approval_mode")
        .or_insert(serde_json::json!(true));
    for (old, new) in [
        ("command_timeout_secs", "command_wait_secs"),
        ("exec_timeout_to_job", "retain_exec_session"),
    ] {
        if let Some(value) = object.remove(old) {
            object.entry(new).or_insert(value);
        }
    }
    object.insert(
        "settings_version".into(),
        serde_json::json!(SETTINGS_VERSION),
    );
    Ok(value)
}

fn migrate_command_policy(
    old: Option<serde_json::Value>,
    block_dangerous: bool,
) -> serde_json::Value {
    let Some(serde_json::Value::Object(mut old)) = old else {
        return serde_json::to_value(CommandPolicy {
            legacy_whitelist: block_dangerous.then(|| {
                LEGACY_DIAGNOSTIC_COMMANDS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }),
            ..Default::default()
        })
        .expect("CommandPolicy serializes");
    };
    if old.contains_key("protected_commands") {
        old.entry("disabled_builtin_rules")
            .or_insert_with(|| serde_json::json!([]));
        return serde_json::Value::Object(old);
    }
    let execution_mode = old
        .remove("execution_mode")
        .and_then(|value| value.as_str().map(str::to_owned));
    let allowed_commands = old
        .remove("allowed_commands")
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .unwrap_or_default();
    let blocked_commands = old
        .remove("blocked_commands")
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .unwrap_or_default();
    let diagnostic_only = old
        .remove("diagnostic_only")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let legacy_whitelist = match execution_mode.as_deref() {
        Some("whitelist") => Some(allowed_commands),
        Some("disabled" | "unrestricted") => None,
        _ if diagnostic_only => Some(
            LEGACY_DIAGNOSTIC_COMMANDS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        ),
        _ => None,
    };
    serde_json::to_value(CommandPolicy {
        protected_commands: blocked_commands,
        disabled_builtin_rules: vec![],
        exec_disabled: execution_mode.as_deref() == Some("disabled"),
        legacy_whitelist,
    })
    .expect("CommandPolicy serializes")
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Server {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: String,
    pub key_path: String,
    pub fingerprint: String,
    pub group: String,
    pub color: String,
    pub enabled: bool,
    pub allow_exec: bool,
    pub allow_write: bool,
    pub allow_terminal: bool,
    pub mcp_enabled: bool,
    pub mcp_permissions: Option<Vec<String>>,
    pub root: String,
    pub login_path: Option<String>,
    pub login_path_synced_at: Option<String>,

    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_updated_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_server_id: Option<String>,
}

#[derive(Clone, Deserialize, Debug)]
pub struct LoginPathUpdate {
    pub value: Option<String>,
}
impl Default for Server {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: String::new(),
            port: 22,
            username: "root".into(),
            auth: "key".into(),
            key_path: String::new(),
            fingerprint: String::new(),
            group: "默认分组".into(),
            color: "blue".into(),
            enabled: true,
            allow_exec: false,
            allow_write: false,
            allow_terminal: false,
            mcp_enabled: true,
            mcp_permissions: None,
            root: "/".into(),
            login_path: None,
            login_path_synced_at: None,
            notes: String::new(),
            notes_updated_at: None,
            jump_server_id: None,
        }
    }
}
pub const MCP_OPERATIONS: &[&str] = &[
    "port_forward_open",
    "port_forward_list",
    "port_forward_read",
    "port_forward_close",
    "read_file",
    "list_files",
    "stat_file",
    "write_file",
    "edit_file",
    "remove_path",
    "exec",
    "exec_session",
    "upload_file",
    "download_file",
    "transfer",
    "list_terminals",
    "terminal_open",
    "terminal_read",
    "terminal_write",
    "terminal_close",
];
fn granted(permissions: &[String], kind: &str) -> bool {
    permissions.iter().any(|permission| permission == kind)
        || (kind == "exec_session" && permissions.iter().any(|permission| permission == "job"))
}

pub const MCP_PERMISSION_GROUPS: &[(&str, &[&str])] = &[
    ("read", &["read_file", "list_files", "stat_file"]),
    ("write", &["write_file", "edit_file"]),
    ("upload", &["upload_file"]),
    ("download", &["download_file"]),
    ("exec", &["exec", "exec_session"]),
    (
        "terminal",
        &[
            "list_terminals",
            "terminal_open",
            "terminal_read",
            "terminal_write",
            "terminal_close",
        ],
    ),
    (
        "port_forward",
        &[
            "port_forward_open",
            "port_forward_list",
            "port_forward_read",
            "port_forward_close",
        ],
    ),
    ("delete", &["remove_path"]),
];

impl Server {
    pub fn without_notes(&self) -> Self {
        let mut copy = self.clone();
        copy.notes = String::new();
        copy.notes_updated_at = None;
        copy
    }

    pub fn permits_mcp(&self, kind: &str) -> bool {
        if !self.enabled || !self.mcp_enabled || !MCP_OPERATIONS.contains(&kind) {
            return false;
        }
        if let Some(permissions) = &self.mcp_permissions {
            return granted(permissions, kind)
                && (kind != "edit_file" || granted(permissions, "read_file"));
        }
        match kind {
            "exec" | "exec_session" => self.allow_exec,
            "write_file" => self.allow_write,
            "list_terminals" | "terminal_open" | "terminal_read" | "terminal_write"
            | "terminal_close" => self.allow_terminal,
            "read_file" | "list_files" | "stat_file" => true,
            _ => false,
        }
    }
    pub fn effective_mcp_permissions(&self) -> Vec<&'static str> {
        MCP_OPERATIONS
            .iter()
            .copied()
            .filter(|kind| self.permits_mcp(kind))
            .collect()
    }

    pub fn mcp_permission_groups(
        &self,
        available: &[&str],
    ) -> (Vec<&'static str>, Vec<(&'static str, Vec<&'static str>)>) {
        let configured = self.effective_mcp_permissions();
        let mut groups = Vec::new();
        let mut partial = Vec::new();
        for (group, operations) in MCP_PERMISSION_GROUPS {
            let usable: Vec<&str> = operations
                .iter()
                .copied()
                .filter(|kind| configured.contains(kind) && available.contains(kind))
                .collect();
            if usable.is_empty() {
                continue;
            }
            if usable.len() == operations.len() {
                groups.push(*group);
            } else {
                partial.push((*group, usable));
            }
        }
        (groups, partial)
    }
}

#[derive(Clone, Default)]
pub struct Config {
    pub servers: Vec<Server>,

    pub revisions: std::collections::HashMap<String, ConnectionRevision>,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    #[default]
    Success,
    Running,
    NonzeroExit,
    ActionRequired,
    Rejected,
    Cancelled,
    Partial,
    Unknown,
    Failed,
}

impl AuditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Running => "running",
            Self::NonzeroExit => "nonzero_exit",
            Self::ActionRequired => "action_required",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "success" => Self::Success,
            "running" => Self::Running,
            "nonzero_exit" => Self::NonzeroExit,
            "action_required" => Self::ActionRequired,
            "rejected" => Self::Rejected,
            "cancelled" => Self::Cancelled,
            "partial" => Self::Partial,
            "unknown" => Self::Unknown,
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditEventKind {
    #[default]
    ToolCall,
    ExecSessionFinished,
    ApprovalDecision,
    TransferFinished,
}

impl AuditEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::ExecSessionFinished => "exec_session_finished",
            Self::ApprovalDecision => "approval_decision",
            Self::TransferFinished => "transfer_finished",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "exec_session_finished" | "job_finished" => Self::ExecSessionFinished,
            "approval_decision" => Self::ApprovalDecision,
            "transfer_finished" => Self::TransferFinished,
            _ => Self::ToolCall,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Audit {
    pub id: String,
    pub time: String,
    pub server_id: String,
    pub server_name: String,
    pub source: String,
    pub kind: String,
    pub detail: String,
    pub success: bool,
    pub duration_ms: u64,
    pub summary: String,
    #[serde(default)]
    pub outcome: AuditOutcome,
    #[serde(default)]
    pub event_kind: AuditEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<AuditResponse>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct AuditResponse {
    pub data: serde_json::Value,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<AuditInput>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct AuditInput {
    pub data: serde_json::Value,
    pub truncated: bool,
}
#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Operation {
    pub tunnel_id: String,
    pub local_port: u16,
    pub remote_port: u16,
    pub remote_host: String,
    pub kind: String,
    pub server_id: String,
    pub path: String,
    pub target: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub justification: String,
    pub command: String,
    pub workdir: String,
    pub session_id: String,
    pub cursor: u64,
    pub cols: u32,
    pub rows: u32,
    pub session_action: String,
    pub wait_secs: u64,

    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub transfer_request: Option<crate::transfer::TransferSpec>,
    pub transfer_id: String,
    pub transfer_action: String,
    pub priority: Option<i32>,
    pub bandwidth_kib: Option<u64>,
    pub request_id: Option<String>,

    #[serde(default, skip_serializing_if = "is_false")]
    pub approval_request: bool,
    pub transfer_group: Option<String>,
    pub version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_request: Option<FileRequest>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileRequest {
    Remove {
        recursive: bool,
        missing_ok: bool,
    },
    Read {
        offset: u64,
        limit: u64,
    },

    Preview,
    List {
        offset: u64,
        limit: u64,
    },
    Write {
        mode: WriteMode,
        #[serde(default)]
        create_parents: bool,
    },
    Edit {
        edits: Vec<FileEdit>,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, schemars::JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    Create,
    #[default]
    Overwrite,
}

#[derive(Clone, Serialize, Deserialize, Debug, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileEdit {
    #[schemars(length(min = 1), description = "Must match exactly once.")]
    pub old_text: String,

    pub new_text: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    Connecting,
    Running,
    Closing,
    Closed,
    Disconnected,
    Failed,
}

impl TerminalState {
    pub fn alive(self) -> bool {
        matches!(self, Self::Connecting | Self::Running)
    }
}

#[derive(Clone, Serialize)]
pub struct TerminalInfo {
    pub id: String,
    pub server_id: String,
    pub name: String,
    pub created_at: String,
    pub alive: bool,
    pub state: TerminalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
#[derive(Clone, Serialize, Default)]
pub struct McpStatus {
    pub running: bool,
    pub host: String,
    pub port: u16,
    pub token: String,
    pub error: Option<String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdaterPhase {
    #[default]
    Idle,
    Preparing,
    StoppingMcp,
    Updating,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpdateStatus {
    pub phase: UpdaterPhase,
    pub mcp_running: bool,
    pub mcp_active_requests: usize,
}

impl McpStatus {
    pub fn client_url(&self) -> String {
        let host = match self.host.as_str() {
            "" | "0.0.0.0" => "127.0.0.1",
            "::" => "::1",
            host => host,
        };
        if host.contains(':') {
            format!("http://[{}]:{}/mcp", host, self.port)
        } else {
            format!("http://{}:{}/mcp", host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_with(permissions: &[&str]) -> Server {
        Server {
            enabled: true,
            mcp_enabled: true,
            mcp_permissions: Some(permissions.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn tool_mode_serializes_and_defaults_to_standard() {
        assert_eq!(
            serde_json::to_string(&McpToolMode::Standard).unwrap(),
            "\"standard\""
        );
        assert_eq!(
            serde_json::to_string(&McpToolMode::Lite).unwrap(),
            "\"lite\""
        );
        let settings: RuntimeSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.mcp_tool_mode, McpToolMode::Standard);
        let lite: RuntimeSettings = serde_json::from_str("{\"mcp_tool_mode\":\"lite\"}").unwrap();
        assert_eq!(lite.mcp_tool_mode, McpToolMode::Lite);
    }

    #[test]
    fn tool_mode_gates_only_dedicated_file_operations() {
        let standard = RuntimeSettings::default();
        let lite = RuntimeSettings {
            mcp_tool_mode: McpToolMode::Lite,
            ..Default::default()
        };
        for kind in [
            "read_file",
            "list_files",
            "stat_file",
            "write_file",
            "edit_file",
            "remove_path",
        ] {
            assert!(standard.mcp_tool_registered(kind));
            assert!(!lite.mcp_tool_registered(kind));
        }
        for kind in [
            "exec",
            "exec_session",
            "upload_file",
            "download_file",
            "transfer",
            "list_servers",
            "server_info",
        ] {
            assert!(standard.mcp_tool_registered(kind));
            assert!(lite.mcp_tool_registered(kind));
        }
    }

    #[test]
    fn fully_granted_groups_are_listed_without_partial_permissions() {
        let server = server_with(&[
            "read_file",
            "list_files",
            "stat_file",
            "write_file",
            "edit_file",
            "exec",
            "exec_session",
        ]);
        let available: Vec<&str> = server.effective_mcp_permissions();
        let (groups, partial) = server.mcp_permission_groups(&available);
        assert_eq!(groups, ["read", "write", "exec"]);
        assert!(partial.is_empty());
    }

    #[test]
    fn a_partially_granted_group_reports_its_usable_operations() {
        let server = server_with(&["exec"]);
        let available: Vec<&str> = server.effective_mcp_permissions();
        let (groups, partial) = server.mcp_permission_groups(&available);
        assert!(groups.is_empty());
        assert_eq!(partial, [("exec", vec!["exec"])]);
    }

    #[test]
    fn global_switches_turn_a_group_partial_or_remove_it() {
        let server = server_with(&["exec", "exec_session", "remove_path"]);
        let (groups, partial) = server.mcp_permission_groups(&["exec_session", "remove_path"]);
        assert_eq!(groups, ["delete"]);
        assert_eq!(partial, [("exec", vec!["exec_session"])]);
        let (groups, partial) = server.mcp_permission_groups(&["exec", "exec_session"]);
        assert_eq!(groups, ["exec"]);
        assert!(partial.is_empty());
    }

    #[test]
    fn settings_v7_migrate_to_v8_with_defaults_and_rule_ids_are_validated() {
        let migrated = migrate_settings_value(serde_json::json!({
            "settings_version": 7,
            "approval_mode": true,
            "command_policy": {
                "protected_commands": ["curl"],
                "exec_disabled": false
            }
        }))
        .unwrap();
        assert_eq!(migrated["settings_version"], 10);
        assert_eq!(
            migrated["command_policy"]["disabled_builtin_rules"],
            serde_json::json!([])
        );
        assert_eq!(migrated["ai_approval"]["enabled"], false);
        assert_eq!(migrated["ai_approval"]["base_url"], "");
        assert_eq!(migrated["ai_approval"]["model"], "");
        assert_eq!(migrated["ai_approval"]["timeout_secs"], 30);
        assert_eq!(migrated["ai_approval"]["max_tokens"], 512);
        assert_eq!(migrated["ai_approval"]["temperature"], 0.0);
        assert_eq!(migrated["ai_approval"]["extra_body"], serde_json::json!({}));
        let settings: RuntimeSettings = serde_json::from_value(migrated).unwrap();
        settings.validate().unwrap();
        let invalid = CommandPolicy {
            disabled_builtin_rules: vec!["not-a-rule".into()],
            ..Default::default()
        };
        assert!(invalid.validate().is_err());
        let valid = CommandPolicy {
            disabled_builtin_rules: vec!["rm".into(), crate::security::policy::MKFS_RULE_ID.into()],
            ..Default::default()
        };
        valid.validate().unwrap();
        let ai = AiApprovalSettings {
            enabled: true,
            base_url: "ftp://invalid".into(),
            model: "model".into(),
            ..Default::default()
        };
        assert!(ai.validate().is_err());
        let ai = AiApprovalSettings {
            enabled: true,
            base_url: "https://api.example.com/v1/".into(),
            model: "model".into(),
            ..Default::default()
        };
        ai.validate().unwrap();
        for invalid in [
            AiApprovalSettings {
                timeout_secs: 0,
                ..ai.clone()
            },
            AiApprovalSettings {
                timeout_secs: 301,
                ..ai.clone()
            },
            AiApprovalSettings {
                max_tokens: 0,
                ..ai.clone()
            },
            AiApprovalSettings {
                max_tokens: 320_001,
                ..ai.clone()
            },
            AiApprovalSettings {
                temperature: 2.5,
                ..ai.clone()
            },
            AiApprovalSettings {
                temperature: f64::NAN,
                ..ai.clone()
            },
            AiApprovalSettings {
                extra_body: serde_json::Map::from_iter([(
                    "stream".to_string(),
                    serde_json::json!(true),
                )]),
                ..ai.clone()
            },
            AiApprovalSettings {
                extra_body: serde_json::Map::from_iter([(
                    "max_tokens".to_string(),
                    serde_json::json!(64),
                )]),
                ..ai.clone()
            },
            AiApprovalSettings {
                extra_body: serde_json::Map::from_iter([(
                    "thinking".to_string(),
                    serde_json::Value::String("x".repeat(AI_APPROVAL_MAX_EXTRA_BODY_BYTES)),
                )]),
                ..ai.clone()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
        let custom = AiApprovalSettings {
            enabled: true,
            base_url: "https://api.example.com/v1/".into(),
            model: "model".into(),
            timeout_secs: 120,
            max_tokens: 1024,
            temperature: 0.3,
            extra_body: serde_json::Map::from_iter([(
                "thinking".to_string(),
                serde_json::json!({"type": "disabled"}),
            )]),
        };
        custom.validate().unwrap();
    }

    #[test]
    fn legacy_master_switches_map_to_the_same_groups() {
        let server = Server {
            enabled: true,
            mcp_enabled: true,
            allow_exec: true,
            allow_write: true,
            allow_terminal: true,
            ..Default::default()
        };
        let available: Vec<&str> = server.effective_mcp_permissions();
        let (groups, partial) = server.mcp_permission_groups(&available);
        assert_eq!(groups, ["read", "exec", "terminal"]);
        assert_eq!(partial, [("write", vec!["write_file"])]);
    }
}
