import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { StageDefinition } from "./types";

export interface ModelSettings {
  provider: "codex" | "anthropic" | "local";
  model: string;
  localPort: number;
}

export interface TimefoldComparison {
  base: string;
  head: string;
  changes: {
    added: number;
    removed: number;
    modified: number;
    moved: number;
    areas: { path: string; count: number }[];
    moves: { from: string; to: string }[];
  };
}

export interface Selection {
  repository: string;
  base: string;
  head: string;
  version: string;
  comparison?: TimefoldComparison | null;
}

export interface Commit {
  id: string;
  sha: string;
  subject: string;
  date?: string;
}

export interface Evidence {
  base: string;
  head: string;
  version: string;
  commits: Commit[];
  comparison?: TimefoldComparison;
}

export interface Preview {
  evidence: Evidence;
  fingerprint: string;
}

export interface ReleaseContext {
  repositories: (Omit<Selection, "repository"> & { path: string })[];
  settings: ModelSettings;
  keySaved: boolean;
  codexAvailable: boolean;
}

export interface DraftEntry {
  category: string;
  text: string;
  sources: string[];
}

interface ReviewIssue {
  entry: number;
  reason: string;
}

interface ReleaseEvent {
  attempt: number;
  stage: string;
  message: string;
  requests: number;
  elapsedMs: number;
  inputTokens: number;
  outputTokens: number;
  issues?: ReviewIssue[];
}

export interface ReleaseRun {
  id: string;
  startedAt: string;
  status: "running" | "needs_approval" | "approved" | "rejected" | "failed" | "blocked" | "interrupted";
  message: string;
  provider: "codex" | "anthropic" | "local" | "sample";
  model: string;
  promptVersion: string;
  evidence: Evidence;
  draft: { entries: DraftEntry[] } | null;
  fingerprint: string | null;
  events: ReleaseEvent[];
}

export const defaults: Record<ModelSettings["provider"], string> = {
  codex: "",
  anthropic: "claude-haiku-4-5",
  local: "qwen3-4b-instruct",
};

const demoKey = (stageId: string) => `stage-release-example:${stageId}`;

function demoRuns(stageId: string): ReleaseRun[] {
  try {
    return JSON.parse(localStorage.getItem(demoKey(stageId)) ?? "[]") as ReleaseRun[];
  } catch {
    return [];
  }
}

function saveDemo(stageId: string, run: ReleaseRun) {
  localStorage.setItem(demoKey(stageId), JSON.stringify(
    [run, ...demoRuns(stageId).filter(({ id }) => id !== run.id)].slice(0, 20),
  ));
  return run;
}

export const releaseAvailable = isTauri;

export interface ReleaseHandoff {
  stage: StageDefinition;
  selection: Selection;
}

export async function takeReleaseHandoff(): Promise<ReleaseHandoff | null> {
  return isTauri() ? invoke("take_release_handoff") : null;
}

export async function onReleaseHandoff(handler: () => void): Promise<() => void> {
  return isTauri() ? listen("stage://release-handoff", handler) : () => undefined;
}

export async function getReleaseContext(stageId: string): Promise<ReleaseContext> {
  if (isTauri()) return invoke("release_context", { stageId });
  return { repositories: [], settings: { provider: "codex", model: defaults.codex, localPort: 8080 }, keySaved: false, codexAvailable: false };
}

export function previewRelease(stageId: string, selection: Selection): Promise<Preview> {
  return invoke("release_preview", { stageId, selection });
}

export function saveReleaseSettings(settings: ModelSettings, apiKey: string | null, removeKey = false): Promise<boolean> {
  return invoke("release_settings", { settings, apiKey, removeKey });
}

export async function listReleaseRuns(stageId: string): Promise<ReleaseRun[]> {
  if (isTauri()) return invoke("release_runs", { stageId });
  return demoRuns(stageId);
}

export async function startRelease(stageId: string, preview?: Preview, repository?: string): Promise<ReleaseRun> {
  if (isTauri()) {
    const selection = preview ? {
      repository, base: preview.evidence.base, head: preview.evidence.head, version: preview.evidence.version,
      comparison: preview.evidence.comparison,
    } : null;
    return invoke("release_start", { stageId, selection, evidenceId: preview?.fingerprint ?? null });
  }
  if (preview) throw new Error("Open Stage on your desktop to draft from Git.");
  const id = crypto.randomUUID();
  const evidence = {
    version: "v1.4.0-demo",
    base: "a".repeat(40),
    head: "b".repeat(40),
    commits: [
      { id: "C01", sha: "b".repeat(40), subject: "feat: Export reports as CSV" },
      { id: "C02", sha: "c".repeat(40), subject: "Preserve filters when switching tabs" },
    ],
  };
  return saveDemo(stageId, {
    id, startedAt: new Date().toISOString(), status: "needs_approval", provider: "sample",
    model: "fixture", promptVersion: "browser-example", fingerprint: id,
    message: "Compare the draft with its cited commits before approving.", evidence,
    draft: { entries: [
      { category: "Added", text: "Export reports as CSV", sources: ["C01"] },
      { category: "Fixed", text: "Preserve filters when switching tabs", sources: ["C02"] },
    ] },
    events: [
      { attempt: 1, stage: "Review", message: "Model requested revision.", elapsedMs: 0, requests: 0, inputTokens: 0, outputTokens: 0, issues: [
        { entry: 1, reason: "The commit does not establish a performance improvement." },
      ] },
      { attempt: 2, stage: "Review", message: "Model review passed.", elapsedMs: 0, requests: 0, inputTokens: 0, outputTokens: 0 },
    ],
  });
}

export function retryRelease(id: string): Promise<ReleaseRun> {
  return invoke("release_retry", { id });
}

export async function decideRelease(stageId: string, run: ReleaseRun, approve: boolean): Promise<ReleaseRun> {
  if (isTauri()) return invoke("release_decide", { id: run.id, fingerprint: run.fingerprint, approve });
  const stored = demoRuns(stageId).find((candidate) => candidate.id === run.id);
  if (!stored || stored.status !== "needs_approval" || stored.fingerprint !== run.fingerprint) {
    throw new Error("The reviewed draft changed. Reopen it before making a decision.");
  }
  return saveDemo(stageId, {
    ...stored, status: approve ? "approved" : "rejected",
    message: approve ? "Approved. The Markdown is ready to download." : "Draft rejected. Generate a new draft when ready.",
  });
}

export async function releaseMarkdown(stageId: string, id: string): Promise<string> {
  if (isTauri()) return invoke("release_markdown", { id });
  const run = demoRuns(stageId).find((candidate) => candidate.id === id);
  if (run?.status !== "approved" || !run.draft) throw new Error("Approve the draft before downloading it.");
  const sections = run.draft.entries.map((entry) => {
    const source = run.evidence.commits.find((commit) => commit.id === entry.sources[0]);
    return `## ${entry.category}\n\n- ${entry.text} (\`${source?.sha.slice(0, 12)}\`)\n`;
  });
  return `# Release ${run.evidence.version}\n\n${sections.join("\n")}`;
}
