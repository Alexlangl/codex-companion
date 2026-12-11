import type { BadgeTone } from "../components/ui";
import type {
  ProviderAccountInfo,
  ProviderConfig,
  ProviderHealth,
  ProviderQuotaWindow,
} from "../types/domain";
import { daysUntil, formatPercent, formatTime } from "./format";
import { providerEndpointIsChatCompletions } from "./provider-url";

const GENERIC_OFFICIAL_ACCOUNT_NAMES = new Set([
  "codex 官方账号",
  "官方账号",
  "codex official account",
  "official account",
]);

export function providerAccountTitle(provider: ProviderConfig) {
  const account = provider.account;
  if (provider.kind === "official_codex") {
    return (
      meaningfulAccountLabel(provider, account?.email) ||
      meaningfulAccountLabel(provider, account?.displayName) ||
      extractEmail(provider.name) ||
      meaningfulAccountLabel(provider, provider.name) ||
      "Codex 官方账号"
    );
  }
  return (
    clean(account?.email) ||
    clean(account?.displayName) ||
    extractEmail(provider.name) ||
    extractEmail(provider.id) ||
    clean(provider.name) ||
    provider.id
  );
}

export function providerAccountSubtitle(provider: ProviderConfig) {
  const account = provider.account;
  const title = providerAccountTitle(provider);
  if (provider.kind === "official_codex") {
    const userId = clean(account?.userId) || clean(account?.accountId);
    const displayName = meaningfulAccountLabel(provider, account?.displayName);
    const providerName = meaningfulAccountLabel(provider, provider.name);
    const parts = [
      clean(account?.teamName) ? `Team Name: ${account?.teamName}` : null,
      userId ? `使用 workos 登录 | 用户 ID: ${shortId(userId, 30)}` : null,
      displayName && displayName !== title ? displayName : null,
    ].filter(Boolean);
    return parts.length ? parts.join(" · ") : providerName && providerName !== title ? providerName : provider.id;
  }
  const displayName = clean(account?.displayName);
  const parts = [
    clean(account?.teamName) ? `Team ${account?.teamName}` : null,
    clean(account?.accountId) ? `账号 ${shortId(account?.accountId ?? "")}` : null,
    clean(account?.userId) ? `用户 ${shortId(account?.userId ?? "")}` : null,
    displayName && displayName !== title ? displayName : null,
  ].filter(Boolean);
  return parts.length ? parts.join(" · ") : provider.name !== title ? provider.name : provider.id;
}

export function providerSecondaryLine(provider: ProviderConfig) {
  const account = provider.account;
  return [
    account?.subscriptionStatus,
    validityLabel(account?.validUntil),
    account?.lastRefreshAt ? `上次刷新 ${formatTime(account.lastRefreshAt)}` : null,
  ]
    .filter(Boolean)
    .join(" · ");
}

export function providerRunMode(provider: ProviderConfig, directConnectionAvailable?: boolean) {
  if (providerUsesChatgptPlan(provider)) return "仅代理（ChatGPT 套餐）";
  if (providerEndpointIsChatCompletions(provider.baseUrl)) return "仅代理（Chat Completions）";
  if (provider.kind === "official_codex") {
    const authMode = provider.account?.authMode?.trim().toLowerCase();
    if (providerUsesAgentIdentity(provider)) return "仅代理（Agent Identity）";
    if (isOfficialPatMode(authMode)) {
      if (directConnectionAvailable === false) return "仅代理（PAT 凭据不可用）";
      return "可直连（PAT）";
    }
    return "仅代理（OAuth 保活）";
  }
  if (directConnectionAvailable === false) return "可本地代理";
  if (directConnectionAvailable === true) return "可直连";
  const directAuthRef = provider.directAuthRef?.trim();
  const authRef = provider.authRef?.trim();
  const directRef = directAuthRef || authRef;
  if (!directRef || directRef.startsWith("env:") || directRef.startsWith("file:")) return "可直连";
  return "可本地代理";
}

export function providerUsesChatgptPlan(provider: ProviderConfig): boolean {
  return provider.account?.authMode === "chatgpt_plan";
}

export function providerTypeLabel(provider: ProviderConfig) {
  if (providerUsesChatgptPlan(provider)) return "ChatGPT 套餐授权";
  if (provider.kind === "official_codex") return "Codex 官方账号";
  return "API Key";
}

export function providerUsesAgentIdentity(provider: ProviderConfig): boolean {
  const authMode = provider.account?.authMode?.trim().toLowerCase();
  return authMode === "agentidentity" || authMode === "agent_identity";
}

function isOfficialPatMode(mode?: string): boolean {
  return ["pat", "personal_access_token", "personalaccesstoken", "token", "apikey", "api_key"].includes(mode || "");
}

export function providerUsesWebSocket(provider: ProviderConfig): boolean {
  return Boolean(provider.websocketUrl?.trim());
}

export function providerHealthLabel(status?: string) {
  switch (status) {
    case "healthy":
      return "健康";
    case "degraded":
      return "异常";
    case "cooldown":
      return "冷却中";
    case "quota_exhausted":
      return "额度耗尽";
    case "rate_limited":
      return "限流";
    case "auth_failed":
      return "认证失败";
    case "model_missing":
      return "模型缺失";
    case "offline":
      return "离线";
    case "unknown":
    default:
      return "未刷新";
  }
}

export function providerHealthTone(status?: string): BadgeTone {
  switch (status) {
    case "healthy":
      return "ok";
    case "degraded":
    case "cooldown":
    case "rate_limited":
      return "warn";
    case "quota_exhausted":
    case "auth_failed":
    case "model_missing":
    case "offline":
      return "danger";
    case "unknown":
    default:
      return "neutral";
  }
}

export function providerHealthDetail(health?: ProviderHealth): string | null {
  if (!health) return null;
  if (health.status === "auth_failed") return "凭证失效，需重新授权或更新凭证";
  const parts: string[] = [];
  const causes: Record<string, string> = {
    rate_limited: "上游限流",
    quota_exhausted: "上游报告额度耗尽",
    network_failed: "上游连接失败",
    upstream_failed: "上游服务失败",
    model_missing: "上游模型不可用",
  };
  const cause = causes[health.lastFailureKind ?? ""];
  if (health.cooldownUntil) {
    const remaining = Math.ceil((Date.parse(health.cooldownUntil) - Date.now()) / 1000);
    if (remaining > 0) {
      const retryAt = new Date(health.cooldownUntil).toLocaleString("zh-CN", { hour12: false });
      parts.push(`${cause ?? "上游请求失败"}；冷却至 ${retryAt}，到期后可重试`);
    } else if (Number.isFinite(remaining)) {
      parts.push("冷却已结束，可再次尝试请求");
    }
  } else if (cause) {
    parts.push(`上次请求：${cause}`);
  }
  if (health.refreshError) {
    let refreshDetail = "状态探测失败（单独退避，不暂停推理请求）";
    if (health.nextRefreshAfter) refreshDetail += `，下次探测 ${formatTime(health.nextRefreshAfter)}`;
    parts.push(refreshDetail);
  }
  return parts.length > 0 ? parts.join("；") : null;
}

export function quotaInfo(account?: ProviderAccountInfo | null): {
  label: string;
  percent: number | null;
  percentLabel: string;
  resetAt: string | null;
  tone: BadgeTone;
} {
  const window = primaryQuotaWindow(account?.quotaWindows);
  const percent = window?.remainingPercent ?? account?.quotaPercent ?? null;
  // 88API's wallet and key limit are separate balances. The window describes
  // only the key; replacing this label with the window would hide the wallet.
  if (account?.subscriptionType === "88API" && account.quotaLabel) {
    return {
      label: account.quotaLabel,
      percent,
      percentLabel: percent === null ? "CNY" : `Key 剩余 ${formatPercent(percent)}`,
      resetAt: null,
      tone: quotaTone(percent),
    };
  }
  const usage = formatApiUsage(account?.usageAvailable, account?.usageTotal, account?.usageUsed, account?.quotaLabel);
  const label = window ? `${window.label} 剩余额度` : account?.quotaLabel || usage || "额度待刷新";
  return {
    label,
    percent,
    percentLabel: formatPercent(percent) || usage || (account?.quotaLabel ? "已记录" : "待刷新"),
    resetAt: window?.resetAt ?? account?.quotaResetAt ?? null,
    tone: quotaTone(percent),
  };
}

export function hasQuotaInfo(quota: { label: string; percentLabel: string }) {
  return quota.label !== "额度待刷新" || quota.percentLabel !== "待刷新";
}

export function validityLabel(value?: string | null) {
  if (!value) return null;
  const days = daysUntil(value);
  return days ? `${days} · ${formatTime(value)}` : formatTime(value);
}

export function validityTone(value?: string | null): BadgeTone {
  if (!value) return "neutral";
  const days = daysUntil(value);
  if (days === "已过期") return "danger";
  const numericDays = days ? Number.parseInt(days, 10) : Number.NaN;
  return Number.isFinite(numericDays) && numericDays <= 7 ? "warn" : "ok";
}

export function subscriptionLabel(provider: ProviderConfig) {
  if (provider.kind === "official_codex") {
    return [provider.account?.subscriptionType, provider.account?.subscriptionStatus].filter(Boolean).join(" / ") || "待刷新订阅";
  }
  return ["API Key", provider.account?.subscriptionStatus].filter(Boolean).join(" / ");
}

export function quotaTone(value?: number | null): BadgeTone {
  if (value === undefined || value === null || Number.isNaN(value)) return "neutral";
  if (value <= 15) return "danger";
  if (value <= 35) return "warn";
  return "ok";
}

export function shortId(value: string, visible = 8) {
  return value.length > visible + 3 ? `${value.slice(0, visible)}...` : value;
}

function primaryQuotaWindow(windows?: ProviderQuotaWindow[] | null) {
  if (!windows?.length) return null;
  const accountWindows = windows.filter((window) => !window.label.includes(" "));
  const candidates = accountWindows.length > 0 ? accountWindows : windows;
  return candidates.reduce((lowest, window) => (window.remainingPercent < lowest.remainingPercent ? window : lowest), candidates[0]);
}

function formatApiUsage(available?: number | null, total?: number | null, used?: number | null, label?: string | null) {
  if (available === undefined || available === null) return null;
  if (label?.includes("余额")) {
    const usedText = used !== undefined && used !== null ? `已用 $${compactNumber(used)} · ` : "";
    return `${usedText}剩余 $${compactNumber(available)} USD`;
  }
  if (total !== undefined && total !== null && total > 0) {
    const usedText = used !== undefined && used !== null ? ` · 已用 ${compactNumber(used)}` : "";
    return `${compactNumber(available)} / ${compactNumber(total)}${usedText}`;
  }
  return `剩余 ${compactNumber(available)}`;
}

function compactNumber(value: number) {
  return Number.isInteger(value) ? `${value}` : value.toFixed(2);
}

function clean(value?: string | null) {
  const trimmed = value?.trim();
  return trimmed || null;
}

function meaningfulAccountLabel(provider: ProviderConfig, value?: string | null) {
  const label = clean(value);
  if (!label || provider.kind !== "official_codex") return label;
  if (isGenericOfficialAccountName(label)) return null;
  if (
    label === clean(provider.account?.accountId) ||
    label === clean(provider.account?.userId) ||
    label === provider.id ||
    /^openai_account_[a-f0-9]+$/i.test(label) ||
    /^codex_openai_.+_[a-f0-9]{8}$/i.test(label) ||
    /^[a-f0-9]{12,}$/i.test(label)
  ) {
    return null;
  }
  return label;
}

export function isGenericOfficialAccountName(value: string) {
  return GENERIC_OFFICIAL_ACCOUNT_NAMES.has(value.trim().toLowerCase());
}

function extractEmail(value?: string | null) {
  return value?.match(/[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/i)?.[0] ?? null;
}
