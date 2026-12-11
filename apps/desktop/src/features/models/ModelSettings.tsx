import { useCallback, useEffect, useRef, useState } from "react";
import { Button, Field } from "../../components/ui";
import { applyCodexSettings, getCodexSettings, saveCodexSettings } from "../../lib/codex-settings-api";
import type { CodexModelPreferences, CodexSettingsDocument, CodexSettingsSnapshot } from "../../lib/codex-settings-api";
import { userFacingError } from "../../lib/errors";
import { AgentSettings } from "./AgentSettings";
import "./model-settings.css";

export function ModelSettings({ active }: { active: boolean }) {
  const [snapshot, setSnapshot] = useState<CodexSettingsSnapshot | null>(null);
  const [draft, setDraft] = useState<CodexSettingsDocument | null>(null);
  const [providerId, setProviderId] = useState("");
  const [modelId, setModelId] = useState("");
  const [newModelId, setNewModelId] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const loadRef = useRef(false);
  const errorRef = useRef<HTMLDivElement>(null);

  const load = useCallback(async () => {
    if (loadRef.current) return;
    loadRef.current = true;
    setBusy(true);
    setError("");
    try {
      const next = await getCodexSettings();
      setSnapshot(next);
      setDraft(next.settings);
      setProviderId((current) => next.providers.some((p) => p.id === current) ? current : next.providers[0]?.id ?? "");
    } catch (failure) {
      setError(userFacingError(failure));
    } finally {
      loadRef.current = false;
      setBusy(false);
    }
  }, []);

  useEffect(() => { if (active && snapshot === null) void load(); }, [active, load, snapshot]);
  useEffect(() => { if (error) errorRef.current?.focus(); }, [error]);

  const provider = snapshot?.providers.find((item) => item.id === providerId);
  const providerSettings = draft?.providers[providerId] ?? {};
  const modelIds = [...new Set([...(provider?.models ?? []), ...Object.keys(providerSettings)])].sort();
  const selectedId = modelIds.includes(modelId) ? modelId : modelIds[0] ?? "";
  const preferences = providerSettings[selectedId] ?? {};
  const metadata = snapshot?.models.find((item) => item.id === selectedId);
  const effortChoices = [...new Set([...(metadata?.reasoningEfforts ?? ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"]), ...(preferences.reasoningEffort ? [preferences.reasoningEffort] : [])])];
  const dirty = Boolean(draft && snapshot && JSON.stringify(draft) !== JSON.stringify(snapshot.settings));

  function updatePreferences(patch: Partial<CodexModelPreferences>) {
    setDraft((current) => {
      if (!current || !selectedId) return current;
      return { ...current, providers: { ...current.providers, [providerId]: { ...current.providers[providerId], [selectedId]: { ...current.providers[providerId]?.[selectedId], ...patch } } } };
    });
    setNotice("");
  }

  function removePreferences() {
    setDraft((current) => {
      if (!current) return current;
      const models = { ...current.providers[providerId] };
      delete models[selectedId];
      return { ...current, providers: { ...current.providers, [providerId]: models } };
    });
  }

  function addModel() {
    const id = newModelId.trim();
    if (!/^gpt-[A-Za-z0-9_.-]+$/.test(id) || id.startsWith("gpt-image") || id.length > 256) {
      setError("请输入 GPT 文本模型 ID，例如 gpt-6.2-sol。图片生成模型不能用于 Codex 会话。");
      return;
    }
    setDraft((current) => {
      if (!current) return current;
      return { ...current, providers: { ...current.providers, [providerId]: { ...current.providers[providerId], [id]: current.providers[providerId]?.[id] ?? {} } } };
    });
    // A new ID starts with its own metadata. It never copies the current row's capabilities.
    setModelId(id);
    setNewModelId("");
    setError("");
  }

  async function save() {
    if (!draft) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const saved = await saveCodexSettings(draft);
      setDraft(saved);
      setSnapshot((current) => current ? { ...current, settings: saved } : current);
      const report = await applyCodexSettings();
      const restart = report.restartRequired ? "重新打开 Codex 会话后生效。" : "";
      setNotice(`设置已保存。${restart}${report.warnings.join("；")}`);
    } catch (failure) {
      setError(userFacingError(failure));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section className="panel codex-model-settings" aria-labelledby="codex-model-settings-title" aria-busy={busy}>
      <div className="codex-settings-heading">
        <div><h2 id="codex-model-settings-title">Codex 模型设置</h2><p>按服务商保存。选择“沿用默认”保留原有行为；能力调整仅对当前模型生效。</p></div>
        <Button variant="secondary" disabled={busy} onClick={() => void load()}>重新加载</Button>
      </div>
      {error ? <div className="model-matrix-error" role="alert" tabIndex={-1} ref={errorRef}>{error}</div> : null}
      {notice ? <p className="codex-settings-notice" role="status">{notice}</p> : null}
      {!snapshot ? <p role="status">正在读取模型设置…</p> : null}
      {snapshot && snapshot.providers.length === 0 ? <p>添加服务商后，可在这里设置 GPT 模型和官方子代理。</p> : null}
      {draft && provider ? (
        <>
          <fieldset disabled={busy} className="codex-settings-fieldset">
            <legend>服务商与模型</legend>
            <div className="codex-settings-grid">
              <Field label="服务商"><select value={providerId} onChange={(event) => { setProviderId(event.target.value); setModelId(""); }}>
                {snapshot?.providers.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
              </select></Field>
              <Field label="模型"><select value={selectedId} onChange={(event) => setModelId(event.target.value)} disabled={modelIds.length === 0}>
                {modelIds.length === 0 ? <option value="">请添加模型</option> : null}
                {modelIds.map((id) => <option key={id} value={id}>{id}</option>)}
              </select></Field>
              <Field label="添加模型 ID"><input value={newModelId} placeholder="gpt-6.2-sol" onChange={(event) => setNewModelId(event.target.value)} autoComplete="off" /></Field>
              <div className="codex-settings-inline-action"><Button disabled={!newModelId.trim()} onClick={addModel}>添加独立设置</Button></div>
            </div>
          </fieldset>
          {selectedId ? <fieldset disabled={busy} className="codex-settings-fieldset">
            <legend>{selectedId}</legend>
            <div className="codex-settings-grid">
              <Field label="显示名称"><input value={preferences.displayName ?? ""} placeholder={metadata?.displayName ?? selectedId} onChange={(event) => updatePreferences({ displayName: event.target.value || null })} maxLength={256} /></Field>
              {provider.nativeResponses ? <Field label="工具调用模式"><select value={preferences.toolMode ?? ""} onChange={(event) => {
                const mode = event.target.value;
                if (mode === "direct" || mode === "code_mode_only") updatePreferences({ toolMode: mode });
                else updatePreferences({ toolMode: null });
              }}><option value="">沿用默认</option><option value="direct">Direct · 直接调用工具</option><option value="code_mode_only">Code Mode Only · 代码统一调用</option></select></Field> : null}
              <Field label="Fast 选项"><select value={booleanChoice(preferences.fast)} onChange={(event) => updatePreferences({ fast: parseBooleanChoice(event.target.value) })}><BooleanOptions /></select></Field>
              {provider.official ? <Field label="Responses Lite · 官方账号"><select value={booleanChoice(preferences.responsesLite)} onChange={(event) => updatePreferences({ responsesLite: parseBooleanChoice(event.target.value) })}><BooleanOptions /></select></Field> : null}
              <Field label="默认服务档位"><select value={preferences.serviceTier ?? ""} onChange={(event) => updatePreferences({ serviceTier: event.target.value || null })}><option value="">沿用默认</option><option value="default">Standard</option><option value="priority">Priority / Fast</option><option value="flex">Flex</option></select></Field>
              <Field label="默认推理强度"><select value={preferences.reasoningEffort ?? ""} onChange={(event) => updatePreferences({ reasoningEffort: event.target.value || null })}><option value="">沿用默认</option>{effortChoices.map((effort) => <option key={effort} value={effort}>{effort}</option>)}</select></Field>
              <Field label="Hosted 联网搜索"><select value={preferences.hostedWebSearchDisabled === true ? "disabled" : ""} onChange={(event) => updatePreferences({ hostedWebSearchDisabled: event.target.value === "disabled" ? true : null })}><option value="">沿用默认</option><option value="disabled">禁用上游托管搜索</option></select></Field>
              {!provider.nativeResponses ? <Field label="Chat 推理开关字段"><select value={preferences.chatReasoningField ?? ""} onChange={(event) => updatePreferences({ chatReasoningField: chatReasoningField(event.target.value) })}><option value="">沿用现有转换</option><option value="reasoning_effort">仅 reasoning_effort</option><option value="thinking">thinking.type</option><option value="enable_thinking">enable_thinking</option><option value="reasoning_split">reasoning_split</option><option value="omit">不发送额外推理开关</option></select></Field> : null}
              <Field label="输入能力"><select value={modalityChoice(preferences.inputModalities)} onChange={(event) => updatePreferences({ capabilityModelId: selectedId, inputModalities: parseModalities(event.target.value) })}><option value="">沿用模型能力</option><option value="text">仅文本</option><option value="image">文本与图片</option></select></Field>
              <Field label="上下文窗口（Token）"><input type="number" min="1" max="100000000" value={preferences.contextWindow ?? ""} placeholder={String(metadata?.contextWindow ?? "沿用默认")} onChange={(event) => updatePreferences({ capabilityModelId: selectedId, contextWindow: optionalNumber(event.target.value) })} /></Field>
              <Field label="最大上下文（Token）"><input type="number" min="1" max="100000000" value={preferences.maxContextWindow ?? ""} placeholder={String(metadata?.maxContextWindow ?? "沿用默认")} onChange={(event) => updatePreferences({ capabilityModelId: selectedId, maxContextWindow: optionalNumber(event.target.value) })} /></Field>
              <Field label="自动压缩阈值（Token）"><input type="number" min="1" max="100000000" value={preferences.autoCompactTokenLimit ?? ""} placeholder={String(metadata?.autoCompactTokenLimit ?? "沿用默认")} onChange={(event) => updatePreferences({ capabilityModelId: selectedId, autoCompactTokenLimit: optionalNumber(event.target.value) })} /></Field>
            </div>
            <Field label="基础指令（留空沿用上游）"><textarea rows={5} value={preferences.baseInstructions ?? ""} onChange={(event) => updatePreferences({ baseInstructions: event.target.value || null })} maxLength={262144} /></Field>
            <p className="codex-settings-help">Fast 只展示模型已声明的加速档位。服务档位和推理强度作为默认值，保留会话中已明确选择的值。手动能力需与上游实际支持一致。</p>
            <Button variant="secondary" onClick={removePreferences}>恢复此模型默认设置</Button>
          </fieldset> : null}
          <AgentSettings value={draft.agents} models={snapshot?.models ?? []} disabled={busy} onChange={(agents) => setDraft((current) => current ? { ...current, agents } : current)} />
          <div className="codex-settings-actions"><Button disabled={busy} onClick={() => void save()}>{busy ? "正在保存…" : "保存并应用"}</Button><span>{dirty ? "有未保存的设置" : "设置已同步"}</span></div>
        </>
      ) : null}
    </section>
  );
}

function BooleanOptions() { return <><option value="">沿用默认</option><option value="true">启用</option><option value="false">禁用</option></>; }
function booleanChoice(value: boolean | null | undefined) { if (value === true) return "true"; if (value === false) return "false"; return ""; }
function parseBooleanChoice(value: string) { if (value === "true") return true; if (value === "false") return false; return null; }
function modalityChoice(value: string[] | null | undefined) { if (!value) return ""; return value.includes("image") ? "image" : "text"; }
function parseModalities(value: string) { if (!value) return null; return value === "image" ? ["text", "image"] : ["text"]; }
function optionalNumber(value: string) { return value === "" ? null : Number(value); }
function chatReasoningField(value: string): CodexModelPreferences["chatReasoningField"] {
  switch (value) { case "reasoning_effort": case "thinking": case "enable_thinking": case "reasoning_split": case "omit": return value; default: return null; }
}
