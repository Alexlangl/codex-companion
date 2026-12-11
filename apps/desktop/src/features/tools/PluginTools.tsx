import { useState, type FormEvent } from "react";
import { Button, Field, Panel } from "../../components/ui";
import { record, recordArray, textField, type RunTool, type ToolsSnapshot } from "./api";

type PluginView = "installed" | "discover" | "marketplaces";
export function PluginTools({ snapshot, busy, run }: { snapshot: ToolsSnapshot; busy: boolean; run: RunTool }) {
  const [view, setView] = useState<PluginView>("installed");
  const [query, setQuery] = useState("");
  const [source, setSource] = useState("");
  const plugins = record(snapshot.plugins);
  const listKey = view === "discover" ? "available" : "installed";
  const entries = recordArray(plugins?.[listKey]).filter((entry) => `${textField(entry, "name")} ${textField(entry, "pluginId")}`.toLocaleLowerCase().includes(query.toLocaleLowerCase()));
  const markets = recordArray(record(snapshot.marketplaces)?.marketplaces ?? snapshot.marketplaces);

  function addMarketplace(event: FormEvent): void {
    event.preventDefault();
    void run({ kind: "marketplaceAdd", source: source.trim() });
  }
  function removePlugin(id: string): void {
    if (window.confirm(`卸载插件 ${id}？`)) void run({ kind: "pluginRemove", id });
  }
  function removeMarketplace(name: string): void {
    if (window.confirm(`移除市场 ${name}？`)) void run({ kind: "marketplaceRemove", name });
  }
  return <Panel title="Plugins 与市场">
    <div className="tools-actions" aria-label="插件视图">
      <Button variant={view === "installed" ? "default" : "secondary"} onClick={() => setView("installed")}>已安装</Button>
      <Button variant={view === "discover" ? "default" : "secondary"} onClick={() => setView("discover")}>发现</Button>
      <Button variant={view === "marketplaces" ? "default" : "secondary"} onClick={() => setView("marketplaces")}>市场</Button>
      <Button disabled={busy || !snapshot.cli} onClick={() => void run({ kind: view === "marketplaces" ? "marketplacesRefresh" : "pluginsRefresh" })}>刷新列表</Button>
      <Button disabled={busy || !snapshot.cli} variant="secondary" onClick={() => void run({ kind: "login" })}>登录 Codex</Button>
    </div>
    <p>列表按需刷新，失败时保留上次成功结果。插件需要服务授权时，请在 MCP 页面选择对应服务登录。</p>
    {view !== "marketplaces" && <>
      <Field label="搜索插件"><input value={query} onChange={(event) => setQuery(event.target.value)} type="search" /></Field>
      {!plugins && <p>点击刷新列表读取已安装插件和可用插件。</p>}
      {plugins && entries.length === 0 && <p>没有匹配的插件。</p>}
      <ul className="tools-list">{entries.map((entry) => {
        const id = textField(entry, "pluginId");
        const name = textField(entry, "name", id);
        const enabled = entry.enabled === true;
        const installed = entry.installed === true;
        const unavailable = entry.installPolicy === "NOT_AVAILABLE";
        return <li key={id}>
          <h3>{name}</h3><p><code>{id}</code> · {textField(entry, "version", "版本未声明")}</p>
          {installed && <p>{enabled ? "已启用" : "已停用"}</p>}
          <div className="tools-actions">
            {!installed && <Button disabled={busy || unavailable || !id} onClick={() => void run({ kind: "pluginInstall", id })}>安装</Button>}
            {installed && <Button disabled={busy || !id} onClick={() => void run({ kind: "pluginEnabled", id, enabled: !enabled })}>{enabled ? "停用" : "启用"}</Button>}
            {installed && <Button disabled={busy || !id} variant="secondary" onClick={() => void run({ kind: "pluginUpdate", id })}>更新</Button>}
            {installed && <Button disabled={busy || !id} variant="danger" onClick={() => removePlugin(id)}>卸载</Button>}
          </div>
        </li>;
      })}</ul>
    </>}
    {view === "marketplaces" && <>
      <form onSubmit={addMarketplace} className="tools-form">
        <Field label="市场来源（必填）"><input required value={source} onChange={(event) => setSource(event.target.value)} aria-describedby="market-source-help" /></Field>
        <p id="market-source-help">支持 GitHub owner/repo、Git URL 或本地目录。添加会下载市场内容。</p>
        <Button type="submit" disabled={busy || !source.trim() || !snapshot.cli}>添加市场</Button>
      </form>
      {!snapshot.marketplaces && <p>点击刷新列表读取市场。</p>}
      <ul className="tools-list">{markets.map((market) => {
        const name = textField(market, "name", textField(market, "marketplaceName"));
        const source = record(market.source);
        return <li key={name}><h3>{name}</h3><p>{textField(source, "source", textField(market, "path"))}</p>
          <div className="tools-actions"><Button disabled={busy || !name} onClick={() => void run({ kind: "marketplaceUpdate", name })}>刷新市场</Button><Button disabled={busy || !name} variant="danger" onClick={() => removeMarketplace(name)}>移除</Button></div>
        </li>;
      })}</ul>
    </>}
  </Panel>;
}
