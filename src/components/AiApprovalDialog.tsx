import { useState } from "react";
import { PlugZap } from "lucide-react";
import { api } from "../api";
import type { AiApprovalSettings, RuntimeSettings } from "../runtime-settings";
import { ModalFrame, ModalHeader, ModalBody, ModalFooter } from "./ModalFrame";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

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
    setTesting(true);
    try {
      const message = await api<string>("test_ai_approval", {
        settings: {
          enabled: true,
          base_url: baseUrl.trim(),
          model: model.trim(),
        },
        api_key: apiKey.trim() || null,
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
    setSaving(true);
    try {
      const saved = await api<RuntimeSettings>("save_ai_approval", {
        settings: {
          enabled: enableOnSave || initial.enabled,
          base_url: baseUrl.trim(),
          model: model.trim(),
        },
        api_key: apiKey.trim() || null,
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
      width={520}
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
