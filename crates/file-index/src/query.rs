use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, functions::FunctionFlags, params};

use crate::{IndexError, extract::text_contents};

/// Characters of context on each side of the first match in the contents.
const SNIPPET_CONTEXT: usize = 40;
/// Extra contents matches for ranking after removing files already found by name.
const CANDIDATES_PER_HIT: usize = 6;
/// Shorter words match too many files by their contents to rank them fast.
const MIN_CONTENTS_WORD: usize = 3;
/// Age limits, in seconds, of the recency groups: a day, a week, a month, a year.
const RECENCY_GROUPS: [i64; 4] = [86_400, 604_800, 2_592_000, 31_536_000];

const NAMES_SQL: &str = "SELECT f.path, f.is_dir, f.modified
     FROM names JOIN files f ON f.id = names.rowid
     WHERE names MATCH ?1
     ORDER BY filename_starts_with(f.path, ?2) DESC, f.modified DESC
     LIMIT ?3";
const CONTENTS_SQL: &str = "SELECT f.path, f.is_dir, f.modified
     FROM contents JOIN files f ON f.id = contents.rowid
     WHERE contents MATCH ?1
     ORDER BY rank
     LIMIT ?2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHit {
    pub path: PathBuf,
    pub is_dir: bool,
    /// The part of the contents that matched, when the name did not.
    pub snippet: Option<String>,
}

// SQLite's built-in lower() only folds ASCII. Match the Unicode query words in Rust.
pub(super) fn register_name_prefix(connection: &Connection) -> rusqlite::Result<()> {
    connection.create_scalar_function(
        "filename_starts_with",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let path = ctx.get::<String>(0)?;
            let prefix = ctx.get::<String>(1)?;
            Ok(Path::new(&path)
                .file_name()
                .is_some_and(|name| name.to_string_lossy().to_lowercase().starts_with(&prefix)))
        },
    )
}

/// Files whose name has every word first, the name starting with the query before the
/// others and the newer before the older; then files whose text has every word.
pub fn search(
    connection: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<FileHit>, IndexError> {
    let words = query_words(query);
    let Some(expression) = match_expression(&words, still_typing_last_word(query)) else {
        return Ok(Vec::new());
    };
    let candidates = limit.saturating_mul(CANDIDATES_PER_HIT);
    let now = unix_now();
    let whole_query = words.join(" ");
    let mut hits: Vec<FileHit> = candidates_for(
        connection,
        NAMES_SQL,
        params![
            expression,
            whole_query,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
    )?
    .into_iter()
    .map(|candidate| candidate.into_hit(None))
    .collect();

    let wants_contents = hits.len() < limit
        && words.iter().all(|word| word.chars().count() >= MIN_CONTENTS_WORD);
    if wants_contents {
        let shown: HashSet<PathBuf> = hits.iter().map(|hit| hit.path.clone()).collect();
        let mut by_contents: Vec<(usize, Candidate)> = candidates_for(
            connection,
            CONTENTS_SQL,
            params![expression, i64::try_from(candidates).unwrap_or(i64::MAX)],
        )?
        .into_iter()
        .filter(|candidate| !shown.contains(&candidate.path))
        .map(|candidate| (recency_group(now - candidate.modified), candidate))
        .collect();
        by_contents.sort_by_key(|(recency, _)| *recency);
        let room = limit - hits.len();
        hits.extend(by_contents.into_iter().take(room).map(|(_, candidate)| {
            let snippet = (!candidate.is_dir)
                .then(|| snippet_from_file(&candidate.path, &words))
                .flatten();
            candidate.into_hit(snippet)
        }));
    }
    Ok(hits)
}

struct Candidate {
    path: PathBuf,
    is_dir: bool,
    modified: i64,
}

impl Candidate {
    fn into_hit(self, snippet: Option<String>) -> FileHit {
        FileHit {
            path: self.path,
            is_dir: self.is_dir,
            snippet,
        }
    }
}

fn candidates_for(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<Candidate>, IndexError> {
    let mut statement = connection.prepare_cached(sql)?;
    let rows = statement.query_map(parameters, |row| {
        Ok(Candidate {
            path: PathBuf::from(row.get::<_, String>(0)?),
            is_dir: row.get(1)?,
            modified: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX))
}

/// 0 for a file changed today, up to 4 for one older than a year.
fn recency_group(age_seconds: i64) -> usize {
    RECENCY_GROUPS
        .iter()
        .position(|limit| age_seconds < *limit)
        .unwrap_or(RECENCY_GROUPS.len())
}

/// The text around the first query word in the file, on one line: read the way the index
/// reads it, so a PDF gives its words and not its bytes.
fn snippet_from_file(path: &Path, words: &[String]) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    let text = text_contents(path, size)?;
    let lowercase = text.to_lowercase();
    let at = words
        .iter()
        .filter_map(|word| lowercase.find(word.as_str()))
        .min()?;
    let characters: Vec<char> = text.chars().collect();
    let char_at = lowercase[..at].chars().count().min(characters.len());
    let start = char_at.saturating_sub(SNIPPET_CONTEXT);
    let end = (char_at + SNIPPET_CONTEXT).min(characters.len());
    let piece: String = characters[start..end].iter().collect();
    let line = piece.split_whitespace().collect::<Vec<_>>().join(" ");
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < characters.len() { "…" } else { "" };
    Some(format!("{prefix}{line}{suffix}"))
}

fn query_words(query: &str) -> Vec<String> {
    query
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether the last word may still grow: the query does not end with a space or a mark.
fn still_typing_last_word(query: &str) -> bool {
    query.chars().last().is_some_and(char::is_alphanumeric)
}

/// Each word as a quoted term, all of them required: `"budget" "q3"*`. A word the person
/// typed past is whole; only the word they are still typing is a prefix, as in Spotlight. A
/// prefix of a short word (`the*`) matches thousands of words and is slow to merge. Quotes
/// keep FTS5 operators that a person types from changing the search.
fn match_expression(words: &[String], last_is_prefix: bool) -> Option<String> {
    let last = words.len().checked_sub(1)?;
    let terms: Vec<String> = words
        .iter()
        .enumerate()
        .map(|(at, word)| {
            let prefix = if at == last && last_is_prefix { "*" } else { "" };
            format!("\"{word}\"{prefix}")
        })
        .collect();
    Some(terms.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_become_quoted_prefix_terms() {
        let expression = |query| match_expression(&query_words(query), still_typing_last_word(query));
        assert_eq!(
            expression("q3 budget.xlsx").as_deref(),
            Some("\"q3\" \"budget\" \"xlsx\"*")
        );
        assert_eq!(expression("the quick ").as_deref(), Some("\"the\" \"quick\""));
        assert_eq!(expression(" - * ").as_deref(), None);
        assert_eq!(expression("NOT OR").as_deref(), Some("\"not\" \"or\"*"));
    }
}
