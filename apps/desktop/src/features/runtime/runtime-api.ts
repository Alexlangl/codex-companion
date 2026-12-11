import { invoke } from "@tauri-apps/api/core";

export type AccountProxy =
  | { mode: "inherit" }
  | { mode: "direct" }
  | { mode: "url"; url: string; bypass: string[] };
export type SshTarget = {
  id: string;
  name: string;
  destination: string;
  port: number;
  codexDir: string;
  identityFile: string | null;
  knownHostsFile: string | null;
};
export type RuntimePreferences = {
  revision: number;
  globalProxy: AccountProxy;
  codexDir: string | null;
  accountProxies: Record<string, AccountProxy>;
  sshTargets: SshTarget[];
};
export type SshSyncPreview = {
  id: string;
  targetId: string;
  providerId: string;
  files: string[];
  historyPreserved: boolean;
  expiresAt: string;
};
export type SshSyncHistory = { targetId: string; operationId: string; providerId: string; destination: string; codexDir: string; createdAt: string; status: "pending" | "applied" | "restored" };
export type SyncResult = { applied: boolean; operationId: string; migratedRows: number };
export const runtimeApi = {
  history: () => invoke<SshSyncHistory[]>("ssh_sync_history"),
  load: () => invoke<RuntimePreferences>("runtime_preferences"),
  save: (preferences: RuntimePreferences) => invoke<RuntimePreferences>("save_runtime_preferences", { preferences }),
  probe: (providerId: string) => invoke<{ ip: string; country: string; elapsedMs: number }>("probe_account_proxy", { providerId }),
  check: (targetId: string) => invoke<{ connected: boolean; pythonVersion: string; profileExists: boolean }>("check_ssh_target", { targetId }),
  preview: (targetId: string, providerId: string) => invoke<SshSyncPreview>("preview_ssh_sync", { targetId, providerId }),
  apply: (previewId: string) => invoke<SyncResult>("apply_ssh_sync", { previewId }),
  rollback: (targetId: string, operationId: string) => invoke<SyncResult>("rollback_ssh_sync", { targetId, operationId }),
};
