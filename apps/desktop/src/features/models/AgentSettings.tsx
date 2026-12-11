import { useState } from "react";
import { Button, Field } from "../../components/ui";
import type { CodexSettingsModel, ManagedAgentPreferences, ManagedAgentRole } from "../../lib/codex-settings-api";

type AgentSettingsProps = {
  value: ManagedAgentPreferences;
  models: CodexSettingsModel[];
  disabled: boolean;
  onChange: (value: ManagedAgentPreferences) => void;
};

export function AgentSettings({ value, models, disabled, onChange }: AgentSettingsProps) {
  const [newRole, setNewRole] = useState("");
  const [error, setError] = useState("");
  const eligible = models.filter((model) => model.officialSubagentEligible);
  const defaultMetadata = eligible.find((model) => model.id === value.defaultModel);

  function updateRole(name: string, patch: Partial<ManagedAgentRole>) {
    onChange({ ...value, roles: { ...value.roles, [name]: { ...value.roles[name], ...patch } } });
  }

  function addRole() {
    const name = newRole.trim();
    if (!/^[A-Za-z0-9_]{1,48}$/.test(name)) { setError("角色名称限 1～48 个字母、数字或下划线。"); return; }
    if (value.roles[name]) { setError("角色名称已存在。"); return; }
    const model = eligible[0];
    if (!model) { setError("当前官方目录没有可用于子代理的 GPT 模型，请先刷新模型目录。"); return; }
    onChange({ ...value, roles: { ...value.roles, [name]: { model: model.id, reasoningEffort: null, description: `${name} 子代理` } } });
    setNewRole("");
    setError("");
  }

  function removeRole(name: string) {
    const roles = { ...value.roles };
    delete roles[name];
    onChange({ ...value, roles });
  }

  return <fieldset className="codex-settings-fieldset" disabled={disabled}>
    <legend>官方子代理</legend>
    <p className="codex-settings-help">默认服务商为官方账号时写入受管角色；切到第三方时撤回，切回官方时恢复。已有的用户角色与自行修改的配置会保留。</p>
    <Field label="受管子代理配置"><select value={value.enabled ? "on" : "off"} onChange={(event) => onChange({ ...value, enabled: event.target.value === "on" })}><option value="off">关闭 · 保留 Codex 原有配置</option><option value="on">启用</option></select></Field>
    {value.enabled ? <>
      <div className="codex-settings-grid">
        <Field label="默认子代理模型"><select value={value.defaultModel ?? ""} onChange={(event) => onChange({ ...value, defaultModel: event.target.value || null, defaultReasoningEffort: null })}>
          <option value="">沿用 Codex 默认</option>
          {value.defaultModel && !defaultMetadata ? <option value={value.defaultModel}>{value.defaultModel}（当前不可用）</option> : null}
          {eligible.map((model) => <option key={model.id} value={model.id}>{model.displayName}</option>)}
        </select></Field>
        <Field label="默认子代理推理强度"><select disabled={!defaultMetadata} value={value.defaultReasoningEffort ?? ""} onChange={(event) => onChange({ ...value, defaultReasoningEffort: event.target.value || null })}><option value="">沿用模型默认</option>{defaultMetadata?.reasoningEfforts.map((effort) => <option key={effort} value={effort}>{effort}</option>)}</select></Field>
      </div>
      {Object.entries(value.roles).map(([name, role]) => {
        const metadata = eligible.find((model) => model.id === role.model);
        return <fieldset key={name} className="codex-settings-role"><legend>{`companion_${name}`}</legend><div className="codex-settings-grid">
          <Field label="角色模型"><select value={role.model} onChange={(event) => updateRole(name, { model: event.target.value, reasoningEffort: null })}>
            {!metadata ? <option value={role.model}>{role.model}（当前不可用）</option> : null}
            {eligible.map((model) => <option key={model.id} value={model.id}>{model.displayName}</option>)}
          </select></Field>
          <Field label="角色推理强度"><select value={role.reasoningEffort ?? ""} disabled={!metadata} onChange={(event) => updateRole(name, { reasoningEffort: event.target.value || null })}><option value="">沿用模型默认</option>{metadata?.reasoningEfforts.map((effort) => <option key={effort} value={effort}>{effort}</option>)}</select></Field>
          <Field label="角色描述"><input value={role.description} onChange={(event) => updateRole(name, { description: event.target.value })} maxLength={2000} required /></Field>
          <div className="codex-settings-inline-action"><Button variant="secondary" onClick={() => removeRole(name)}>移除 {name}</Button></div>
        </div></fieldset>;
      })}
      <div className="codex-settings-grid">
        <Field label="新角色名称"><input value={newRole} onChange={(event) => setNewRole(event.target.value)} aria-describedby={error ? "agent-role-error" : undefined} aria-invalid={Boolean(error)} maxLength={48} /></Field>
        <div className="codex-settings-inline-action"><Button disabled={!newRole.trim() || eligible.length === 0} onClick={addRole}>添加角色</Button></div>
      </div>
      {error ? <p id="agent-role-error" role="alert" className="model-matrix-error">{error}</p> : null}
      {eligible.length === 0 ? <p role="status">本机官方模型目录尚未提供可选模型。刷新官方模型后再配置。</p> : null}
    </> : null}
  </fieldset>;
}
