import { useEffect, useRef, useState } from "react";
import { Copy, Eye, Search, X, RefreshCw } from "lucide-react";
import { api } from "../api";
import { useRefreshRequest } from "../refresh";
import {
  type ExecSessionInfo,
  type ExecSessionOutput,
  type ExecSessionStatus,
  execSessionStatusLabels,
} from "../exec-sessions";
import { CompactTime } from "./CompactTime";
import { ModalFrame, ModalHeader, ModalBody, ModalFooter } from "./ModalFrame";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { Tabs, TabsList, TabsTrigger } from "./ui/tabs";
import { SelectField } from "./SelectField";

function Status({
  status,
  code,
  signal,
}: {
  status: ExecSessionStatus;
  code: number | null;
  signal?: string | null;
}) {
  const failed =
    status === "disconnected" ||
    (status === "exited" && (code !== 0 || Boolean(signal)));
  const color = status === "running" ? "green" : failed ? "red" : "gray";
  const detail =
    status !== "exited"
      ? null
      : signal
        ? signal
        : code === null
          ? null
          : String(code);
  return (
    <span className={`exec-session-status ${color}`}>
      <span className={`status-dot ${color}`} />
      {execSessionStatusLabels[status]}
      {detail === null ? "" : ` · ${detail}`}
    </span>
  );
}
function duration(ms: number) {
  const seconds = Math.floor(ms / 1000);
  return seconds < 60
    ? `${seconds} 秒`
    : seconds < 3600
      ? `${Math.floor(seconds / 60)} 分 ${seconds % 60} 秒`
      : `${Math.floor(seconds / 3600)} 小时 ${Math.floor((seconds % 3600) / 60)} 分`;
}

export function ExecSessions({
  notify,
}: {
  notify: (message: string, error?: boolean) => void;
}) {
  const [items, setItems] = useState<ExecSessionInfo[]>([]);
  const [status, setStatus] = useState("running");
  const [search, setSearch] = useState("");
  const [server, setServer] = useState("all");
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  const [selected, setSelected] = useState<ExecSessionInfo | null>(null);
  const [closing, setClosing] = useState<ExecSessionInfo | null>(null);
  const [closeError, setCloseError] = useState("");
  const [busy, setBusy] = useState(false);
  const refresh = useRefreshRequest(
    async (signal) => {
      try {
        const result = await api<{ sessions: ExecSessionInfo[] }>(
          "list_exec_sessions",
        );
        if (!signal.aborted) {
          setItems((previous) =>
            JSON.stringify(previous) === JSON.stringify(result.sessions)
              ? previous
              : result.sessions,
          );
          setError("");
        }
      } catch (e) {
        if (!signal.aborted) setError(String(e));
      } finally {
        if (!signal.aborted) setLoading(false);
      }
    },
    items.some((item) => item.status === "running") ? 3000 : 30000,
  );
  const servers = new Map(
    items.map((item) => [item.server_id, item.server_name || item.server_id]),
  );
  const visible = items.filter(
    (item) =>
      (status === "all" || item.status === status) &&
      (server === "all" || item.server_id === server) &&
      `${item.command} ${item.session_id} ${item.server_name} ${item.server_id}`
        .toLowerCase()
        .includes(search.trim().toLowerCase()),
  );
  const requestClose = (item: ExecSessionInfo) => {
    setSelected(null);
    setCloseError("");
    setClosing(item);
  };
  return (
    <>
      <div className="audit-toolbar exec-sessions-toolbar">
        <div className="audit-filter-summary">
          <Tabs
            className="audit-filters"
            value={status}
            onValueChange={setStatus}
          >
            <TabsList aria-label="执行会话状态">
              {[
                ["running", "运行中"],
                ["all", "全部"],
                ["exited", "已退出"],
                ["closed", "已关闭"],
                ["disconnected", "已断线"],
              ].map(([key, label]) => (
                <TabsTrigger value={key} key={key}>
                  {label}
                </TabsTrigger>
              ))}
            </TabsList>
          </Tabs>
          <span
            className="audit-record-count"
            role="status"
            aria-label="执行会话数量"
          >
            {visible.length} 个
          </span>
        </div>
        <div className="exec-sessions-toolbar-controls">
          <SelectField
            aria-label="筛选执行会话服务器"
            className="exec-sessions-server-filter"
            value={server}
            onValueChange={setServer}
          >
            <option value="all">全部服务器</option>
            {[...servers].map(([id, name]) => (
              <option key={id} value={id}>
                {name}
              </option>
            ))}
          </SelectField>
          <div className="audit-search search-box">
            <Search size={14} />
            <Input
              aria-label="搜索执行会话"
              placeholder="搜索命令、服务器或会话 ID"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
          </div>
        </div>
      </div>
      <div className="panel">
        <div
          className="table-scroll exec-sessions-table-scroll"
          aria-label="执行会话列表"
        >
          <table className="data-table audit-table exec-sessions-table">
            <colgroup>
              <col className="exec-session-col-command" />
              <col className="audit-col-server exec-session-col-server" />
              <col className="audit-col-source exec-session-col-source" />
              <col className="exec-session-col-state" />
              <col className="audit-col-duration exec-session-col-duration" />
              <col className="exec-session-col-time" />
              <col className="exec-session-col-actions" />
            </colgroup>
            <thead>
              <tr>
                <th>命令 / 执行会话</th>
                <th className="audit-col-server">服务器</th>
                <th className="audit-col-source">来源</th>
                <th>状态</th>
                <th className="audit-col-duration">持续时间</th>
                <th>创建时间</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              {visible.map((item) => (
                <tr
                  key={item.session_id}
                  tabIndex={0}
                  onClick={() => setSelected(item)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && e.target === e.currentTarget)
                      setSelected(item);
                  }}
                >
                  <td>
                    <strong className="mono" title={item.command}>
                      {item.command || "SSH 执行会话"}
                    </strong>
                    <p className="mono" title={item.session_id}>
                      {item.session_id}
                    </p>
                    {item.workdir && (
                      <p className="mono muted" title={item.workdir}>
                        {item.workdir}
                      </p>
                    )}
                    <div className="audit-inline-context">
                      <span>{item.server_name || item.server_id}</span>
                      <span>{item.source === "mcp" ? "MCP" : "手动操作"}</span>
                    </div>
                  </td>
                  <td className="audit-col-server">
                    <span
                      className="audit-server-name"
                      title={item.server_name}
                    >
                      {item.server_name || item.server_id}
                    </span>
                  </td>
                  <td className="audit-col-source">
                    {item.source === "mcp" ? "MCP" : "手动操作"}
                  </td>
                  <td>
                    <Status
                      status={item.status}
                      code={item.exit_code}
                      signal={item.exit_signal}
                    />
                    {item.error && (
                      <p
                        className="exec-session-error-preview"
                        title={item.error}
                      >
                        {item.error}
                      </p>
                    )}
                  </td>
                  <td className="audit-col-duration muted">
                    {duration(item.duration_ms)}
                  </td>
                  <td className="muted">
                    <CompactTime value={item.created_at} />
                  </td>
                  <td>
                    <div className="exec-session-actions">
                      <Button
                        variant="ghost"
                        size="icon"
                        className="icon-btn"
                        aria-label={`查看执行会话 ${item.session_id}`}
                        title="查看输出"
                        onClick={(e) => {
                          e.stopPropagation();
                          setSelected(item);
                        }}
                      >
                        <Eye size={15} />
                      </Button>
                      {item.status === "running" && (
                        <Button
                          variant="ghost"
                          size="icon"
                          className="icon-btn"
                          aria-label={`关闭执行会话 ${item.session_id}`}
                          title="关闭会话"
                          onClick={(e) => {
                            e.stopPropagation();
                            requestClose(item);
                          }}
                        >
                          <X size={15} />
                        </Button>
                      )}
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          {loading && (
            <div className="audit-load-status" role="status">
              正在加载执行会话…
            </div>
          )}
          {error && (
            <div className="empty-panel" role="alert">
              {error}
              <Button
                variant="outline"
                size="sm"
                onClick={() => {
                  setLoading(true);
                  void refresh();
                }}
              >
                重试加载
              </Button>
            </div>
          )}
          {!loading && !error && !visible.length && (
            <div className="empty-panel">
              <strong>
                {items.length
                  ? "没有符合筛选条件的执行会话"
                  : "暂无保留的执行会话"}
              </strong>
              <p>命令超过首次等待时间并保留执行会话后，会在这里显示。</p>
            </div>
          )}
          {!loading && !error && visible.length > 0 && (
            <div className="audit-load-status">
              已显示 {visible.length} 个执行会话 · 已结束会话保留 30 分钟
            </div>
          )}
        </div>
      </div>
      {selected && (
        <SessionDetails
          session={selected}
          notify={notify}
          onClose={() => setSelected(null)}
          onCloseSession={() => requestClose(selected)}
        />
      )}
      {closing && (
        <ModalFrame
          className="compact-modal"
          onClose={() => {
            if (!busy) setClosing(null);
          }}
        >
          <form
            className="modal-layout"
            onSubmit={async (e) => {
              e.preventDefault();
              setBusy(true);
              setCloseError("");
              try {
                await api("exec_session", {
                  serverId: closing.server_id,
                  sessionId: closing.session_id,
                  action: "close",
                });
                setClosing(null);
                void refresh();
                notify("执行会话已关闭");
              } catch (e) {
                setCloseError(String(e));
                void refresh();
              } finally {
                setBusy(false);
              }
            }}
          >
            <ModalHeader title="关闭执行会话" />
            <ModalBody>
              <pre className="audit-code">
                {closing.command || closing.session_id}
              </pre>
              <p>
                关闭将断开这次 SSH 执行连接，不发送
                kill，也不保证远端派生进程终止。
              </p>
              {closeError && (
                <p className="error-inline" role="alert">
                  {closeError}
                </p>
              )}
            </ModalBody>
            <ModalFooter>
              <Button
                type="button"
                variant="outline"
                disabled={busy}
                onClick={() => setClosing(null)}
              >
                取消
              </Button>
              <Button type="submit" disabled={busy}>
                {busy ? "关闭中…" : "关闭会话"}
              </Button>
            </ModalFooter>
          </form>
        </ModalFrame>
      )}
    </>
  );
}

const OUTPUT_LIMIT = 256 * 1024;
function appendOutput(before: string, chunk: string) {
  const text = before + chunk;
  let start = Math.max(0, text.length - OUTPUT_LIMIT);
  if (
    start > 0 &&
    text.charCodeAt(start) >= 0xdc00 &&
    text.charCodeAt(start) <= 0xdfff
  )
    start++;
  return { text: text.slice(start), dropped: start > 0 };
}
function SessionDetails({
  session,
  notify,
  onClose,
  onCloseSession,
}: {
  session: ExecSessionInfo;
  notify: (message: string, error?: boolean) => void;
  onClose: () => void;
  onCloseSession: () => void;
}) {
  const [view, setView] = useState({
    output: "",
    status: session.status,
    code: session.exit_code,
    signal: session.exit_signal,
    connectionError: session.error,
    omitted: 0,
    dropped: false,
  });
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  const [retry, setRetry] = useState(0);
  const [stick, setStick] = useState(true);
  const log = useRef<HTMLPreElement>(null);
  useEffect(() => {
    let disposed = false;
    let reading = false;
    let more = true;
    let timer: ReturnType<typeof setTimeout>;
    let cursor = 0;
    setLoading(true);
    setError("");
    setView({
      output: "",
      status: session.status,
      code: session.exit_code,
      signal: session.exit_signal,
      connectionError: session.error,
      omitted: 0,
      dropped: false,
    });
    const read = async () => {
      if (disposed || reading || !more) return;
      reading = true;
      try {
        const result = await api<ExecSessionOutput>("exec_session", {
          serverId: session.server_id,
          sessionId: session.session_id,
          action: "read",
          cursor,
        });
        if (disposed) return;
        const advanced = result.cursor > cursor;
        cursor = result.cursor;
        setView((previous) => {
          const output = appendOutput(previous.output, result.output);
          return {
            output: output.text,
            status: result.status,
            code: result.exit_code,
            signal: result.exit_signal,
            connectionError: result.error,
            omitted: previous.omitted + result.omitted,
            dropped: previous.dropped || output.dropped,
          };
        });
        setLoading(false);
        more = result.has_more || result.status === "running";
        if (more && !document.hidden)
          timer = setTimeout(
            () => void read(),
            advanced && result.has_more ? 0 : 1000,
          );
      } catch (e) {
        more = false;
        if (!disposed) {
          setError(String(e));
          setLoading(false);
        }
      } finally {
        reading = false;
      }
    };
    const wake = () => {
      clearTimeout(timer);
      if (!document.hidden) void read();
    };
    void read();
    document.addEventListener("visibilitychange", wake);
    return () => {
      disposed = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", wake);
    };
  }, [session.session_id, session.server_id, retry]);
  useEffect(() => {
    const element = log.current;
    if (element && stick) element.scrollTop = element.scrollHeight;
  }, [view.output, stick]);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(view.output);
      notify("已复制输出");
    } catch (e) {
      notify(String(e), true);
    }
  };
  return (
    <ModalFrame width={860} onClose={onClose}>
      <div className="modal-layout exec-session-detail-layout">
        <ModalHeader
          title="执行会话输出"
          actions={
            <Button
              variant="ghost"
              size="icon"
              className="icon-btn"
              aria-label="关闭执行会话详情"
              onClick={onClose}
            >
              <X size={16} />
            </Button>
          }
        />
        <ModalBody>
          <div className="audit-detail-meta">
            <span>{session.server_name || session.server_id}</span>
            <span>{session.source === "mcp" ? "MCP" : "手动操作"}</span>
            <Status
              status={view.status}
              code={view.code}
              signal={view.signal}
            />
            <CompactTime value={session.created_at} />
          </div>
          <pre className="audit-code">
            {session.command || session.session_id}
          </pre>
          <p className="mono muted">{session.session_id}</p>
          {session.workdir && (
            <p className="mono muted">工作目录：{session.workdir}</p>
          )}
          {error && (
            <p className="error-inline" role="alert">
              {error}
              <Button
                variant="ghost"
                size="sm"
                onClick={() => setRetry((v) => v + 1)}
              >
                <RefreshCw size={13} />
                重新读取
              </Button>
            </p>
          )}
          {view.connectionError && (
            <p className="error-inline">{view.connectionError}</p>
          )}
          <section className="audit-section">
            <div className="audit-section-heading">
              <h3>输出</h3>
              <Button
                variant="ghost"
                size="icon"
                className="icon-btn"
                title="复制输出"
                aria-label="复制输出"
                disabled={!view.output}
                onClick={() => void copy()}
              >
                <Copy size={14} />
              </Button>
            </div>
            {view.omitted > 0 && (
              <p className="audit-message">
                较早输出已超出缓冲区，
                {view.omitted.toLocaleString()} 字节被省略。
              </p>
            )}
            {view.dropped && (
              <p className="audit-message">
                界面仅保留最近 256 Ki 字符，更早内容已从视图中移除。
              </p>
            )}
            <pre
              ref={log}
              className="audit-code audit-output exec-session-output"
              aria-label="执行会话日志"
              tabIndex={0}
              onScroll={(e) => {
                const element = e.currentTarget;
                setStick(
                  element.scrollHeight -
                    element.scrollTop -
                    element.clientHeight <
                    24,
                );
              }}
            >
              {view.output || (loading ? "正在读取…" : "（无输出）")}
            </pre>
          </section>
        </ModalBody>
        <ModalFooter>
          {view.status === "running" && (
            <Button variant="outline" onClick={onCloseSession}>
              关闭会话
            </Button>
          )}
          <Button onClick={onClose}>关闭</Button>
        </ModalFooter>
      </div>
    </ModalFrame>
  );
}
