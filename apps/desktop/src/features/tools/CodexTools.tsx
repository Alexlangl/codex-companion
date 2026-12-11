import { useEffect, useRef, useState } from "react";
import { Button, Panel } from "../../components/ui";
import { cancelToolTask, getToolTask, startTool, textField, toolsSnapshot, type ToolAction, type ToolsSnapshot, type ToolTask } from "./api";
import { PluginTools } from "./PluginTools";
import { SkillTools } from "./SkillTools";
import { McpTools } from "./McpTools";
import "./tools.css";

type Section = "cli" | "plugins" | "skills" | "mcp";
const SECTIONS = [{ id: "cli", label: "CLI" }, { id: "plugins", label: "Plugins" }, { id: "skills", label: "Skills" }, { id: "mcp", label: "MCP" }] as const;
const PLUGIN_WRITES = new Set(["pluginInstall", "pluginUpdate", "pluginRemove", "pluginEnabled"]);
const MARKET_WRITES = new Set(["marketplaceAdd", "marketplaceUpdate", "marketplaceRemove"]);

export function CodexTools({ active, codexDir }: { active: boolean; codexDir: string }) {
  const [section, setSection] = useState<Section>("plugins");
  const [snapshot, setSnapshot] = useState<ToolsSnapshot | null>(null);
  const [snapshotHome, setSnapshotHome] = useState("");
  const [task, setTask] = useState<ToolTask | null>(null);
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  const [isLoading, setLoading] = useState(false);
  const [isStarting, setStarting] = useState(false);
  const [latest, setLatest] = useState("");
  const generation = useRef(0);
  const mounted = useRef(true);
  const running = isStarting || task?.state === "running";
  const busy = running || task?.state === "interrupted";

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; generation.current += 1; };
  }, []);

  useEffect(() => {
    if (!active) return;
    const current = ++generation.current;
    setLoading(true);
    setSnapshot(null);
    setTask(null);
    setStarting(false);
    setError("");
    void toolsSnapshot(codexDir).then((next) => {
      if (current !== generation.current || !mounted.current) return;
      setSnapshot(next);
      setSnapshotHome(codexDir);
      const restored = next.tasks.find((entry) => entry.state === "interrupted") ?? next.tasks.find((entry) => entry.state === "running") ?? null;
      setTask(restored);
      if (restored?.error) setError(restored.error);
    }).catch((reason: unknown) => {
      if (current === generation.current && mounted.current) setError(String(reason));
    }).finally(() => {
      if (current === generation.current && mounted.current) setLoading(false);
    });
  }, [active, codexDir]);

  useEffect(() => {
    if (task?.state !== "running") return;
    const current = generation.current;
    const timer = window.setInterval(() => {
      void getToolTask(task.id).then((next) => {
        if (current !== generation.current || !mounted.current) return;
        setTask(next);
        if (next.state !== "running") {
          if (next.error) setError(next.error);
          void toolsSnapshot(codexDir).then((updated) => {
            if (current === generation.current && mounted.current) { setSnapshot(updated); setSnapshotHome(codexDir); }
          }).catch((reason: unknown) => {
            if (current === generation.current && mounted.current) setError(String(reason));
          });
        }
      }).catch((reason: unknown) => {
        if (current === generation.current && mounted.current) setError(String(reason));
      });
    }, 700);
    return () => window.clearInterval(timer);
  }, [codexDir, task?.id, task?.state]);

  async function waitForTask(initial: ToolTask, current: number): Promise<ToolTask> {
    let next = initial;
    while (next.state === "running") {
      await new Promise((resolve) => window.setTimeout(resolve, 500));
      next = await getToolTask(next.id);
      if (mounted.current && current === generation.current) setTask(next);
    }
    if (next.state !== "succeeded") throw new Error(next.error ?? "操作未完成");
    return next;
  }

  async function run(action: ToolAction): Promise<unknown> {
    const current = generation.current;
    setStarting(true);
    setError("");
    setMessage("");
    try {
      const initial = await startTool(codexDir, action);
      if (mounted.current && current === generation.current) setTask(initial);
      const completed = await waitForTask(initial, current);
      if (PLUGIN_WRITES.has(action.kind)) {
        await waitForTask(await startTool(codexDir, { kind: "pluginsRefresh" }), current);
      }
      if (MARKET_WRITES.has(action.kind)) {
        await waitForTask(await startTool(codexDir, { kind: "marketplacesRefresh" }), current);
      }
      const next = await toolsSnapshot(codexDir);
      if (mounted.current && current === generation.current) {
        setSnapshot(next);
        setSnapshotHome(codexDir);
        setMessage(textField(completed.result, "message", "操作已完成"));
        if (action.kind === "cliCheck") setLatest(textField(completed.result, "latest"));
      }
      return completed.result;
    } catch (reason) {
      if (mounted.current && current === generation.current) setError(String(reason));
      return null;
    } finally {
      if (mounted.current && current === generation.current) setStarting(false);
    }
  }

  function cancel(): void {
    if (!task) return;
    void cancelToolTask(task.id).catch((reason: unknown) => setError(String(reason)));
    setMessage("正在取消；已完成的安装或配置写入会保留。");
  }

  const source = snapshot?.cli;
  return (
    <div className="codex-tools" hidden={!active}>
      <Panel title="Codex 工具管理" eyebrow="CLI · Plugins · Skills · MCP">
        <p>管理目录：<code>{codexDir}</code></p>
        <nav className="tools-actions" aria-label="Codex 工具分类">
          {SECTIONS.map((item) => <button type="button" className="button button-secondary" aria-current={section === item.id ? "page" : undefined} key={item.id} onClick={() => setSection(item.id)}>{item.label}</button>)}
        </nav>
        <div role="status" aria-live="polite" className="tools-status">
          {isLoading && <p>读取本地配置…</p>}
          {running && <p>任务运行中，冷启动列表最长等待 300 秒。离开页面后仍会继续。<Button variant="secondary" onClick={cancel} disabled={!task || task.state !== "running"}>取消任务</Button></p>}
          {task?.state === "interrupted" && <p><Button variant="secondary" disabled={isStarting} onClick={() => {
            if (window.confirm("上次任务可能已经完成，也可能仍有外部进程运行。确认你已核对安装或配置状态？此操作只解除暂停，不会重新执行任务。")) void run({ kind: "acknowledgeInterrupted" });
          }}>已核对状态，继续管理</Button></p>}
          {message && <p>{message}</p>}
          {error && <p className="tools-error">{error}</p>}
        </div>
      </Panel>
      {snapshot && snapshotHome === codexDir && section === "cli" && <Panel title="Codex CLI">
        <dl><dt>版本</dt><dd>{source?.version ?? "未检测到"}</dd><dt>来源</dt><dd>{source?.source ?? "未安装"}</dd><dt>路径</dt><dd><code>{source?.path ?? "—"}</code></dd></dl>
        <p>版本检查按需联网。桌面应用自带的 CLI 随桌面应用更新，不会被 npm 覆盖。</p>
        {latest && <p>npm 最新版本：{latest}</p>}
        <div className="tools-actions">
          <Button disabled={busy} onClick={() => void run({ kind: "cliCheck" })}>检查最新版本</Button>
          {!source && <Button disabled={busy} onClick={() => void run({ kind: "cliInstall" })}>使用 npm 安装 Codex CLI</Button>}
          {source?.canUpdate && <Button disabled={busy} onClick={() => void run({ kind: "cliUpdate" })}>更新 CLI</Button>}
          <Button disabled={busy || !source} variant="secondary" onClick={() => void run({ kind: "login" })}>登录 Codex</Button>
        </div>
      </Panel>}
      {snapshot && snapshotHome === codexDir && section === "plugins" && <PluginTools key={codexDir} snapshot={snapshot} busy={busy} run={run} />}
      {snapshot && snapshotHome === codexDir && section === "skills" && <SkillTools key={codexDir} snapshot={snapshot} busy={busy} run={run} />}
      {snapshot && snapshotHome === codexDir && section === "mcp" && <McpTools key={codexDir} snapshot={snapshot} busy={busy} run={run} />}
    </div>
  );
}
