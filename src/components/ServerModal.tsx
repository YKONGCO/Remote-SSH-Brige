import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "./ui/select";
import { Tabs, TabsList, TabsTrigger } from "./ui/tabs";
import { EnvironmentGroup } from "./EnvironmentGroup";
import { Checkbox } from "./ui/checkbox";
import { ModalFrame, DialogTitle } from "./ModalFrame";
import { Input } from "./ui/input";
import { Textarea } from "./ui/textarea";
import { Button } from "./ui/button";
import { useEffect, useState } from "react";
import {
  X,
  Server as ServerIcon,
  ShieldCheck,
  KeyRound,
  ArrowRight,
  Plus,
  Trash2,
  RefreshCw,
} from "lucide-react";
import {
  MAX_SERVER_NOTES_CHARS,
  type Server,
  type LoginPathUpdate,
} from "../types";
import { canUseAsJump, formatJumpPath, resolveJumpPath } from "../jump";
import {
  permissionGroups,
  selectedMcpPermissions,
  withMcpPermissions,
  permissionGroupState,
  togglePermissionGroup,
} from "../mcp-permissions";

import { api } from "../api";
import type { RuntimeSettings } from "../runtime-settings";

const serverColors = [
  { value: "blue", label: "雾蓝", swatch: "var(--direct-text)" },
  { value: "orange", label: "暖橙", swatch: "var(--warning-text)" },
  { value: "purple", label: "浅紫", swatch: "var(--stack-text)" },
  { value: "green", label: "松绿", swatch: "var(--route-text)" },
  { value: "cyan", label: "湖青", swatch: "var(--chart-1)" },
  { value: "rose", label: "玫红", swatch: "var(--chart-2)" },
  { value: "red", label: "珊瑚红", swatch: "var(--danger-text)" },
  { value: "gray", label: "岩灰", swatch: "var(--text-2)" },
];

export function ServerModal({
  initial,
  groups = [],
  servers = [],
  onClose,
  onSave,
  onOpenSettings,
  onPathSynced,
}: {
  onPathSynced?: () => void;
  onOpenSettings?: () => void;
  initial: Server;
  groups?: string[];
  servers?: Server[];
  onClose: () => void;
  onSave: (
    s: Server,
    secret: string,
    loginPathUpdate?: LoginPathUpdate,
    notesUpdate?: string,
  ) => Promise<void>;
}) {
  const [server, setServer] = useState(initial),
    [secret, setSecret] = useState(""),
    [saving, setSaving] = useState(false),
    [syncing, setSyncing] = useState(false),
    [pathBaseline, setPathBaseline] = useState(initial.login_path ?? null),
    [error, setError] = useState("");
  const busy = saving || syncing;
  const [pathRows, setPathRows] = useState(() =>
    initial.login_path == null
      ? []
      : initial.login_path.split(":").map((value) => ({
          id: crypto.randomUUID(),
          value,
          added: false,
        })),
  );
  const set = (key: keyof Server, value: unknown) =>
    setServer((s) => ({ ...s, [key]: value }));
  const [deletionProtection, setDeletionProtection] = useState<boolean | null>(
    null,
  );
  const [settingsError, setSettingsError] = useState("");
  const previewTarget: Server = {
    ...server,
    id: initial.id || "__new__",
  };
  const previewServers = servers.some((s) => s.id === previewTarget.id)
    ? servers.map((s) => (s.id === previewTarget.id ? previewTarget : s))
    : [...servers, previewTarget];
  const resolvedPath = resolveJumpPath(previewServers, previewTarget);
  const useJump = Boolean(server.jump_server_id);
  useEffect(() => {
    let active = true;
    api<RuntimeSettings>("runtime_settings")
      .then((settings) => {
        if (active) setDeletionProtection(settings.deletion_protection);
      })
      .catch(() => {
        if (active)
          setSettingsError("无法读取删除保护设置，请关闭窗口后重试。");
      });
    return () => {
      active = false;
    };
  }, []);
  const selectedPermissions = selectedMcpPermissions(server);
  const savedRows = pathRows.filter((row) => !row.added || row.value !== "");
  const loginPath = savedRows.length
    ? savedRows.map((row) => row.value).join(":")
    : null;
  const pathChanged = loginPath !== pathBaseline;
  const identityChanged =
    !!initial.id &&
    (server.host.trim() !== initial.host ||
      server.port !== initial.port ||
      server.username !== initial.username ||
      (server.jump_server_id ?? null) !== (initial.jump_server_id ?? null));
  const notes = server.notes ?? "";
  const noteChars = Array.from(notes).length;
  const notesChanged = notes !== (initial.notes ?? "");
  const notesTooLong = noteChars > MAX_SERVER_NOTES_CHARS;
  const mcpEnabled = server.mcp_enabled !== false;
  const connectionChanged =
    identityChanged ||
    server.auth !== initial.auth ||
    server.key_path !== initial.key_path ||
    !!secret;
  const canSync =
    !!initial.id &&
    !!initial.fingerprint &&
    server.enabled &&
    !connectionChanged;
  const syncPath = async () => {
    if (busy || !canSync) return;
    setSyncing(true);
    setError("");
    try {
      const synced = await api<Server>("sync_login_path", { id: initial.id });
      setPathRows(
        synced.login_path == null
          ? []
          : synced.login_path.split(":").map((value) => ({
              id: crypto.randomUUID(),
              value,
              added: false,
            })),
      );
      setPathBaseline(synced.login_path ?? null);
      setServer((current) => ({
        ...current,
        login_path: synced.login_path,
        login_path_synced_at: synced.login_path_synced_at,
      }));
      onPathSynced?.();
    } catch (error) {
      setError(String(error));
    } finally {
      setSyncing(false);
    }
  };
  return (
    <ModalFrame
      onClose={() => {
        if (!busy) onClose();
      }}
      className="server-modal"
    >
      <form
        className="modal-form"
        onSubmit={async (e) => {
          e.preventDefault();
          if (busy) return;
          if (notesTooLong) {
            setError(`备注最多 ${MAX_SERVER_NOTES_CHARS} 字符`);
            return;
          }
          setSaving(true);
          setError("");
          try {
            await onSave(
              withMcpPermissions(
                { ...server, login_path: loginPath },
                selectedPermissions,
              ),
              secret,
              pathChanged ? { value: loginPath } : undefined,
              notesChanged || identityChanged
                ? notesChanged
                  ? notes
                  : ""
                : undefined,
            );
            onClose();
          } catch (e) {
            setError(String(e));
          } finally {
            setSaving(false);
          }
        }}
      >
        <div className="modal-head">
          <div className="heading-icon">
            <ServerIcon size={21} />
          </div>
          <div>
            <DialogTitle asChild>
              <h2>{server.id ? "编辑服务器" : "添加服务器"}</h2>
            </DialogTitle>
          </div>
          <Button
            variant="ghost"
            size="icon"
            type="button"
            className="icon-btn"
            onClick={onClose}
            aria-label="关闭"
            disabled={busy}
          >
            <X size={20} />
          </Button>
        </div>
        <div className="modal-body">
          <div className="section-label">基本信息</div>
          <div className="form-grid">
            <label>
              服务器名称
              <Input
                required
                placeholder="例如：生产服务器"
                value={server.name}
                onChange={(e) => set("name", e.target.value)}
              />
            </label>
            <label>
              环境分组
              <EnvironmentGroup
                value={server.group}
                groups={groups}
                onChange={(value) => set("group", value)}
              />
            </label>
            <label>
              主机地址
              <Input
                required
                placeholder="IP 地址或域名"
                value={server.host}
                onChange={(e) => set("host", e.target.value)}
              />
            </label>
            <label>
              SSH 端口
              <Input
                required
                type="number"
                min="1"
                max="65535"
                value={server.port}
                onChange={(e) => set("port", +e.target.value)}
              />
            </label>
            <label>
              标识颜色
              <Select
                value={server.color}
                onValueChange={(value) => set("color", value)}
              >
                <SelectTrigger aria-label="标识颜色">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {serverColors.map((color) => (
                    <SelectItem key={color.value} value={color.value}>
                      <span className="server-color-option">
                        <span
                          className="server-color-swatch"
                          style={{ backgroundColor: color.swatch }}
                          aria-hidden="true"
                        />
                        {color.label}
                      </span>
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </label>
          </div>
          <div className="server-notes-editor">
            <div className="server-notes-header">
              <label htmlFor="server-notes">备注</label>
              {server.notes_updated_at && (
                <time
                  dateTime={server.notes_updated_at}
                  title={new Date(server.notes_updated_at).toLocaleString()}
                >
                  更新于 {new Date(server.notes_updated_at).toLocaleString()}
                </time>
              )}
            </div>
            <Textarea
              id="server-notes"
              aria-label="服务器备注"
              className="server-notes-input"
              rows={4}
              spellCheck={false}
              placeholder="记录后台任务、PID、端口、日志路径等；仅作为上下文，不会被执行。"
              value={notes}
              onChange={(e) => set("notes", e.target.value)}
            />
            <div className="server-notes-footer">
              {notesChanged && (
                <span className="field-help">备注已修改，保存后生效</span>
              )}
              {identityChanged && !notesChanged && notes && (
                <span className="field-help">连接信息变更后旧备注将被清空</span>
              )}
              <span
                className={
                  notesTooLong
                    ? "server-notes-count over-limit"
                    : "server-notes-count"
                }
              >
                {noteChars}/{MAX_SERVER_NOTES_CHARS}
              </span>
            </div>
          </div>
          <div className="section-label">
            <ServerIcon size={14} />
            连接方式
          </div>
          <div className="form-grid">
            <label>
              连接模式
              <Select
                value={useJump ? "jump" : "direct"}
                onValueChange={(value) =>
                  set(
                    "jump_server_id",
                    value === "jump"
                      ? (servers.find(
                          (candidate) =>
                            canUseAsJump(servers, candidate, previewTarget.id)
                              .ok,
                        )?.id ?? null)
                      : null,
                  )
                }
              >
                <SelectTrigger aria-label="连接模式">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="direct">直接连接</SelectItem>
                  <SelectItem value="jump">通过跳板机</SelectItem>
                </SelectContent>
              </Select>
            </label>
            {useJump && (
              <label>
                上游跳板机
                <Select
                  value={server.jump_server_id ?? ""}
                  onValueChange={(value) => set("jump_server_id", value)}
                >
                  <SelectTrigger aria-label="上游跳板机">
                    <SelectValue placeholder="选择跳板机" />
                  </SelectTrigger>
                  <SelectContent>
                    {servers.map((candidate) => {
                      const check = canUseAsJump(
                        servers,
                        candidate,
                        previewTarget.id,
                      );
                      return (
                        <SelectItem
                          key={candidate.id}
                          value={candidate.id}
                          disabled={!check.ok}
                        >
                          {candidate.name} · {candidate.host}
                          {candidate.group ? ` · ${candidate.group}` : ""}
                          {check.ok ? "" : `（${check.reason}）`}
                        </SelectItem>
                      );
                    })}
                  </SelectContent>
                </Select>
              </label>
            )}
          </div>
          {useJump && (
            <div className="jump-path-preview">
              <ArrowRight size={14} />
              <span>
                {resolvedPath
                  ? formatJumpPath(previewServers, previewTarget)
                  : "连接路径无效：请选择有效的跳板机"}
              </span>
              {!!initial.id &&
                initial.jump_server_id !== server.jump_server_id && (
                  <span className="jump-path-note">
                    连接路径变更后需要重新验证主机指纹
                  </span>
                )}
            </div>
          )}
          <div className="section-label">
            <KeyRound size={14} />
            身份认证
          </div>
          <Tabs
            value={server.auth}
            onValueChange={(value) => {
              set("auth", value);
              setSecret("");
            }}
          >
            <TabsList className="auth-tabs h-10 w-full" aria-label="认证方式">
              <TabsTrigger value="key">SSH 私钥</TabsTrigger>
              <TabsTrigger value="password">账户密码</TabsTrigger>
              <TabsTrigger value="agent">代理认证</TabsTrigger>
            </TabsList>
          </Tabs>
          <label>
            登录账号
            <Input
              required
              name="username"
              autoComplete="username"
              placeholder="请输入服务器登录账号，例如 root 或 ubuntu"
              value={server.username}
              onChange={(e) => set("username", e.target.value)}
            />
          </label>
          {server.auth === "key" && (
            <label>
              本地私钥路径
              <Input
                required
                placeholder="C:\Users\you\.ssh\id_ed25519"
                value={server.key_path}
                onChange={(e) => set("key_path", e.target.value)}
              />
            </label>
          )}
          {server.auth !== "agent" && (
            <label>
              {server.auth === "key" ? "私钥口令（可选）" : "登录密码"}
              <Input
                type="password"
                name="password"
                required={
                  server.auth === "password" &&
                  (!server.id || initial.auth !== "password")
                }
                autoComplete="new-password"
                placeholder={
                  server.id && initial.auth === server.auth
                    ? "留空保留已保存的凭据"
                    : server.auth === "password"
                      ? "请输入服务器登录密码"
                      : "私钥有口令时请填写，无口令可留空"
                }
                value={secret}
                onChange={(e) => setSecret(e.target.value)}
              />
            </label>
          )}
          <div className="section-label">
            <ShieldCheck size={14} />
            MCP 访问权限
          </div>
          <label className="mcp-access-toggle">
            <Checkbox
              checked={mcpEnabled}
              disabled={busy}
              onCheckedChange={(checked) =>
                set("mcp_enabled", checked === true)
              }
            />
            允许 MCP 访问此服务器
          </label>
          <label>
            文件访问根目录
            <Input
              required
              value={server.root}
              onChange={(e) => set("root", e.target.value)}
            />
          </label>
          <div className="mcp-permission-groups">
            <fieldset disabled={!mcpEnabled || busy}>
              <legend>MCP 操作权限</legend>
              <div className="permission-group-content permission-categories">
                <button
                  type="button"
                  className="permission-select-all"
                  disabled={!mcpEnabled || busy}
                  onClick={() =>
                    setServer((current) => {
                      const available = permissionGroups.filter(
                        (group) =>
                          group.id !== "delete" || deletionProtection === false,
                      );
                      const allSelected = available.every(
                        (group) =>
                          permissionGroupState(
                            selectedMcpPermissions(current),
                            group,
                          ) === true,
                      );
                      return available.reduce(
                        (next, group) =>
                          togglePermissionGroup(next, group, !allSelected),
                        current,
                      );
                    })
                  }
                >
                  {permissionGroups
                    .filter(
                      (group) =>
                        group.id !== "delete" || deletionProtection === false,
                    )
                    .every(
                      (group) =>
                        permissionGroupState(selectedPermissions, group) ===
                        true,
                    )
                    ? "取消全选"
                    : "全选"}
                </button>
                <div className="permissions">
                  {permissionGroups.map((group) => {
                    const state = permissionGroupState(
                      selectedPermissions,
                      group,
                    );
                    const protectedDelete =
                      group.id === "delete" && deletionProtection !== false;
                    return (
                      <div key={group.id} className="permission-option">
                        <label title={group.description}>
                          <Checkbox
                            aria-label={group.title}
                            checked={state}
                            disabled={!mcpEnabled || busy || protectedDelete}
                            onCheckedChange={(checked) =>
                              setServer((current) =>
                                togglePermissionGroup(
                                  current,
                                  group,
                                  checked === true,
                                ),
                              )
                            }
                          />
                          <span className="permission-option-text">
                            <span>{group.title}</span>
                            {state === "indeterminate" && (
                              <span className="field-help">部分授权</span>
                            )}
                            {protectedDelete && (
                              <span className="field-help">
                                {deletionProtection === null
                                  ? "删除保护状态未就绪"
                                  : (state ? "已授权，" : "") +
                                    "受全局删除保护限制"}
                              </span>
                            )}
                          </span>
                        </label>
                      </div>
                    );
                  })}
                </div>
                {deletionProtection && onOpenSettings && (
                  <button
                    type="button"
                    className="text-btn"
                    onClick={onOpenSettings}
                  >
                    前往删除保护设置
                  </button>
                )}
                {settingsError && (
                  <p role="alert" className="error-inline">
                    {settingsError}
                  </p>
                )}
              </div>
            </fieldset>
          </div>
          <section className="server-path-editor">
            <div className="server-path-header">
              <div className="server-path-title">PATH 目录</div>
              <div className="flex items-center gap-1">
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  disabled={busy || !canSync}
                  title={
                    connectionChanged
                      ? "连接信息已修改，请先保存后同步"
                      : "使用已保存的连接信息同步 PATH，立即生效并替换当前目录列表"
                  }
                  onClick={() => void syncPath()}
                >
                  <RefreshCw
                    size={14}
                    className={syncing ? "spinning" : undefined}
                  />
                  {syncing ? "正在同步…" : "同步PATH"}
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  disabled={busy || identityChanged}
                  onClick={() =>
                    setPathRows((rows) => [
                      ...rows,
                      { id: crypto.randomUUID(), value: "", added: true },
                    ])
                  }
                >
                  <Plus size={14} />
                  添加目录
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  aria-label="清空 PATH"
                  title="清空 PATH"
                  disabled={busy || identityChanged || pathRows.length === 0}
                  onClick={() => setPathRows([])}
                >
                  <Trash2 size={14} />
                </Button>
              </div>
            </div>
            <div
              className="server-path-list"
              role="group"
              aria-label="PATH 目录"
            >
              {pathRows.length === 0 && (
                <p className="server-path-empty">暂无 PATH 目录</p>
              )}
              {pathRows.map((row, index) => (
                <div className="server-path-row" key={row.id}>
                  <Input
                    className="min-w-0 flex-1 font-mono"
                    aria-label={"PATH 目录 " + (index + 1)}
                    spellCheck={false}
                    disabled={busy || identityChanged}
                    placeholder={
                      row.added ? "/opt/venv/bin" : "当前目录（空路径项）"
                    }
                    value={row.value}
                    pattern="[^:]*"
                    title="每行填写一个目录"
                    onChange={(e) =>
                      setPathRows((rows) =>
                        rows.map((item) =>
                          item.id === row.id
                            ? { ...item, value: e.target.value }
                            : item,
                        ),
                      )
                    }
                  />
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    aria-label={"删除 PATH 目录 " + (index + 1)}
                    disabled={busy || identityChanged}
                    onClick={() =>
                      setPathRows((rows) =>
                        rows.filter((item) => item.id !== row.id),
                      )
                    }
                  >
                    <Trash2 size={14} />
                  </Button>
                </div>
              ))}
            </div>
          </section>
          {error && (
            <div role="alert" className="error-inline">
              {error}
            </div>
          )}
        </div>
        <div className="modal-foot">
          <Button
            variant="outline"
            size="sm"
            type="button"
            className="btn"
            onClick={onClose}
            disabled={busy}
          >
            取消
          </Button>
          <Button
            variant="default"
            size="sm"
            className="btn primary"
            disabled={busy}
          >
            {saving ? "正在保存…" : "保存服务器"}
            <ArrowRight size={15} />
          </Button>
        </div>
      </form>
    </ModalFrame>
  );
}
