import { invoke, isTauri } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { Button, Field, Panel } from "../../components/ui";
import { userFacingError } from "../../lib/errors";
import { formatTime } from "../../lib/format";
import type { SessionSummary } from "../../types/domain";
import "./session-content.css";

type Entry = { index: number; timestamp: string | null; kind: string; text: string };
type ContentPage = { path: string; entries: Entry[]; nextOffset: number | null; truncated: boolean };
const names: Record<string, string> = { user: "用户", assistant: "助手", tool: "工具调用", tool_result: "工具结果", goal: "目标", turn: "轮次" };
export function cancelSessionRequest(requestId: string): void {
  if (isTauri()) void invoke("cancel_session_search", { requestId }).catch(() => undefined);
}
function read(codexDir: string, path: string, offset: number, limit: number, requestId: string): Promise<ContentPage> {
  if (!isTauri()) return Promise.resolve({ path, entries: [], nextOffset: null, truncated: false });
  return invoke<ContentPage>("get_session_content", { codexDir, path, offset, limit, requestId });
}

export function SessionContent({ codexDir, session, onClose }: { codexDir: string; session: SessionSummary; onClose: () => void }) {
  const [entries, setEntries] = useState<Entry[]>([]);
  const [next, setNext] = useState<number | null>(null);
  const [truncated, setTruncated] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [query, setQuery] = useState("");
  const [tools, setTools] = useState(false);
  const pending = useRef("");
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    const id = crypto.randomUUID(); pending.current = id;
    setBusy(true); setEntries([]); setError(""); setNext(null); setQuery(""); setTruncated(false);
    heading.current?.focus();
    void read(codexDir, session.path, 0, 100, id).then((page) => {
      if (pending.current === id) { setEntries(page.entries); setNext(page.nextOffset); setTruncated(page.truncated); }
    }).catch((cause) => { if (pending.current === id) setError(userFacingError(cause)); })
      .finally(() => { if (pending.current === id) setBusy(false); });
    return () => { cancelSessionRequest(id); if (pending.current) cancelSessionRequest(pending.current); pending.current = ""; };
  }, [codexDir, session.path]);
  async function more(): Promise<void> {
    if (next === null || busy) return;
    const id = crypto.randomUUID(); pending.current = id; setBusy(true); setError("");
    try {
      const page = await read(codexDir, session.path, next, 100, id);
      if (pending.current !== id) return;
      setEntries((current) => [...current, ...page.entries]); setNext(page.nextOffset); setTruncated((value) => value || page.truncated);
    } catch (cause) { if (pending.current === id) setError(userFacingError(cause)); }
    finally { if (pending.current === id) setBusy(false); }
  }
  async function download(format: "json" | "md"): Promise<void> {
    const id = crypto.randomUUID(); pending.current = id; setBusy(true); setError("");
    try {
      const page = await read(codexDir, session.path, 0, 10000, id);
      if (pending.current !== id) return;
      if (page.nextOffset !== null || page.truncated) throw new Error("会话超过单次完整导出上限，未导出不完整文件。可从原始会话文件读取全部内容。");
      const text = format === "json" ? JSON.stringify({ sessionId: session.id, title: session.title, entries: page.entries }, null, 2)
        : `# ${session.title}\n\n${page.entries.map((entry) => `## ${names[entry.kind] ?? entry.kind} · ${entry.timestamp ?? ""}\n\n${entry.text}`).join("\n\n")}`;
      const url = URL.createObjectURL(new Blob([text], { type: format === "json" ? "application/json;charset=utf-8" : "text/markdown;charset=utf-8" }));
      const anchor = document.createElement("a"); anchor.href = url; anchor.download = `codex-${session.id.replace(/[^a-zA-Z0-9_-]/g, "_")}.${format}`;
      document.body.append(anchor); anchor.click(); anchor.remove(); window.setTimeout(() => URL.revokeObjectURL(url), 1000);
    } catch (cause) { if (pending.current === id) setError(userFacingError(cause)); }
    finally { if (pending.current === id) setBusy(false); }
  }
  function cancel(): void { cancelSessionRequest(pending.current); pending.current = ""; setBusy(false); }
  const visible = entries.filter((entry) => (tools || !entry.kind.startsWith("tool")) && entry.text.toLocaleLowerCase().includes(query.toLocaleLowerCase()));
  return <Panel eyebrow="会话详情" title={session.title}>
    <h3 tabIndex={-1} ref={heading}>消息与目标时间线</h3>
    <div className="session-content-actions">
      <Button variant="secondary" onClick={onClose}>关闭详情</Button>
      <Button variant="secondary" disabled={busy} onClick={() => void download("md")}>导出 Markdown</Button>
      <Button variant="secondary" disabled={busy} onClick={() => void download("json")}>导出 JSON</Button>
      {busy ? <Button variant="secondary" onClick={cancel}>取消读取</Button> : null}
    </div>
    <Field label="在已加载的消息中查找"><input type="search" value={query} onChange={(event) => setQuery(event.target.value)} /></Field>
    <label className="toggle-row"><input type="checkbox" checked={tools} onChange={(event) => setTools(event.target.checked)} />显示工具调用及结果</label>
    <p role="status" className="field-hint">已加载 {entries.length} 条，当前显示 {visible.length} 条。{busy ? "正在读取…" : ""}</p>
    {truncated ? <p role="status">部分超大记录已截断。原始会话文件保持完整。</p> : null}
    {error ? <p role="alert" className="error-banner">{error}</p> : null}
    <ol className="session-timeline">{visible.map((entry) => <li key={entry.index}><details open={entry.kind === "goal" || entry.kind === "user"}><summary>{names[entry.kind] ?? entry.kind} · {formatTime(entry.timestamp)}</summary><pre>{entry.text}</pre></details></li>)}</ol>
    {next !== null ? <Button disabled={busy} onClick={() => void more()}>加载更多消息</Button> : null}
  </Panel>;
}
