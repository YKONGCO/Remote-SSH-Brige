export const MAX_TRANSFER_MIB = 8_589_934_591;
export const RUNTIME_SETTINGS_CHANGED = "runtime-settings-changed";
export const SETTINGS_VERSION = 10;
export const APPROVAL_JUSTIFICATION_MAX_CHARS = 500;
export interface CommandPolicy {
  protected_commands: string[];
  disabled_builtin_rules: string[];
  exec_disabled: boolean;
  legacy_whitelist?: string[] | null;
}
export interface AiApprovalSettings {
  enabled: boolean;
  base_url: string;
  model: string;
  timeout_secs: number;
  max_tokens: number;
  temperature: number;
  extra_body: Record<string, unknown>;
}
export const defaultAiApprovalSettings: AiApprovalSettings = {
  enabled: false,
  base_url: "",
  model: "",
  timeout_secs: 30,
  max_tokens: 512,
  temperature: 0,
  extra_body: {},
};
export const MAX_COMMAND_RULES = 4096;
export function parseProtectedCommandRules(value: string): string[] {
  return [
    ...new Set(
      value
        .split(/\r\n?|\n/)
        .map((line) => line.trim().replace(/[ \t]+/g, " "))
        .filter(Boolean),
    ),
  ];
}
function validRule(name: unknown) {
  return (
    typeof name === "string" &&
    name.length > 0 &&
    [...name].length <= 512 &&
    (name === ":" || !/[^\p{L}\p{N}_.+\-/]/u.test(name)) &&
    (!name.includes("/") ||
      (name.startsWith("/") &&
        name
          .split("/")
          .slice(1)
          .every((part) => !!part && part !== "." && part !== "..")))
  );
}
export function validCommandRules(rules: unknown) {
  return (
    Array.isArray(rules) &&
    rules.length <= MAX_COMMAND_RULES &&
    rules.every(validRule)
  );
}
export function validProtectedCommandRules(rules: unknown) {
  return (
    Array.isArray(rules) &&
    rules.length <= MAX_COMMAND_RULES &&
    rules.every((rule: unknown) => {
      if (typeof rule !== "string" || [...rule].length > 512) return false;
      const [name, ...args] = rule.split(/[ \t]+/).filter(Boolean);
      return (
        validRule(name) &&
        args.every((arg) => !/[^\p{L}\p{N}_.+\-/:=@%]/u.test(arg))
      );
    })
  );
}
export const defaultCommandPolicy: CommandPolicy = {
  protected_commands: [],
  disabled_builtin_rules: [],
  exec_disabled: false,
  legacy_whitelist: null,
};
export function effectiveCommandPolicy(
  settings: RuntimeSettings,
): CommandPolicy {
  const policy = settings.command_policy;
  return {
    ...defaultCommandPolicy,
    ...policy,
    protected_commands: policy?.protected_commands ?? [],
    disabled_builtin_rules: [...(policy?.disabled_builtin_rules ?? [])],
  };
}
export interface AdvancedMcpTools {
  terminal: boolean;
  port_forward: boolean;
  server_notes: boolean;
}
export const defaultAdvancedMcpTools: AdvancedMcpTools = {
  terminal: false,
  port_forward: true,
  server_notes: true,
};
export type McpTokenRotation = "on_app_start" | "manual";
export type McpToolMode = "standard" | "lite";
export interface RuntimeSettings {
  settings_version?: number;
  close_to_tray: boolean;
  mcp_auto_start: boolean;
  mcp_auto_sync_clients: boolean;
  mcp_token_rotation: McpTokenRotation;
  mcp_tool_mode: McpToolMode;
  mcp_host: string;
  mcp_port: number;
  deletion_protection: boolean;
  command_policy?: CommandPolicy | null;
  ai_approval: AiApprovalSettings;
  remote_read_only: boolean;
  approval_mode: boolean;
  approval_timeout_secs: number;
  upload_limit_mib: number;
  download_limit_mib: number;
  local_upload_roots: string[];
  local_download_roots: string[];
  connect_timeout_secs: number;
  io_timeout_secs: number;
  handshake_timeout_secs: number;
  transfers: TransferSettings;
  command_wait_secs: number;
  retain_exec_session: boolean;
  max_terminals: number;
  advanced_mcp_tools: AdvancedMcpTools;
}
export interface TransferSettings {
  max_concurrent: number;
  per_server_concurrent: number;
  max_retries: number;
  retry_base_secs: number;
  io_timeout_secs: number;
  idle_timeout_secs: number;
  bandwidth_kib: number;
}

export const defaultTransferSettings: TransferSettings = {
  max_concurrent: 4,
  per_server_concurrent: 2,
  max_retries: 5,
  retry_base_secs: 1,
  io_timeout_secs: 30,
  idle_timeout_secs: 120,
  bandwidth_kib: 0,
};
export const defaultRuntimeSettings: RuntimeSettings = {
  settings_version: SETTINGS_VERSION,
  close_to_tray: true,
  mcp_auto_start: true,
  mcp_auto_sync_clients: true,
  mcp_token_rotation: "manual",
  mcp_tool_mode: "standard",
  mcp_host: "127.0.0.1",
  mcp_port: 18920,
  deletion_protection: true,
  ai_approval: { ...defaultAiApprovalSettings },
  remote_read_only: false,
  approval_mode: true,
  approval_timeout_secs: 120,
  upload_limit_mib: 0,
  download_limit_mib: 0,
  local_upload_roots: [],
  local_download_roots: [],
  connect_timeout_secs: 8,
  io_timeout_secs: 15,
  handshake_timeout_secs: 15,
  transfers: { ...defaultTransferSettings },
  command_wait_secs: 30,
  retain_exec_session: false,
  max_terminals: 32,
  advanced_mcp_tools: { ...defaultAdvancedMcpTools },
};
export type NumericRuntimeSetting = {
  [K in keyof RuntimeSettings]-?: RuntimeSettings[K] extends number ? K : never;
}[keyof RuntimeSettings];

export interface BuiltinRule {
  id: string;
  command: string;
  arguments?: string[];
  reason: string;
}
