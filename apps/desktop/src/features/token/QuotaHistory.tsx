import { invoke, isTauri } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import { Button, Field, Panel } from "../../components/ui";
import { userFacingError } from "../../lib/errors";
import { formatTime } from "../../lib/format";
import { providerAccountTitle } from "../../lib/provider-display";
import type { CompanionStatus } from "../../types/domain";

type Point = { providerId: string; pool: string; label: string; observedAt: string; remainingPercent: number; resetAt: string | null; windowMinutes: number | null };
function pace(point: Point): string {
  if (!point.resetAt || !point.windowMinutes) return "缺少窗口信息";
  const observed = Date.parse(point.observedAt);
  if (!Number.isFinite(observed) || Date.now() - observed > 180_000) return "历史快照";
  const timeRemaining = Math.max(0, Math.min(100, (Date.parse(point.resetAt) - observed) / (point.windowMinutes * 600)));
  if (!Number.isFinite(timeRemaining)) return "未知";
  const delta = point.remainingPercent - timeRemaining;
  return `${delta >= 0 ? "低于" : "高于"}均匀消耗 ${Math.abs(delta).toFixed(1)} 个百分点`;
}

export function QuotaHistory({ status }: { status: CompanionStatus }) {
  const providers = Object.values(status.config.providers).filter((p) => p.kind === "official_codex");
  const [providerId, setProviderId] = useState(providers[0]?.id ?? "");
  const [days, setDays] = useState(7);
  const [refresh, setRefresh] = useState(0);
  const [history, setHistory] = useState<Point[]>([]);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  useEffect(() => {
    let current = true;
    setLoading(true);
    const load = isTauri() ? invoke<Point[]>("get_quota_history", { providerId: providerId || null, from: new Date(Date.now() - days * 86400_000).toISOString(), to: new Date().toISOString() }) : Promise.resolve([]);
    void load.then((points) => { if (current) { setHistory(points); setError(""); } })
      .catch((cause) => { if (current) setError(userFacingError(cause)); })
      .finally(() => { if (current) setLoading(false); });
    return () => { current = false; };
  }, [providerId, days, refresh]);
  const account = status.config.providers[providerId]?.account;
  const pools = { codex: account?.quotaWindows ?? [], ...account?.modelQuotaWindows };
  const current = Object.entries(pools).flatMap(([pool, windows]) => windows.map((window): Point => ({
    providerId, pool, label: window.label, remainingPercent: window.remainingPercent, resetAt: window.resetAt ?? null,
    windowMinutes: window.windowMinutes ?? null, observedAt: account?.quotaUpdatedAt?.[`${pool}:${window.label}`] ?? account?.lastRefreshAt ?? "",
  })));
  return <Panel eyebrow="官号" title="配额与消耗节奏">
    <div className="form-grid">
      <Field label="账号"><select value={providerId} onChange={(event) => setProviderId(event.target.value)}><option value="">全部账号历史</option>{providers.map((provider) => <option key={provider.id} value={provider.id}>{providerAccountTitle(provider)}</option>)}</select></Field>
      <Field label="历史区间"><select value={days} onChange={(event) => setDays(Number(event.target.value))}><option value={1}>最近一天</option><option value={7}>最近一周</option><option value={30}>最近一个月</option><option value={90}>最近三个月</option></select></Field>
      <Button variant="secondary" disabled={loading} onClick={() => setRefresh((value) => value + 1)}>刷新历史</Button>
    </div>
    <p className="field-hint">额度来自服务端快照，模型专属额度单独展示。历史最多保存 90 天；同一分钟合并记录。</p>
    {error ? <p role="alert" className="error-banner">{error}</p> : null}
    <div className="table-scroll"><table className="data-table"><caption>当前额度与窗口消耗节奏</caption><thead><tr><th scope="col">额度池</th><th scope="col">窗口</th><th scope="col">剩余</th><th scope="col">重置时间</th><th scope="col">更新于</th><th scope="col">节奏</th></tr></thead><tbody>
      {current.map((point) => <tr key={`${point.pool}:${point.label}`}><td>{point.pool}</td><td>{point.label}</td><td>{point.remainingPercent.toFixed(1)}%</td><td>{formatTime(point.resetAt)}</td><td>{formatTime(point.observedAt)}</td><td>{pace(point)}</td></tr>)}
      {!current.length ? <tr><td colSpan={6}>选择有配额快照的官方账号查看当前额度。</td></tr> : null}
    </tbody></table></div>
    <details><summary>配额历史（{history.length} 条）</summary><p role="status">{loading ? "读取中" : "已读取"}，展示最近 200 条。最多读取 10,000 条。</p>
      <div className="table-scroll"><table className="data-table"><caption>服务端配额快照历史</caption><thead><tr><th scope="col">时间</th><th scope="col">账号</th><th scope="col">额度池／窗口</th><th scope="col">剩余</th></tr></thead><tbody>{history.slice(0, 200).map((point) => <tr key={`${point.providerId}:${point.pool}:${point.label}:${point.observedAt}`}><td>{formatTime(point.observedAt)}</td><td>{status.config.providers[point.providerId]?.name ?? point.providerId}</td><td>{point.pool} / {point.label}</td><td>{point.remainingPercent.toFixed(1)}%</td></tr>)}</tbody></table></div>
    </details>
  </Panel>;
}
