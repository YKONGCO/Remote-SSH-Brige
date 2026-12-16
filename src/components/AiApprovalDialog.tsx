import { useState } from "react";
import { PlugZap } from "lucide-react";
import { api } from "../api";
import type { AiApprovalSettings, RuntimeSettings } from "../runtime-settings";
import { ModalFrame, ModalHeader, ModalBody, ModalFooter } from "./ModalFrame";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { Textarea } from "./ui/textarea";

type RequestParamsResult =
  | { error: string }
  | {
      params: {
        timeout_secs: number;
        max_tokens: number;
        temperature: number;
        extra_body: Record<string, unknown>;
      };
    };

export function AiApprovalDialog({
  initial,
  enableOnSave,
  hasKey,
  onClose,
  onSaved,
}: {
  initial: AiApprovalSettings;
  enableOnSave: boolean;
  hasKey: boolean;
  onClose: () => void;
  onSaved: (settings: RuntimeSettings) => void;
}) {
  const [baseUrl, setBaseUrl] = useState(initial.base_url);
  const [model, setModel] = useState(initial.model);
  const [apiKey, setApiKey] = useState("");
  const [timeoutSecs, setTimeoutSecs] = useState(
    String(initial.timeout_secs ?? 30),
  );
  const [maxTokens, setMaxTokens] = useState(String(initial.max_tokens ?? 512));
  const [temperature, setTemperature] = useState(
    String(initial.temperature ?? 0),
  );
  const [extraBody, setExtraBody] = useState(() =>
    initial.extra_body && Object.keys(initial.extra_body).length
      ? JSON.stringify(initial.extra_body, null, 2)
      : "",
  );
  const [saving, setSaving] = useState(false);
  const [testing, setTesting] = useState(false);
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");
  const busy = saving || testing;
  const valid = (() => {
    const url = baseUrl.trim();
    return (
      /^https?:\/\/\S+$/.test(url) &&
      model.trim().length > 0 &&
      (hasKey || apiKey.trim().length > 0)
    );
  })();
  function requestParams(): RequestParamsResult {
    const timeout = Number(timeoutSecs.trim());
    if (
      timeoutSecs.trim() === "" ||
      !Number.isInteger(timeout) ||
      timeout < 1 ||
      timeout > 300
    ) {
      return { error: "等待时间需为 1–300 秒的整数" } as const;
    }
    const tokens = Number(maxTokens.trim());
    if (
      maxTokens.trim() === "" ||
      !Number.isInteger(tokens) ||
      tokens < 1 ||
      tokens > 320000
    ) {
      return { error: "最大输出 Token 需为 1–320000 的整数" } as const;
    }
    const temp = Number(temperature.trim());
    if (
      temperature.trim() === "" ||
      !Number.isFinite(temp) ||
      temp < 0 ||
      temp > 2
    ) {
      return { error: "温度需在 0–2 之间" } as const;
    }
    let extra: Record<string, unknown> = {};
    const raw = extraBody.trim();
    if (raw) {
      let parsed: unknown;
      try {
        parsed = JSON.parse(raw);
      } catch {
        return { error: "额外请求参数需为 JSON 对象" } as const;
      }
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        return { error: "额外请求参数需为 JSON 对象" } as const;
      }
      extra = parsed as Record<string, unknown>;
    }
    for (const key of [
      "model",
      "messages",
      "temperature",
      "stream",
      "max_tokens",
    ]) {
      if (key in extra) {
        return { error: `额外请求参数不能覆盖 ${key}` } as const;
      }
    }
    if (new TextEncoder().encode(JSON.stringify(extra)).length > 4096) {
      return { error: "额外请求参数不能超过 4096 字节" } as const;
    }
    return {
      params: {
        timeout_secs: timeout,
        max_tokens: tokens,
        temperature: temp,
        extra_body: extra,
      },
    } as const;
  }
  async function test() {
    if (busy) return;
    setError("");
    setNotice("");
    if (!/^https?:\/\/\S+$/.test(baseUrl.trim())) {
      setError("API Base URL 需以 http:// 或 https:// 开头");
      return;
    }
    if (!model.trim()) {
      setError("请填写模型名称");
      return;
    }
    if (!hasKey && !apiKey.trim()) {
      setError("请填写 API Key");
      return;
    }
    const parsed = requestParams();
    if ("error" in parsed) {
      setError(parsed.error);
      return;
    }
    setTesting(true);
    try {
      const message = await api<string>("test_ai_approval", {
        settings: {
          enabled: true,
          base_url: baseUrl.trim(),
          model: model.trim(),
          ...parsed.params,
        },
        apiKey: apiKey.trim() || null,
      });
      setNotice(message);
    } catch (e) {
      setError(String(e));
    } finally {
      setTesting(false);
    }
  }
  async function save() {
    if (busy) return;
    setError("");
    setNotice("");
    if (!/^https?:\/\/\S+$/.test(baseUrl.trim())) {
      setError("API Base URL 需以 http:// 或 https:// 开头");
      return;
    }
    if (!model.trim()) {
      setError("请填写模型名称");
      return;
    }
    if (!hasKey && !apiKey.trim()) {
      setError("请填写 API Key");
      return;
    }
    const parsed = requestParams();
    if ("error" in parsed) {
      setError(parsed.error);
      return;
    }
    setSaving(true);
    try {
      const saved = await api<RuntimeSettings>("save_ai_approval", {
        settings: {
          enabled: enableOnSave || initial.enabled,
          base_url: baseUrl.trim(),
          model: model.trim(),
          ...parsed.params,
        },
        apiKey: apiKey.trim() || null,
      });
      onSaved(saved);
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  }
  return (
    <ModalFrame
      width={560}
      className="ai-approval-modal"
      onClose={() => {
        if (!busy) onClose();
      }}
    >
      <ModalHeader title="AI 审批模型配置" />
      <ModalBody>
        <label className="field">
          <span>API Base URL</span>
          <Input
            aria-label="API Base URL"
            autoFocus
            value={baseUrl}
            placeholder="https://api.openai.com/v1"
            disabled={busy}
            onChange={(event) => setBaseUrl(event.target.value)}
          />
        </label>
        <label className="field">
          <span>API Key</span>
          <Input
            aria-label="API Key"
            type="password"
            autoComplete="off"
            value={apiKey}
            placeholder={hasKey ? "已保存，留空保持不变" : "sk-..."}
            disabled={busy}
            onChange={(event) => setApiKey(event.target.value)}
          />
        </label>
        <label className="field">
          <span>Model Name</span>
          <Input
            aria-label="Model Name"
            value={model}
            placeholder="gpt-4.1-mini"
            disabled={busy}
            onChange={(event) => setModel(event.target.value)}
          />
        </label>
        <div className="request-params">
          <div className="request-params-title">请求参数</div>
          <div className="field-row">
            <label className="field">
              <span>等待时间（秒）</span>
              <Input
                aria-label="等待时间（秒）"
                type="number"
                min={1}
                max={300}
                step={1}
                value={timeoutSecs}
                disabled={busy}
                onChange={(event) => setTimeoutSecs(event.target.value)}
              />
            </label>
            <label className="field">
              <span>最大输出 Token</span>
              <Input
                aria-label="最大输出 Token"
                type="number"
                min={1}
                max={320000}
                step={1}
                value={maxTokens}
                disabled={busy}
                onChange={(event) => setMaxTokens(event.target.value)}
              />
            </label>
            <label className="field">
              <span>温度</span>
              <Input
                aria-label="温度"
                type="number"
                min={0}
                max={2}
                step={0.1}
                value={temperature}
                disabled={busy}
                onChange={(event) => setTemperature(event.target.value)}
              />
            </label>
          </div>
          <label className="field">
            <span>额外请求参数（JSON）</span>
            <Textarea
              aria-label="额外请求参数（JSON）"
              rows={3}
              value={extraBody}
              placeholder={'{"thinking": {"type": "disabled"}}'}
              disabled={busy}
              onChange={(event) => setExtraBody(event.target.value)}
            />
          </label>
        </div>
        {notice && (
          <p className="modal-notice success" role="status">
            {notice}
          </p>
        )}
        {error && (
          <p className="modal-notice error" role="alert">
            {error}
          </p>
        )}
      </ModalBody>
      <ModalFooter
        leading={
          <Button
            variant="ghost"
            disabled={busy || !valid}
            aria-busy={testing}
            onClick={() => void test()}
          >
            <PlugZap size={14} />
            {testing ? "测试中…" : "测试连接"}
          </Button>
        }
      >
        <Button variant="outline" disabled={busy} onClick={onClose}>
          取消
        </Button>
        <Button
          disabled={busy || !valid}
          aria-busy={saving}
          onClick={() => void save()}
        >
          {saving ? "保存中…" : "保存"}
        </Button>
      </ModalFooter>
    </ModalFrame>
  );
}
