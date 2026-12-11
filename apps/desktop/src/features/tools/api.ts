import { invoke } from "@tauri-apps/api/core";

export type CliInstallation = {
  path: string;
  source: string;
  version: string | null;
  canUpdate: boolean;
  wslDistribution: string | null;
};
export type SkillEntry = {
  name: string;
  description: string;
  path: string;
  repository: string | null;
  managed: boolean;
  modified: boolean;
};
export type SkillRepository = { id: string; url: string; branch: string | null; skills: SkillEntry[] };
export type ToolTask = {
  id: string;
  codexDir: string;
  state: "running" | "succeeded" | "failed" | "cancelled" | "interrupted";
  result: unknown;
  error: string | null;
};
export type ToolsSnapshot = {
  cli: CliInstallation | null;
  plugins: unknown;
  marketplaces: unknown;
  repositories: SkillRepository[];
  skills: SkillEntry[];
  tokenHosts: string[];
  mcp: { revision: string; servers: Record<string, unknown> };
  tasks: ToolTask[];
};
export type ToolAction =
  | { kind: "cliCheck" | "cliInstall" | "cliUpdate" | "pluginsRefresh" | "marketplacesRefresh" | "login" | "acknowledgeInterrupted" }
  | { kind: "pluginInstall" | "pluginUpdate" | "pluginRemove"; id: string }
  | { kind: "pluginEnabled"; id: string; enabled: boolean }
  | { kind: "marketplaceAdd"; source: string }
  | { kind: "marketplaceUpdate" | "marketplaceRemove"; name: string }
  | { kind: "repositoryAdd"; url: string; branch: string | null }
  | { kind: "repositoryRefresh" | "repositoryRemove"; id: string }
  | { kind: "hostToken"; host: string; token: string | null }
  | { kind: "skillInstall"; repository: string; path: string }
  | { kind: "skillUpdate" | "skillRemove"; name: string }
  | { kind: "mcpPreview"; text: string }
  | { kind: "mcpLink"; servers: unknown }
  | { kind: "mcpSave"; servers: unknown; revision: string }
  | { kind: "mcpRemove"; name: string; revision: string }
  | { kind: "mcpTest" | "mcpLogin" | "mcpLogout"; name: string };

export type RunTool = (action: ToolAction) => Promise<unknown>;

export const toolsSnapshot = (codexDir: string): Promise<ToolsSnapshot> => invoke("codex_tools_snapshot", { codexDir });
export const startTool = (codexDir: string, action: ToolAction): Promise<ToolTask> => invoke("codex_tools_start", { request: { codexDir, action } });
export const getToolTask = (taskId: string): Promise<ToolTask> => invoke("codex_tools_task", { taskId });
export const cancelToolTask = (taskId: string): Promise<ToolTask> => invoke("codex_tools_cancel", { taskId });

export function record(value: unknown): Record<string, unknown> | null {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return null;
  return value as Record<string, unknown>;
}
export function textField(value: unknown, key: string, fallback = ""): string {
  const field = record(value)?.[key];
  return typeof field === "string" ? field : fallback;
}
export function recordArray(value: unknown): Record<string, unknown>[] {
  if (!Array.isArray(value)) return [];
  return value.map(record).filter((entry): entry is Record<string, unknown> => entry !== null);
}
