import { useState, type FormEvent } from "react";
import { Button, Field, Panel } from "../../components/ui";
import { record, textField, type RunTool, type ToolsSnapshot } from "./api";

type ImportPreview = { servers: Record<string, unknown>; revision: string; warnings: string[] };
function parsePreview(value: unknown): ImportPreview | null {
  const result = record(value);
  const servers = record(result?.servers);
  if (!result || !servers || typeof result.revision !== "string") return null;
  const warnings = Array.isArray(result.warnings) ? result.warnings.filter((warning): warning is string => typeof warning === "string") : [];
  return { servers, revision: result.revision, warnings };
}

export function McpTools({ snapshot, busy, run }: { snapshot: ToolsSnapshot; busy: boolean; run: RunTool }) {
  const [text, setText] = useState('{\n  "mcpServers": {\n    "example": { "url": "https://example.com/mcp" }\n  }\n}');
  const [preview, setPreview] = useState<ImportPreview | null>(null);
  const [editing, setEditing] = useState("");
  const [link, setLink] = useState("");
  async function previewImport(event: FormEvent): Promise<void> {
    event.preventDefault();
    setPreview(null);
    setPreview(parsePreview(await run({ kind: "mcpPreview", text })));
  }
  function edit(name: string): void {
    setLink("");
    setEditing(name);
    setText(JSON.stringify({ mcpServers: { [name]: snapshot.mcp.servers[name] } }, null, 2));
    setPreview(null);
    window.setTimeout(() => document.getElementById("mcp-import-json")?.focus(), 0);
  }
  function remove(name: string): void {
    if (window.confirm(`删除 MCP 服务 ${name}？`)) void run({ kind: "mcpRemove", name, revision: snapshot.mcp.revision });
  }
  async function save(): Promise<void> {
    if (!preview) return;
    const result = await run({ kind: "mcpSave", servers: preview.servers, revision: preview.revision });
    if (result !== null) { setPreview(null); setEditing(""); setLink(""); }
  }
  function changeText(next: string): void { setText(next); setPreview(null); setLink(""); }
  async function generateLink(name: string): Promise<void> {
    const result = await run({ kind: "mcpLink", servers: { [name]: snapshot.mcp.servers[name] } });
    setLink(textField(result, "link"));
  }
  return <>
    <Panel title="MCP 服务">
      <p>配置保留未知字段和其他 Codex 设置。连接测试会启动配置的本地程序或访问远程服务。</p>
      {Object.keys(snapshot.mcp.servers).length === 0 && <p>尚未配置 MCP 服务。</p>}
      <ul className="tools-list">{Object.entries(snapshot.mcp.servers).map(([name, config]) => <li key={name}>
        <h3>{name}</h3><p><code>{textField(config, "url", textField(config, "command"))}</code></p>
        <div className="tools-actions">
          <Button disabled={busy} onClick={() => edit(name)}>编辑</Button>
          <Button disabled={busy} variant="secondary" onClick={() => void run({ kind: "mcpTest", name })}>测试连接</Button>
          <Button disabled={busy} variant="secondary" onClick={() => void generateLink(name)}>生成导入链接</Button>
          {textField(config, "url") && <Button disabled={busy} variant="secondary" onClick={() => void run({ kind: "mcpLogin", name })}>OAuth 登录</Button>}
          {textField(config, "url") && <Button disabled={busy} variant="secondary" onClick={() => void run({ kind: "mcpLogout", name })}>退出授权</Button>}
          <Button disabled={busy} variant="danger" onClick={() => remove(name)}>删除</Button>
        </div>
      </li>)}</ul>
    </Panel>
    <Panel title={editing ? `编辑 ${editing}` : "新增 / 导入 MCP"}>
      <form onSubmit={(event) => void previewImport(event)} className="tools-form">
        <Field label="JSON、TOML 或 MCP 深链接（必填）"><textarea id="mcp-import-json" required disabled={busy} rows={12} spellCheck={false} value={text} onChange={(event) => changeText(event.target.value)} aria-describedby="mcp-import-help" /></Field>
        <p id="mcp-import-help">支持 mcpServers、Codex mcp_servers TOML、服务名称映射和 ccswitch:// MCP 链接。完整预览 command、args、env、url、请求头等字段后保存。链接只在这里解析，不会自动执行或打开网站。</p>
        <Button type="submit" disabled={busy || !text.trim()}>预览配置变更</Button>
      </form>
      {preview && <section aria-label="MCP 变更预览" className="tools-preview">
        <h3>将保存 {Object.keys(preview.servers).length} 个服务</h3>
        <ul>{preview.warnings.map((warning) => <li key={warning}>{warning}</li>)}</ul>
        <pre>{JSON.stringify(preview.servers, null, 2)}</pre>
        <Button disabled={busy} onClick={() => void save()}>确认保存配置</Button>
      </section>}
      {link && <section aria-label="MCP 导入链接">
        <p id="mcp-link-warning">链接包含完整配置，可能含 env 或请求头中的令牌。请只分享给可信接收方。本应用可粘贴导入，未注册系统全局链接处理。</p>
        <Field label="MCP 导入链接"><textarea readOnly rows={5} value={link} aria-describedby="mcp-link-warning" onFocus={(event) => event.currentTarget.select()} /></Field>
      </section>}
    </Panel>
  </>;
}
