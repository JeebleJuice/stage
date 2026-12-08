import { useEffect, useState } from "react";
import { ArrowLeft, Check, Download, FileText, GitCommitHorizontal, Settings2, Sparkles } from "lucide-react";
import {
  decideRelease, defaults, getReleaseContext, listReleaseRuns, previewRelease, releaseAvailable,
  releaseMarkdown, retryRelease, saveReleaseSettings, startRelease,
  type Commit, type ModelSettings, type Preview, type ReleaseContext, type ReleaseRun, type Selection, type TimefoldComparison,
} from "./release";

const statusNames: Record<ReleaseRun["status"], string> = {
  running: "Working", needs_approval: "Ready for review", approved: "Approved", rejected: "Rejected",
  failed: "Failed", blocked: "Needs a new draft", interrupted: "Interrupted",
};

function initialRange(repository: ReleaseContext["repositories"][number]): Selection {
  return { repository: repository.path, base: repository.base, head: repository.head, version: repository.version };
}

const lookbacks = [
  { base: ":last:20", label: "Last 20 commits" },
  { base: ":last:50", label: "Last 50 commits" },
  { base: ":last:100", label: "Last 100 commits" },
  { base: ":all", label: "Entire history (up to 100 commits)" },
];

function Sources({ commits, title }: { commits: Commit[]; title: string }) {
  return <details className="release-sources">
    <summary><GitCommitHorizontal size={15} /> {title}</summary>
    <ul>{commits.map((commit) => <li key={commit.id}>
      <code title={commit.sha}>{commit.id} · {commit.sha.slice(0, 12)}{commit.date && <> · {commit.date}</>}</code>
      <span>{commit.subject}</span>
    </li>)}</ul>
  </details>;
}

function FileComparison({ comparison }: { comparison: TimefoldComparison }) {
  const { added, removed, modified, moved, areas, moves } = comparison.changes;
  return <details className="release-sources file-comparison">
    <summary>Timefold file comparison</summary>
    <p>{added} added · {removed} removed · {modified} modified · {moved} moved</p>
    {areas.length > 0 && <ul aria-label="Most changed areas">
      {areas.map((area) => <li key={area.path}>{area.path === "." ? "Repository root" : area.path} · {area.count} changed</li>)}
    </ul>}
    {moves.length > 0 && <ul aria-label="Detected moves">
      {moves.map((move) => <li key={move.from}>{move.from} → {move.to}</li>)}
    </ul>}
  </details>;
}

function ModelOptions({ settings, keySaved, onSave }: {
  settings: ModelSettings;
  keySaved: boolean;
  onSave: (settings: ModelSettings, key: string | null, remove?: boolean) => Promise<void>;
}) {
  const [values, setValues] = useState(settings);
  const [key, setKey] = useState("");
  const [saving, setSaving] = useState(false);

  const save = async (remove = false) => {
    setSaving(true);
    try {
      await onSave(values, remove ? null : key.trim() || null, remove);
      setKey("");
    } finally { setSaving(false); }
  };

  return <form className="release-model" onSubmit={(event) => { event.preventDefault(); void save(); }}>
    <label>Provider<select value={values.provider} onChange={(event) => {
      const provider = event.target.value as ModelSettings["provider"];
      setValues({ ...values, provider, model: defaults[provider] });
      setKey("");
    }}><option value="codex">Codex CLI</option><option value="anthropic">Anthropic</option><option value="local">Local model</option></select></label>
    <label>Model<input required={values.provider !== "codex"} placeholder={values.provider === "codex" ? "Use Codex default" : undefined} maxLength={180} value={values.model} onChange={(event) => setValues({ ...values, model: event.target.value })} /></label>
    {values.provider === "local"
      ? <label>Local server port<input required type="number" min="1" max="65535" value={values.localPort || ""} onChange={(event) => setValues({ ...values, localPort: Number(event.target.value) })} /></label>
      : values.provider === "anthropic" && <label>Anthropic API key<input autoComplete="off" type="password" maxLength={512} value={key} placeholder={keySaved ? "Saved in system keyring" : "Enter an API key"} onChange={(event) => setKey(event.target.value)} /></label>}
    <p>{values.provider === "local"
      ? "Connects to a running Ollama or llama.cpp chat server on 127.0.0.1. Use the model name and port configured there."
      : values.provider === "codex"
        ? "Stage uses your existing Codex CLI login. Drafts and reviews count toward your Codex usage."
        : "Stage saves the key in your system keyring. Drafting sends the previewed commit subjects, draft, and review feedback to Anthropic."}</p>
    <div className="release-actions">
      <button type="submit" className="primary" disabled={saving}>Save model settings</button>
      {keySaved && values.provider === "anthropic" && <button type="button" disabled={saving} onClick={() => void save(true)}>Remove saved key</button>}
    </div>
  </form>;
}

export default function ReleaseNotes({ stageId, stageName, initialSelection, onBack }: {
  stageId: string; stageName: string; initialSelection?: Selection; onBack: () => void;
}) {
  const [context, setContext] = useState<ReleaseContext>();
  const [selection, setSelection] = useState<Selection>();
  const [preview, setPreview] = useState<Preview>();
  const [customBase, setCustomBase] = useState(false);
  const [runs, setRuns] = useState<ReleaseRun[]>([]);
  const [selectedId, setSelectedId] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [previewing, setPreviewing] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [error, setError] = useState("");
  const native = releaseAvailable();
  const activeRun = runs.find((run) => run.id === selectedId) ?? runs[0];
  const runningId = runs.find((run) => run.status === "running")?.id;

  useEffect(() => {
    let current = true;
    Promise.all([getReleaseContext(stageId), listReleaseRuns(stageId)])
      .then(async ([nextContext, nextRuns]) => {
        if (!current) return;
        setContext(nextContext);
        setRuns(nextRuns);
        if (!nextContext.repositories.length) return;
        const range = initialSelection ?? initialRange(nextContext.repositories[0]);
        setSelection(range);
        setCustomBase(initialSelection !== undefined);
        if (!range.base) return;
        setPreviewing(true);
        try {
          const next = await previewRelease(stageId, range);
          if (current) setPreview(next);
        } catch { /* The suggested range can be edited and previewed manually. */ }
        finally { if (current) setPreviewing(false); }
      }).catch((failure) => { if (current) setError(String(failure)); });
    return () => { current = false; };
  }, [stageId, initialSelection]);

  useEffect(() => {
    if (!runningId) return;
    let current = true;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      try {
        const updated = await listReleaseRuns(stageId);
        if (!current) return;
        setRuns(updated);
        if (updated.some((run) => run.id === runningId && run.status === "running")) {
          timer = setTimeout(refresh, 1200);
        }
      } catch (failure) {
        if (!current) return;
        setError(String(failure));
        timer = setTimeout(refresh, 2000);
      }
    };
    timer = setTimeout(refresh, 500);
    return () => { current = false; clearTimeout(timer); };
  }, [stageId, runningId]);

  const changeRange = (range: Selection) => {
    const current = selection;
    if (current && (range.base !== current.base || range.head !== current.head || range.repository !== current.repository)) {
      range = { ...range, comparison: undefined };
    }
    setSelection(range);
    setPreview(undefined);
    setError("");
  };

  const previewRange = async (range = selection) => {
    if (!range) return;
    setPreviewing(true);
    setError("");
    setPreview(undefined);
    try { setPreview(await previewRelease(stageId, range)); }
    catch (failure) { setError(String(failure)); }
    finally { setPreviewing(false); }
  };

  const showRun = (run: ReleaseRun) => {
    setRuns((previous) => {
      if (!previous.some((candidate) => candidate.id === run.id)) return [run, ...previous].slice(0, 20);
      return previous.map((candidate) => candidate.id === run.id ? run : candidate);
    });
    setSelectedId(run.id);
  };

  const start = async (sample = false) => {
    if (!sample && (!preview || !selection)) return;
    setBusy(true);
    setError("");
    try { showRun(await startRelease(stageId, sample ? undefined : preview, selection?.repository)); }
    catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };

  const retry = async () => {
    if (!activeRun) return;
    setBusy(true);
    setError("");
    try { showRun(await retryRelease(activeRun.id)); }
    catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };

  const decision = async (approve: boolean) => {
    if (!activeRun) return;
    setBusy(true);
    setError("");
    try { showRun(await decideRelease(stageId, activeRun, approve)); }
    catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };

  const download = async () => {
    if (!activeRun) return;
    setError("");
    try {
      const text = await releaseMarkdown(stageId, activeRun.id);
      const url = URL.createObjectURL(new Blob([text], { type: "text/markdown" }));
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = `release-${activeRun.evidence.version}.md`;
      anchor.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    } catch (failure) { setError(String(failure)); }
  };

  const saveSettings = async (values: ModelSettings, key: string | null, remove?: boolean) => {
    setError("");
    try {
      const keySaved = await saveReleaseSettings(values, key, remove);
      setContext((previous) => previous ? { ...previous, settings: values, keySaved } : previous);
      setShowSettings(false);
    } catch (failure) { setError(String(failure)); }
  };

  const suggested = context?.repositories.find((repo) => repo.path === selection?.repository)?.base;
  const tagPreset = suggested && !suggested.startsWith(":") ? suggested : undefined;
  const rangeValue = customBase ? "custom" : selection?.base === tagPreset ? "tag"
    : lookbacks.some((option) => option.base === selection?.base) ? selection?.base : "custom";

  const changeLookback = (value: string) => {
    if (!selection) return;
    if (value === "custom") {
      setCustomBase(true);
      if (selection.base.startsWith(":")) changeRange({ ...selection, base: "" });
      return;
    }
    const base = value === "tag" ? tagPreset : value;
    if (!base) return;
    setCustomBase(false);
    const next = { ...selection, base, comparison: undefined };
    changeRange(next);
    if (next.head && next.version) void previewRange(next);
  };

  const dates = preview?.evidence.commits.flatMap((commit) => commit.date ? [commit.date] : []).sort() ?? [];
  const previewDates = dates.length
    ? dates[0] === dates.at(-1) ? dates[0] : `${dates[0]} → ${dates.at(-1)}`
    : undefined;

  const needsKey = context?.settings.provider === "anthropic" && !context.keySaved;
  const hasSelection = !!selection?.base && !!selection.head && !!selection.version;
  const codexMissing = context?.settings.provider === "codex" && !context.codexAvailable;
  const providerName = context?.settings.provider === "local" ? "Local model"
    : context?.settings.provider === "codex" ? "Codex CLI" : "Anthropic";
  return <>
    <header className="editor-topbar release-topbar">
      <button className="back" onClick={onBack}><ArrowLeft size={17} /> {stageName}</button>
      {native && context && <button onClick={() => setShowSettings(!showSettings)} aria-expanded={showSettings}>
        <Settings2 size={16} /> Model settings
      </button>}
    </header>
    <div className="editor-page release-page">
      <h1>Release notes</h1>
      {initialSelection && selection?.base === initialSelection.base && selection.head === initialSelection.head && <p>Commit range from Timefold</p>}
      {error && <p className="release-error" role="alert">{error}</p>}
      <div className="release-layout">
        <section className="release-card release-setup" aria-label="Release setup">
          {native && !context && <p role="status">Finding project repositories…</p>}
          {showSettings && context && <ModelOptions settings={context.settings} keySaved={context.keySaved} onSave={saveSettings} />}
          {selection && context ? <>
            <h2>Git range</h2>
            <fieldset disabled={previewing || busy}>
              <label>Repository<select value={selection.repository} onChange={(event) => {
                const repository = context.repositories.find((candidate) => candidate.path === event.target.value);
                if (repository) {
                  setCustomBase(false);
                  const next = initialRange(repository);
                  changeRange(next);
                  if (next.base) void previewRange(next);
                }
              }}>{context.repositories.map((repo) => <option key={repo.path} value={repo.path}>{repo.path}</option>)}</select></label>
              <label>Lookback<select value={rangeValue} onChange={(event) => changeLookback(event.target.value)}>
                {tagPreset && <option value="tag">Since {tagPreset}</option>}
                {lookbacks.map(({ base, label }) => <option value={base} key={base}>{label}</option>)}
                <option value="custom">Custom base commit or tag</option>
              </select></label>
              <div className="release-range">
                {rangeValue === "custom" && <label>Base<input value={selection.base} onChange={(event) => changeRange({ ...selection, base: event.target.value })} /></label>}
                <label>Head<input value={selection.head} onChange={(event) => changeRange({ ...selection, head: event.target.value })} /></label>
              </div>
              <label>Release label<input maxLength={60} value={selection.version} onChange={(event) => changeRange({ ...selection, version: event.target.value })} /></label>
              <button onClick={() => void previewRange()} disabled={!hasSelection}>{previewing ? "Reading Git…" : "Preview commits"}</button>
            </fieldset>
            {preview && <>
              <Sources commits={preview.evidence.commits} title={`${preview.evidence.commits.length} commits in this draft`} />
              {previewDates && <p className="release-dates">{previewDates}</p>}
              {preview.evidence.comparison && <FileComparison comparison={preview.evidence.comparison} />}
            </>}
            <div className="release-connection">
              <strong>{providerName}</strong>{context.settings.model && <> · {context.settings.model}</>}
              {needsKey && <p>Add an API key or choose a local model in <button className="release-link" onClick={() => setShowSettings(true)}>Model settings</button>.</p>}
              {codexMissing && <p>Stage could not find the Codex CLI. Choose another provider in <button className="release-link" onClick={() => setShowSettings(true)}>Model settings</button>.</p>}
              {preview && !needsKey && !codexMissing && <p>
                {preview.evidence.comparison ? "Drafting uses the commit subjects and Timefold’s file comparison. " : "Drafting uses the commit subjects. "}
                {context.settings.provider === "local" ? "Uses your loopback model server."
                  : context.settings.provider === "codex" ? "Uses your existing Codex CLI login."
                    : "Uses the Anthropic API."}
              </p>}
            </div>
            <button className="primary" onClick={() => void start()} disabled={!preview || !!needsKey || !!codexMissing || busy || !!runningId || previewing}><Sparkles size={16} /> Draft notes</button>
          </> : native && context ? <p>Add a folder or terminal directory inside a Git repository to draft notes for this Stage.</p> : !native && <p>The browser preview uses a fictional release. Open the desktop app to draft from Git.</p>}
          <button className="release-example" onClick={() => void start(true)} disabled={busy || !!runningId}>Try sample release</button>
          {runs.length > 0 && <div className="release-history">
            <label>Run history<select value={activeRun?.id ?? ""} onChange={(event) => setSelectedId(event.target.value)}>
              {runs.map((run) => <option key={run.id} value={run.id}>
                {run.evidence.version} · {statusNames[run.status]} · {new Date(run.startedAt).toLocaleString()}
              </option>)}
            </select></label>
          </div>}
        </section>

        <section className="release-card release-result" aria-label="Release draft">
          {activeRun ? <>
            <div className="release-result-header">
              <div><h2>{activeRun.evidence.version}</h2><p>{activeRun.provider === "sample" ? "Fictional example" : activeRun.model}</p></div>
              <span className={`release-status ${activeRun.status}`}>{statusNames[activeRun.status]}</span>
            </div>
            <p role="status">{activeRun.message}</p>
            {activeRun.draft && <div className="release-draft">
              {["Added", "Changed", "Fixed", "Removed"].map((category) => {
                const items = activeRun.draft!.entries.filter((entry) => entry.category === category);
                if (!items.length) return null;
                return <div key={category}><h3>{category}</h3><ul>{items.map((entry) => <li key={entry.sources.join(",")}>
                  {entry.text} <code title={entry.sources.map((id) => activeRun.evidence.commits.find((commit) => commit.id === id)?.subject).join(" · ")}>{entry.sources.join(", ")}</code>
                </li>)}</ul></div>;
              })}
            </div>}
            {activeRun.evidence.comparison && <FileComparison comparison={activeRun.evidence.comparison} />}
            <Sources commits={activeRun.evidence.commits} title="Cited commit subjects" />
            <div className="release-actions">
              {activeRun.status === "needs_approval" && <>
                <button className="primary" disabled={busy} onClick={() => void decision(true)}><Check size={16} /> Approve draft</button>
                <button disabled={busy} onClick={() => void decision(false)}>Reject draft</button>
              </>}
              {native && ["failed", "blocked", "interrupted"].includes(activeRun.status) && <button className="primary" disabled={busy || !!runningId} onClick={() => void retry()}>Retry with same commits</button>}
              {activeRun.status === "approved" && <button className="primary" onClick={() => void download()}><Download size={16} /> Download Markdown</button>}
            </div>
            {activeRun.events.length > 0 && <details className="release-audit">
              <summary>Draft and review history</summary>
              <ol>{activeRun.events.map((event, index) => <li key={index}>
                <strong>Round {event.attempt} · {event.stage}</strong><span>{event.message}</span>
                {event.issues?.length ? <ul>{event.issues.map((issue, item) => <li key={item}>Entry {issue.entry} · {issue.reason}</li>)}</ul> : null}
                {event.requests > 0 && <small>{event.requests} request{event.requests === 1 ? "" : "s"} · {(event.elapsedMs / 1000).toFixed(1)} s · {event.inputTokens} input / {event.outputTokens} output tokens</small>}
              </li>)}</ol>
            </details>}
          </> : <div className="release-empty"><FileText size={32} /><h2>No draft yet</h2><p>Draft from the previewed commits or try the fictional example.</p></div>}
        </section>
      </div>
    </div>
  </>;
}
