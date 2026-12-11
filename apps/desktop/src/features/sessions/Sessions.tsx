import { SessionContent, cancelSessionRequest } from "./SessionContent";
import { Copy, History, Play, RefreshCw, RotateCcw, Search } from "lucide-react";
import { useCallback, useDeferredValue, useEffect, useRef, useState } from "react";
import { Badge, Button, Field, IconButton, Panel } from "../../components/ui";
import {
  clearSessionProviderPreference,
  getSessionPage,
  getSessionProviderPreferences,
  launchCli,
  setSessionProviderPreference,
} from "../../lib/api";
import { userFacingError } from "../../lib/errors";
import { compactPath, formatTime } from "../../lib/format";
import type { CompanionStatus, SessionPage, SessionSummary } from "../../types/domain";

type SessionsProps = {
  active: boolean;
  status: CompanionStatus;
};

export function Sessions({ active, status }: SessionsProps) {
  const [codexDir, setCodexDir] = useState(status.codex.codexDir);
  const [query, setQuery] = useState("");
  const [fullText, setFullText] = useState(false);
  const [archive, setArchive] = useState("all");
  const [selected, setSelected] = useState<SessionSummary | null>(null);
  const pendingSearch = useRef("");
  const [page, setPage] = useState<SessionPage | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [launchingId, setLaunchingId] = useState<string | null>(null);
  const [savingPreferenceIds, setSavingPreferenceIds] = useState<Set<string>>(() => new Set());
  const [providerPreferences, setProviderPreferences] = useState<Record<string, string>>({});
  const [launchMessage, setLaunchMessage] = useState("");
  const loadRequestRef = useRef(0);
  const preferenceRequestRef = useRef(0);
  const preferenceMutationVersionsRef = useRef(new Map<string, number>());
  const pendingPreferenceMutationsRef = useRef(new Set<string>());
  const deferredQuery = useDeferredValue(query);

  const load = useCallback(async (rebuild = false): Promise<void> => {
    const requestId = loadRequestRef.current + 1;
    loadRequestRef.current = requestId;
    if (pendingSearch.current) cancelSessionRequest(pendingSearch.current);
    const searchId = crypto.randomUUID(); pendingSearch.current = searchId;
    setLoading(true);
    try {
      const nextPage = await getSessionPage(codexDir, {
        query: deferredQuery,
        limit: 50,
        rebuild, fullText, archive, requestId: searchId,
      });
      if (loadRequestRef.current === requestId) {
        setPage(nextPage);
        setError(null);
      }
    } catch (unknownError) {
      if (loadRequestRef.current === requestId) {
        setError(userFacingError(unknownError));
      }
    } finally {
      if (loadRequestRef.current === requestId) {
        setLoading(false);
      }
    }
  }, [codexDir, deferredQuery, fullText, archive]);

  useEffect(() => {
    if (!active) return;
    const timer = window.setTimeout(() => void load(), deferredQuery ? 180 : 0);
    return () => { window.clearTimeout(timer); if (pendingSearch.current) cancelSessionRequest(pendingSearch.current); loadRequestRef.current += 1; };
  }, [active, deferredQuery, load]);

  useEffect(() => {
    if (!active || !page?.sessions.length) {
      preferenceRequestRef.current += 1;
      setProviderPreferences({});
      return;
    }
    const requestId = preferenceRequestRef.current + 1;
    preferenceRequestRef.current = requestId;
    const sessions = page.sessions;
    const mutationVersions = new Map(
      sessions.map((session) => [
        session.id,
        preferenceMutationVersionsRef.current.get(session.id) ?? 0,
      ]),
    );
    void getSessionProviderPreferences(page.sessions.map((session) => session.id))
      .then((preferences) => {
        if (preferenceRequestRef.current === requestId) {
          setProviderPreferences((current) => {
            const merged: Record<string, string> = {};
            for (const session of sessions) {
              const sessionId = session.id;
              const mutationChanged =
                (preferenceMutationVersionsRef.current.get(sessionId) ?? 0)
                !== mutationVersions.get(sessionId);
              const preserveLocalValue =
                mutationChanged || pendingPreferenceMutationsRef.current.has(sessionId);
              const providerId = preserveLocalValue ? current[sessionId] : preferences[sessionId];
              if (providerId) {
                merged[sessionId] = providerId;
              }
            }
            return merged;
          });
        }
      })
      .catch((unknownError) => {
        if (preferenceRequestRef.current === requestId) {
          setError(userFacingError(unknownError));
        }
      });
  }, [active, page]);

  async function handleCopyResume(session: SessionSummary): Promise<void> {
    const command = `codex resume ${shellQuote(session.id)}`;
    await navigator.clipboard.writeText(command);
    setCopiedId(session.id);
    window.setTimeout(() => setCopiedId((current) => current === session.id ? null : current), 1600);
  }

  async function handleLaunchResume(session: SessionSummary): Promise<void> {
    const fallbackDirectory = status.config.app.recentWorkingDirectories[0] ?? status.codex.codexDir;
    const workingDirectory = session.cwdAvailable && session.cwd ? session.cwd : fallbackDirectory;
    const fallbackWorkingDirectories = uniqueFallbackDirectories(workingDirectory, [
      fallbackDirectory,
      status.codex.codexDir,
    ]);
    setLaunchingId(session.id);
    setLaunchMessage("");
    try {
      const outcome = await launchCli({
        codexDir,
        workingDirectory,
        fallbackWorkingDirectories,
        terminal: status.config.app.preferredTerminal,
        resumeSessionId: session.id,
      });
      setLaunchMessage(outcome.message);
    } catch (unknownError) {
      setLaunchMessage(userFacingError(unknownError));
    } finally {
      setLaunchingId(null);
    }
  }

  async function handleProviderPreference(sessionId: string, providerId: string): Promise<void> {
    const previousProviderId = providerPreferences[sessionId];
    preferenceMutationVersionsRef.current.set(
      sessionId,
      (preferenceMutationVersionsRef.current.get(sessionId) ?? 0) + 1,
    );
    pendingPreferenceMutationsRef.current.add(sessionId);
    setSavingPreferenceIds((current) => new Set(current).add(sessionId));
    setProviderPreferences((current) => {
      if (providerId) return { ...current, [sessionId]: providerId };
      const remaining = { ...current };
      delete remaining[sessionId];
      return remaining;
    });
    try {
      if (providerId) {
        await setSessionProviderPreference(sessionId, providerId);
      } else {
        await clearSessionProviderPreference(sessionId);
      }
      setError(null);
    } catch (unknownError) {
      setProviderPreferences((current) => {
        if (previousProviderId) return { ...current, [sessionId]: previousProviderId };
        const remaining = { ...current };
        delete remaining[sessionId];
        return remaining;
      });
      setError(userFacingError(unknownError));
    } finally {
      preferenceMutationVersionsRef.current.set(
        sessionId,
        (preferenceMutationVersionsRef.current.get(sessionId) ?? 0) + 1,
      );
      pendingPreferenceMutationsRef.current.delete(sessionId);
      setSavingPreferenceIds((current) => {
        const remaining = new Set(current);
        remaining.delete(sessionId);
        return remaining;
      });
    }
  }

  const rootIsIsolated = status.dataRoots.companionIsolated || status.dataRoots.codexIsolated;
  const sessions = page?.sessions ?? [];
  const activeGroup = status.activeGroup ?? status.config.groups[status.config.relay.activeGroupId];
  const groupProviders = (activeGroup?.providerOrder ?? [])
    .map((providerId) => status.config.providers[providerId])
    .filter((provider) => provider?.enabled);

  return (
    <div className="content-grid sessions-stack">
      {selected ? <SessionContent key={`${codexDir}:${selected.path}`} codexDir={codexDir} session={selected} onClose={() => setSelected(null)} /> : null}
      <Panel eyebrow="历史" title="Codex 会话">
        <div className="session-toolbar">
          <Field label="搜索会话">
            <div className="session-search-control">
              <Search aria-hidden="true" size={15} />
              <input
                onChange={(event) => setQuery(event.target.value)}
                placeholder="标题、项目、Session ID、模型或 Provider"
                type="search"
                value={query}
              />
            </div>
          </Field>
          <Field label="Codex 数据目录">
            <input onChange={(event) => setCodexDir(event.target.value)} value={codexDir} />
          </Field>
          <Field label="归档状态"><select value={archive} onChange={(event) => setArchive(event.target.value)}><option value="all">全部会话</option><option value="active">未归档</option><option value="archived">已归档</option></select></Field>
          <label className="toggle-row"><input type="checkbox" checked={fullText} onChange={(event) => setFullText(event.target.checked)} />搜索正文与工具记录</label>
          <div className="session-toolbar-actions">
            {loading ? <Button variant="secondary" onClick={() => { cancelSessionRequest(pendingSearch.current); loadRequestRef.current += 1; setLoading(false); }}>取消搜索</Button> : null}
            <Button disabled={loading} onClick={() => void load()} variant="secondary">
              <RefreshCw className={loading ? "spin-icon" : undefined} size={15} /> 刷新
            </Button>
            <IconButton disabled={loading} label="重建会话索引" onClick={() => void load(true)}>
              <RotateCcw size={15} />
            </IconButton>
          </div>
        </div>
        <div className="session-index-status" aria-live="polite">
          <span>{page?.total ?? 0} 个会话</span>
          <span>{page?.fromCache ? "首屏缓存" : "索引已更新"}</span>
          <span>{rootIsIsolated ? "隔离数据根" : "默认数据根"}</span>
          <code>{compactPath(page?.dataRoot ?? codexDir)}</code>
        </div>
        {error ? <div className="error-banner">{error}</div> : null}
        {launchMessage ? <p className="field-hint" role="status">{launchMessage}</p> : null}
      </Panel>

      <section className="session-list" aria-label="会话列表" aria-busy={loading}>
        {sessions.length === 0 ? (
          <div className="empty session-empty"><History size={20} />{loading ? "正在读取会话" : "没有匹配的会话"}</div>
        ) : sessions.map((session) => (
          <article className="session-row" key={session.path}>
            <div className="session-row-main">
              <div className="session-row-title">
                <strong title={session.title}>{session.title}</strong>
                {session.isRunning ? <Badge tone="ok">运行中</Badge> : null}
                {session.isSubagent ? <Badge tone="info">子任务</Badge> : null}
              </div>
              <span title={session.cwd ?? undefined}>{sessionContextLabel(session)}</span>
              {session.parentId ? (
                <span title={session.parentId}>父会话 {compactSessionId(session.parentId)}</span>
              ) : null}
              <code>{session.id}</code>
              <Button variant="secondary" onClick={() => setSelected(session)}>查看消息与目标</Button>
            </div>
            <div className="session-row-meta">
              <span>{formatTime(session.modifiedAt)}</span>
              <span>{formatBytes(session.bytes)}</span>
              <label className="session-provider-preference">
                <span>首选 Provider</span>
                <select
                  aria-label={`${session.title} 的首选 Provider`}
                  disabled={savingPreferenceIds.has(session.id) || groupProviders.length === 0}
                  onChange={(event) => void handleProviderPreference(session.id, event.target.value)}
                  value={providerPreferences[session.id] ?? ""}
                >
                  <option value="">跟随分组策略</option>
                  {providerPreferences[session.id]
                    && !groupProviders.some((provider) => provider.id === providerPreferences[session.id]) ? (
                      <option disabled value={providerPreferences[session.id]}>
                        {providerPreferences[session.id]}（当前不可用）
                      </option>
                    ) : null}
                  {groupProviders.map((provider) => (
                    <option key={provider.id} value={provider.id}>{provider.name}</option>
                  ))}
                </select>
              </label>
              <IconButton
                label={copiedId === session.id ? "恢复命令已复制" : `复制 ${session.title} 的恢复命令`}
                onClick={() => void handleCopyResume(session)}
              >
                <Copy size={14} />
              </IconButton>
              <IconButton
                disabled={launchingId !== null}
                label={`在终端恢复 ${session.title}`}
                onClick={() => void handleLaunchResume(session)}
              >
                <Play size={14} />
              </IconButton>
            </div>
          </article>
        ))}
      </section>
    </div>
  );
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function shellQuote(value: string): string {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

function compactSessionId(value: string): string {
  return value.length > 16 ? `${value.slice(0, 8)}...${value.slice(-5)}` : value;
}

function sessionContextLabel(session: SessionSummary): string {
  const context: string[] = [];
  if (session.cwd) {
    context.push(compactPath(session.cwd));
  }
  context.push(session.model);
  if (session.providerId) {
    context.push(session.providerId);
  }
  return context.join(" · ");
}

function uniqueFallbackDirectories(workingDirectory: string, candidates: string[]): string[] {
  return candidates.filter((directory, index) => (
    directory !== workingDirectory && candidates.indexOf(directory) === index
  ));
}
