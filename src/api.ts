import {
  defaultRuntimeSettings,
  defaultCommandPolicy,
  defaultAiApprovalSettings,
  MAX_TRANSFER_MIB,
  validCommandRules,
  validProtectedCommandRules,
  type RuntimeSettings,
  type AiApprovalSettings,
} from "./runtime-settings";
import { MAX_SERVER_NOTES_CHARS } from "./types";
import { invoke, isTauri } from "@tauri-apps/api/core";
import type {
  Snapshot,
  Server,
  Operation,
  FileEntry,
  AuditQuery,
  AuditDeleteRange,
  LoginPathUpdate,
  Session,
} from "./types";
import { chooseBrowserSave } from "./save-file";
import { newServer } from "./types";
import { clientNames } from "./mcp-clients";
import type { ExecSessionInfo } from "./exec-sessions";
import type { TunnelInfo } from "./tunnels";
const SHORT_ID_ALPHABET = "0123456789abcdefghijklmnopqrstuvwxyz";
const SHORT_ID_LIMIT = 252;

function shortId(): string {
  const bytes = new Uint8Array(16);
  let id = "";
  while (id.length < 8) {
    crypto.getRandomValues(bytes);
    for (const byte of bytes) {
      if (byte < SHORT_ID_LIMIT) {
        id += SHORT_ID_ALPHABET[byte % 36];
        if (id.length === 8) break;
      }
    }
  }
  return id;
}

const demoTunnels: TunnelInfo[] = [];
export const desktop = isTauri();
let demoSettings = { ...defaultRuntimeSettings };
let demoAiKeyConfigured = false;
function validAiRequestParams(settings: AiApprovalSettings) {
  const extra = settings.extra_body;
  return (
    Number.isInteger(settings.timeout_secs) &&
    settings.timeout_secs >= 1 &&
    settings.timeout_secs <= 300 &&
    Number.isInteger(settings.max_tokens) &&
    settings.max_tokens >= 1 &&
    settings.max_tokens <= 320000 &&
    typeof settings.temperature === "number" &&
    Number.isFinite(settings.temperature) &&
    settings.temperature >= 0 &&
    settings.temperature <= 2 &&
    !!extra &&
    typeof extra === "object" &&
    !Array.isArray(extra) &&
    !["model", "messages", "temperature", "stream", "max_tokens"].some(
      (key) => key in extra,
    ) &&
    JSON.stringify(extra).length <= 4096
  );
}
const demoApprovals: import("./types").ApprovalRequest[] = [];
const demoBuiltinRules = [
  ["rm", "rm", [], "Deletes files or directories; data may be unrecoverable"],
  ["unlink", "unlink", [], "Removes a filesystem entry"],
  ["rmdir", "rmdir", [], "Removes directories"],
  ["shred", "shred", [], "Overwrites file contents irrecoverably"],
  ["truncate", "truncate", [], "Can discard file contents"],
  ["dd", "dd", [], "Can overwrite disks, devices or files"],
  ["mkswap", "mkswap", [], "Reformats a swap device"],
  ["wipefs", "wipefs", [], "Erases filesystem signatures"],
  ["fdisk", "fdisk", [], "Modifies disk partitions"],
  ["sfdisk", "sfdisk", [], "Modifies disk partitions"],
  ["cfdisk", "cfdisk", [], "Modifies disk partitions"],
  ["parted", "parted", [], "Modifies disk partitions"],
  ["gdisk", "gdisk", [], "Modifies disk partitions"],
  ["sgdisk", "sgdisk", [], "Modifies disk partitions"],
  ["shutdown", "shutdown", [], "Powers off or restarts the machine"],
  ["reboot", "reboot", [], "Restarts the machine"],
  ["halt", "halt", [], "Stops the machine"],
  ["poweroff", "poweroff", [], "Powers off the machine"],
  ["init", "init", [], "Changes the system runlevel"],
  ["telinit", "telinit", [], "Changes the system runlevel"],
  ["kill", "kill", [], "Terminates processes"],
  ["killall", "killall", [], "Terminates processes by name"],
  ["pkill", "pkill", [], "Terminates processes by pattern"],
  [
    "chroot",
    "chroot",
    [],
    "Changes the filesystem root and executes a command",
  ],
  [
    "find",
    "find",
    ["-delete", "-exec", "-execdir", "-ok", "-okdir"],
    "find may delete files or execute commands",
  ],
  [
    "systemctl",
    "systemctl",
    ["reboot", "poweroff", "halt", "rescue", "emergency"],
    "System power or rescue state changes",
  ],
  ["mkfs", "mkfs.*", [], "Formats a filesystem; existing data is destroyed"],
].map(([id, command, args, reason]) => ({
  id: String(id),
  command: String(command),
  arguments: args as string[],
  reason: String(reason),
}));
const now = Date.now();
const demoSessions: ExecSessionInfo[] = [
  {
    session_id: "exec_demo_running",
    server_id: "demo-1",
    server_name: "生产服务器",
    command: "tail -f /var/log/app.log",
    source: "mcp",
    created_at: new Date(now - 60000).toISOString(),
    status: "running",
    exit_code: null,
    exit_signal: null,
    error: null,
    duration_ms: 60000,
    output_end_cursor: 44,
  },
  {
    session_id: "exec_demo_exited",
    server_id: "demo-2",
    server_name: "开发服务器",
    command: "sleep 40 && echo completed",
    source: "mcp",
    created_at: new Date(now - 180000).toISOString(),
    status: "exited",
    exit_code: 0,
    exit_signal: null,
    error: null,
    duration_ms: 40000,
    output_end_cursor: 10,
  },
];
let demo: Snapshot = {
  servers: [
    {
      ...newServer(),
      id: "demo-1",
      name: "生产服务器",
      host: "192.168.1.100",
      group: "生产环境",
      color: "orange",
      username: "ubuntu",
      key_path: "~/.ssh/id_ed25519",
      fingerprint: "SHA256:demo",
      allow_exec: true,
      allow_write: false,
      allow_terminal: true,
      mcp_permissions: null,
    },
    {
      ...newServer(),
      id: "demo-2",
      name: "开发服务器",
      host: "192.168.1.101",
      group: "开发环境",
      color: "blue",
      username: "developer",
      key_path: "~/.ssh/id_ed25519",
      fingerprint: "SHA256:demo",
      allow_exec: true,
      allow_write: true,
      allow_terminal: true,
      mcp_permissions: null,
    },
    {
      ...newServer(),
      id: "demo-3",
      name: "数据库服务器",
      host: "10.0.0.12",
      group: "生产环境",
      color: "purple",
      username: "admin",
      auth: "password",
      fingerprint: "SHA256:demo",
    },
    {
      ...newServer(),
      id: "demo-4",
      name: "测试服务器",
      host: "10.0.0.25",
      group: "测试环境",
      color: "green",
      username: "root",
      key_path: "~/.ssh/id_ed25519",
      fingerprint: "SHA256:demo",
      enabled: false,
    },
  ],
  audits: [
    ["read_file", "/etc/nginx/nginx.conf", true, 128],
    ["exec", 'docker ps --format "table {{.Names}}\\t{{.Status}}"', true, 243],
    ["write_file", "/home/developer/app/.env.example", true, 86],
    ["terminal_open", "交互式 shell", true, 176],
  ].map((r, i) => ({
    id: "audit-" + i,
    time: new Date(now - (i + 1) * 180000).toISOString(),
    server_id: i === 2 ? "demo-2" : "demo-1",
    server_name: i === 2 ? "开发服务器" : "生产服务器",
    source: "mcp",
    kind: String(r[0]),
    detail: String(r[1]),
    success: Boolean(r[2]),
    duration_ms: Number(r[3]),
    summary: "完成",
    response:
      r[0] === "exec"
        ? {
            data: {
              output: "NAMES        STATUS\nweb          Up 2 hours\n",
              exit_code: 0,
            },
            truncated: false,
          }
        : undefined,
  })),
  terminals: [],
  mcp: { running: false, port: 18920, token: "" },
  data_dir: "浏览器演示 · 数据仅保存在当前页面内存",
};
let demoGpuTick = 0;
let files: Record<string, string | null> = {
  "/etc": null,
  "/home": null,
  "/var": null,
  "/tmp": null,
  "/README.md":
    "# Remote SSH Brige\n\n通过 MCP 为 AI Agent 提供可控的 SSH 远程服务器访问。这是浏览器演示文件，实际 SSH 操作请使用桌面应用。\n",
  "/etc/nginx": null,
  "/etc/nginx/nginx.conf":
    "worker_processes auto;\nevents { worker_connections 1024; }\nhttp {\n    server { listen 80; root /var/www/html; }\n}\n",
  "/home/developer": null,
  "/home/developer/app": null,
  "/home/developer/app/package.json":
    '{\n  "name": "my-app",\n  "version": "1.0.0"\n}\n',
};
export async function api<T = unknown>(
  command: string,
  args: Record<string, unknown> = {},
): Promise<T> {
  if (desktop) return invoke<T>(command, args);
  if (command === "list_port_forwards")
    return { tunnels: demoTunnels.map((t) => ({ ...t })) } as T;
  if (command === "delete_port_forward") {
    const index = demoTunnels.findIndex((t) => t.tunnel_id === args.id);
    if (index >= 0) {
      if (demoTunnels[index].status !== "closed")
        throw new Error("请先关闭端口转发，再删除记录");
      demoTunnels.splice(index, 1);
    }
    return undefined as T;
  }
  if (command === "delete_audits") {
    const range = args.range as AuditDeleteRange | undefined;
    const start = Date.parse(range?.start_time ?? "");
    const end = Date.parse(range?.end_time ?? "");
    if (
      !range ||
      !Number.isFinite(start) ||
      !Number.isFinite(end) ||
      start >= end ||
      !Number.isSafeInteger(range.upper) ||
      range.upper < 0
    )
      throw new Error("请选择有效的删除日期范围");
    const previous = demo.audits.length;
    demo.audits = demo.audits.filter(
      (entry, index) =>
        index >= range.upper ||
        Date.parse(entry.time) < start ||
        Date.parse(entry.time) >= end,
    );
    return (previous - demo.audits.length) as T;
  }
  if (command === "port_forward") {
    const request = args.args as {
      action: string;
      server_id: string;
      tunnel_id?: string;
      local_port?: number;
      remote_port?: number;
      remote_host?: string;
    };
    const server = demo.servers.find((s) => s.id === request.server_id);
    if (!server) throw new Error("服务器不存在");
    if (request.action === "open") {
      if (demoSettings.remote_read_only)
        throw new Error("只读模式禁止创建端口转发");
      if (!server.enabled) throw new Error("服务器已停用");
      if (
        !request.remote_port ||
        !Number.isInteger(request.remote_port) ||
        request.remote_port < 1 ||
        request.remote_port > 65535 ||
        !Number.isInteger(request.local_port ?? 0) ||
        (request.local_port ?? 0) < 0 ||
        (request.local_port ?? 0) > 65535
      )
        throw new Error("端口无效");
      if (!["127.0.0.1", "::1"].includes(request.remote_host ?? "127.0.0.1"))
        throw new Error("远端地址无效");
      let port = request.local_port || 18080;
      if (!request.local_port)
        while (
          demoTunnels.some(
            (t) => t.local_port === port && t.status === "running",
          )
        )
          port++;
      if (
        demoTunnels.some((t) => t.local_port === port && t.status === "running")
      )
        throw new Error("端口已被占用");
      const item: TunnelInfo = {
        tunnel_id: shortId(),
        server_id: server.id,
        server_name: server.name,
        source: "desktop",
        local_host: "127.0.0.1",
        local_port: port,
        remote_host: request.remote_host || "127.0.0.1",
        remote_port: request.remote_port,
        status: "running",
        created_at: new Date().toISOString(),
        connections: 0,
        bytes_sent: 0,
        bytes_received: 0,
        error: null,
      };
      demoTunnels.unshift(item);
      return { ...item } as T;
    }
    const item = demoTunnels.find(
      (t) => t.tunnel_id === request.tunnel_id && t.server_id === server.id,
    );
    if (!item) throw new Error("转发不存在");
    if (request.action === "close") item.status = "closed";
    return { ...item } as T;
  }
  if (command === "list_exec_sessions")
    return {
      sessions: demoSessions.map((session) => ({
        ...session,
        duration_ms:
          session.status === "running"
            ? Date.now() - Date.parse(session.created_at)
            : session.duration_ms,
      })),
    } as T;
  if (command === "exec_session") {
    const session = demoSessions.find(
      (item) =>
        item.session_id === args.sessionId && item.server_id === args.serverId,
    );
    if (!session) throw new Error("执行会话不存在或已过期");
    if (args.action === "close" && session.status === "running") {
      session.status = "closed";
      session.duration_ms = Date.now() - Date.parse(session.created_at);
    }
    const output = new TextEncoder().encode(
      session.session_id === "exec_demo_exited"
        ? "completed\n"
        : "Worker started.\nWaiting for output...\n",
    );
    const cursor = Math.min(Number(args.cursor || 0), output.length);
    return {
      session_id: session.session_id,
      server_id: session.server_id,
      status: session.status,
      exit_code: session.exit_code,
      exit_signal: session.exit_signal,
      error: null,
      output: new TextDecoder().decode(output.slice(cursor)),
      cursor: output.length,
      end_cursor: output.length,
      has_more: false,
      omitted: 0,
    } as T;
  }
  if (command === "mcp_clients")
    return Object.entries(clientNames).map(([id, name]) => ({
      id,
      name,
      path: "桌面应用中检测本机配置路径",
      status: "missing",
    })) as T;
  if (command === "configure_mcp_client")
    throw new Error("一键配置需要在桌面应用中使用。");
  if (command === "transfer") return { transfers: [] } as T;
  if (command === "upload_file")
    throw new Error("File streaming requires the desktop app.");
  if (command === "pick_local_directories")
    throw new Error("请选择桌面应用中的文件夹，浏览器预览支持手动填写目录。");
  if (command === "runtime_settings") return structuredClone(demoSettings) as T;
  if (command === "protected_rules")
    return { builtin: structuredClone(demoBuiltinRules) } as T;
  if (command === "ai_approval_key_configured") return demoAiKeyConfigured as T;
  if (command === "test_ai_approval") {
    const settings = args.settings as AiApprovalSettings;
    const apiKey = args.apiKey as string | null | undefined;
    const baseUrl = settings.base_url.trim();
    if (!baseUrl.startsWith("http://") && !baseUrl.startsWith("https://"))
      throw new Error("AI API base URL must start with http:// or https://");
    if (!settings.model.trim()) throw new Error("请填写模型名称");
    if (!apiKey && !demoAiKeyConfigured) throw new Error("请填写 API Key");
    if (!validAiRequestParams(settings)) throw new Error("AI 请求参数无效");
    await new Promise((resolve) => setTimeout(resolve, 350));
    return `连接成功 · ${settings.model.trim()} · 320ms` as T;
  }
  if (command === "save_ai_approval") {
    const settings = args.settings as AiApprovalSettings;
    const apiKey = args.apiKey as string | null | undefined;
    if (!settings.base_url.trim().startsWith("http"))
      throw new Error("AI API base URL must start with http:// or https://");
    if (!settings.model.trim()) throw new Error("请填写模型名称");
    if (settings.enabled && !apiKey && !demoAiKeyConfigured)
      throw new Error("AI 审批已启用，请先填写 API Key");
    if (!validAiRequestParams(settings)) throw new Error("AI 请求参数无效");
    if (typeof apiKey === "string" && apiKey.trim()) demoAiKeyConfigured = true;
    demoSettings = {
      ...demoSettings,
      ai_approval: {
        enabled: settings.enabled,
        base_url: settings.base_url.trim(),
        model: settings.model.trim(),
        timeout_secs: settings.timeout_secs,
        max_tokens: settings.max_tokens,
        temperature: settings.temperature,
        extra_body: structuredClone(settings.extra_body),
      },
    };
    return structuredClone(demoSettings) as T;
  }
  if (command === "pending_approvals") {
    if (
      typeof location !== "undefined" &&
      new URLSearchParams(location.search).has("demoApproval")
    ) {
      if (!demoApprovals.length) {
        const now = Date.now();
        demoApprovals.push({
          id: "ai-review-demo",
          server_id: "demo-2",
          server_name: "开发服务器",
          host: "192.168.1.101:22",
          username: "developer",
          source: "mcp",
          kind: "exec",
          command: "kill 12345",
          justification: "重启前清理残留的 worker 进程，避免端口占用",
          reason: "Terminates processes",
          risk: "high",
          matched_rules: [
            {
              source: "builtin",
              rule_id: "kill",
              command: "kill",
              reason: "Terminates processes",
            },
          ],
          command_bytes: 10,
          command_sha256: "9f2c".repeat(16),
          server_sha256: "7a1b".repeat(16),
          workdir: "/home/developer/project",
          created_at: new Date(now).toISOString(),
          expires_at: new Date(now + 96000).toISOString(),
          decided_by: "desktop",
          ai_review: {
            model: "gpt-4.1-mini",
            decision: "reject",
            reason: "无法确认目标进程的用途，AI 已拒绝。",
            elapsed_ms: 820,
            elapsed_display: "820ms",
          },
        });
      }
      return structuredClone(demoApprovals) as T;
    }
    return [] as T;
  }
  if (command === "resolve_approval") {
    const index = demoApprovals.findIndex((item) => item.id === args.id);
    if (index >= 0) demoApprovals.splice(index, 1);
    return undefined as T;
  }
  if (command === "save_runtime_settings") {
    const next = args.settings as RuntimeSettings;
    const ranges = {
      mcp_port: [1, 65535],
      approval_timeout_secs: [1, 120],
      upload_limit_mib: [0, MAX_TRANSFER_MIB],
      download_limit_mib: [0, MAX_TRANSFER_MIB],
      connect_timeout_secs: [1, 120],
      io_timeout_secs: [1, 300],
      handshake_timeout_secs: [1, 120],
      command_wait_secs: [1, 300],
      max_terminals: [1, 64],
    };
    if (typeof next.mcp_auto_start !== "boolean")
      throw new Error("MCP 自动启动设置无效");
    if (typeof next.mcp_auto_sync_clients !== "boolean")
      throw new Error("客户端自动同步设置无效");
    if (
      next.mcp_token_rotation !== "on_app_start" &&
      next.mcp_token_rotation !== "manual"
    )
      throw new Error("Token 更新策略无效");
    if (typeof next.close_to_tray !== "boolean")
      throw new Error("关闭窗口设置无效");
    if (
      ![
        next.deletion_protection,
        next.remote_read_only,
        next.approval_mode,
      ].every((value) => typeof value === "boolean")
    )
      throw new Error("安全设置无效");
    if (
      next.command_policy != null &&
      (Object.keys(next.command_policy).some(
        (key) => !(key in defaultCommandPolicy),
      ) ||
        (["exec_disabled"] as const).some(
          (key) => typeof next.command_policy![key] !== "boolean",
        ))
    )
      throw new Error("命令权限设置无效");
    if (
      !next.advanced_mcp_tools ||
      typeof next.advanced_mcp_tools.terminal !== "boolean" ||
      typeof next.advanced_mcp_tools.port_forward !== "boolean" ||
      typeof next.advanced_mcp_tools.server_notes !== "boolean"
    )
      throw new Error("高级 MCP 工具设置无效");
    if (
      !next.ai_approval ||
      typeof next.ai_approval.enabled !== "boolean" ||
      typeof next.ai_approval.base_url !== "string" ||
      typeof next.ai_approval.model !== "string" ||
      !validAiRequestParams(next.ai_approval)
    )
      throw new Error("AI 审批设置无效");
    if (
      next.command_policy &&
      (!validProtectedCommandRules(
        next.command_policy.protected_commands ?? [],
      ) ||
        !Array.isArray(next.command_policy.disabled_builtin_rules) ||
        (next.command_policy.legacy_whitelist != null &&
          !validCommandRules(next.command_policy.legacy_whitelist)))
    )
      throw new Error("命令名单或执行范围无效");
    for (const key of Object.keys(ranges) as (keyof typeof ranges)[]) {
      if (
        !Number.isInteger(next[key]) ||
        next[key] < ranges[key][0] ||
        next[key] > ranges[key][1]
      )
        throw new Error("设置值超出范围");
    }
    demoSettings = { ...next };
    return structuredClone(demoSettings) as T;
  }
  if (command === "gpu_status") {
    const id = String(args.id ?? "");
    const server = demo.servers.find((s) => s.id === id);
    if (!server) throw new Error("服务器不存在");
    if (!server.enabled) throw new Error("服务器已停用");
    demoGpuTick += 1;
    const count = server.id === "demo-3" ? 4 : 8;
    const total = 49140;
    const base = [92, 48, 78, 33, 12, 64, 18, 71];
    const gpus = Array.from({ length: count }, (_, index) => {
      const ratio = Math.max(
        0.03,
        Math.min(
          0.98,
          base[index % base.length] / 100 +
            Math.sin(demoGpuTick * 0.6 + index) * 0.03,
        ),
      );
      return {
        index,
        uuid: `GPU-demo-${index}`,
        name: server.id === "demo-3" ? "NVIDIA L20" : "NVIDIA RTX A6000",
        memory_total_mib: total,
        memory_used_mib: Math.round(total * ratio),
        utilization_percent: Math.round(ratio * 100),
        temperature_c: 38 + index * 3,
      };
    });
    return {
      server_id: id,
      status: "ok",
      gpus,
      updated_at: new Date().toISOString(),
      error: null,
    } as T;
  }
  if (command === "snapshot")
    return structuredClone({ ...demo, audits: [] }) as T;
  if (command === "audit_page" || command === "export_audits") {
    const query = args.query as AuditQuery;
    const upper = query.upper ?? demo.audits.length;
    const entries = demo.audits
      .slice(0, upper)
      .reverse()
      .filter(
        (a) =>
          (query.category === "all" ||
            (query.category === "mcp" && a.source === "mcp") ||
            (query.category === "failed" &&
              (a.outcome ?? (a.success ? "success" : "failed")) === "failed") ||
            (query.category === "error" &&
              (a.outcome ?? (a.success ? "success" : "failed")) === "failed") ||
            (query.category === "nonzero" && a.outcome === "nonzero_exit") ||
            (query.category === "security" &&
              (a.kind.startsWith("security_") ||
                a.outcome === "action_required" ||
                a.outcome === "rejected")) ||
            (query.category === "exec" && a.kind === "exec") ||
            (query.category === "files" &&
              [
                "list_files",
                "read_file",
                "write_file",
                "edit_file",
                "remove_path",
                "mkdir",
                "remove",
                "rename",
                "upload",
                "download",
                "upload_file",
                "download_file",
              ].includes(a.kind))) &&
          (!query.start_time ||
            Date.parse(a.time) >= Date.parse(query.start_time)) &&
          (!query.end_time ||
            Date.parse(a.time) < Date.parse(query.end_time)) &&
          (a.server_name + " " + a.detail + " " + a.kind)
            .toLowerCase()
            .includes(query.search.toLowerCase()),
      );
    if (command === "export_audits") {
      const save = await chooseBrowserSave("操作记录.json");
      if (!save) return false as T;
      await save(
        new Blob([JSON.stringify(entries, null, 2)], {
          type: "application/json",
        }),
      );
      return true as T;
    }
    return {
      entries: entries
        .slice(query.offset, query.offset + query.limit)
        .map(({ response: _response, ...entry }) => entry),
      total: entries.length,
      upper,
    } as T;
  }
  if (command === "audit_details") {
    const entry = demo.audits.find((entry) => entry.id === args.id);
    if (!entry) throw new Error("记录不存在");
    return structuredClone(entry) as T;
  }
  if (command === "save_server") {
    const s = { ...(args.server as Server) };
    if (!s.id) s.id = shortId();
    const i = demo.servers.findIndex((v) => v.id === s.id);
    const old = demo.servers[i];
    const same =
      old &&
      old.host === s.host &&
      old.port === s.port &&
      old.username === s.username;
    s.login_path = same ? old.login_path : null;
    s.login_path_synced_at = same ? old.login_path_synced_at : null;
    const pathUpdate = args.loginPathUpdate as LoginPathUpdate | undefined;
    if (pathUpdate && (!old || same)) {
      if (
        pathUpdate.value != null &&
        (pathUpdate.value.includes("\0") ||
          new TextEncoder().encode(pathUpdate.value).length > 65536)
      )
        throw new Error("PATH 不能包含 NUL 或超过 65536 字节");
      s.login_path = pathUpdate.value;
      s.login_path_synced_at = null;
    }
    const identityChanged =
      !!old &&
      (!same || (old.jump_server_id ?? null) !== (s.jump_server_id ?? null));
    const notesUpdate =
      (args.notesUpdate as string | undefined) ??
      (identityChanged ? "" : undefined);
    if (notesUpdate !== undefined) {
      if (
        Array.from(notesUpdate).length > MAX_SERVER_NOTES_CHARS ||
        notesUpdate.includes("\0")
      )
        throw new Error(
          `备注不能超过 ${MAX_SERVER_NOTES_CHARS} 字符或包含 NUL`,
        );
      if (
        old &&
        (old.notes_updated_at ?? null) !== (s.notes_updated_at ?? null)
      )
        throw new Error("备注已被其他客户端修改，请刷新后重试");
      s.notes = notesUpdate;
      s.notes_updated_at =
        notesUpdate === old?.notes
          ? (old?.notes_updated_at ?? null)
          : notesUpdate
            ? new Date().toISOString()
            : null;
    } else {
      s.notes = old?.notes ?? "";
      s.notes_updated_at = old?.notes_updated_at ?? null;
    }
    if (i < 0) demo.servers.push(s);
    else demo.servers[i] = s;
    return s as T;
  }
  if (command === "route_impact")
    return {
      server_id: args.id,
      dependent_servers: [],
      terminals: 0,
      tunnels: 0,
      sessions: 0,
      transfers: 0,
    } as T;
  if (command === "remove_server") {
    demo.servers = demo.servers.filter((s) => s.id !== args.id);
    return undefined as T;
  }
  if (command === "sync_login_path")
    throw new Error("同步登录 PATH 需要在桌面应用中连接远端服务器。");
  if (command === "probe_host")
    return "SHA256:BrowserDemoFingerprintForPreviewOnly" as T;
  if (command === "mcp_status") return { ...demo.mcp } as T;
  if (command === "start_mcp" || command === "stop_mcp")
    throw new Error(
      "MCP 服务需要在 Tauri 桌面应用中启动，浏览器只提供界面演示。",
    );
  if (command === "rotate_mcp_token")
    throw new Error("更新 Token 需要在 Tauri 桌面应用中使用。");
  if (command.startsWith("update_"))
    throw new Error("自动更新需要在桌面应用中使用。");
  throw new Error("未知操作");
}
function resolveDemoPath(root: string, path: string): string {
  if (
    !path ||
    path.length > 8192 ||
    path.includes("\0") ||
    path.includes("\\") ||
    path.split("/").includes("..")
  )
    throw new Error("路径无效：不能为空或包含 ..、NUL 或反斜杠");
  if (!path.startsWith("/") && path.startsWith("~"))
    throw new Error("不支持 ~ 主目录展开");
  const parts: string[] = [];
  for (const part of [
    ...(path.startsWith("/") ? [] : root.split("/")),
    ...path.split("/"),
  ]) {
    if (!part || part === ".") continue;
    parts.push(part);
  }
  return "/" + parts.join("/");
}
export async function operate<T = Record<string, unknown>>(
  op: Operation,
): Promise<T> {
  if (desktop) return api<T>("operate", { op });
  const server = demo.servers.find((s) => s.id === op.server_id);
  if (!server?.enabled) throw new Error("服务器已停用或不存在");
  const p = resolveDemoPath(server.root, op.path || ".");
  const sensitive = [
    "write_file",
    "edit_file",
    "upload",
    "mkdir",
    "rename",
    "remove_path",
    "exec",
    "terminal_open",
    "terminal_write",
  ].includes(op.kind);
  if (demoSettings.remote_read_only && sensitive)
    throw new Error("只读保护已开启");
  if (demoSettings.deletion_protection && op.kind === "remove_path")
    throw new Error("删除保护已开启，请在设置中关闭后再删除");

  let result: unknown = {};
  switch (op.kind) {
    case "test":
      result = { connected: true };
      break;
    case "list_files": {
      if (p !== "/" && files[p] !== null) throw new Error("目录不存在");
      const prefix = p === "/" ? "/" : p + "/";
      const entries: FileEntry[] = Object.entries(files)
        .filter(
          ([k]) =>
            k.startsWith(prefix) && !k.slice(prefix.length).includes("/"),
        )
        .map(([k, v]) => ({
          name: k.slice(prefix.length),
          path: k,
          is_dir: v === null,
          size: v?.length || 4096,
          modified: Math.floor(now / 1000),
          permissions: v === null ? "755" : "644",
        }));
      entries.sort(
        (a, b) =>
          Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name),
      );
      result = { path: p, entries };
      break;
    }
    case "read_file":
      if (typeof files[p] !== "string") throw new Error("文件不存在");
      if (op.file_request?.type === "preview") {
        const bytes = new TextEncoder().encode(files[p]);
        const limit =
          Math.min(20, demoSettings.download_limit_mib || 256) * 1024 * 1024;
        const prefix = bytes.subarray(0, limit);
        let end = prefix.length;

        if (bytes.length > limit) {
          while (end > 0 && (bytes[end] & 0xc0) === 0x80) end--;
        }
        result = {
          kind: "text",
          content: new TextDecoder().decode(prefix.subarray(0, end)),
          bytes: bytes.length,
          truncated: bytes.length > limit,
          preview_limit_bytes: limit,
        };
      } else result = { content: files[p] };
      break;
    case "write_file":
      files[p] = op.content || "";
      result = { written: op.content?.length };
      break;
    case "upload":
      files[p] = new TextDecoder().decode(
        Uint8Array.from(atob(op.content || ""), (c) => c.charCodeAt(0)),
      );
      break;
    case "mkdir":
      if (p in files) throw new Error("目录已存在");
      files[p] = null;
      break;
    case "remove_path": {
      const request =
        op.file_request?.type === "remove" ? op.file_request : null;
      if (!request) throw new Error("删除请求缺少参数");
      const targets = Object.keys(files).filter(
        (k) => k === p || k.startsWith(p + "/"),
      );
      if (!targets.length) {
        if (request.missing_ok) break;
        throw new Error("路径不存在");
      }
      if (!request.recursive && targets.length > 1)
        throw new Error("目录非空，请递归删除");
      for (const key of targets) delete files[key];
      break;
    }
    case "rename": {
      const target = resolveDemoPath(server.root, op.target!);
      if (target in files) throw new Error("目标已存在");
      for (const k of Object.keys(files))
        if (k === p || k.startsWith(p + "/")) {
          files[target + k.slice(p.length)] = files[k];
          delete files[k];
        }
      break;
    }
    case "download":
      result = {
        base64: btoa(
          String.fromCharCode(...new TextEncoder().encode(files[p] || "")),
        ),
      };
      break;
    case "exec":
      result = {
        output:
          "[浏览器演示] " +
          op.command +
          "\n\n此处不执行或校验真实命令；桌面端会按命令权限检查后通过 SSH 执行。\n",
        exit_code: 0,
      };
      break;
    case "terminal_open": {
      const id = shortId();
      const terminal: Session = {
        id,
        server_id: server.id,
        name: server.name + " · 终端",
        created_at: new Date().toISOString(),
        alive: true,
        state: "running",
      };
      demo.terminals.push(terminal);
      result = { session_id: id, terminal };
      break;
    }
    case "terminal_read":
      result = {
        stdout: op.cursor
          ? ""
          : "\r\nRemote SSH Brige - browser preview\r\nPermission-controlled SSH access for AI agents over MCP.\r\nUse the desktop app for a real SSH shell.\r\n\r\n$ ",
        cursor: 1,
        alive: true,
        state: "running",
        truncated: false,
        has_more: false,
      };
      break;
    case "terminal_write":
    case "terminal_resize":
      break;
    case "terminal_close":
      demo.terminals = demo.terminals.filter((s) => s.id !== op.session_id);
      result = { closed: true, state: "closed" };
      break;
    default:
      throw new Error("操作不受支持");
  }
  if (!["terminal_read", "terminal_resize"].includes(op.kind))
    demo.audits.push({
      id: shortId(),
      time: new Date().toISOString(),
      server_id: server.id,
      server_name: server.name,
      source: "desktop",
      kind: op.kind,
      detail: op.command || p,
      success: true,
      duration_ms: 32,
      summary: "演示操作",
      response: {
        data:
          op.kind === "read_file"
            ? { message: "读取完成，文件正文不写入操作记录" }
            : op.kind === "download"
              ? { message: "下载完成" }
              : (result as Record<string, unknown>),
        truncated: false,
      },
    });
  return result as T;
}
