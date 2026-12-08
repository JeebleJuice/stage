use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_CHANGED_FILES: usize = 1_000_000;
pub(super) const MAX_HANDOFF_BYTES: usize = 16_384;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Context {
    pub base: String,
    pub head: String,
    pub changes: Summary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Summary {
    pub added: usize,
    pub removed: usize,
    pub modified: usize,
    pub moved: usize,
    pub areas: Vec<Area>,
    pub moves: Vec<Move>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Area {
    pub path: String,
    pub count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Move {
    pub from: String,
    pub to: String,
}

fn relative_path(text: &str) -> bool {
    super::safe_text(text, 300) &&
        text.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

impl Summary {
    pub fn valid(&self) -> bool {
        let counts = [self.added, self.removed, self.modified, self.moved];
        if counts.iter().any(|count| *count > MAX_CHANGED_FILES)
            || self.areas.len() > 6 || self.moves.len() > 8 || self.moves.len() > self.moved {
            return false;
        }
        let total: usize = counts.iter().sum();
        let mut paths = BTreeSet::new();
        let mut previous_paths = BTreeSet::new();
        let mut new_paths = BTreeSet::new();
        let mut covered = 0;
        self.areas.iter().all(|area| {
            covered += area.count.min(total + 1);
            area.count > 0 && covered <= total && (area.path == "." || relative_path(&area.path))
                && paths.insert(area.path.as_str())
        }) && self.moves.iter().all(|entry| {
            relative_path(&entry.from) && relative_path(&entry.to) && entry.from != entry.to
                && previous_paths.insert(entry.from.as_str()) && new_paths.insert(entry.to.as_str())
        })
    }

    pub fn append_markdown(&self, out: &mut String) {
        use super::safe_markdown as escape;
        out.push_str(&format!(
            "\n## Repository comparison from Timefold\n\n- {} added, {} removed, {} modified, {} moved\n",
            self.added, self.removed, self.modified, self.moved,
        ));
        if !self.areas.is_empty() {
            out.push_str("\n### Most changed areas\n\n");
            for area in &self.areas {
                let name = if area.path == "." { "Repository root".into() } else { escape(&area.path) };
                out.push_str(&format!("- {name} · {} changed files\n", area.count));
            }
        }
        if !self.moves.is_empty() {
            out.push_str("\n### Detected moves\n\n");
            for entry in &self.moves {
                out.push_str(&format!("- {} → {}\n", escape(&entry.from), escape(&entry.to)));
            }
            if self.moves.len() < self.moved {
                out.push_str(&format!("\n{} additional moves omitted.\n", self.moved - self.moves.len()));
            }
        }
    }
}
