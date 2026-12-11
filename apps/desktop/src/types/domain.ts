export type ThemeMode = "light" | "dark" | "system";
export type ProviderViewMode = "compact" | "cards";
export type ProviderLaunchMode = "auto" | "direct" | "relay";
export type ProviderKind = "official_codex" | "openai_compatible" | "relay_provider";
export type GroupPolicy = "priority_fallback" | "round_robin" | "random" | "weighted" | "least_loaded" | "manual";
export type TerminalKind = "auto" | "terminal" | "i_term2" | "power_shell" | "pwsh" | "windows_terminal" | "cmd" | "shell" | "ghostty" | "oxide_term" | "gnome_terminal" | "konsole" | "xfce_terminal" | "ptyxis" | "gnome_console" | "terminator" | "wez_term" | "foot" | "xdg_terminal";

export interface AccountPolicy {
  excludedModels: string[];
  serviceTier?: "default" | "priority" | "flex" | null;
  maxConcurrency?: number | null;
  manualQuotaRefresh?: boolean;
  quotaReserve?: { hourlyThresholdPercent: number; weeklyThresholdPercent: number } | null;
}

export interface AccountProtection {
  codexClientVersion?: string | null;
  maxAccountConcurrency: number;
  accountConcurrencyWaitMs: number;
  excludedModels: string[];
  providers: Record<string, AccountPolicy>;
}

export interface ModelPriceSettings {
  model: string;
  inputPerMillion: string;
  cachedInputPerMillion: string;
  cacheWriteInputPerMillion: string;
  outputPerMillion: string;
  aliases: string[];
}

export interface PricingSettings {
  models: ModelPriceSettings[];
  providerMultipliers: Record<string, string>;
}

export interface PricingSettingsSnapshot {
  builtinModels: ModelPriceSettings[];
  overrides: PricingSettings;
  pricingAsOf: string;
}

export interface RelayConfig {
  mapSessionIds?: boolean;
  accountProtection?: AccountProtection;
  host: string;
  port: number;
  activeGroupId: string;
  requireApiKey: boolean;
  retryBudget: number;
  modelCooldownSeconds: number;
  sessionAffinityTtlSeconds: number;
  requestLogRetentionDays: number;
}

export interface RelaySettingsUpdate {
  mapSessionIds?: boolean;
  accountProtection?: AccountProtection;
  host: string;
  requireApiKey: boolean;
  retryBudget: number;
  modelCooldownSeconds: number;
  sessionAffinityTtlSeconds: number;
  requestLogRetentionDays: number;
}

export interface ApiClient {
  id: string;
  name: string;
  keyPrefix: string;
  allowedModels: string[];
  enabled: boolean;
  createdAt: string;
  lastUsedAt?: string | null;
  requestCount: number;
  usage: ApiClientUsage;
  health: ApiClientHealth;
}

export interface ApiClientUsage {
  today: ApiClientPeriodUsage;
  week: ApiClientPeriodUsage;
  month: ApiClientPeriodUsage;
}

export interface ApiClientPeriodUsage {
  requests: number;
  succeeded: number;
  failed: number;
  successRate: number;
  averageLatencyMs?: number | null;
}

export interface ApiClientHealth {
  status: string;
  lastRequestAt?: string | null;
  lastSuccessAt?: string | null;
  lastFailureAt?: string | null;
  consecutiveFailures: number;
}

export interface ApiClientCreate {
  name: string;
  allowedModels: string[];
}

export interface ApiClientUpdate extends ApiClientCreate {
  id: string;
  enabled: boolean;
}

export interface ApiClientSecret {
  client: ApiClient;
  apiKey: string;
}

export interface ApiRequestAttemptLog {
  attempt: number;
  providerId: string;
  routeReason: string;
  startedAt: string;
  finishedAt?: string | null;
  statusCode?: number | null;
  outcome: string;
  latencyMs?: number | null;
  firstResponseMs?: number | null;
  error?: string | null;
  upstreamModel?: string | null;
  turnStateLength?: number | null;
}

export interface ApiRequestLog {
  actualServiceTier?: string | null;
  requestId: string;
  startedAt: string;
  method: string;
  path: string;
  model?: string | null;
  reasoningEffort?: string | null;
  serviceTier?: string | null;
  clientId?: string | null;
  clientName?: string | null;
  providerId?: string | null;
  statusCode?: number | null;
  outcome: string;
  attempts: number;
  latencyMs?: number | null;
  firstResponseMs?: number | null;
  error?: string | null;
  upstreamModel?: string | null;
  turnStateLength?: number | null;
  attemptLog: ApiRequestAttemptLog[];
}

export interface ModelCooldown {
  providerId: string;
  model: string;
  reason: string;
  cooldownUntil: string;
}

export interface ApiServiceSnapshot {
  clients: ApiClient[];
  recentRequests: ApiRequestLog[];
  modelCooldowns: ModelCooldown[];
  affinityBindings: number;
  poolHealth: ApiPoolHealth;
}

export interface ApiPoolHealth {
  total: number;
  enabled: number;
  healthy: number;
  degraded: number;
  cooldown: number;
}

export interface ProviderRefreshProgress {
  active: boolean;
  completed: number;
  total: number;
  currentProviderId?: string | null;
  startedAt?: string | null;
  finishedAt?: string | null;
  lastError?: string | null;
}

export interface ProviderImportProgress {
  active: boolean;
  completed: number;
  total: number;
  currentLabel?: string | null;
  succeeded: number;
  failed: number;
  startedAt?: string | null;
  finishedAt?: string | null;
}

export interface TokenUsageSyncStatus {
  active: boolean;
  scannedFiles: number;
  totalFiles: number;
  deferredFiles: number;
  suspectedDuplicates: number;
  phase: string;
  startedAt?: string | null;
  finishedAt?: string | null;
}

export interface SessionSummary {
  id: string;
  title: string;
  cwd?: string | null;
  cwdAvailable: boolean;
  model: string;
  providerId?: string | null;
  path: string;
  modifiedAt: string;
  bytes: number;
  isSubagent: boolean;
  parentId?: string | null;
  isRunning: boolean;
}

export interface SessionPage {
  sessions: SessionSummary[];
  total: number;
  query: string;
  fromCache: boolean;
  dataRoot: string;
}

export interface ApiServiceSelfTest {
  ok: boolean;
  baseUrl: string;
  websocketUrl?: string | null;
  latencyMs: number;
  databaseOk: boolean;
  listenerOk: boolean;
  message: string;
}

export interface ProviderConfig {
  id: string;
  name: string;
  kind: ProviderKind;
  baseUrl: string;
  websocketUrl?: string | null;
  authRef?: string | null;
  directAuthRef?: string | null;
  modelMap: Record<string, string>;
  priority: number;
  enabled: boolean;
  refreshIntervalSeconds: number;
  account?: ProviderAccountInfo | null;
}

export interface ProviderAccountInfo {
  authMode?: string | null;
  displayName?: string | null;
  email?: string | null;
  teamName?: string | null;
  accountId?: string | null;
  userId?: string | null;
  usageQuery?: ProviderUsageQuery | null;
  subscriptionType?: string | null;
  subscriptionStatus?: string | null;
  quotaLabel?: string | null;
  quotaPercent?: number | null;
  quotaResetAt?: string | null;
  quotaWindows?: ProviderQuotaWindow[];
  modelQuotaWindows?: Record<string, ProviderQuotaWindow[]>;
  quotaUpdatedAt?: Record<string, string>;
  usageTotal?: number | null;
  usageUsed?: number | null;
  usageAvailable?: number | null;
  validUntil?: string | null;
  lastRefreshAt?: string | null;
}

export type ProviderUsageQueryTemplate = "general" | "new_api" | "api88" | "open_router" | "custom";

export interface ProviderUsageQuery {
  template: ProviderUsageQueryTemplate;
  baseUrl: string;
  script: string;
  timeoutSeconds: number;
}

export interface ProviderUsageQueryUpdate {
  enabled: boolean;
  template: ProviderUsageQueryTemplate;
  baseUrl?: string | null;
  script?: string | null;
  timeoutSeconds?: number;
  apiKey?: string | null;
  accessToken?: string | null;
  userId?: string | null;
}

export interface ProviderUsageQueryTestInput {
  providerId?: string | null;
  providerBaseUrl: string;
  providerApiKey?: string | null;
  usageQuery: ProviderUsageQueryUpdate;
}

export interface ProviderQuotaWindow {
  label: string;
  remainingPercent: number;
  resetAt?: string | null;
  windowMinutes?: number | null;
}

export interface ProviderHealth {
  status: string;
  lastChecked?: string | null;
  lastRefreshAttempt?: string | null;
  lastSuccess?: string | null;
  lastError?: string | null;
  lastFailureKind?: string | null;
  refreshError?: string | null;
  nextRefreshAfter?: string | null;
  cooldownUntil?: string | null;
  failureCount: number;
  turnStateLength?: number | null;
  turnStateCheckedAt?: string | null;
}

export interface ProviderGroup {
  id: string;
  name: string;
  policy: GroupPolicy;
  providerOrder: string[];
  providerWeights: Record<string, number>;
  fallbackEnabled: boolean;
  priorityFailbackIntervalSeconds: number;
  priorityFailbackRevision: number;
  priorityFailbackTargetProviderId?: string | null;
}

export type ModelSourceKind = "local_cache" | "official_oauth" | "official_pat" | "relay";
export type ModelSourceStatus = "available" | "failed" | "skipped";

export interface ModelMatrixSource {
  id: string;
  name: string;
  kind: ModelSourceKind;
  providerId?: string | null;
  activeGroup: boolean;
  status: ModelSourceStatus;
  modelCount: number;
  fetchedAt?: string | null;
  error?: string | null;
}

export interface ModelMatrixModel {
  id: string;
  displayName: string;
  sourceIds: string[];
  reasoningEfforts: string[];
  multiAgentVersion?: string | null;
  ultraCapable: boolean;
  visibility?: string | null;
  contextWindow?: number | null;
  maxContextWindow?: number | null;
  autoCompactTokenLimit?: number | null;
}

export interface ModelMatrixSnapshot {
  generatedAt: string;
  sources: ModelMatrixSource[];
  models: ModelMatrixModel[];
}

export interface CompanionConfig {
  relay: RelayConfig;
  providers: Record<string, ProviderConfig>;
  groups: Record<string, ProviderGroup>;
  health: Record<string, ProviderHealth>;
  app: AppSettings;
}

export interface AppSettings {
  theme: ThemeMode;
  providerViewMode: ProviderViewMode;
  providerLaunchModes: Record<string, ProviderLaunchMode>;
  lastCodexLaunchMode?: CodexLaunchMode | null;
  lastCodexTargetProviderId?: string | null;
  codexRestartRequiredOnNextRelay?: boolean;
  preserveOfficialCodexAuth?: boolean;
  tokenUsageRefreshIntervalSeconds: number;
  preferredTerminal: TerminalKind;
  recentWorkingDirectories: string[];
}

export interface CodexInstallStatus {
  codexDir: string;
  configPath: string;
  installed: boolean;
  modelProvider?: string | null;
  companionBaseUrl: string;
  message: string;
}

export type CodexLaunchMode = "group_relay" | "provider_direct" | "provider_relay";

export interface CodexLaunchOutcome {
  mode: CodexLaunchMode;
  targetId: string;
  targetProviderId: string;
  codex: CodexInstallStatus;
  repair: RepairOutcome;
  restartRequired: boolean;
  codexStarted: boolean;
  message: string;
}

export interface CompanionStatus {
  config: CompanionConfig;
  dataDir: string;
  configPath: string;
  relayBaseUrl: string;
  activeGroup?: ProviderGroup | null;
  activeProviders: ProviderConfig[];
  directConnectProviderIds?: string[];
  codex: CodexInstallStatus;
  recentEvents: RelayEvent[];
  dataRoots: DataRootStatus;
}

export interface DataRootStatus {
  companionIsolated: boolean;
  codexIsolated: boolean;
}

export interface RelayEvent {
  timestamp: string;
  kind: string;
  providerId?: string | null;
  message: string;
}

export interface TokenUsageSummary {
  codexDir: string;
  filesScanned: number;
  deferredFiles: number;
  suspectedDuplicates: number;
  cacheVersion: number;
  sessions: number;
  events: number;
  inputTokens: number;
  cachedInputTokens: number;
  cacheWriteInputTokens: number;
  outputTokens: number;
  totalTokens: number;
  cost: TokenCostBreakdown;
  pricedEvents: number;
  inferredPricedEvents: number;
  unpricedEvents: number;
  unpricedModels: string[];
  pricingAsOf: string;
  pricingOverridePath?: string | null;
  availableProviders: string[];
  availableModels: string[];
  byDay: TokenUsageBucket[];
  byModel: TokenUsageBucket[];
  byProvider: TokenUsageBucket[];
  byDayProvider?: { day: string; providerId: string; usage: TokenUsageBucket }[];
  byDayHour?: { day: string; hour: number; usage: TokenUsageBucket }[];
  recentEvents: TokenUsageEvent[];
}

export interface TokenUsageDateRange {
  startDate?: string;
  endDate?: string;
}

export interface TokenUsageQuery extends TokenUsageDateRange {
  providerId?: string;
  model?: string;
  rebuild?: boolean;
}

export interface TokenUsageBucket {
  firstResponseMedianMs?: number | null;
  key: string;
  events: number;
  inputTokens: number;
  cachedInputTokens: number;
  cacheWriteInputTokens: number;
  outputTokens: number;
  totalTokens: number;
  cost: TokenCostBreakdown;
  pricedEvents: number;
  inferredPricedEvents: number;
  unpricedEvents: number;
}

export interface TokenCostBreakdown {
  freshInputUsd: string;
  cachedInputUsd: string;
  cacheWriteInputUsd: string;
  outputUsd: string;
  totalUsd: string;
}

export interface TokenUsageEvent {
  requestId?: string | null;
  costMultiplier?: string | null;
  firstResponseMs?: number | null;
  latencyMs?: number | null;
  eventId?: string | null;
  timestamp?: string | null;
  sessionId?: string | null;
  model: string;
  providerId?: string | null;
  inputTokens: number;
  cachedInputTokens: number;
  cacheWriteInputTokens: number;
  outputTokens: number;
  totalTokens: number;
  cost?: TokenCostBreakdown | null;
  pricingModel?: string | null;
  pricingSource?: "eventModel" | "inferredParentModel" | null;
}

export interface ProviderUpsert {
  id: string;
  name: string;
  kind: ProviderKind;
  baseUrl: string;
  websocketUrl?: string | null;
  authRef?: string | null;
  directAuthRef?: string | null;
  modelMap: Record<string, string>;
  priority: number;
  enabled: boolean;
  refreshIntervalSeconds: number;
  account?: ProviderAccountInfo | null;
}

export interface ApiKeyProviderUpdate {
  id: string;
  providerDisplayName?: string | null;
  providerName: string;
  kind: Extract<ProviderKind, "openai_compatible" | "relay_provider">;
  baseUrl: string;
  azureApiKey?: boolean | null;
  websocketUrl?: string | null;
  apiKey?: string | null;
  envVar?: string | null;
  refreshIntervalSeconds: number;
  usageQuery?: ProviderUsageQueryUpdate | null;
}

export type ProviderExportFormat = "codex_companion" | "sub2api" | "cpa";

export interface ProviderExportOutput {
  fileNameBase: string;
  jsonContent: string;
}

export interface ProviderImportOutcome {
  provider: ProviderConfig;
  importKind: string;
  accountId: string;
  authPath: string;
  created: boolean;
  message: string;
}

export interface CodexOAuthStartResponse {
  plan: boolean;
  loginId: string;
  authUrl: string;
  callbackUrl: string;
  expiresAt: number;
  callbackServerReady: boolean;
}

export interface CodexOAuthStatus {
  plan: boolean;
  loginId: string;
  authUrl: string;
  callbackUrl: string;
  expiresAt: number;
  callbackReceived: boolean;
  callbackServerReady: boolean;
  error?: string | null;
}

export interface ProviderImportFailure {
  index: number;
  label: string;
  message: string;
}

export interface ProviderImportReviewItem {
  index: number;
  label: string;
  providerId: string;
  providerName: string;
  providerKind: ProviderKind;
  importKind: string;
  credentialKind: string;
  baseUrl: string;
  websocketUrl?: string | null;
  model?: string | null;
  willOverwrite: boolean;
}

export interface ProviderImportReviewReport {
  total: number;
  ready: ProviderImportReviewItem[];
  failed: ProviderImportFailure[];
}

export interface ProviderImportBatchReport {
  total: number;
  succeeded: ProviderImportOutcome[];
  failed: ProviderImportFailure[];
  addedToGroup: string[];
}

export interface GroupUpsert {
  id: string;
  name: string;
  policy: GroupPolicy;
  providerOrder: string[];
  providerWeights: Record<string, number>;
  fallbackEnabled: boolean;
  priorityFailbackIntervalSeconds: number;
}

export interface CliLaunchRequest {
  codexDir?: string | null;
  workingDirectory: string;
  fallbackWorkingDirectories?: string[];
  terminal: TerminalKind;
  resumeSessionId?: string | null;
}

export interface CliLaunchOutcome {
  command: string;
  terminal: TerminalKind;
  workingDirectory: string;
  launched: boolean;
  message: string;
}

export interface DiagnosticInfo {
  logDirectory: string;
  currentLogPath: string;
  retainedFiles: number;
  totalBytes: number;
}

export interface RepairOutcome {
  plan: {
    codexDir: string;
    targetProviderId: string;
    historyFiles: number;
    historyLines: number;
    pluginFiles: number;
    stateRows: number;
    sourceProviderIds: string[];
    dryRun: boolean;
  };
  backupRoot?: string | null;
  migratedHistoryFiles: number;
  migratedHistoryLines: number;
  migratedPluginFiles: number;
  migratedStateRows: number;
  skippedReason?: string | null;
}

export type BusyState = "idle" | "loading" | "saving" | "repairing" | "launching";

export interface HistoryIndexRepairReport {
  dryRun: boolean;
  scannedSessions: number;
  affectedSessions: string[];
  skippedSessions: { threadId: string; reason: string }[];
  repairedSessions: number;
  backupPath?: string | null;
}
