use super::model::{Completion, MAX_RESPONSE};
use serde_json::Value;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(180);
const MAX_EVENTS: u64 = 512 * 1024;

pub(super) fn executable() -> Option<PathBuf> {
    let candidate = dirs::home_dir().map(|home| home.join(".local/bin/codex"));
    candidate.into_iter()
        .chain(std::env::var_os("PATH").iter().flat_map(std::env::split_paths).map(|path| path.join("codex")))
        .find(|path| path.is_absolute() && path.is_file())
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("stage-codex-{}", Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_limited(path: &Path, limit: u64) -> Result<String, String> {
    let mut buffer = String::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_string(&mut buffer))
        .map_err(|_| "Codex did not return a readable response.")?;
    if buffer.len() as u64 > limit {
        return Err("The Codex response exceeded the size limit.".into());
    }
    Ok(buffer)
}

fn usage(events: &str) -> (u64, u64) {
    events.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "turn.completed")
        .map(|event| {
            let counts = &event["usage"];
            (counts["input_tokens"].as_u64().unwrap_or(0), counts["output_tokens"].as_u64().unwrap_or(0))
        })
        .last()
        .unwrap_or_default()
}

pub(super) fn complete(
    binary: &Path, model: &str, prompt: &str, data: &Value, schema: &Value,
) -> Result<Completion, String> {
    let scratch = Scratch::new().map_err(|_| "Could not create a private working directory for Codex.")?;
    let input = scratch.0.join("input.txt");
    let definition = scratch.0.join("schema.json");
    let answer = scratch.0.join("answer.json");
    let events = scratch.0.join("events.jsonl");
    let contents = format!("{prompt}\nUse only the supplied JSON data. Do not call tools.\n\n{data}\n");
    fs::write(&input, contents).and_then(|_| fs::write(&definition, schema.to_string()))
        .map_err(|_| "Could not prepare Codex inputs.")?;
    let mut command = Command::new(binary);
    command
        .args([
            "-a", "never", "exec", "--ephemeral", "--ignore-user-config", "--ignore-rules",
            "--sandbox", "read-only", "--disable", "shell_tool", "--disable", "plugins",
            "--disable", "multi_agent", "--disable", "multi_agent_v2",
            "-c", "web_search=\"disabled\"", "-c", "features.unbounded_connection_retries=false",
            "--skip-git-repo-check", "--color", "never", "--json",
        ])
        .arg("--output-schema").arg(&definition)
        .arg("--output-last-message").arg(&answer)
        .current_dir(&scratch.0)
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdin(File::open(&input).map_err(|_| "Could not read the Codex request.")?)
        .stdout(File::create(&events).map_err(|_| "Could not capture the Codex result.")?)
        .stderr(Stdio::null());
    if !model.is_empty() {
        command.arg("--model").arg(model);
    }
    let mut child = command.arg("-").spawn().map_err(|_| "Could not start the Codex CLI.")?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => {
                return Err("Codex could not complete the request. Check the CLI login, connection, and available usage.".into());
            }
            Ok(None) if start.elapsed() < TIMEOUT
                && fs::metadata(&events).is_ok_and(|file| file.len() <= MAX_EVENTS) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Codex exceeded the time or output limit.".into());
            }
        }
    }
    let text = read_limited(&answer, MAX_RESPONSE)?;
    let (input_tokens, output_tokens) = usage(&read_limited(&events, MAX_EVENTS)?);
    Ok(Completion { text, requests: 1, input_tokens, output_tokens })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_completed_turn_metrics() {
        assert_eq!(usage(r#"{"type":"item.completed"}
not json
{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":4}}"#), (12, 4));
    }
}
