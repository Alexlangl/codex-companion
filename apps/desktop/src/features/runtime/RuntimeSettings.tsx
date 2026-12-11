import { useEffect, useState } from "react";
import { Button, Field, Panel } from "../../components/ui";
import { ConfirmAction } from "../../components/ConfirmAction";
import { userFacingError } from "../../lib/errors";
import type { ProviderConfig } from "../../types/domain";
import { runtimeApi, type AccountProxy, type RuntimePreferences, type SshSyncPreview, type SshSyncHistory, type SshTarget } from "./runtime-api";
import "./runtime-settings.css";

function syncStatusLabel(status: SshSyncHistory["status"]): string {
  if (status === "pending") return "结果待确认";
  if (status === "applied") return "已应用";
  return "已撤回";
}

function emptyTarget(): SshTarget {
  return { id: crypto.randomUUID(), name: "", destination: "", port: 22, codexDir: "", identityFile: null, knownHostsFile: null };
}

export function RuntimeSettings({ providers }: { providers: ProviderConfig[] }) {
  const [preferences, setPreferences] = useState<RuntimePreferences | null>(null);
  const [providerId, setProviderId] = useState(providers[0]?.id ?? "");
  const [target, setTarget] = useState<SshTarget>(emptyTarget);
  const [preview, setPreview] = useState<SshSyncPreview | null>(null);
  const [history, setHistory] = useState<SshSyncHistory[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  const proxy = preferences?.accountProxies[providerId] ?? { mode: "inherit" };

  useEffect(() => {
    let disposed = false;
    void runtimeApi.history().then((entries) => { if (!disposed) setHistory(entries); }).catch((cause) => { if (!disposed) setError(userFacingError(cause)); });
    void runtimeApi.load().then((value) => { if (!disposed) setPreferences(value); }).catch((cause) => { if (!disposed) setError(userFacingError(cause)); });
    return () => { disposed = true; };
  }, []);

  async function run(action: () => Promise<void>): Promise<void> {
    setBusy(true); setError(""); setMessage("");
    try { await action(); } catch (cause) { setError(userFacingError(cause)); } finally { setBusy(false); }
  }
  function changeProxy(next: AccountProxy): void {
    if (!preferences) return;
    setPreferences({ ...preferences, accountProxies: { ...preferences.accountProxies, [providerId]: next } });
  }
  async function save(): Promise<void> {
    if (!preferences) return;
    setPreferences(await runtimeApi.save(preferences));
    setMessage("设置已保存；账号下次请求使用新出口，重新启动客户端后应用启动环境。");
  }
  async function saveDirectory(): Promise<void> {
    await save();
    setMessage("Codex 目录设置已保存，下次启动生效；现有文件保留在原目录。");
  }
  async function saveTarget(): Promise<void> {
    if (!preferences) return;
    const next = { ...preferences, sshTargets: [...preferences.sshTargets.filter((item) => item.id !== target.id), target] };
    setPreferences(await runtimeApi.save(next)); setTarget(emptyTarget()); setPreview(null); setMessage("SSH 主机已保存。");
  }
  async function applyPreview(): Promise<void> {
    if (!preview) return;
    setBusy(true);
    try {
      const result = await runtimeApi.apply(preview.id);
      setPreview(null); setMessage(`同步完成，保留会话历史，更新 ${result.migratedRows} 条索引。`);
    } finally {
      const entries = await runtimeApi.history().catch(() => null);
      if (entries) setHistory(entries);
      setBusy(false);
    }
  }

  return (
    <div className="settings-grid runtime-settings" aria-busy={busy}>
      {error && <p className="error-banner" role="alert">{error}</p>}
      {message && <p role="status">{message}</p>}
      <Panel title="Codex 配置目录">
        <p className="muted">显式 CODEX_COMPANION_CODEX_DIR 环境变量优先。留空时跟随 CODEX_HOME 或默认目录；已有配置与会话文件不会自动搬迁。</p>
        <Field label="Codex 绝对目录（可选）"><input value={preferences?.codexDir ?? ""} disabled={busy || !preferences} placeholder="例如 /Users/name/.codex-work" onChange={(event) => { if (preferences) setPreferences({ ...preferences, codexDir: event.target.value || null }); }} /></Field>
        <Button disabled={busy || !preferences} onClick={() => void run(saveDirectory)}>保存目录</Button>
      </Panel>
      <Panel title="默认网络出口">
        <p className="muted">账号选择“跟随默认”时使用此设置。未配置独立默认出口时，沿用环境与系统代理。</p>
        <Field label="默认代理方式">
          <select disabled={busy || !preferences} value={preferences?.globalProxy.mode ?? "inherit"} onChange={(event) => {
            if (!preferences) return;
            const mode = event.target.value;
            if (mode === "url") setPreferences({ ...preferences, globalProxy: { mode, url: "", bypass: [] } });
            else if (mode === "direct" || mode === "inherit") setPreferences({ ...preferences, globalProxy: { mode } });
          }}>
            <option value="inherit">跟随环境与系统代理</option><option value="direct">直连</option><option value="url">指定代理</option>
          </select>
        </Field>
        {preferences?.globalProxy.mode === "url" && <Field label="默认代理 URL（必填）"><input type="password" autoComplete="off" required disabled={busy} value={preferences.globalProxy.url} placeholder="http://127.0.0.1:7890" onChange={(event) => { if (preferences.globalProxy.mode === "url") setPreferences({ ...preferences, globalProxy: { ...preferences.globalProxy, url: event.target.value } }); }} /></Field>}
        <Button disabled={busy || !preferences} onClick={() => void run(save)}>保存默认出口</Button>
      </Panel>
      <Panel title="账号代理">
        <p className="muted">跟随环境与系统代理，或为账号指定独立出口。回环地址始终直连。切回“跟随系统”可恢复原有代理方式。</p>
        <Field label="账号">
          <select value={providerId} disabled={busy} onChange={(event) => { setProviderId(event.target.value); setPreview(null); }}>
            {providers.map((provider) => <option key={provider.id} value={provider.id}>{provider.name}</option>)}
          </select>
        </Field>
        <Field label="代理方式">
          <select value={proxy.mode} disabled={busy || !preferences || !providerId} onChange={(event) => {
            const mode = event.target.value;
            if (mode === "url") changeProxy({ mode, url: "", bypass: [] });
            else if (mode === "direct" || mode === "inherit") changeProxy({ mode });
          }}>
            <option value="inherit">跟随默认出口</option>
            <option value="direct">强制直连</option>
            <option value="url">独立代理</option>
          </select>
        </Field>
        {proxy.mode === "url" && <>
          <Field label="代理 URL（必填）"><input type="password" autoComplete="off" required value={proxy.url} placeholder="http://127.0.0.1:7890 或 socks5h://127.0.0.1:1080" disabled={busy} onChange={(event) => changeProxy({ ...proxy, url: event.target.value })} /></Field>
          <Field label="额外绕过地址（逗号分隔）"><input value={proxy.bypass.join(", ")} disabled={busy} placeholder=".internal.example, 10.0.0.0/8" onChange={(event) => changeProxy({ ...proxy, bypass: event.target.value.split(",").map((value) => value.trim()).filter(Boolean) })} /></Field>
        </>}
        <div className="button-row">
          <Button disabled={busy || !preferences} onClick={() => void run(save)}>保存代理</Button>
          <Button variant="secondary" disabled={busy || !providerId} onClick={() => void run(async () => { await save(); const result = await runtimeApi.probe(providerId); setMessage(`出口 ${result.ip} · ${result.country} · ${result.elapsedMs} ms`); })}>保存并检测出口</Button>
          <Button variant="ghost" disabled={busy} onClick={() => void run(async () => { setPreferences(await runtimeApi.load()); setPreview(null); setMessage("已重新加载设置。"); })}>重新加载</Button>
        </div>
      </Panel>
      <Panel title="Codex SSH 同步">
        <p className="muted">使用已在 known_hosts 验证过的主机和 SSH 密钥。远端需要 Python 3.11+。配置与凭据仅通过 SSH 传输；已有会话只允许同源账号续接。</p>
        <form onSubmit={(event) => { event.preventDefault(); void run(saveTarget); }}>
          <Field label="主机名称（必填）"><input value={target.name} required disabled={busy} onChange={(event) => setTarget({ ...target, name: event.target.value })} /></Field>
          <Field label="SSH 目标（必填）"><input value={target.destination} required disabled={busy} placeholder="user@host 或 ~/.ssh/config 中的主机别名" onChange={(event) => setTarget({ ...target, destination: event.target.value })} /></Field>
          <Field label="端口"><input type="number" min={1} max={65535} value={target.port} required disabled={busy} onChange={(event) => setTarget({ ...target, port: Number(event.target.value) })} /></Field>
          <Field label="远端 Codex 绝对目录（必填）"><input value={target.codexDir} required disabled={busy} placeholder="/home/user/.codex" onChange={(event) => setTarget({ ...target, codexDir: event.target.value })} /></Field>
          <Field label="本机密钥路径（可选）"><input value={target.identityFile ?? ""} disabled={busy} onChange={(event) => setTarget({ ...target, identityFile: event.target.value || null })} /></Field>
          <Field label="known_hosts 路径（可选）"><input value={target.knownHostsFile ?? ""} disabled={busy} onChange={(event) => setTarget({ ...target, knownHostsFile: event.target.value || null })} /></Field>
          <Button type="submit" disabled={busy || !preferences}>保存主机</Button>
        </form>
        <ul>
          {preferences?.sshTargets.map((item) => <li key={item.id}>
            <p><strong>{item.name}</strong> · {item.destination}:{item.port} · {item.codexDir}</p>
            <div className="button-row">
              <Button variant="secondary" disabled={busy} onClick={() => setTarget(item)}>编辑</Button>
              <Button variant="secondary" disabled={busy} onClick={() => void run(async () => { const result = await runtimeApi.check(item.id); setMessage(`连接正常 · Python ${result.pythonVersion}`); })}>检查连接</Button>
              <Button disabled={busy || !providerId} onClick={() => void run(async () => { await save(); setPreview(await runtimeApi.preview(item.id, providerId)); })}>预览同步所选账号</Button>
              <ConfirmAction title="移除 SSH 主机" description="只移除本机设置，保留远端配置和会话。" disabled={busy} onConfirm={async () => {
                if (!preferences) return;
                setBusy(true);
                try {
                  setPreferences(await runtimeApi.save({ ...preferences, sshTargets: preferences.sshTargets.filter((entry) => entry.id !== item.id) }));
                  setPreview(null);
                } finally { setBusy(false); }
              }}>移除</ConfirmAction>
            </div>
          </li>)}
        </ul>
        {preview && <section aria-label="同步预览">
          <h3>同步预览</h3>
          <p>目标：{preferences?.sshTargets.find((item) => item.id === preview.targetId)?.name}；账号：{providers.find((item) => item.id === preview.providerId)?.name}。</p>
          <p>更新 {preview.files.join("、")}，保留原文件备份及会话。预览五分钟内有效。</p>
          <ConfirmAction title="应用 SSH 同步" description="将所选账号的配置与登录凭据写入预览中的远端目录；原文件会保留备份。" disabled={busy} onConfirm={applyPreview}>应用同步</ConfirmAction>
        </section>}
        {history.length > 0 && <section aria-label="SSH 同步记录"><h3>同步记录</h3><ul>
          {history.map((entry) => <li key={entry.operationId}>
            <p>{entry.destination} · {entry.codexDir} · {new Date(entry.createdAt).toLocaleString()} · {syncStatusLabel(entry.status)}</p>
            {entry.status !== "restored" && <ConfirmAction title="撤回 SSH 同步" description={`恢复 ${entry.destination} 的 ${entry.codexDir}；若远端已有后续修改，将保留修改并报告冲突。`} disabled={busy} onConfirm={async () => {
              setBusy(true);
              try {
                await runtimeApi.rollback(entry.targetId, entry.operationId);
                setHistory((entries) => entries.map((item) => item.operationId === entry.operationId ? { ...item, status: "restored" } : item));
                setMessage("已恢复同步前的远端配置。");
              } finally { setBusy(false); }
            }}>撤回同步</ConfirmAction>}
          </li>)}
        </ul></section>}
      </Panel>
    </div>
  );
}
