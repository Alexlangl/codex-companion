import { invoke, isTauri } from "@tauri-apps/api/core";

export type CodexModelPreferences = {
  baseInstructions?: string | null;
  hostedWebSearchDisabled?: boolean | null;
  chatReasoningField?: "reasoning_effort" | "thinking" | "enable_thinking" | "reasoning_split" | "omit" | null;
  toolMode?: "direct" | "code_mode_only" | null;
  fast?: boolean | null;
  responsesLite?: boolean | null;
  serviceTier?: string | null;
  reasoningEffort?: string | null;
  displayName?: string | null;
  capabilityModelId?: string | null;
  inputModalities?: string[] | null;
  contextWindow?: number | null;
  maxContextWindow?: number | null;
  autoCompactTokenLimit?: number | null;
};

export type ManagedAgentRole = { model: string; reasoningEffort?: string | null; description: string };
export type ManagedAgentPreferences = {
  enabled: boolean;
  defaultModel?: string | null;
  defaultReasoningEffort?: string | null;
  roles: Record<string, ManagedAgentRole>;
};
export type CodexSettingsDocument = {
  revision: number;
  providers: Record<string, Record<string, CodexModelPreferences>>;
  agents: ManagedAgentPreferences;
};
export type CodexSettingsProvider = { id: string; name: string; official: boolean; nativeResponses: boolean; models: string[] };
export type CodexSettingsModel = {
  id: string;
  displayName: string;
  reasoningEfforts: string[];
  serviceTiers: string[];
  inputModalities: string[];
  contextWindow: number | null;
  maxContextWindow: number | null;
  autoCompactTokenLimit: number | null;
  officialSubagentEligible: boolean;
};
export type CodexSettingsSnapshot = { settings: CodexSettingsDocument; providers: CodexSettingsProvider[]; models: CodexSettingsModel[] };
export type CodexSettingsApplyReport = { changed: boolean; restartRequired: boolean; warnings: string[] };

export async function getCodexSettings(): Promise<CodexSettingsSnapshot> {
  if (!isTauri()) return { settings: { revision: 0, providers: {}, agents: { enabled: false, roles: {} } }, providers: [], models: [] };
  return invoke<CodexSettingsSnapshot>("get_codex_settings");
}

export async function saveCodexSettings(settings: CodexSettingsDocument): Promise<CodexSettingsDocument> {
  if (!isTauri()) throw new Error("请在桌面应用中保存模型设置");
  return invoke<CodexSettingsDocument>("save_codex_settings", { expectedRevision: settings.revision, settings });
}

export async function applyCodexSettings(): Promise<CodexSettingsApplyReport> {
  return invoke<CodexSettingsApplyReport>("apply_codex_settings");
}
