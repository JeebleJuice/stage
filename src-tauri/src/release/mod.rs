mod codex;
mod comparison;
mod model;

use super::{AppState, StageDefinition};
use chrono::Utc;
use model::{Completion, Model};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use tauri::State;
use uuid::Uuid;

const CATEGORIES: [&str; 4] = ["Added", "Changed", "Fixed", "Removed"];
const MAX_COMMITS: usize = 100;
const ENTIRE_HISTORY: &str = ":all";
const DEFAULT_LOOKBACK: &str = ":last:20";
const MAX_ATTEMPTS: u8 = 5;
const MAX_NOTE_CHARS: usize = 300;

type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Provider { Codex, Anthropic, Local }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Settings {
    provider: Provider,
    model: String,
    local_port: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self { provider: Provider::Codex, model: String::new(), local_port: 8080 }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Context {
    repositories: Vec<Repository>,
    settings: Settings,
    key_saved: bool,
    codex_available: bool,
}

#[derive(Clone, Debug, Serialize)]
struct Repository {
    path: String,
    base: String,
    head: String,
    version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Selection {
    repository: String,
    base: String,
    head: String,
    version: String,
    comparison: Option<comparison::Context>,
}

#[derive(Clone, Debug)]
pub(super) struct Handoff {
    repository: String,
    base: String,
    head: String,
    comparison_payload: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OpenRelease {
    stage: StageDefinition,
    selection: Selection,
}

pub(super) fn handoff_arguments(args: &[String]) -> Option<Handoff> {
    let index = args.iter().position(|arg| arg == "--release-range")?;
    let fields = args.get(index + 1..index + 4)?;
    if !Path::new(&fields[0]).is_absolute() || !valid_sha(&fields[1]) || !valid_sha(&fields[2]) {
        return None;
    }
    let comparison_payload = args.get(index + 4)
        .filter(|flag| *flag == "--timefold-comparison")
        .and_then(|_| args.get(index + 5))
        .cloned();
    Some(Handoff {
        repository: fields[0].clone(), base: fields[1].clone(), head: fields[2].clone(), comparison_payload,
    })
}

fn resolve_handoff(db: &Path, handoff: Handoff) -> Result<OpenRelease> {
    let source = Path::new(&handoff.repository);
    let repository = git_text(source, &["rev-parse", "--show-toplevel"])?;
    if !Path::new(&repository).is_absolute() {
        return Err("Timefold did not provide a Git repository.".into());
    }
    let repo = Path::new(&repository);
    if handoff.base == handoff.head {
        return Err("Pin two different commits in Timefold first.".into());
    }
    git(repo, &["merge-base", "--is-ancestor", &handoff.base, &handoff.head])
        .map_err(|_| "The Timefold range could not be resolved from its older commit to its newer commit.")?;
    let comparison = handoff.comparison_payload.as_deref().map(|payload| {
        if payload.len() > comparison::MAX_HANDOFF_BYTES {
            return Err("The Timefold comparison exceeded the handoff limit.".to_string());
        }
        let changes: comparison::Summary = serde_json::from_str(payload)
            .map_err(|_| "Timefold sent an unreadable comparison.")?;
        if !changes.valid() {
            return Err("Timefold sent invalid file comparison details.".into());
        }
        Ok(comparison::Context { base: handoff.base.clone(), head: handoff.head.clone(), changes })
    }).transpose()?;
    let version = git_text(repo, &["describe", "--exact-match", "--tags", &handoff.head])
        .ok().filter(|label| valid_version(label)).unwrap_or_else(|| "Unreleased".into());

    let stage = match super::load_stages(db)?.into_iter().find(|stage| repositories(stage).contains(&repository)) {
        Some(stage) => stage,
        None => {
            let hash = fingerprint(&repository)?;
            let name = repo.file_name().and_then(|component| component.to_str()).unwrap_or("Repository");
            let now = Utc::now().to_rfc3339();
            let stage = StageDefinition {
                id: format!("release-{hash}"),
                name: name.into(),
                description: "Release workspace linked from Timefold".into(),
                color: "#b1d470".into(), notes: String::new(), clear_workspaces: false,
                focus_workspace: 1, created_at: now.clone(), updated_at: now,
                resources: vec![super::StageResource {
                    id: format!("release-folder-{hash}"), kind: "folder".into(), name: name.into(),
                    target: repository.clone(), command: vec![], working_directory: String::new(),
                    match_class: String::new(), match_title: String::new(), desktop_file: None, icon: None,
                    wait_for_url: None, pre_launch: vec![], confirmed: true,
                    placement: super::Placement {
                        workspace: 1, monitor: String::new(), mode: "tiled".into(), pinned: false,
                        x: None, y: None, width: None, height: None,
                    },
                }],
            };
            super::store_stage(db, &stage)?;
            stage
        }
    };
    Ok(OpenRelease {
        stage,
        selection: Selection { repository, base: handoff.base, head: handoff.head, version, comparison },
    })
}

#[tauri::command]
pub(super) async fn take_release_handoff(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<Option<OpenRelease>> {
    let request = state.release_handoff.lock().map_err(error)?.take();
    let Some(request) = request else { return Ok(None); };
    let db = state.db_path.clone();
    blocking(move || {
        let opened = resolve_handoff(&db, request)?;
        let _ = super::refresh_tray_menu(&app, &db);
        Ok(Some(opened))
    }).await
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Commit {
    id: String,
    sha: String,
    subject: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    date: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Evidence {
    base: String,
    head: String,
    version: String,
    commits: Vec<Commit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comparison: Option<comparison::Context>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Preview {
    evidence: Evidence,
    fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    category: String,
    text: String,
    sources: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    entry: usize,
    reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    issues: Vec<Issue>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    attempt: u8,
    stage: String,
    message: String,
    requests: u8,
    elapsed_ms: u64,
    input_tokens: u64,
    output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<Draft>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    issues: Vec<Issue>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Run {
    id: String,
    stage_id: String,
    started_at: String,
    status: String,
    message: String,
    provider: String,
    model: String,
    prompt_version: String,
    evidence: Evidence,
    draft: Option<Draft>,
    fingerprint: Option<String>,
    events: Vec<Event>,
}

fn error(e: impl std::fmt::Display) -> String { e.to_string() }

pub(super) fn initialise(db: &Path) -> Result<()> {
    Connection::open(db).map_err(error)?.execute_batch(
        "CREATE TABLE IF NOT EXISTS release_runs (
            id TEXT PRIMARY KEY, stage_id TEXT NOT NULL, started_at TEXT NOT NULL,
            status TEXT NOT NULL, document TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS release_recent ON release_runs(stage_id, started_at DESC);
        CREATE UNIQUE INDEX IF NOT EXISTS release_in_progress ON release_runs(stage_id) WHERE status = 'running';
        CREATE TABLE IF NOT EXISTS release_settings (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL);
        UPDATE release_runs SET status='interrupted',
            document=json_set(document,'$.status','interrupted','$.message','Stage closed before this run finished.')
            WHERE status='running';"
    ).map_err(error)
}

fn stage_by_id(db: &Path, id: &str) -> Result<StageDefinition> {
    let document: String = Connection::open(db).map_err(error)?.query_row(
        "SELECT document FROM stages WHERE id=?1", [id], |row| row.get(0),
    ).optional().map_err(error)?.ok_or("Save this Stage before drafting release notes.")?;
    serde_json::from_str(&document).map_err(error)
}

fn settings(db: &Path) -> Result<Settings> {
    let document: Option<String> = Connection::open(db).map_err(error)?.query_row(
        "SELECT document FROM release_settings WHERE id=1", [], |row| row.get(0),
    ).optional().map_err(error)?;
    document.map(|json| serde_json::from_str(&json).map_err(error))
        .transpose().map(|settings| settings.unwrap_or_default())
}

fn saved_key_flag(db: &Path) -> Result<bool> {
    let saved: Option<i64> = Connection::open(db).map_err(error)?.query_row(
        "SELECT coalesce(json_extract(document,'$.keySaved'),0) FROM release_settings WHERE id=1",
        [], |row| row.get(0),
    ).optional().map_err(error)?;
    Ok(saved == Some(1))
}

fn credential() -> Result<keyring::Entry> {
    keyring::Entry::new("dev.jeeblejuice.stage", "release-anthropic").map_err(|_| "Could not open the system keyring.".into())
}

fn get_key() -> Result<Option<String>> {
    match credential()?.get_password() {
        Ok(key) => Ok(Some(key)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err("The system keyring is unavailable. Unlock it or choose a local model.".into()),
    }
}

fn safe_text(text: &str, max: usize) -> bool {
    !text.is_empty() && text.trim() == text && text.chars().count() <= max &&
        !text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn git(path: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .args(["--no-replace-objects", "--no-optional-locks", "-C"]).arg(path)
        .arg("--no-pager").args(args).env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|_| "Git is required to read project history.")?;
    let mut bytes = Vec::new();
    let read = child.stdout.take().ok_or("Git output was unavailable.")?
        .take(128 * 1024 + 1).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > 128 * 1024 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Git output exceeded the read limit or could not be read.".into());
    }
    if !child.wait().map_err(error)?.success() {
        return Err("Git could not read this repository or range.".into());
    }
    Ok(bytes)
}

fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git(path, args)?).trim_end_matches('\n').to_string())
}

fn valid_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn resolve(path: &Path, reference: &str) -> Result<String> {
    if !safe_text(reference, 200) { return Err("Enter a Git tag, branch, revision, or commit ID.".into()); }
    let sha = git_text(path, &["rev-parse", "--verify", "--end-of-options", &format!("{reference}^{{commit}}")])?;
    if valid_sha(&sha) { Ok(sha) } else { Err("Git returned an invalid commit ID.".into()) }
}

fn valid_version(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty() && bytes.len() <= 60 && bytes[0].is_ascii_alphanumeric() &&
        bytes.iter().all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(c))
}

fn repositories(stage: &StageDefinition) -> Vec<String> {
    stage.resources.iter().flat_map(|resource| {
        [Some(resource.working_directory.as_str()), (resource.kind == "folder").then_some(resource.target.as_str())]
    }).flatten().filter(|path| Path::new(path).is_absolute())
        .collect::<BTreeSet<_>>().into_iter()
        .filter_map(|path| git_text(Path::new(path), &["rev-parse", "--show-toplevel"]).ok())
        .collect::<BTreeSet<_>>().into_iter().collect()
}

fn default_selection(path: String) -> Repository {
    let repo = Path::new(&path);
    let version = git_text(repo, &["describe", "--exact-match", "--tags", "HEAD"]).ok()
        .filter(|value| valid_version(value)).unwrap_or_else(|| "Unreleased".into());
    let base = git_text(repo, &["describe", "--tags", "--abbrev=0", "HEAD^"])
        .unwrap_or_else(|_| DEFAULT_LOOKBACK.into());
    Repository { path, base, head: "HEAD".into(), version }
}

fn capture(path: &Path, selection: &Selection) -> Result<Evidence> {
    if !valid_version(&selection.version) {
        return Err("Use a release label of up to 60 letters, digits, dots, underscores, pluses or dashes.".into());
    }
    let head = resolve(path, &selection.head)?;
    let (base, revision, count) = if selection.base == ENTIRE_HISTORY {
        (ENTIRE_HISTORY.into(), head.clone(), MAX_COMMITS + 1)
    } else if let Some(count) = selection.base.strip_prefix(":last:") {
        let count = count.parse::<usize>().ok().filter(|count| (1..=MAX_COMMITS).contains(count))
            .ok_or("Choose a lookback between 1 and 100 commits.")?;
        (format!(":last:{count}"), head.clone(), count)
    } else {
        let base = resolve(path, &selection.base)?;
        git(path, &["merge-base", "--is-ancestor", &base, &head])
            .map_err(|_| "The base commit must be an ancestor of the head commit.")?;
        let revision = format!("{base}..{head}");
        (base, revision, MAX_COMMITS + 1)
    };
    let bytes = git(path, &[
        "log", "--no-merges", "--no-notes", "--no-show-signature", "--no-decorate", "--no-patch",
        "--encoding=UTF-8", &format!("--max-count={count}"), "-z", "--format=%H%x00%cs%x00%s", &revision, "--",
    ])?;
    if bytes.is_empty() { return Err("The range contains no non-merge commits.".into()); }
    let raw = String::from_utf8_lossy(&bytes);
    let fields = raw.strip_suffix('\0').ok_or("Git returned an incomplete commit log.")?
        .split('\0').collect::<Vec<_>>();
    if fields.len() % 3 != 0 { return Err("Git returned an invalid commit log.".into()); }
    if fields.len() / 3 > MAX_COMMITS { return Err("This range exceeds 100 non-merge commits. Narrow the range or choose Last 100 commits.".into()); }
    let mut commits = Vec::new();
    for (index, pair) in fields.chunks_exact(3).enumerate() {
        if !valid_sha(pair[0]) { return Err("Git returned an invalid commit ID.".into()); }
        let visible: String = pair[2].chars().map(|c| if safe_text(&c.to_string(), 1) { c } else { ' ' }).collect();
        let subject: String = visible.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
        commits.push(Commit {
            id: format!("C{:02}", index + 1), sha: pair[0].into(),
            subject: if subject.is_empty() { "(empty subject)".into() } else { subject.trim_end().into() },
            date: pair[1].to_owned(),
        });
    }
    let comparison = selection.comparison.as_ref().filter(|context| context.base == base && context.head == head).cloned();
    if comparison.as_ref().is_some_and(|context| !context.changes.valid()) {
        return Err("The file comparison contains invalid details. Send the range from Timefold again.".into());
    }
    Ok(Evidence { base, head, version: selection.version.clone(), commits, comparison })
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value).map_err(error)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn validate_draft(text: &str, evidence: &Evidence) -> Result<Draft> {
    let mut draft: Draft = serde_json::from_str(text).map_err(|_| "Return a JSON object with an entries array.")?;
    let expected: BTreeSet<_> = evidence.commits.iter().map(|commit| commit.id.as_str()).collect();
    if draft.entries.is_empty() || draft.entries.len() > expected.len() {
        return Err("Return between one entry and the number of source commits.".into());
    }
    let mut seen = BTreeSet::new();
    for (index, entry) in draft.entries.iter_mut().enumerate() {
        let number = index + 1;
        let category = CATEGORIES.iter().find(|category| category.eq_ignore_ascii_case(entry.category.trim()))
            .ok_or_else(|| format!("Entry {number} needs category Added, Changed, Fixed, or Removed."))?;
        entry.category = (*category).into();
        entry.text = entry.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !safe_text(&entry.text, MAX_NOTE_CHARS) {
            return Err(format!("Entry {number} needs visible text of 1–{MAX_NOTE_CHARS} characters."));
        }
        if entry.sources.is_empty() {
            return Err(format!("Entry {number} needs at least one source commit ID."));
        }
        for source in &mut entry.sources {
            *source = source.trim().to_owned();
            if !expected.contains(source.as_str()) {
                return Err(format!("Entry {number} cites an ID outside the supplied commits."));
            }
            if !seen.insert(source.as_str()) {
                return Err(format!("Entry {number} repeats source {source}. Cite each source exactly once."));
            }
        }
    }
    if seen != expected {
        let missing: Vec<_> = expected.difference(&seen).take(10).copied().collect();
        return Err(format!("Some commits still need an entry, including {}.", missing.join(", ")));
    }
    Ok(draft)
}

fn validate_review(text: &str, draft: &Draft) -> Result<Review> {
    let review: Review = serde_json::from_str(text).map_err(|_| "Return a JSON object with an issues array.")?;
    if review.issues.len() > 10 || review.issues.iter().any(|issue| {
        issue.entry == 0 || issue.entry > draft.entries.len() || !safe_text(&issue.reason, 240)
    }) {
        return Err("Return up to ten review issues with valid entry numbers and short reasons.".into());
    }
    Ok(review)
}

fn sample() -> Evidence {
    Evidence {
        version: "v1.4.0-demo".into(), base: "a".repeat(40), head: "b".repeat(40),
        comparison: None, commits: vec![
            Commit { id: "C01".into(), sha: "b".repeat(40), subject: "feat: Export reports as CSV".into(), date: String::new() },
            Commit { id: "C02".into(), sha: "c".repeat(40), subject: "Preserve filters when switching tabs".into(), date: String::new() },
        ],
    }
}

fn load_run(db: &Path, id: &str) -> Result<Run> {
    let document: String = Connection::open(db).map_err(error)?.query_row(
        "SELECT document FROM release_runs WHERE id=?1", [id], |row| row.get(0),
    ).optional().map_err(error)?.ok_or("Release run not found.")?;
    serde_json::from_str(&document).map_err(error)
}

fn begin_run(db: &Path, stage_id: String, evidence: Evidence, provider: String, model: String) -> Result<Run> {
    let run = Run {
        id: Uuid::new_v4().to_string(), stage_id, started_at: Utc::now().to_rfc3339(),
        status: "running".into(), message: "Preparing to draft.".into(), provider,
        model, prompt_version: model::VERSION.into(), evidence, draft: None, fingerprint: None, events: Vec::new(),
    };
    let written = Connection::open(db).map_err(error)?.execute(
        "INSERT INTO release_runs(id,stage_id,started_at,status,document)
            SELECT ?1,?2,?3,'running',?4 FROM stages WHERE id=?2",
        params![run.id, run.stage_id, run.started_at, serde_json::to_string(&run).map_err(error)?],
    ).map_err(|e| {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            "Release notes are already being drafted for this Stage.".into()
        } else { error(e) }
    })?;
    if written == 0 { return Err("This Stage has been deleted.".into()); }
    Ok(run)
}

fn write_run(db: &Path, run: &Run, expected: &str) -> Result<()> {
    let changed = Connection::open(db).map_err(error)?.execute(
        "UPDATE release_runs SET status=?1,document=?2 WHERE id=?3 AND status=?4",
        params![run.status, serde_json::to_string(run).map_err(error)?, run.id, expected],
    ).map_err(error)?;
    if changed == 1 { Ok(()) } else { Err("This release run has already changed.".into()) }
}

fn event(stage: &str, attempt: u8, completed: &Completion, elapsed: Instant, message: impl Into<String>) -> Event {
    Event {
        attempt, stage: stage.into(), message: message.into(), requests: completed.requests,
        elapsed_ms: elapsed.elapsed().as_millis() as u64, input_tokens: completed.input_tokens,
        output_tokens: completed.output_tokens, draft: None, issues: Vec::new(),
    }
}

fn await_approval(db: &Path, run: &mut Run, draft: Draft, message: &str) -> Result<()> {
    run.status = "needs_approval".into();
    run.message = message.into();
    run.fingerprint = Some(fingerprint(&(&run.evidence, &draft))?);
    run.draft = Some(draft);
    write_run(db, run, "running")
}

fn use_source_wording(evidence: &Evidence, reviewed: Option<(Draft, Review)>) -> Draft {
    let mut entries = Vec::new();
    let mut retained = BTreeSet::new();
    if let Some((draft, review)) = reviewed {
        for (index, entry) in draft.entries.into_iter().enumerate() {
            if review.issues.iter().all(|issue| issue.entry != index + 1) {
                retained.extend(entry.sources.iter().cloned());
                entries.push(entry);
            }
        }
    }
    entries.extend(evidence.commits.iter().filter(|commit| !retained.contains(&commit.id)).map(|commit| Entry {
        category: "Changed".into(),
        text: commit.subject.clone(),
        sources: vec![commit.id.clone()],
    }));
    Draft { entries }
}

fn run_loop(db: &Path, run: &mut Run, model: Option<&Model>) -> Result<()> {
    run_loop_with(db, run, |review, attempt, evidence, draft, input| match model {
        Some(model) => model.call(review, input),
        None => Ok(model::fixture(review, evidence, attempt, draft)),
    })
}

fn run_loop_with(
    db: &Path,
    run: &mut Run,
    mut request: impl FnMut(bool, u8, &Evidence, Option<&Draft>, serde_json::Value) -> Result<Completion>,
) -> Result<()> {
    let mut feedback = json!(null);
    let mut previous = None;
    let mut reviewed = None;
    for attempt in 1..=MAX_ATTEMPTS {
        run.message = format!("Drafting · round {attempt} of {MAX_ATTEMPTS}");
        write_run(db, run, "running")?;
        let start = Instant::now();
        let data = json!({
            "version":run.evidence.version,
            "commits":run.evidence.commits.iter().map(|commit| json!({"id":commit.id,"subject":commit.subject})).collect::<Vec<_>>(),
            "timefoldComparison":run.evidence.comparison.as_ref().map(|context| &context.changes),
            "feedback":feedback, "previousDraft":previous,
        });
        let draft_response = request(false, attempt, &run.evidence, None, data)?;
        let draft = match validate_draft(&draft_response.text, &run.evidence) {
            Ok(draft) => draft,
            Err(error) => {
                feedback = json!({"draftError":error});
                run.events.push(event("Draft", attempt, &draft_response, start, error));
                write_run(db, run, "running")?;
                continue;
            }
        };
        let mut drafted = event("Draft", attempt, &draft_response, start, "Citations and draft format validated.");
        drafted.draft = Some(draft.clone());
        run.events.push(drafted);
        run.message = format!("Reviewing · round {attempt} of {MAX_ATTEMPTS}");
        write_run(db, run, "running")?;

        let start = Instant::now();
        let review_response = request(true, attempt, &run.evidence, Some(&draft), model::review_input(&run.evidence, &draft))?;
        match validate_review(&review_response.text, &draft) {
            Ok(review) if review.issues.is_empty() => {
                run.events.push(event("Review", attempt, &review_response, start, "Model review passed."));
                return await_approval(db, run, draft, "Compare the draft with its cited commits before approving.");
            }
            Ok(review) => {
                feedback = json!({"reviewIssues": review.issues});
                let mut record = event("Review", attempt, &review_response, start, "Model requested revision.");
                record.issues = review.issues.clone();
                run.events.push(record);
                reviewed = Some((draft.clone(), review));
            }
            Err(error) => {
                feedback = json!({"reviewError":error});
                run.events.push(event("Review", attempt, &review_response, start, error));
            }
        }
        previous = Some(draft);
        write_run(db, run, "running")?;
    }
    let message = if reviewed.is_some() {
        "The model flagged some claims after the final revision. Stage replaced those notes with their cited commit subjects. Review the draft before approving."
    } else {
        "The model did not return a reviewed draft. Stage prepared the original commit subjects for your review."
    };
    let draft = use_source_wording(&run.evidence, reviewed);
    run.events.push(Event {
        attempt: MAX_ATTEMPTS, stage: "Source wording".into(), message: message.into(),
        requests: 0, elapsed_ms: 0, input_tokens: 0, output_tokens: 0, draft: Some(draft.clone()), issues: Vec::new(),
    });
    await_approval(db, run, draft, message)
}

fn safe_markdown(text: &str) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        if "\\`*_{}[]<>#!|~".contains(c) { escaped.push('\\'); }
        escaped.push(c);
    }
    escaped
}

fn markdown(run: &Run) -> Result<String> {
    if run.status != "approved" { return Err("Approve the draft before downloading it.".into()); }
    let draft = run.draft.as_ref().ok_or("The approved draft is missing.")?;
    if run.fingerprint.as_deref() != Some(&fingerprint(&(&run.evidence, draft))?) {
        return Err("The approved draft changed. Start a new run.".into());
    }
    let mut text = format!("# Release {}\n", safe_markdown(&run.evidence.version));
    if let Some(context) = &run.evidence.comparison {
        context.changes.append_markdown(&mut text);
    }
    for category in CATEGORIES {
        let mut entries = draft.entries.iter().filter(|entry| entry.category == category).peekable();
        if entries.peek().is_none() { continue; }
        text.push_str(&format!("\n## {category}\n\n"));
        for entry in entries {
            let citations = run.evidence.commits.iter().filter(|commit| entry.sources.contains(&commit.id))
                .map(|commit| format!("`{}`", &commit.sha[..12])).collect::<Vec<_>>().join(", ");
            text.push_str(&format!("- {} ({citations})\n", safe_markdown(&entry.text)));
        }
    }
    Ok(text)
}

async fn blocking<T: Send + 'static>(task: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tauri::async_runtime::spawn_blocking(task).await.map_err(error)?
}

#[tauri::command]
pub(super) async fn release_context(stage_id: String, state: State<'_, AppState>) -> Result<Context> {
    let db = state.db_path.clone();
    blocking(move || Ok(Context {
        repositories: repositories(&stage_by_id(&db, &stage_id)?).into_iter().map(default_selection).collect(),
        settings: settings(&db)?,
        key_saved: saved_key_flag(&db)?,
        codex_available: codex::executable().is_some(),
    })).await
}

#[tauri::command]
pub(super) async fn release_settings(settings: Settings, api_key: Option<String>, remove_key: bool, state: State<'_, AppState>) -> Result<bool> {
    let db = state.db_path.clone();
    blocking(move || {
        let default_codex_model = settings.provider == Provider::Codex && settings.model.is_empty();
        if (!default_codex_model && !safe_text(&settings.model, 180)) || settings.local_port == 0 {
            return Err("Enter a model name and a valid port.".into());
        }
        let key_saved = if let Some(key) = api_key {
            if key.is_empty() || key.len() > 512 || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
                return Err("Enter a valid Anthropic API key.".into());
            }
            credential()?.set_password(&key).map_err(|_| "Could not save your API key in the system keyring.")?;
            true
        } else if remove_key {
            match credential()?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(_) => return Err("Could not remove the key from the system keyring.".into()),
            }
            false
        } else {
            saved_key_flag(&db)?
        };
        let mut document = serde_json::to_value(&settings).map_err(error)?;
        document["keySaved"] = json!(key_saved);
        Connection::open(&db).map_err(error)?.execute(
            "INSERT INTO release_settings(id,document) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET document=excluded.document",
            [document.to_string()],
        ).map_err(error)?;
        Ok(key_saved)
    }).await
}

fn preview(db: &Path, stage_id: &str, selection: &Selection) -> Result<Preview> {
    let stage = stage_by_id(db, stage_id)?;
    if !repositories(&stage).contains(&selection.repository) {
        return Err("Choose a Git repository from this Stage’s resources.".into());
    }
    let evidence = capture(Path::new(&selection.repository), selection)?;
    Ok(Preview { fingerprint: fingerprint(&evidence)?, evidence })
}

#[tauri::command]
pub(super) async fn release_preview(stage_id: String, selection: Selection, state: State<'_, AppState>) -> Result<Preview> {
    let db = state.db_path.clone();
    blocking(move || preview(&db, &stage_id, &selection)).await
}

fn prepare_model(db: &Path) -> Result<(String, String, Model)> {
    let settings = settings(db)?;
    let (provider, key) = match settings.provider {
        Provider::Codex => ("codex", None),
        Provider::Local => ("local", None),
        Provider::Anthropic => ("anthropic", get_key()?),
    };
    let model = Model::new(&settings, key)?;
    let label = if settings.model.is_empty() { "Codex default".into() } else { settings.model };
    Ok((provider.into(), label, model))
}

fn execute_run(db: PathBuf, run: &Run, model: Option<Model>) {
    let mut work = run.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(message) = run_loop(&db, &mut work, model.as_ref()) {
            work.status = "failed".into();
            work.message = message;
            let _ = write_run(&db, &work, "running");
        }
    });
}

#[tauri::command]
pub(super) async fn release_start(stage_id: String, selection: Option<Selection>, evidence_id: Option<String>, state: State<'_, AppState>) -> Result<Run> {
    let db = state.db_path.clone();
    let (run, model) = blocking({
        let db = db.clone();
        move || {
            let Some(selection) = selection else { return Ok((begin_run(&db, stage_id, sample(), "sample".into(), "fixture".into())?, None)); };
            let current = preview(&db, &stage_id, &selection)?;
            if evidence_id.as_deref() != Some(&current.fingerprint) {
                return Err("The selected commits changed. Preview the range again.".into());
            }
            let (provider, label, model) = prepare_model(&db)?;
            Ok((begin_run(&db, stage_id, current.evidence, provider, label)?, Some(model)))
        }
    }).await?;
    execute_run(db, &run, model);
    Ok(run)
}

#[tauri::command]
pub(super) async fn release_retry(id: String, state: State<'_, AppState>) -> Result<Run> {
    let db = state.db_path.clone();
    let (run, model) = blocking({
        let db = db.clone();
        move || {
            let previous = load_run(&db, &id)?;
            if !matches!(previous.status.as_str(), "failed" | "blocked" | "interrupted") {
                return Err("Only a failed or interrupted release run can be retried.".into());
            }
            if previous.provider == "sample" {
                return Ok((begin_run(&db, previous.stage_id, previous.evidence, "sample".into(), "fixture".into())?, None));
            }
            let (provider, label, model) = prepare_model(&db)?;
            let run = begin_run(&db, previous.stage_id, previous.evidence, provider, label)?;
            Ok((run, Some(model)))
        }
    }).await?;
    execute_run(db, &run, model);
    Ok(run)
}

#[tauri::command]
pub(super) async fn release_runs(stage_id: String, state: State<'_, AppState>) -> Result<Vec<Run>> {
    let db: PathBuf = state.db_path.clone();
    blocking(move || {
        let conn = Connection::open(db).map_err(error)?;
        let mut query = conn.prepare(
            "SELECT document FROM release_runs WHERE stage_id=?1 ORDER BY started_at DESC,rowid DESC LIMIT 20"
        ).map_err(error)?;
        let rows = query.query_map([stage_id], |row| row.get::<_, String>(0)).map_err(error)?;
        rows.map(|row| serde_json::from_str(&row.map_err(error)?).map_err(error)).collect()
    }).await
}

fn decide(db: &Path, id: &str, fingerprint: &str, approve: bool) -> Result<Run> {
    let mut run = load_run(db, id)?;
    if run.status != "needs_approval" || run.fingerprint.as_deref() != Some(fingerprint) {
        return Err("The reviewed draft changed. Reopen it before making a decision.".into());
    }
    run.status = if approve { "approved" } else { "rejected" }.into();
    run.message = if approve { "Approved on this device. The Markdown is ready to download." } else { "Draft rejected. Generate a new draft when ready." }.into();
    write_run(db, &run, "needs_approval")?;
    Ok(run)
}

#[tauri::command]
pub(super) async fn release_decide(id: String, fingerprint: String, approve: bool, state: State<'_, AppState>) -> Result<Run> {
    let db = state.db_path.clone();
    blocking(move || decide(&db, &id, &fingerprint, approve)).await
}

#[tauri::command]
pub(super) async fn release_markdown(id: String, state: State<'_, AppState>) -> Result<String> {
    let db = state.db_path.clone();
    blocking(move || markdown(&load_run(&db, &id)?)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TestProject {
        root: PathBuf,
        repo: PathBuf,
        db: PathBuf,
    }

    impl TestProject {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("stage-release-{}", Uuid::new_v4()));
            let repo = root.join("repository");
            fs::create_dir_all(&repo).unwrap();
            let db = root.join("stage.sqlite3");
            crate::initialise_database(&db).unwrap();
            initialise(&db).unwrap();
            let stage: StageDefinition = serde_json::from_value(json!({
                "id":"conduit","name":"Conduit","description":"","color":"","notes":"",
                "focusWorkspace":1,"createdAt":"2026-01-01","updatedAt":"2026-01-01",
                "resources":[{
                    "id":"repo","kind":"terminal","name":"Repo","target":"","command":[],
                    "workingDirectory":repo,"matchClass":"","matchTitle":"","confirmed":true,
                    "placement":{"workspace":1,"monitor":"","mode":"tiled","pinned":false}
                }]
            })).unwrap();
            crate::store_stage(&db, &stage).unwrap();
            Self { root, repo, db }
        }

        fn history(&self) {
            for args in [
                &["init", "-b", "trunk"][..],
                &["config", "user.name", "Stage test"],
                &["config", "user.email", "test@example.invalid"],
                &["config", "commit.gpgSign", "false"],
                &["commit", "--allow-empty", "-m", "Initial commit"],
                &["tag", "v1.0.0"],
                &["commit", "--allow-empty", "-m", "feat: Export reports as CSV", "-m", "Private commit body"],
                &["commit", "--allow-empty", "-m", "fix: Preserve filters when switching tabs"],
            ] {
                git(&self.repo, args).unwrap();
            }
        }

        fn selection(&self) -> Selection {
            let repository = default_selection(git_text(&self.repo, &["rev-parse", "--show-toplevel"]).unwrap());
            Selection { repository: repository.path, base: repository.base, head: repository.head, version: repository.version, comparison: None }
        }

        fn sample_run(&self) -> Run {
            begin_run(&self.db, "conduit".into(), sample(), "sample".into(), "fixture".into()).unwrap()
        }
    }

    impl Drop for TestProject {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
    }

    #[test]
    fn predicts_range_from_stage_and_pins_preview_after_head_moves() {
        let project = TestProject::new();
        project.history();
        let selection = project.selection();
        assert_eq!(selection.base, "v1.0.0");
        let previewed = preview(&project.db, "conduit", &selection).unwrap();
        assert_eq!(previewed.evidence.commits.len(), 2);
        assert!(previewed.evidence.commits[1].subject.contains("CSV"));
        assert!(!serde_json::to_string(&previewed).unwrap().contains("Private commit body"));
        assert!(preview(&project.db, "missing", &selection).is_err());
        assert!(preview(&project.db, "conduit", &Selection { repository: "/tmp".into(), ..selection.clone() }).is_err());

        git(&project.repo, &["commit", "--allow-empty", "-m", "fix: another change"]).unwrap();
        assert_ne!(preview(&project.db, "conduit", &selection).unwrap().fingerprint, previewed.fingerprint);
        let pinned = Selection { base: previewed.evidence.base, head: previewed.evidence.head, ..selection };
        assert_eq!(preview(&project.db, "conduit", &pinned).unwrap().fingerprint, previewed.fingerprint);
    }

    #[test]
    fn formatting_problems_do_not_consume_the_last_review_revision() {
        let project = TestProject::new();
        let mut run = project.sample_run();
        let no_source = r#"{"entries":[{"category":"Fixed","text":"Repair","sources":[]}]}"#;
        let overclaim = r#"{"entries":[{"category":" added ","text":"Export reports\n instantly","sources":[" C01 "]},{"category":"Fixed","text":"Preserve filters","sources":["C02"]}]}"#;
        let supported = r#"{"entries":[{"category":"Added","text":"Export reports as CSV","sources":["C01"]},{"category":"Fixed","text":"Preserve filters","sources":["C02"]}]}"#;
        let mut incoming = [
            (false, no_source), (false, no_source), (false, overclaim),
            (true, r#"{"issues":[{"entry":1,"reason":"The cited commit does not establish speed."}]}"#),
            (false, supported), (true, r#"{"issues":[]}"#),
        ].into_iter();
        run_loop_with(&project.db, &mut run, |review, attempt, _, _, data| {
            let (expected, answer) = incoming.next().unwrap();
            assert_eq!(review, expected);
            if attempt == 4 && !review {
                assert!(data["feedback"]["reviewIssues"][0]["reason"].as_str().unwrap().contains("speed"));
            }
            Ok(Completion { text: answer.into(), requests: 1, input_tokens: 0, output_tokens: 0 })
        }).unwrap();
        assert_eq!(run.status, "needs_approval");
        assert_eq!(run.events.last().unwrap().message, "Model review passed.");
        assert_eq!(run.draft.unwrap().entries[0].text, "Export reports as CSV");
        assert!(incoming.next().is_none());
    }

    #[test]
    fn exhaustion_replaces_only_flagged_claims_and_still_requires_approval() {
        let project = TestProject::new();
        let mut run = project.sample_run();
        run_loop_with(&project.db, &mut run, |review, _, _, _, _| {
            let text = if review { r#"{"issues":[{"entry":1,"reason":"Instant is unsupported."}]}"# }
            else { r#"{"entries":[{"category":"Added","text":"Instant CSV export","sources":["C01"]},{"category":"Fixed","text":"Preserve filters across tabs","sources":["C02"]}]}"# };
            Ok(Completion { text: text.into(), requests: 1, input_tokens: 0, output_tokens: 0 })
        }).unwrap();
        assert_eq!(run.status, "needs_approval");
        let draft = run.draft.as_ref().unwrap();
        assert!(draft.entries.iter().any(|entry| entry.sources == ["C02"] && entry.text == "Preserve filters across tabs"));
        assert!(draft.entries.iter().any(|entry| entry.sources == ["C01"] && entry.text == run.evidence.commits[0].subject));
        assert_eq!(run.events.last().unwrap().stage, "Source wording");
        assert!(markdown(&run).is_err());
    }

    #[test]
    fn longer_lookback_and_entire_history_have_predictable_boundaries() {
        let project = TestProject::new();
        project.history();
        for index in 0..55 {
            git(&project.repo, &["commit", "--allow-empty", "-m", &format!("Document change {index}")]).unwrap();
        }
        let mut selection = project.selection();
        selection.base = ":last:50".into();
        let recent = preview(&project.db, "conduit", &selection).unwrap();
        assert_eq!(recent.evidence.commits.len(), 50);
        selection.base = ENTIRE_HISTORY.into();
        let entire = preview(&project.db, "conduit", &selection).unwrap();
        assert_eq!(entire.evidence.commits.len(), 58);
        assert!(entire.evidence.commits.iter().all(|commit| commit.date.len() == 10));
        assert!(entire.evidence.commits.iter().any(|commit| commit.subject == "Initial commit"));
        selection.base = ":last:101".into();
        assert!(preview(&project.db, "conduit", &selection).is_err());
    }

    #[test]
    fn timefold_handoff_uses_exact_ids_and_reuses_the_project_stage() {
        let project = TestProject::new();
        project.history();
        let selection = project.selection();
        let evidence = preview(&project.db, "conduit", &selection).unwrap().evidence;
        let args = vec![
            "stage".into(), "--release-range".into(), selection.repository,
            evidence.base.clone(), evidence.head.clone(), "--timefold-comparison".into(),
            r#"{"added":1,"removed":0,"modified":1,"moved":1,"areas":[{"path":"src","count":3}],"moves":[{"from":"src/report.ts","to":"src/reports.ts"}]}"#.into(),
        ];
        let handoff = resolve_handoff(&project.db, handoff_arguments(&args).unwrap()).unwrap();
        assert_eq!(handoff.stage.id, "conduit");
        assert_eq!(handoff.selection.base, evidence.base);
        assert_eq!(handoff.selection.head, evidence.head);
        let comparison = preview(&project.db, "conduit", &handoff.selection).unwrap();
        assert_eq!(comparison.evidence.comparison.as_ref().unwrap().changes.moved, 1);
        let edited = Selection { base: ":last:20".into(), ..handoff.selection.clone() };
        assert!(preview(&project.db, "conduit", &edited).unwrap().evidence.comparison.is_none());

        let mut run = begin_run(&project.db, "conduit".into(), comparison.evidence, "sample".into(), "fixture".into()).unwrap();
        run_loop(&project.db, &mut run, None).unwrap();
        let approved = decide(&project.db, &run.id, run.fingerprint.as_deref().unwrap(), true).unwrap();
        let markdown = markdown(&approved).unwrap();
        assert!(markdown.contains("## Repository comparison from Timefold"));
        assert!(markdown.contains("1 added, 0 removed, 1 modified, 1 moved"));
        assert!(markdown.contains("src/report.ts → src/reports.ts"));
        assert!(handoff_arguments(&args[..4]).is_none());
        let mut invalid = args;
        invalid[3] = "--help".into();
        assert!(handoff_arguments(&invalid).is_none());
    }

    #[test]
    #[ignore = "uses the signed-in Codex CLI and network"]
    fn real_codex_can_draft_review_and_export_from_a_git_range() {
        let project = TestProject::new();
        project.history();
        let evidence = match (std::env::var_os("STAGE_RELEASE_REPRO_DB"), std::env::var("STAGE_RELEASE_REPRO_RUN")) {
            (Some(db), Ok(id)) => load_run(Path::new(&db), &id).unwrap().evidence,
            _ => preview(&project.db, "conduit", &project.selection()).unwrap().evidence,
        };
        let model = Model::new(&Settings::default(), None).unwrap();
        let mut run = begin_run(&project.db, "conduit".into(), evidence, "codex".into(), "default".into()).unwrap();
        run_loop(&project.db, &mut run, Some(&model)).unwrap();
        assert_eq!(run.status, "needs_approval", "{:?}", run.events);
        assert_eq!(run.events.last().map(|event| event.message.as_str()), Some("Model review passed."),
            "Live run did not pass model review: {:?}", run.events);
        let approved = decide(&project.db, &run.id, run.fingerprint.as_deref().unwrap(), true).unwrap();
        let output = markdown(&approved).unwrap();
        for commit in &approved.evidence.commits {
            assert!(output.contains(&commit.sha[..12]));
        }
    }

    #[test]
    fn sample_revises_then_requires_an_exact_and_exclusive_human_decision() {
        let project = TestProject::new();
        let mut run = project.sample_run();
        assert!(begin_run(&project.db, "conduit".into(), sample(), "sample".into(), "fixture".into()).is_err());
        run_loop(&project.db, &mut run, None).unwrap();
        assert_eq!(run.status, "needs_approval");
        assert_eq!(run.events.len(), 4);
        assert!(run.events[1].issues[0].reason.contains("performance"));
        assert!(markdown(&run).is_err());
        assert!(decide(&project.db, &run.id, "wrong", true).is_err());
        let hash = run.fingerprint.as_deref().unwrap();
        let approved = decide(&project.db, &run.id, hash, true).unwrap();
        assert!(decide(&project.db, &run.id, hash, false).is_err());
        let output = markdown(&approved).unwrap();
        assert!(output.contains("Export reports as CSV (`bbbbbbbbbbbb`)"));
        assert!(!output.contains("instantly"));

        let mut tampered = approved;
        tampered.draft.as_mut().unwrap().entries[0].text = "Changed after approval".into();
        assert!(markdown(&tampered).is_err());
    }

    #[test]
    fn restart_marks_jobs_interrupted_and_releases_the_slot() {
        let project = TestProject::new();
        let run = project.sample_run();
        initialise(&project.db).unwrap();
        assert_eq!(load_run(&project.db, &run.id).unwrap().status, "interrupted");
        assert!(markdown(&load_run(&project.db, &run.id).unwrap()).is_err());
        assert_eq!(project.sample_run().status, "running");
    }

    #[test]
    fn rejects_invalid_citations_and_out_of_bounds_review_items() {
        let invalid = br#"{"entries":[{"category":"Fixed","text":"Repair","sources":["C01","C99"]}]}"#;
        assert!(validate_draft(std::str::from_utf8(invalid).unwrap(), &sample()).is_err());
        let valid = validate_draft(r#"{"entries":[{"category":"Changed","text":"Reports and filters","sources":["C01","C02"]}]}"#, &sample()).unwrap();
        assert!(validate_review(r#"{"issues":[{"entry":2,"reason":"Out of bounds"}]}"#, &valid).is_err());
        assert_eq!(safe_markdown("[link](url) <b>"), r"\[link\](url) \<b\>");
    }

    #[test]
    #[ignore = "requires a running local model server"]
    fn real_local_model_can_draft_review_and_export_from_a_git_range() {
        let project = TestProject::new();
        project.history();
        let evidence = preview(&project.db, "conduit", &project.selection()).unwrap().evidence;
        let settings = Settings {
            provider: Provider::Local,
            model: std::env::var("STAGE_TEST_MODEL").unwrap_or_else(|_| "qwen3-4b-instruct".into()),
            local_port: std::env::var("STAGE_TEST_PORT").ok().and_then(|port| port.parse().ok()).unwrap_or(8080),
        };
        let model = Model::new(&settings, None).unwrap();
        let mut run = begin_run(&project.db, "conduit".into(), evidence, "local".into(), settings.model).unwrap();
        run_loop(&project.db, &mut run, Some(&model)).unwrap();
        assert_eq!(run.status, "needs_approval", "{:?}", run.events);
        let approved = decide(&project.db, &run.id, run.fingerprint.as_deref().unwrap(), true).unwrap();
        let output = markdown(&approved).unwrap();
        for commit in &approved.evidence.commits {
            assert!(output.contains(&commit.sha[..12]));
        }
    }
}
