import { allMcpPermissions } from "./mcp-permissions";

export interface Server {
  id: string;
  name: string;
  host: string;
  port: number;
  username: string;
  auth: "key" | "password" | "agent";
  key_path: string;
  fingerprint: string;
  group: string;
  color: string;
  enabled: boolean;
  allow_exec: boolean;
  allow_write: boolean;
  allow_terminal: boolean;
  mcp_enabled?: boolean;
  mcp_permissions?: string[] | null;
  root: string;
  login_path?: string | null;
  login_path_synced_at?: string | null;
  notes?: string;
  notes_updated_at?: string | null;
  jump_server_id?: string | null;
}
export const MAX_SERVER_NOTES_CHARS = 500;
export interface LoginPathUpdate {
  value: string | null;
}
export interface GpuDevice {
  index: number;
  uuid?: string | null;
  name?: string | null;
  memory_total_mib?: number | null;
  memory_used_mib?: number | null;
  utilization_percent?: number | null;
  temperature_c?: number | null;
}
export interface GpuStatus {
  server_id: string;
  status: "ok" | "unsupported" | "failed" | string;
  gpus: GpuDevice[];
  updated_at: string;
  error?: string | null;
}
export type AuditOutcome =
  | "success"
  | "running"
  | "nonzero_exit"
  | "action_required"
  | "rejected"
  | "cancelled"
  | "partial"
  | "unknown"
  | "failed";
export type AuditEventKind =
  | "tool_call"
  | "exec_session_finished"
  | "approval_decision"
  | "transfer_finished";
export interface Audit {
  id: string;
  time: string;
  server_id: string;
  server_name: string;
  source: string;
  kind: string;
  detail: string;
  success: boolean;
  duration_ms: number;
  summary: string;
  outcome?: AuditOutcome;
  event_kind?: AuditEventKind;
  reason_code?: string | null;
  related_id?: string | null;
  response?: {
    data: Record<string, unknown>;
    truncated: boolean;
    input?: { data: Record<string, unknown>; truncated: boolean } | null;
  } | null;
}
export type TerminalState =
  "connecting" | "running" | "closing" | "closed" | "disconnected" | "failed";
export interface Session {
  id: string;
  server_id: string;
  name: string;
  created_at: string;
  alive: boolean;
  state?: TerminalState;
  error?: string;
}
export interface TerminalOpenResult {
  session_id: string;
  terminal?: Session;
}
export interface TerminalOpenRequest {
  serverId: string;
  requestId: number;
}
export interface AuditQuery {
  category: string;
  search: string;
  start_time?: string;
  end_time?: string;
  offset: number;
  limit: number;
  upper?: number;
}
export interface AuditPage {
  entries: Audit[];
  total: number;
  upper: number;
}
export interface AuditDeleteRange {
  start_time: string;
  end_time: string;
  upper: number;
}
export interface McpStatus {
  running: boolean;
  host?: string;
  port: number;
  token: string;
  error?: string;
}
export type UpdaterPhase = "idle" | "preparing" | "stopping_mcp" | "updating";
export interface UpdateStatus {
  phase: UpdaterPhase;
  mcp_running: boolean;
  mcp_active_requests: number;
}
export interface Snapshot {
  servers: Server[];
  audits: Audit[];
  terminals: Session[];
  mcp: McpStatus;
  data_dir: string;
  database_path?: string;
}
export interface Operation {
  kind: string;
  server_id: string;
  path?: string;
  target?: string;
  content?: string;
  command?: string;
  session_id?: string;
  cursor?: number;
  cols?: number;
  rows?: number;
  timeout_secs?: number;
  file_request?:
    | { type: "preview" }
    | {
        type: "remove";
        recursive: boolean;
        missing_ok: boolean;
      };
}
export interface FileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  is_symlink?: boolean;
  size: number;
  modified: number;
  permissions: string;
}
export interface FilePreview {
  preview_limit_bytes?: number;
  kind: "text";
  content?: string;
  bytes: number;
  truncated: boolean;
}
export interface ApprovalRuleMatch {
  source: "builtin" | "user" | "legacy_whitelist" | "analysis";
  command: string;
  reason: string;
  argument?: string;
  rule_id?: string;
}
export interface AiReview {
  model: string;
  decision: "approve" | "reject" | string;
  reason: string;
  elapsed_ms: number;
  elapsed_display: string;
  fallback?: boolean;
}
export interface ApprovalRequest {
  id: string;
  server_id: string;
  server_name: string;
  host: string;
  username: string;
  source: string;
  kind: string;
  command: string;
  justification?: string;
  reason: string;
  risk: string;
  matched_rules: ApprovalRuleMatch[];
  command_bytes: number;
  command_sha256: string;
  server_sha256: string;
  workdir?: string;
  created_at: string;
  expires_at: string;
  decided_by?: string;
  ai_review?: AiReview | null;
}
export const newServer = (): Server => ({
  id: "",
  name: "",
  host: "",
  port: 22,
  username: "root",
  auth: "key",
  key_path: "",
  fingerprint: "",
  group: "开发环境",
  color: "blue",
  enabled: true,
  allow_exec: false,
  allow_write: false,
  allow_terminal: false,
  mcp_enabled: true,
  mcp_permissions: [...allMcpPermissions],
  root: "/",
  notes: "",
  notes_updated_at: null,
  jump_server_id: null,
});
export const labels: Record<string, string> = {
  port_forward_open: "创建端口转发",
  port_forward_list: "列出端口转发",
  port_forward_read: "查看端口转发",
  port_forward_close: "关闭端口转发",
  list_servers: "列出服务器",
  server_notes: "更新服务器备注",
  list_terminals: "列出终端",
  security_approve: "批准操作",
  security_reject: "拒绝操作",
  exec: "命令执行",
  exec_session: "执行会话",
  job: "执行会话",
  upload_file: "上传文件",
  download_file: "下载文件",
  transfer: "文件传输",
  list_files: "浏览目录",
  stat_file: "查询文件属性",
  read_file: "读取文件",
  write_file: "写入文件",
  edit_file: "精确编辑文件",
  remove_path: "安全删除文件 / 目录",
  mkdir: "创建目录",
  remove: "删除文件",
  rename: "重命名",
  upload: "上传文件",
  download: "下载文件",
  test: "测试连接",
  terminal_open: "创建终端",
  terminal_read: "读取终端输出",
  terminal_resize: "调整终端尺寸",
  terminal_write: "终端输入",
  terminal_close: "关闭终端",
};
export function isExecSession(kind: string) {
  return kind === "exec_session" || kind === "job";
}
export function sessionReference(data: Record<string, unknown>) {
  const value = data.session_id ?? data.job_id;
  return typeof value === "string" ? value : null;
}
