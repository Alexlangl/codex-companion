import { useId } from "react";
import { Field } from "../../components/ui";
import type { ApiKeyForm } from "./provider-types";

// Verified against CC Switch v4.0.52 codexProviderPresets.ts.
// Azure uses Microsoft's current v1 endpoint instead of the old preview query.
const GPT_PROVIDER_PRESETS = [
  { id: "aicodemirror", name: "AICodeMirror", baseUrl: "https://api.aicodemirror.ai/v1" },
  { id: "stringai", name: "StringAI", baseUrl: "https://www.string.ink/v1" },
  { id: "88api", name: "88API", baseUrl: "https://api.88api.net/v1" },
  { id: "azure", name: "Azure OpenAI", baseUrl: "https://YOUR_RESOURCE_NAME.openai.azure.com/openai/v1" },
];

export function GptProviderPresetPicker({ form, onChange, disabled }: {
  form: ApiKeyForm;
  onChange: (form: ApiKeyForm) => void;
  disabled: boolean;
}) {
  const id = useId();
  function choosePreset(value: string) {
    const preset = GPT_PROVIDER_PRESETS.find((item) => item.id === value);
    if (!preset) return;
    onChange({
      ...form,
      providerName: preset.name,
      baseUrl: preset.baseUrl,
      kind: "openai_compatible",
      model: "gpt-6.2-sol",
      azureApiKey: preset.id === "azure",
      azureDeployment: "",
      websocketUrl: "",
      usageQueryEnabled: preset.id === "88api",
      usageQueryTemplate: preset.id === "88api" ? "api88" : "general",
      usageQueryScript: "",
      usageQueryBaseUrl: "",
      usageQueryApiKey: "",
      usageQueryAccessToken: "",
      usageQueryUserId: "",
    });
  }
  return (
    <div>
      <label htmlFor={id}>GPT 供应商预设</label>
      <select id={id} disabled={disabled} defaultValue="" onChange={(event) => choosePreset(event.target.value)}>
        <option value="">选择预设（也可直接填写下方信息）</option>
        {GPT_PROVIDER_PRESETS.map((preset) => <option key={preset.id} value={preset.id}>{preset.name}</option>)}
      </select>
      <p className="field-hint">预设只填写连接信息；地址与 GPT 模型均可修改。模型是否可用取决于供应商和账号权限。</p>
    </div>
  );
}

export function AzureProviderFields({ form, onChange, editing = false }: {
  form: ApiKeyForm;
  onChange: (form: ApiKeyForm) => void;
  editing?: boolean;
}) {
  return (
    <>
      {!editing ? (
        <Field label="GPT 模型 ID（可选）">
          <input
            value={form.model}
            onChange={(event) => onChange({ ...form, model: event.target.value })}
            placeholder="gpt-6.2-sol"
            required={form.azureApiKey}
          />
        </Field>
      ) : null}
      <label className="check-row">
        <input type="checkbox" checked={form.azureApiKey} onChange={(event) => onChange({ ...form, azureApiKey: event.target.checked, azureDeployment: event.target.checked || editing ? form.azureDeployment : "", websocketUrl: "" })} />
        <span>使用 Azure API Key 认证</span>
      </label>
      {form.azureApiKey ? (
        <>
          <Field label="Azure 部署名称">
            <input
              value={form.azureDeployment}
              onChange={(event) => onChange({ ...form, azureDeployment: event.target.value })}
              placeholder="Azure 控制台中创建的部署名称"
              required
              readOnly={editing}
              maxLength={128}
              pattern="[A-Za-z0-9_.\-]+"
            />
          </Field>
          <p className="field-hint">替换地址中的 YOUR_RESOURCE_NAME。Azure 部署名称可以与 GPT 模型 ID 不同；本地代理将自动映射。Azure 使用 HTTPS Responses，需通过 Companion 本地代理启动，不支持直连；无需填写 WebSocket 地址。</p>
          {editing ? <p className="field-hint">如需使用另一个部署，请通过 Azure 预设添加对应账号，保留当前部署的会话配置。</p> : null}
        </>
      ) : null}
    </>
  );
}
