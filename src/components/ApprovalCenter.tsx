import { useEffect, useRef, useState } from "react";
import { ShieldCheck, X } from "lucide-react";
import { api, desktop } from "../api";
import type { ApprovalRequest } from "../types";
import { ModalFrame, ModalHeader, ModalBody, ModalFooter } from "./ModalFrame";
import { Button } from "./ui/button";

const ruleSourceLabels: Record<string, string> = {
  builtin: "内置规则",
  user: "自定义规则",
  legacy_whitelist: "旧版白名单",
  analysis: "静态分析",
};
const aiDecisionLabels: Record<string, string> = {
  approve: "建议批准",
  reject: "建议拒绝",
  manual: "转人工复核",
};

export function ApprovalCenter({
  enabled,
  onResolved,
  onOpenSettings,
}: {
  enabled: boolean;
  onResolved: () => void;
  onOpenSettings?: () => void;
}) {
  const [requests, setRequests] = useState<ApprovalRequest[]>([]);
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [now, setNow] = useState(Date.now);
  const known = useRef(new Set<string>());
  const demo =
    typeof location !== "undefined" &&
    new URLSearchParams(location.search).has("demoApproval");
  const available = enabled && (desktop || demo);
  useEffect(() => {
    if (!available) return;
    let disposed = false;
    let loading = false;
    const load = async () => {
      setNow(Date.now());
      if (loading) return;
      loading = true;
      try {
        const next = await api<ApprovalRequest[]>("pending_approvals");
        if (disposed) return;
        if (next.some((request) => !known.current.has(request.id)))
          setOpen(true);
        if (known.current.size > 0 && next.length === 0) setOpen(false);
        known.current = new Set(next.map((request) => request.id));
        setRequests(next);
      } catch {
        if (!disposed) setError("无法刷新审批请求，请检查桌面服务。");
      } finally {
        loading = false;
      }
    };
    void load();
    const timer = setInterval(() => void load(), 1000);
    window.addEventListener("focus", load);
    return () => {
      disposed = true;
      clearInterval(timer);
      window.removeEventListener("focus", load);
    };
  }, [available]);
  if (!enabled) return null;
  const request = requests[0];
  const remainingSeconds = request
    ? Math.max(0, Math.ceil((Date.parse(request.expires_at) - now) / 1000))
    : 0;
  async function decide(approved: boolean) {
    if (!request || busy) return;
    setBusy(true);
    setError("");
    try {
      await api("resolve_approval", { id: request.id, approved });
      setRequests((current) =>
        current.filter((item) => item.id !== request.id),
      );
      if (requests.length === 1) setOpen(false);
      onResolved();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  return (
    <>
      <button
        className="nav-item approval-entry"
        aria-label="命令审批"
        title={requests.length ? `${requests.length} 条命令待审批` : "命令审批"}
        onClick={() => setOpen(true)}
      >
        <ShieldCheck size={17} />
        <span>命令审批</span>
        {requests.length > 0 && (
          <span className="nav-count tabular-nums">{requests.length}</span>
        )}
      </button>
      {open && (
        <ModalFrame
          width={request ? 600 : 480}
          className={
            request ? "approval-modal" : "approval-modal approval-empty-modal"
          }
          onClose={() => {
            if (!busy) setOpen(false);
          }}
        >
          <ModalHeader
            title="命令审批"
            icon={<ShieldCheck size={16} />}
            actions={
              <Button
                type="button"
                variant="ghost"
                size="icon"
                className="icon-btn"
                aria-label="关闭审批窗口"
                disabled={busy}
                onClick={() => setOpen(false)}
              >
                <X size={16} />
              </Button>
            }
          />
          <ModalBody className="approval-body">
            {request ? (
              <>
                <div className="approval-topline">
                  <span className="approval-badge">待人工审批</span>
                  {request.ai_review && (
                    <span className="approval-ai-decision">
                      AI{" "}
                      {aiDecisionLabels[request.ai_review.decision] ||
                        request.ai_review.decision}
                    </span>
                  )}
                  <span
                    className={
                      "approval-countdown tabular-nums" +
                      (remainingSeconds > 0 ? "" : " expired")
                    }
                  >
                    {remainingSeconds > 0
                      ? `剩余 ${remainingSeconds} 秒`
                      : "已超时"}
                  </span>
                </div>
                <dl className="approval-meta">
                  <dt>服务器</dt>
                  <dd>
                    {request.server_name} · {request.username}@{request.host}
                  </dd>
                  <dt>工作目录</dt>
                  <dd className="mono">{request.workdir || "默认目录"}</dd>
                  <dt>风险等级</dt>
                  <dd>
                    {request.risk === "high"
                      ? "高（命中内置受保护规则）"
                      : request.risk === "protected"
                        ? "自定义受保护命令"
                        : "无法静态确认"}
                  </dd>
                </dl>
                <section className="approval-block">
                  <h3>执行命令</h3>
                  <pre className="approval-code">{request.command}</pre>
                </section>
                {request.justification && (
                  <section className="approval-block">
                    <h3>申请说明</h3>
                    <p className="approval-request-note">
                      {request.justification}
                    </p>
                  </section>
                )}
                {request.ai_review && (
                  <section className="approval-ai">
                    <div className="approval-ai-head">
                      <strong>AI 审批意见</strong>
                      <span className="tabular-nums muted">
                        {request.ai_review.model || "未调用模型"} ·{" "}
                        {request.ai_review.elapsed_display ||
                          `${request.ai_review.elapsed_ms}ms`}
                      </span>
                    </div>
                    <p>{request.ai_review.reason}</p>
                  </section>
                )}
                {request.reason && (
                  <p className="approval-warning">{request.reason}</p>
                )}
                <details className="approval-details">
                  <summary>
                    命中规则
                    <span className="tabular-nums muted">
                      {request.matched_rules.length} 条规则命中
                    </span>
                  </summary>
                  <div className="approval-rules">
                    <ul>
                      {request.matched_rules.map((rule, index) => (
                        <li key={`${rule.source}-${rule.command}-${index}`}>
                          <strong>
                            {ruleSourceLabels[rule.source] || rule.source}
                          </strong>
                          <code>
                            {rule.command}
                            {rule.argument ? ` ${rule.argument}` : ""}
                          </code>
                          <span>{rule.reason}</span>
                        </li>
                      ))}
                    </ul>
                  </div>
                  <p className="approval-note">
                    批准仅对上述原始命令执行一次。执行前仍会重新校验服务器配置、权限、只读模式和命令策略；无法覆盖任何拒绝。
                  </p>
                </details>
                {error && (
                  <p className="error-inline" role="alert">
                    {error}
                  </p>
                )}
              </>
            ) : (
              <div className="approval-empty">
                <ShieldCheck size={26} />
                <h3>暂无待审批命令</h3>
                <p>当受保护命令需要人工处理时，会在这里等待你的单次批准。</p>
                {onOpenSettings && (
                  <Button
                    variant="outline"
                    onClick={() => {
                      setOpen(false);
                      onOpenSettings();
                    }}
                  >
                    打开安全设置
                  </Button>
                )}
              </div>
            )}
          </ModalBody>
          {request && (
            <ModalFooter leading={<span>{requests.length} 条待处理</span>}>
              <Button
                variant="outline"
                disabled={busy}
                onClick={() => void decide(false)}
              >
                拒绝
              </Button>
              <Button
                disabled={busy || Date.parse(request.expires_at) <= Date.now()}
                onClick={() => void decide(true)}
              >
                {busy ? "处理中…" : "批准本次执行"}
              </Button>
            </ModalFooter>
          )}
        </ModalFrame>
      )}
    </>
  );
}
