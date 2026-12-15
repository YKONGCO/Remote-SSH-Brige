import { api, desktop } from "../api";
import type {
  CommandPolicy,
  McpTokenRotation,
  McpToolMode,
  RuntimeSettings,
  NumericRuntimeSetting,
} from "../runtime-settings";
import type { UpdateStatus } from "../types";
import {
  checkForUpdate,
  discardUpdate,
  installUpdate,
  type UpdateInfo,
  type UpdateProgress,
} from "../updater";
import {
  defaultTransferSettings,
  defaultAdvancedMcpTools,
  defaultAiApprovalSettings,
  effectiveCommandPolicy,
  validProtectedCommandRules,
  parseProtectedCommandRules,
  MAX_COMMAND_RULES,
  RUNTIME_SETTINGS_CHANGED,
  type BuiltinRule,
} from "../runtime-settings";
import {
  X,
  RotateCcw,
  Check,
  ShieldBan,
  FolderOpen,
  ShieldAlert,
  ShieldCheck,
  ChevronRight,
  Download,
  Settings2,
} from "lucide-react";
import { ModalFrame, ModalHeader, ModalBody, ModalFooter } from "./ModalFrame";
import { AiApprovalDialog } from "./AiApprovalDialog";
import { Button } from "./ui/button";
import { Textarea } from "./ui/textarea";
import { SelectField } from "./SelectField";
import { TransferLimitField } from "./TransferLimitField";
import { useEffect, useRef, useState, type ReactNode } from "react";
import appPackage from "../../package.json";
import {
  defaults,
  savePreferences,
  usePreferences,
  type Preferences,
} from "../preferences";

function Row({
  title,
  description,
  children,
}: {
  title: string;
  description: string;
  children: ReactNode;
}) {
  return (
    <div className="setting-row">
      <div>
        <strong>{title}</strong>
        <p>{description}</p>
      </div>
      {children}
    </div>
  );
}
export function Settings({
  initialRuntime,
}: {
  initialRuntime?: RuntimeSettings | null;
} = {}) {
  const preferences = usePreferences();
  const [error, setError] = useState("");
  const [runtime, setRuntime] = useState<RuntimeSettings | null>(
    initialRuntime ?? null,
  );
  const [saving, setSaving] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const loadRequest = useRef(0);
  const [listsOpen, setListsOpen] = useState(false);
  const [rootsEditor, setRootsEditor] = useState<
    "local_upload_roots" | "local_download_roots" | null
  >(null);
  const [rootsDraft, setRootsDraft] = useState("");
  const [pickingDirectories, setPickingDirectories] = useState(false);
  const [protectedDraft, setProtectedDraft] = useState("");
  const [builtinRules, setBuiltinRules] = useState<BuiltinRule[]>([]);
  const [disabledDraft, setDisabledDraft] = useState<string[]>([]);
  const [confirmDisableOpen, setConfirmDisableOpen] = useState(false);
  const [aiDialogOpen, setAiDialogOpen] = useState(false);
  const [aiEnableOnSave, setAiEnableOnSave] = useState(false);
  const [aiDialogKey, setAiDialogKey] = useState(false);
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [updateDialogOpen, setUpdateDialogOpen] = useState(false);
  const [updateNotice, setUpdateNotice] = useState("");
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const [updateError, setUpdateError] = useState("");
  const [updateProgress, setUpdateProgress] = useState<UpdateProgress | null>(
    null,
  );
  const [confirmMcpUpdate, setConfirmMcpUpdate] = useState(false);
  const updatePrepared = useRef(false);
  const installingRef = useRef(false);
  const policy = runtime ? effectiveCommandPolicy(runtime) : undefined;
  const aiApproval = {
    ...defaultAiApprovalSettings,
    ...runtime?.ai_approval,
  };
  const disabledBuiltin = new Set(disabledDraft);
  const enabledBuiltinCount = builtinRules.filter(
    (rule) => !disabledBuiltin.has(rule.id),
  ).length;
  const ruleLabel = (rule: BuiltinRule) =>
    rule.arguments?.length
      ? `${rule.command} ${rule.arguments.join(" / ")}`
      : rule.command;
  async function saveRules() {
    const protected_commands = parseProtectedCommandRules(protectedDraft);
    if (!validProtectedCommandRules(protected_commands)) {
      setError(
        `最多 ${MAX_COMMAND_RULES} 条，每行填写命令名或绝对路径，可带固定参数。不支持通配符和 Shell 语法。`,
      );
      return;
    }
    const known = new Set(builtinRules.map((rule) => rule.id));
    const disabled_builtin_rules = disabledDraft.filter((id) => known.has(id));
    if (
      await updateCommand({
        protected_commands,
        disabled_builtin_rules,
      })
    ) {
      setListsOpen(false);
      setConfirmDisableOpen(false);
      setError("");
    }
  }
  useEffect(() => {
    installingRef.current = installingUpdate;
  }, [installingUpdate]);
  useEffect(
    () => () => {
      if (installingRef.current) return;
      if (updatePrepared.current) {
        void api<UpdateStatus>("update_cancel").catch(() => {});
      }
      void discardUpdate();
    },
    [],
  );
  async function pickDirectories() {
    if (pickingDirectories || saving) return;
    setPickingDirectories(true);
    setError("");
    try {
      const selected = await api<string[]>("pick_local_directories");
      if (!selected.length) return;
      const paths = rootsDraft
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter(Boolean);
      const key = (path: string) => {
        const windows = /^[a-z]:[\\/]|^\\\\/i.test(path);
        const normalized = windows
          ? path.replaceAll("\\", "/").toLowerCase()
          : path;
        return normalized.replace(/\/+$/, "") || "/";
      };
      const seen = new Set(paths.map(key));
      for (const path of selected) {
        if (!seen.has(key(path))) {
          paths.push(path);
          seen.add(key(path));
        }
      }
      if (paths.length > 64) {
        setError("最多授权 64 个目录，请先移除部分目录。");
        return;
      }
      setRootsDraft(paths.join("\n"));
    } catch (e) {
      setError(String(e));
    } finally {
      setPickingDirectories(false);
    }
  }
  async function updateCommand(patch: Partial<CommandPolicy>) {
    if (!policy) return false;
    return updateRuntime("command_policy", { ...policy, ...patch });
  }
  async function openRules() {
    if (!policy || !runtime) return;
    setProtectedDraft(policy.protected_commands.join("\n"));
    setDisabledDraft(policy.disabled_builtin_rules ?? []);
    setListsOpen(true);
    setConfirmDisableOpen(false);
    setError("");
    try {
      const rules = await api<{ builtin: BuiltinRule[] }>("protected_rules");
      setBuiltinRules(rules.builtin);
    } catch (e) {
      setError(String(e));
    }
  }
  async function toggleAiApproval() {
    if (!runtime || saving) return;
    if (aiApproval.enabled) {
      await updateRuntime("ai_approval", { ...aiApproval, enabled: false });
      return;
    }
    let configured = false;
    try {
      configured = await api<boolean>("ai_approval_key_configured");
    } catch {
      configured = false;
    }
    if (configured) {
      await updateRuntime("ai_approval", { ...aiApproval, enabled: true });
      return;
    }
    setAiDialogKey(false);
    setAiEnableOnSave(true);
    setAiDialogOpen(true);
    setError("");
  }
  async function openAiDialog() {
    if (!runtime || saving) return;
    try {
      setAiDialogKey(await api<boolean>("ai_approval_key_configured"));
    } catch {
      setAiDialogKey(false);
    }
    setAiEnableOnSave(false);
    setAiDialogOpen(true);
    setError("");
  }
  async function loadRuntime() {
    const request = ++loadRequest.current;
    try {
      const settings = await api<RuntimeSettings>("runtime_settings");
      if (request !== loadRequest.current) return;
      setRuntime((current) =>
        current && JSON.stringify(current) === JSON.stringify(settings)
          ? current
          : settings,
      );
      setLoadFailed(false);
      setError("");
    } catch (e) {
      if (request !== loadRequest.current) return;
      setError(String(e));
      setLoadFailed(true);
    }
  }
  useEffect(() => {
    void loadRuntime();
    return () => {
      ++loadRequest.current;
    };
  }, []);
  async function updateRuntime<K extends keyof RuntimeSettings>(
    name: K,
    value: RuntimeSettings[K],
  ) {
    if (!runtime || saving) return false;
    ++loadRequest.current;
    const previous = runtime;
    const next = {
      ...runtime,
      command_policy: effectiveCommandPolicy(runtime),
      [name]: value,
    };
    setRuntime(next);
    setSaving(true);
    try {
      const saved = await api<RuntimeSettings>("save_runtime_settings", {
        settings: next,
      });
      setRuntime(saved);
      setLoadFailed(false);
      window.dispatchEvent(new Event(RUNTIME_SETTINGS_CHANGED));
      setError("");
      return true;
    } catch (e) {
      setRuntime(previous);
      setError(String(e));
      return false;
    } finally {
      setSaving(false);
    }
  }
  async function checkUpdates() {
    if (!desktop || checkingUpdate || installingUpdate) return;
    setCheckingUpdate(true);
    setUpdateError("");
    setUpdateNotice("");
    try {
      const info = await checkForUpdate();
      setUpdateInfo(info);
      if (info) {
        setUpdateDialogOpen(true);
      } else {
        setUpdateNotice("已是最新版本");
      }
    } catch (e) {
      setUpdateInfo(null);
      setUpdateError(String(e));
      setUpdateNotice("检查更新失败");
    } finally {
      setCheckingUpdate(false);
    }
  }
  async function installNow(stopMcp: boolean) {
    if (installingUpdate || !updateInfo) return;
    installingRef.current = true;
    updatePrepared.current = false;
    setConfirmMcpUpdate(false);
    setUpdateDialogOpen(true);
    setInstallingUpdate(true);
    setUpdateError("");
    setUpdateProgress(null);
    let mcpStopped = false;
    try {
      if (stopMcp) {
        await api<UpdateStatus>("update_stop_mcp");
        mcpStopped = true;
      } else {
        const status = await api<UpdateStatus>("update_begin_install");
        if (status.mcp_running) {
          throw new Error("MCP 服务仍在运行，更新未开始。");
        }
      }
      await installUpdate(setUpdateProgress);
    } catch (e) {
      installingRef.current = false;
      setUpdateNotice("更新失败");
      setUpdateError(String(e));
      setInstallingUpdate(false);
      setUpdateDialogOpen(true);
      try {
        await api<UpdateStatus>("update_failed", { restoreMcp: mcpStopped });
      } catch (restoreError) {
        setUpdateError(`${String(e)}\n${String(restoreError)}`);
      }
    }
  }
  async function startUpdate() {
    if (!desktop || !updateInfo || installingUpdate) return;
    setInstallingUpdate(true);
    setUpdateError("");
    setUpdateNotice("");
    try {
      const status = await api<UpdateStatus>("update_prepare");
      updatePrepared.current = true;
      if (status.mcp_running) {
        setUpdateDialogOpen(false);
        setConfirmMcpUpdate(true);
        setInstallingUpdate(false);
        return;
      }
      await installNow(false);
    } catch (e) {
      updatePrepared.current = false;
      setInstallingUpdate(false);
      setUpdateError(String(e));
      setUpdateNotice("更新准备失败");
      setUpdateDialogOpen(true);
      await api<UpdateStatus>("update_cancel").catch(() => {});
    }
  }
  async function cancelUpdate() {
    updatePrepared.current = false;
    setConfirmMcpUpdate(false);
    setUpdateNotice("已取消更新");
    setUpdateDialogOpen(Boolean(updateInfo));
    await api<UpdateStatus>("update_cancel").catch(() => {});
  }
  function closeUpdateDialog() {
    if (installingUpdate) return;
    setUpdateDialogOpen(false);
  }
  function openUpdateDialog() {
    if (updateInfo) setUpdateDialogOpen(true);
    else void checkUpdates();
  }
  function runtimeSelect(
    name: NumericRuntimeSetting,
    label: string,
    values: number[],
    unit: string,
  ) {
    const options = [
      ...new Set([...values, ...(runtime ? [runtime[name]] : [])]),
    ].sort((a, b) => a - b);
    return (
      <SelectField
        className="setting-select"
        aria-label={label}
        disabled={!runtime || saving}
        value={runtime ? String(runtime[name]) : ""}
        onValueChange={(value) => void updateRuntime(name, Number(value))}
      >
        {!runtime && (
          <option value="">{loadFailed ? "加载失败" : "加载中…"}</option>
        )}
        {options.map((n) => (
          <option key={n} value={n}>
            {n} {unit}
          </option>
        ))}
      </SelectField>
    );
  }
  function transferSelect(
    name: keyof typeof defaultTransferSettings,
    label: string,
    values: number[],
    unit: string,
  ) {
    const current = runtime?.transfers?.[name] ?? defaultTransferSettings[name];
    return (
      <SelectField
        className="setting-select"
        aria-label={label}
        disabled={!runtime || saving}
        value={String(current)}
        onValueChange={(value) =>
          void updateRuntime("transfers", {
            ...defaultTransferSettings,
            ...runtime?.transfers,
            [name]: Number(value),
          })
        }
      >
        {[...new Set([...values, current])]
          .sort((a, b) => a - b)
          .map((n) => (
            <option key={n} value={n}>
              {n} {unit}
            </option>
          ))}
      </SelectField>
    );
  }
  function update(patch: Partial<Preferences>) {
    try {
      savePreferences({ ...preferences, ...patch });
      setError("");
    } catch {
      setError("设置保存失败，请检查本地存储空间后重试。");
    }
  }
  function select(
    name: keyof Preferences,
    label: string,
    options: [string, string][],
  ) {
    return (
      <SelectField
        className="setting-select"
        aria-label={label}
        value={String(preferences[name])}
        onValueChange={(value) => update({ [name]: value })}
      >
        {options.map(([value, text]) => (
          <option key={value} value={value}>
            {text}
          </option>
        ))}
      </SelectField>
    );
  }
  function toggle(name: "showHidden" | "cursorBlink", label: string) {
    return (
      <button
        type="button"
        className="setting-switch"
        role="switch"
        aria-label={label}
        aria-checked={preferences[name]}
        onClick={() => update({ [name]: !preferences[name] })}
      >
        <span />
      </button>
    );
  }
  function runtimeToggle(
    name:
      | "deletion_protection"
      | "remote_read_only"
      | "mcp_auto_start"
      | "mcp_auto_sync_clients"
      | "approval_mode"
      | "retain_exec_session",
    label: string,
  ) {
    return (
      <button
        type="button"
        className="setting-switch"
        role="switch"
        aria-label={label}
        disabled={!runtime || saving}
        aria-checked={runtime?.[name] ?? false}
        onClick={() => void updateRuntime(name, !runtime?.[name])}
      >
        <span />
      </button>
    );
  }
  function commandToggle(name: "exec_disabled", label: string) {
    const checked = policy ? policy[name] : false;
    return (
      <button
        type="button"
        className="setting-switch"
        role="switch"
        aria-label={label}
        aria-checked={checked}
        disabled={!runtime || saving}
        onClick={() => {
          if (!policy) return;
          void updateCommand({ [name]: !checked });
        }}
      >
        <span />
      </button>
    );
  }
  function advancedToggle(
    name: "terminal" | "port_forward" | "server_notes",
    label: string,
  ) {
    const tools = {
      ...defaultAdvancedMcpTools,
      ...runtime?.advanced_mcp_tools,
    };
    return (
      <button
        type="button"
        className="setting-switch"
        role="switch"
        aria-label={label}
        aria-checked={tools[name]}
        disabled={!runtime || saving}
        onClick={() =>
          void updateRuntime("advanced_mcp_tools", {
            ...tools,
            [name]: !tools[name],
          })
        }
      >
        <span />
      </button>
    );
  }
  return (
    <div className="settings-layout" aria-busy={saving}>
      {error &&
        !listsOpen &&
        !rootsEditor &&
        !aiDialogOpen &&
        !confirmDisableOpen && (
          <p role="alert" className="error-inline">
            {error}{" "}
            {loadFailed && (
              <button className="text-btn" onClick={() => void loadRuntime()}>
                重试
              </button>
            )}
          </p>
        )}
      <section className="settings-section">
        <h2 className="settings-group-title">常规</h2>
        <div className="settings-card">
          <Row title="启动页面" description="打开应用时显示的页面。">
            {select("startPage", "启动页面", [
              ["servers", "服务器"],
              ["files", "远程文件"],
              ["terminals", "终端会话"],
              ["exec-sessions", "执行会话"],
              ["tunnels", "端口转发"],
              ["audit", "操作记录"],
              ["mcp", "MCP 服务"],
              ["settings", "设置"],
            ])}
          </Row>
          <Row title="关闭窗口时" description="收起到托盘可保持后台运行。">
            <SelectField
              className="setting-select"
              aria-label="关闭窗口时"
              disabled={!runtime || saving}
              value={runtime ? (runtime.close_to_tray ? "tray" : "exit") : ""}
              onValueChange={(value) =>
                void updateRuntime("close_to_tray", value === "tray")
              }
            >
              {!runtime && (
                <option value="">{loadFailed ? "加载失败" : "加载中…"}</option>
              )}
              <option value="tray">最小化到托盘</option>
              <option value="exit">直接退出</option>
            </SelectField>
          </Row>
          <Row title="主题外观" description="浅色、深色或跟随系统。">
            {select("theme", "主题外观", [
              ["light", "浅色"],
              ["dark", "深色"],
              ["system", "跟随系统"],
            ])}
          </Row>
        </div>
      </section>
      <section className="settings-section">
        <h2 className="settings-group-title">MCP</h2>
        <div className="settings-card">
          <Row title="自动启动 MCP 服务" description="打开应用时自动启动服务。">
            {runtimeToggle("mcp_auto_start", "自动启动 MCP 服务")}
          </Row>
          <Row
            title="自动同步客户端配置"
            description="自动保持已配置客户端的连接信息为最新。"
          >
            {runtimeToggle("mcp_auto_sync_clients", "自动同步客户端配置")}
          </Row>
          <Row
            title="Token 更新策略"
            description="手动更新长期沿用当前 Token，应用启动时更新则每次打开应用更换。"
          >
            <SelectField
              className="setting-select"
              aria-label="Token 更新策略"
              disabled={!runtime || saving}
              value={runtime?.mcp_token_rotation ?? ""}
              onValueChange={(value) =>
                void updateRuntime(
                  "mcp_token_rotation",
                  value as McpTokenRotation,
                )
              }
            >
              {!runtime && (
                <option value="">{loadFailed ? "加载失败" : "加载中…"}</option>
              )}
              <option value="manual">手动更新</option>
              <option value="on_app_start">应用启动时更新</option>
            </SelectField>
          </Row>
          <Row
            title="工具模式"
            description="保留命令执行与文件传输，减少工具上下文开销。"
          >
            <SelectField
              className="setting-select"
              aria-label="工具模式"
              disabled={!runtime || saving}
              value={runtime?.mcp_tool_mode ?? "standard"}
              onValueChange={(value) =>
                void updateRuntime("mcp_tool_mode", value as McpToolMode)
              }
            >
              <option value="standard">标准模式</option>
              <option value="lite">简洁模式</option>
            </SelectField>
          </Row>
          <Row title="交互式终端" description="允许 Agent 使用交互式终端。">
            {advancedToggle("terminal", "交互式终端")}
          </Row>
          <Row title="端口转发" description="允许 Agent 创建和管理端口转发。">
            {advancedToggle("port_forward", "端口转发")}
          </Row>
          <Row
            title="服务器备注"
            description="向 Agent 注入 server_notes 写入工具，由其更新服务器备注。"
          >
            {advancedToggle("server_notes", "服务器备注")}
          </Row>
          <Row title="默认命令等待时间" description="命令首次输出的等待时间。">
            {runtimeSelect(
              "command_wait_secs",
              "默认命令等待时间",
              [10, 30, 60, 120, 300],
              "秒",
            )}
          </Row>
          <Row title="保留执行会话" description="超时后仍可继续读取命令输出。">
            {runtimeToggle("retain_exec_session", "保留执行会话")}
          </Row>
        </div>
      </section>
      <section className="settings-section" id="security-settings">
        <h2 className="settings-group-title">安全</h2>
        <div className="settings-card">
          <Row
            title="只读保护"
            description="只允许读取，禁止修改远端文件和执行命令。"
          >
            {runtimeToggle("remote_read_only", "只读保护")}
          </Row>
          <Row
            title="删除保护"
            description="主要约束文件工具中的删除操作，不等同于限制所有 Shell 删除行为。"
          >
            {runtimeToggle("deletion_protection", "删除保护")}
          </Row>
          <Row title="允许命令审批" description="受保护命令经过审批后执行。">
            {runtimeToggle("approval_mode", "允许命令审批")}
          </Row>
          <Row title="受保护命令" description="管理内置与自定义规则。">
            <Button
              variant="outline"
              size="sm"
              disabled={!runtime || saving}
              onClick={() => void openRules()}
            >
              <ShieldAlert size={14} />
              管理规则
            </Button>
          </Row>
          <Row
            title="AI 自动审批"
            description="使用大模型自动审核受保护命令，普通命令不会调用模型。"
          >
            <button
              type="button"
              className="setting-switch"
              role="switch"
              aria-label="AI 自动审批"
              disabled={!runtime || saving}
              aria-checked={aiApproval.enabled}
              onClick={() => void toggleAiApproval()}
            >
              <span />
            </button>
          </Row>
          {runtime?.ai_approval?.enabled && (
            <Row
              title="审批模型"
              description={
                aiApproval.model
                  ? `当前模型：${aiApproval.model}`
                  : "尚未配置模型，受保护命令将转人工审批。"
              }
            >
              <Button
                variant="outline"
                size="sm"
                disabled={!runtime || saving}
                onClick={() => void openAiDialog()}
              >
                <Settings2 size={14} />
                配置模型
              </Button>
            </Row>
          )}
          {policy?.legacy_whitelist ? (
            <Row
              title="旧版白名单限制"
              description={`已保留 ${policy.legacy_whitelist.length} 条旧规则。切换后，名单外的命令按新版规则判断。`}
            >
              <Button
                variant="outline"
                size="sm"
                disabled={saving}
                onClick={() =>
                  void updateCommand({
                    legacy_whitelist: null,
                  })
                }
              >
                改用新版受保护命令策略
              </Button>
            </Row>
          ) : null}
        </div>
      </section>
      <section className="settings-section">
        <h2 className="settings-group-title">文件传输</h2>
        <div className="settings-card">
          <Row title="同时传输任务数" description="其余任务自动排队。">
            {transferSelect(
              "max_concurrent",
              "同时传输任务数",
              [1, 2, 4, 8, 16],
              "个",
            )}
          </Row>
          <Row
            title="每台服务器并发"
            description="同一主机的别名共享并发限制。"
          >
            {transferSelect(
              "per_server_concurrent",
              "每台服务器并发",
              [1, 2, 4, 8],
              "个",
            )}
          </Row>
          <Row title="自动重试次数" description="可重试的传输失败会自动重试。">
            {transferSelect(
              "max_retries",
              "自动重试次数",
              [0, 1, 3, 5, 10],
              "次",
            )}
          </Row>
          <Row title="显示隐藏文件" description="显示 .ssh 等以点开头的文件。">
            {toggle("showHidden", "显示隐藏文件")}
          </Row>
          <Row
            title="单文件上传上限"
            description="单个上传文件的大小上限，0 表示不限。"
          >
            <TransferLimitField
              label="单文件上传上限"
              value={runtime?.upload_limit_mib}
              disabled={!runtime || saving}
              onSave={(value) => updateRuntime("upload_limit_mib", value)}
            />
          </Row>
          <Row
            title="单文件下载上限"
            description="单个下载文件的大小上限，0 表示不限。"
          >
            <TransferLimitField
              label="单文件下载上限"
              value={runtime?.download_limit_mib}
              disabled={!runtime || saving}
              onSave={(value) => updateRuntime("download_limit_mib", value)}
            />
          </Row>
          <Row
            title="MCP 本地上传目录"
            description="AI 可上传的本机目录，留空禁用。"
          >
            <div className="transfer-roots-summary">
              <span className="muted">
                {runtime?.local_upload_roots?.length
                  ? `已授权 ${runtime.local_upload_roots.length} 个目录`
                  : "未开放"}
              </span>
              <Button
                variant="outline"
                size="sm"
                aria-label="管理 MCP 本地上传目录"
                disabled={!runtime || saving}
                onClick={() => {
                  setRootsDraft((runtime?.local_upload_roots ?? []).join("\n"));
                  setRootsEditor("local_upload_roots");
                  setError("");
                }}
              >
                管理目录
              </Button>
            </div>
          </Row>
          <Row
            title="MCP 本地下载目录"
            description="AI 下载的本机保存目录，留空禁用。"
          >
            <div className="transfer-roots-summary">
              <span className="muted">
                {runtime?.local_download_roots?.length
                  ? `已授权 ${runtime.local_download_roots.length} 个目录`
                  : "未开放"}
              </span>
              <Button
                variant="outline"
                size="sm"
                aria-label="管理 MCP 本地下载目录"
                disabled={!runtime || saving}
                onClick={() => {
                  setRootsDraft(
                    (runtime?.local_download_roots ?? []).join("\n"),
                  );
                  setRootsEditor("local_download_roots");
                  setError("");
                }}
              >
                管理目录
              </Button>
            </div>
          </Row>
        </div>
      </section>
      <section className="settings-section">
        <h2 className="settings-group-title">终端</h2>
        <div className="settings-card">
          <Row title="终端配色" description="独立于界面主题，默认深色。">
            {select("terminalTheme", "终端配色", [
              ["dark", "深色"],
              ["light", "浅色"],
              ["app", "跟随界面"],
            ])}
          </Row>
          <Row title="终端字号" description="调整终端文字大小。">
            {select(
              "terminalFontSize",
              "终端字号",
              [12, 13, 14, 15, 16].map((n) => [String(n), `${n} px`]),
            )}
          </Row>
          <Row title="光标闪烁" description="输入光标的闪烁效果。">
            {toggle("cursorBlink", "光标闪烁")}
          </Row>
          <Row title="回滚行数" description="终端界面保留的历史行数。">
            {select(
              "terminalScrollback",
              "回滚行数",
              [1000, 5000, 10000, 20000].map((n) => [
                String(n),
                `${n.toLocaleString()} 行`,
              ]),
            )}
          </Row>
        </div>
      </section>
      <details className="settings-section settings-advanced">
        <summary className="settings-group-title">
          <ChevronRight size={16} aria-hidden="true" />
          高级设置
        </summary>
        <div className="settings-card">
          <Row
            title="禁止命令执行"
            description="禁止所有命令执行，包括已审批的命令。"
          >
            {commandToggle("exec_disabled", "禁止命令执行")}
          </Row>
          <Row title="审批等待时间" description="审批超时后自动拒绝。">
            {runtimeSelect(
              "approval_timeout_secs",
              "审批等待时间",
              [1, 5, 10, 15, 30, 60, 120],
              "秒",
            )}
          </Row>
          <Row title="连接超时" description="建立服务器连接的最长等待时间。">
            {runtimeSelect(
              "connect_timeout_secs",
              "连接超时",
              [3, 8, 15, 30, 60, 120],
              "秒",
            )}
          </Row>
          <Row title="握手超时" description="等待 SSH 握手完成的最长时间。">
            {runtimeSelect(
              "handshake_timeout_secs",
              "握手超时",
              [5, 15, 30, 60, 120],
              "秒",
            )}
          </Row>
          <Row title="读写超时" description="普通 SSH 操作的单次等待上限。">
            {runtimeSelect(
              "io_timeout_secs",
              "读写超时",
              [5, 15, 30, 60, 120, 300],
              "秒",
            )}
          </Row>
          <Row title="传输 I/O 超时" description="单次读写等待时间。">
            {transferSelect(
              "io_timeout_secs",
              "传输 I/O 超时",
              [5, 15, 30, 60, 120, 300],
              "秒",
            )}
          </Row>
          <Row
            title="传输无进度超时"
            description="传输无进展时的最长等待时间。"
          >
            {transferSelect(
              "idle_timeout_secs",
              "传输无进度超时",
              [15, 30, 60, 120, 300, 600],
              "秒",
            )}
          </Row>
          <Row
            title="默认传输限速"
            description="单个任务的默认速度上限，0 表示不限。"
          >
            {transferSelect(
              "bandwidth_kib",
              "默认传输限速",
              [0, 128, 512, 1024, 4096, 16384],
              "KiB/s",
            )}
          </Row>
          <Row
            title="终端会话上限"
            description="限制新建会话，不关闭已有会话。"
          >
            {runtimeSelect(
              "max_terminals",
              "终端会话上限",
              [1, 4, 8, 16, 32, 64],
              "个",
            )}
          </Row>
        </div>
      </details>
      {rootsEditor && (
        <ModalFrame
          className="directory-roots-modal"
          width={640}
          onClose={() => {
            if (!saving && !pickingDirectories) {
              setRootsEditor(null);
              setError("");
            }
          }}
        >
          <form
            className="modal-layout"
            onSubmit={async (event) => {
              event.preventDefault();
              if (pickingDirectories) return;
              const paths = [
                ...new Set(
                  rootsDraft
                    .split(/\r?\n/)
                    .map((line) => line.trim())
                    .filter(Boolean),
                ),
              ];
              if (await updateRuntime(rootsEditor, paths)) setRootsEditor(null);
            }}
          >
            <ModalHeader
              title={
                rootsEditor === "local_upload_roots"
                  ? "MCP 本地上传目录"
                  : "MCP 本地下载目录"
              }
              subtitle="目录位于运行此应用的电脑，保存后生效。"
            />
            <ModalBody>
              <div className="directory-roots-toolbar">
                <label htmlFor="local-roots-editor">
                  授权目录{" "}
                  <span className="tabular-nums">
                    {
                      new Set(
                        rootsDraft
                          .split(/\r?\n/)
                          .map((line) => line.trim())
                          .filter(Boolean),
                      ).size
                    }{" "}
                    / 64
                  </span>
                </label>
                <Button
                  type="button"
                  variant="outline"
                  disabled={!desktop || saving || pickingDirectories}
                  title={
                    desktop
                      ? "可一次选择多个文件夹"
                      : "仅桌面端支持选择，浏览器请手动填写"
                  }
                  onClick={() => void pickDirectories()}
                >
                  <FolderOpen size={14} />
                  {pickingDirectories ? "选择中…" : "选择文件夹"}
                </Button>
              </div>
              <Textarea
                id="local-roots-editor"
                autoFocus
                className="mono"
                aria-label="本地授权目录"
                rows={12}
                placeholder={
                  "每行一个本地绝对路径，留空禁用\n例如 D:/files 或 /home/user/files"
                }
                title="目录位于运行此应用的电脑，保存后生效"
                value={rootsDraft}
                disabled={saving || pickingDirectories}
                onChange={(event) => setRootsDraft(event.target.value)}
              />
              {error && (
                <p className="error-inline" role="alert">
                  {error}
                </p>
              )}
            </ModalBody>
            <ModalFooter
              leading={
                <Button
                  type="button"
                  variant="ghost"
                  disabled={saving || pickingDirectories}
                  onClick={() => {
                    setRootsDraft("");
                    setError("");
                  }}
                >
                  清空目录
                </Button>
              }
            >
              <Button
                type="button"
                variant="outline"
                disabled={saving || pickingDirectories}
                onClick={() => {
                  setRootsEditor(null);
                  setError("");
                }}
              >
                取消
              </Button>
              <Button type="submit" disabled={saving || pickingDirectories}>
                {saving ? "保存中…" : "保存目录"}
              </Button>
            </ModalFooter>
          </form>
        </ModalFrame>
      )}
      {listsOpen && (
        <ModalFrame
          className="command-list-modal"
          onClose={() => {
            if (!saving) {
              setListsOpen(false);
              setError("");
            }
          }}
          width={720}
        >
          <form
            className="modal-layout"
            onSubmit={(event) => {
              event.preventDefault();
              if (disabledDraft.length > 0) {
                const protected_commands =
                  parseProtectedCommandRules(protectedDraft);
                if (!validProtectedCommandRules(protected_commands)) {
                  setError(
                    `最多 ${MAX_COMMAND_RULES} 条，每行填写命令名或绝对路径，可带固定参数。不支持通配符和 Shell 语法。`,
                  );
                  return;
                }
                setError("");
                setConfirmDisableOpen(true);
                return;
              }
              void saveRules();
            }}
          >
            <ModalHeader
              title="受保护命令"
              actions={
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  className="icon-btn"
                  aria-label="关闭受保护命令管理"
                  disabled={saving}
                  onClick={() => {
                    setListsOpen(false);
                    setError("");
                  }}
                >
                  <X size={16} />
                </Button>
              }
            />
            <ModalBody>
              <div className="rule-section-head">
                <span className="command-editor-label">
                  <ShieldAlert size={14} />
                  内置规则
                </span>
                <small className="tabular-nums">
                  {enabledBuiltinCount}/{builtinRules.length} 已启用
                </small>
              </div>
              <ul className="builtin-rule-list">
                {builtinRules.map((rule) => {
                  const enabled = !disabledBuiltin.has(rule.id);
                  return (
                    <li
                      key={rule.id}
                      className={enabled ? "" : "rule-disabled"}
                    >
                      <div className="builtin-rule-copy">
                        <code>{ruleLabel(rule)}</code>
                        <span>{rule.reason}</span>
                      </div>
                      <button
                        type="button"
                        className="setting-switch"
                        role="switch"
                        aria-label={`${enabled ? "停用" : "启用"}内置规则 ${rule.command}`}
                        aria-checked={enabled}
                        disabled={saving}
                        onClick={() =>
                          setDisabledDraft((current) =>
                            current.includes(rule.id)
                              ? current.filter((id) => id !== rule.id)
                              : [...current, rule.id],
                          )
                        }
                      >
                        <span />
                      </button>
                    </li>
                  );
                })}
                {!builtinRules.length && <li>正在加载内置规则…</li>}
              </ul>
              {disabledDraft.length > 0 && (
                <p className="rule-warning" role="status">
                  已停用 {disabledDraft.length}{" "}
                  项内置规则，对应命令可能未经审批直接执行。
                </p>
              )}
              <div className="command-list-editors">
                <label>
                  <span className="command-editor-label">
                    <span>
                      <ShieldBan size={14} />
                      自定义规则
                    </span>
                    <small className="tabular-nums">
                      {parseProtectedCommandRules(protectedDraft).length}
                      <em> / {MAX_COMMAND_RULES}</em>
                    </small>
                  </span>
                  <Textarea
                    aria-label="自定义受保护命令"
                    className="mono"
                    rows={7}
                    placeholder={
                      "每行一条，按命令开头匹配\ndocker rmi\ndocker compose down\n/opt/tools/deploy"
                    }
                    value={protectedDraft}
                    disabled={saving}
                    onChange={(event) => setProtectedDraft(event.target.value)}
                  />
                </label>
              </div>
              {error && (
                <p className="error-inline" role="alert">
                  {error}
                </p>
              )}
            </ModalBody>
            <ModalFooter
              leading={
                <Button
                  type="button"
                  variant="ghost"
                  disabled={saving}
                  onClick={() => {
                    setDisabledDraft([]);
                    setError("");
                  }}
                >
                  <RotateCcw size={13} />
                  恢复默认
                </Button>
              }
            >
              <Button
                type="button"
                variant="outline"
                disabled={saving}
                onClick={() => {
                  setListsOpen(false);
                  setError("");
                }}
              >
                取消
              </Button>
              <Button type="submit" disabled={saving}>
                <Check size={15} />
                {saving ? "保存中…" : "保存规则"}
              </Button>
            </ModalFooter>
          </form>
        </ModalFrame>
      )}
      {listsOpen && confirmDisableOpen && (
        <ModalFrame
          className="compact-modal"
          width={440}
          onClose={() => {
            if (!saving) setConfirmDisableOpen(false);
          }}
        >
          <ModalHeader title="确认停用内置规则" />
          <ModalBody>
            <p>
              停用后，以下命令命中时将不再因内置规则触发审批，可能被直接执行：
            </p>
            <ul className="disabled-rule-names">
              {builtinRules
                .filter((rule) => disabledBuiltin.has(rule.id))
                .map((rule) => (
                  <li key={rule.id}>
                    <code>{ruleLabel(rule)}</code>
                  </li>
                ))}
            </ul>
            <p className="rule-warning">
              停用规则不会绕过只读模式、命令执行开关等基础安全检查。
            </p>
            {error && (
              <p className="error-inline" role="alert">
                {error}
              </p>
            )}
          </ModalBody>
          <ModalFooter>
            <Button
              variant="outline"
              disabled={saving}
              onClick={() => setConfirmDisableOpen(false)}
            >
              取消
            </Button>
            <Button disabled={saving} onClick={() => void saveRules()}>
              {saving ? "保存中…" : "确认保存"}
            </Button>
          </ModalFooter>
        </ModalFrame>
      )}
      {aiDialogOpen && runtime && (
        <AiApprovalDialog
          initial={aiApproval}
          enableOnSave={aiEnableOnSave}
          hasKey={aiDialogKey}
          onClose={() => setAiDialogOpen(false)}
          onSaved={(saved) => {
            setRuntime(saved);
            setAiDialogOpen(false);
            setAiEnableOnSave(false);
            setAiDialogKey(true);
            setLoadFailed(false);
            setError("");
            window.dispatchEvent(new Event(RUNTIME_SETTINGS_CHANGED));
          }}
        />
      )}
      {updateDialogOpen && (updateInfo || updateError) && (
        <ModalFrame className="compact-modal" onClose={closeUpdateDialog}>
          <ModalHeader
            title={
              updateInfo ? `发现新版本 v${updateInfo.version}` : "检查更新失败"
            }
          />
          <ModalBody>
            {updateInfo?.date && (
              <p className="audit-message tabular-nums">{updateInfo.date}</p>
            )}
            {updateInfo?.body ? (
              <pre className="audit-code audit-output" tabIndex={0}>
                {updateInfo.body}
              </pre>
            ) : (
              updateInfo && (
                <p className="audit-message">新版本已准备好，可以开始更新。</p>
              )
            )}
            {updateError && (
              <p className="error-inline" role="alert">
                {updateError}
              </p>
            )}
            {installingUpdate && (
              <p className="audit-message" role="status">
                {updateProgress?.total
                  ? `已下载 ${Math.min(100, Math.round((updateProgress.downloaded / updateProgress.total) * 100))}%`
                  : "正在准备更新…"}
              </p>
            )}
          </ModalBody>
          <ModalFooter>
            <Button
              variant="outline"
              disabled={installingUpdate}
              onClick={closeUpdateDialog}
            >
              {updateInfo ? "取消" : "关闭"}
            </Button>
            {updateInfo ? (
              <Button
                disabled={installingUpdate}
                aria-busy={installingUpdate}
                onClick={() => void startUpdate()}
              >
                <Download size={15} />
                {installingUpdate ? "更新中…" : "更新应用"}
              </Button>
            ) : (
              <Button onClick={() => void checkUpdates()}>重试</Button>
            )}
          </ModalFooter>
        </ModalFrame>
      )}
      {confirmMcpUpdate && (
        <ModalFrame
          className="compact-modal"
          onClose={() => {
            if (!installingUpdate) void cancelUpdate();
          }}
        >
          <ModalHeader title="更新前需要关闭 MCP 服务" />
          <ModalBody>
            <p>
              当前 MCP 服务正在运行。更新应用需要暂时停止 MCP 服务，已连接的
              Agent 将断开，正在执行的 MCP 请求可能受到影响。
            </p>
            <p>更新完成后，可重新启动 MCP 服务。</p>
          </ModalBody>
          <ModalFooter>
            <Button
              variant="outline"
              disabled={installingUpdate}
              onClick={() => void cancelUpdate()}
            >
              取消更新
            </Button>
            <Button
              disabled={installingUpdate}
              onClick={() => void installNow(true)}
            >
              关闭 MCP 并更新
            </Button>
          </ModalFooter>
        </ModalFrame>
      )}
      <footer className="settings-footer">
        <span role="status">
          {saving
            ? "保存中…"
            : error
              ? "保存失败"
              : desktop
                ? "设置自动保存"
                : "演示模式 · 业务设置仅保存在页面内存"}
        </span>
        <div className="settings-footer-actions">
          <span
            className="version-pill"
            aria-label={`应用版本 ${appPackage.version}`}
          >
            v{appPackage.version}
          </span>
          <button
            className="text-btn"
            disabled={!desktop || checkingUpdate || installingUpdate}
            aria-busy={checkingUpdate}
            onClick={openUpdateDialog}
          >
            {checkingUpdate
              ? "检查更新中…"
              : updateInfo
                ? `更新到 v${updateInfo.version}`
                : "检查更新"}
          </button>
          {updateNotice &&
            (updateError ? (
              <button
                className="text-btn settings-update-note failed"
                title={updateError}
                onClick={() => setUpdateDialogOpen(true)}
              >
                {updateNotice}
              </button>
            ) : (
              <span className="settings-update-note">{updateNotice}</span>
            ))}
          <button className="text-btn" onClick={() => update(defaults)}>
            恢复界面默认设置
          </button>
        </div>
      </footer>
    </div>
  );
}
