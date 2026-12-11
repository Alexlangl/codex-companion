import * as Dialog from "@radix-ui/react-dialog";
import { useMemo, useRef, useState } from "react";
import type { MouseEvent } from "react";
import { Button, Field } from "../../components/ui";
import { formatTokens } from "../../lib/format";
import type { TokenUsageBucket, TokenUsageSummary } from "../../types/domain";
import "./usage-charts.css";

type DailyUsage = NonNullable<TokenUsageSummary["byDayProvider"]>;

type UsageChartsProps = {
  buckets: TokenUsageBucket[];
  dailyProviders: DailyUsage;
  hourly: NonNullable<TokenUsageSummary["byDayHour"]>;
  providerLabel: (id: string) => string;
  onSelectDay: (day: string) => void;
  onSelectRange: (start: string, end: string) => void;
};

export function UsageCharts(props: UsageChartsProps) {
  const { buckets, dailyProviders, hourly, providerLabel, onSelectDay, onSelectRange } = props;
  const [metric, setMetric] = useState<"tokens" | "cost">("tokens");
  const [selectedDay, setSelectedDay] = useState<string | null>(null);
  const [rangeAnchor, setRangeAnchor] = useState<string | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const days = useMemo(() => heatmapDays(buckets), [buckets]);
  const maxTokens = Math.max(1, ...buckets.map((bucket) => bucket.totalTokens));
  const providers = [...new Set(dailyProviders.map((row) => row.providerId))].sort();
  const dates = [...new Set(dailyProviders.map((row) => row.day))].sort().reverse();
  const cells = new Map(dailyProviders.map((row) => [`${row.day}\0${row.providerId}`, row.usage]));
  const hours = new Map(hourly.filter((row) => row.day === selectedDay).map((row) => [row.hour, row.usage]));

  function selectDay(day: string, event: MouseEvent<HTMLButtonElement>) {
    if (event.shiftKey && rangeAnchor) {
      const start = rangeAnchor < day ? rangeAnchor : day;
      const end = rangeAnchor > day ? rangeAnchor : day;
      onSelectRange(start, end);
      return;
    }
    triggerRef.current = event.currentTarget;
    setRangeAnchor(day);
    setSelectedDay(day);
  }

  function applyDay() {
    if (!selectedDay) return;
    onSelectDay(selectedDay);
    setSelectedDay(null);
  }

  return <section className="usage-charts" aria-labelledby="usage-daily-chart-title">
    <div className="usage-heading"><h2 id="usage-daily-chart-title">每日用量</h2><p className="field-hint">点击日期查看小时明细，按住 Shift 再点另一日可筛选区间。颜色越深表示 Token 越多；展示范围内最近一年。</p></div>
    {days.length > 0 ? <ul className="usage-heatmap" aria-label="每日 Token 热力图">
      {days.map((day) => {
        const amount = day.bucket?.totalTokens ?? 0;
        const level = amount === 0 ? 0 : Math.max(1, Math.ceil(4 * amount / maxTokens));
        return <li key={day.date} className={`usage-heatmap-day usage-heatmap-level-${level}`}>
          <button type="button" onClick={(event) => selectDay(day.date, event)} title={`${day.date} · ${formatTokens(amount)} Token`} aria-label={`${day.date}，${formatTokens(amount)} Token，查看当天明细`}>
            <span>{day.date.slice(5)}</span><strong>{formatTokens(amount)}</strong>
          </button>
        </li>;
      })}
    </ul> : <p className="empty">当前范围暂无每日用量。</p>}
    <div className="usage-heading"><h3>每日 Provider 比较</h3><Field label="比较指标"><select value={metric} onChange={(event) => setMetric(event.target.value === "cost" ? "cost" : "tokens")}><option value="tokens">总 Token</option><option value="cost">估算成本</option></select></Field></div>
    {providers.length > 0 ? <div className="usage-table-scroll" role="region" aria-label="每日 Provider 比较" tabIndex={0}>
      <table className="usage-table"><caption className="sr-only">同一天各 Provider 的{metric === "cost" ? "估算成本" : "总 Token"}。未定价项目保留标记。</caption><thead><tr><th scope="col">日期</th>{providers.map((id) => <th scope="col" key={id}>{providerLabel(id)}</th>)}</tr></thead>
        <tbody>{dates.map((day) => <tr key={day}><th scope="row"><button type="button" className="usage-table-link" onClick={() => onSelectDay(day)}>{day}</button></th>{providers.map((id) => <td key={id}>{comparisonValue(cells.get(`${day}\0${id}`), metric)}</td>)}</tr>)}</tbody>
      </table>
    </div> : <p className="empty">暂无可比较的 Provider 用量。</p>}
    <Dialog.Root open={selectedDay !== null} onOpenChange={(open) => { if (!open) setSelectedDay(null); }}>
      <Dialog.Portal><Dialog.Overlay className="dialog-overlay" /><Dialog.Content className="dialog-content settings-dialog usage-day-dialog" onOpenAutoFocus={(event) => { event.preventDefault(); headingRef.current?.focus(); }} onCloseAutoFocus={(event) => { event.preventDefault(); triggerRef.current?.focus(); }}>
        <div className="dialog-header"><div><Dialog.Title className="dialog-title" tabIndex={-1} ref={headingRef}>{selectedDay} 小时明细</Dialog.Title><Dialog.Description className="dialog-description">按本地时间汇总全部事件。无请求计时的旧记录不推算首响。</Dialog.Description></div><Dialog.Close className="button button-secondary">关闭</Dialog.Close></div>
        <div className="settings-dialog-body">
          <Button onClick={applyDay}>查看该日全部统计</Button>
          <div className="usage-table-scroll" role="region" aria-label="小时用量" tabIndex={0}><table className="usage-table"><caption className="sr-only">所选日期每小时 Token 与事件数</caption><thead><tr><th scope="col">小时</th><th scope="col">Token</th><th scope="col">事件</th><th scope="col">估算成本</th></tr></thead><tbody>{Array.from({ length: 24 }, (_, hour) => <tr key={hour}><th scope="row">{String(hour).padStart(2, "0")}:00</th><td>{formatTokens(hours.get(hour)?.totalTokens ?? 0)}</td><td>{hours.get(hour)?.events ?? 0}</td><td>{comparisonValue(hours.get(hour), "cost")}</td></tr>)}</tbody></table></div>
        </div>
      </Dialog.Content></Dialog.Portal>
    </Dialog.Root>
  </section>;
}

function comparisonValue(bucket: TokenUsageBucket | undefined, metric: "tokens" | "cost") {
  if (!bucket) return "—";
  if (metric === "tokens") return formatTokens(bucket.totalTokens);
  if (bucket.pricedEvents === 0 && bucket.unpricedEvents > 0) return "未定价";
  const value = Number(bucket.cost.totalUsd);
  const formatted = Number.isFinite(value) ? `$${value.toFixed(4)}` : "—";
  return bucket.unpricedEvents > 0 ? `${formatted} + 未定价` : formatted;
}

function heatmapDays(buckets: TokenUsageBucket[]) {
  const valid = buckets.filter((bucket) => /^\d{4}-\d{2}-\d{2}$/.test(bucket.key)).sort((a, b) => a.key.localeCompare(b.key));
  const first = valid[0];
  const last = valid.at(-1);
  if (!first || !last) return [];
  const map = new Map(valid.map((bucket) => [bucket.key, bucket]));
  const end = new Date(`${last.key}T12:00:00`);
  const start = new Date(`${first.key}T12:00:00`);
  const limit = new Date(end);
  limit.setDate(limit.getDate() - 365);
  const date = start < limit ? limit : start;
  const days: { date: string; bucket?: TokenUsageBucket }[] = [];
  for (; date <= end; date.setDate(date.getDate() + 1)) {
    const key = `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`;
    days.push({ date: key, bucket: map.get(key) });
  }
  return days;
}
