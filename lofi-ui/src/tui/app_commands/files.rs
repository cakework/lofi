#![allow(clippy::wildcard_imports)]

use super::*;

/// Cap on the ranked candidates held by the popover, so a keystroke in a
/// large repository stays bounded. The host walk caps the snapshot itself.
const MAX_FILE_CANDIDATES: usize = 200;

/// The byte offset where the whitespace-delimited token holding the cursor
/// begins, paired with the text after its `@`. Returns `None` when the cursor
/// is not inside an `@` token, so `git@github.com` never triggers.
fn at_token(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = &text[..cursor];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let token = &text[start..cursor];
    token.strip_prefix('@').map(|query| (start, query))
}

/// The byte offset just past the token containing the cursor.
fn token_end(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(text.len(), |(i, _)| cursor + i)
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Matches the query characters in order anywhere in the path. Returns the
/// number of skipped characters between the first and last match, and the
/// index of the first match, so tighter and earlier matches rank higher.
fn fuzzy_score(path: &str, query: &str) -> Option<(usize, usize)> {
    let mut wanted = query.chars();
    let mut next = wanted.next()?;
    let mut first = None;
    let mut last = 0;
    let mut matched = 0;
    let mut complete = false;
    for (i, c) in path.chars().enumerate() {
        if c.eq_ignore_ascii_case(&next) {
            first.get_or_insert(i);
            last = i;
            matched += 1;
            if let Some(c) = wanted.next() {
                next = c;
            } else {
                complete = true;
                break;
            }
        }
    }
    if !complete {
        return None;
    }
    let start = first.unwrap_or(0);
    Some((last - start + 1 - matched, start))
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct FileRank {
    tier: u8,
    gap: usize,
    start: usize,
    len: usize,
}

/// Ranks a path for `query`: a file-name prefix match beats a match at any
/// path segment boundary, which beats a fuzzy subsequence match. The shorter
/// path wins ties.
fn file_rank(path: &str, query: &str) -> Option<FileRank> {
    if query.is_empty() {
        return Some(FileRank {
            tier: 0,
            gap: 0,
            start: 0,
            len: path.len(),
        });
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if starts_with_ignore_ascii_case(name, query) {
        return Some(FileRank {
            tier: 0,
            gap: 0,
            start: 0,
            len: path.len(),
        });
    }
    let segment = starts_with_ignore_ascii_case(path, query)
        || path
            .match_indices('/')
            .any(|(i, _)| starts_with_ignore_ascii_case(&path[i + 1..], query));
    if segment {
        return Some(FileRank {
            tier: 1,
            gap: 0,
            start: 0,
            len: path.len(),
        });
    }
    let (gap, start) = fuzzy_score(path, query)?;
    Some(FileRank {
        tier: 2,
        gap,
        start,
        len: path.len(),
    })
}

impl App {
    /// Ask the host for a fresh workspace file snapshot. The walk runs off
    /// the UI thread and lands through the picker-load channel.
    pub(in crate::tui) fn request_workspace_files(&mut self) {
        let (Some(executor), Some(tx)) = (self.executor.clone(), self.picker_load_tx.clone())
        else {
            return;
        };
        if self.workspace_files_in_flight {
            self.workspace_files_pending = true;
            return;
        }
        self.workspace_files_in_flight = true;
        tokio::spawn(async move {
            let files = executor.workspace_files().await;
            let _ = tx.send(PickerLoad::WorkspaceFiles(files));
        });
    }

    /// The token range under the cursor, including the trailing token text.
    pub(in crate::tui) fn file_complete_token(&self) -> Option<(usize, usize)> {
        let (start, _) = at_token(&self.prompt.text, self.prompt.cursor)?;
        Some((start, token_end(&self.prompt.text, self.prompt.cursor)))
    }

    /// Open, narrow, or close the `@` file popover from the cached snapshot.
    /// Never walks the tree.
    pub(in crate::tui) fn refresh_file_complete(&mut self) {
        let Some(snapshot) = self.workspace_files.clone() else {
            self.prompt.file_complete = None;
            return;
        };
        let Some((start, query)) = at_token(&self.prompt.text, self.prompt.cursor) else {
            self.prompt.file_complete = None;
            self.prompt.file_complete_dismissed = None;
            return;
        };
        let end = token_end(&self.prompt.text, self.prompt.cursor);
        if self.prompt.file_complete_dismissed == Some((start, end)) {
            self.prompt.file_complete = None;
            return;
        }
        if snapshot.paths.iter().any(|path| path == query) {
            self.prompt.file_complete = None;
            return;
        }
        let mut ranked: Vec<(FileRank, &str)> = snapshot
            .paths
            .iter()
            .filter_map(|path| file_rank(path, query).map(|rank| (rank, path.as_str())))
            .collect();
        if ranked.is_empty() {
            self.prompt.file_complete = None;
            return;
        }
        let order =
            |a: &(FileRank, &str), b: &(FileRank, &str)| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1));
        if ranked.len() > MAX_FILE_CANDIDATES {
            ranked.select_nth_unstable_by(MAX_FILE_CANDIDATES, order);
            ranked.truncate(MAX_FILE_CANDIDATES);
        }
        ranked.sort_unstable_by(order);
        // A row the user moved to with the nav keys stays selected; the
        // default top row follows the new ranking so narrowing picks the best
        // match.
        let previous = self
            .prompt
            .file_complete
            .as_ref()
            .filter(|popover| popover.selected > 0)
            .and_then(|popover| popover.current())
            .cloned();
        let candidates: Vec<String> = ranked
            .into_iter()
            .map(|(_, path)| path.to_string())
            .collect();
        let selected = previous
            .and_then(|prev| candidates.iter().position(|c| *c == prev))
            .unwrap_or(0);
        self.prompt.slash_complete = None;
        self.prompt.file_complete_dismissed = None;
        self.prompt.file_complete = Some(FileComplete::new(candidates, selected));
    }

    pub(in crate::tui) fn file_complete_accept(&mut self) {
        let Some(path) = self
            .prompt
            .file_complete
            .take()
            .and_then(|popover| popover.current().cloned())
        else {
            return;
        };
        let Some((start, _)) = at_token(&self.prompt.text, self.prompt.cursor) else {
            return;
        };
        let end = token_end(&self.prompt.text, self.prompt.cursor);
        let replacement = if path.chars().any(char::is_whitespace) {
            format!("@\"{path}\" ")
        } else {
            format!("@{path} ")
        };
        self.prompt.text.replace_range(start..end, &replacement);
        self.prompt.cursor = start + replacement.len();
        self.prompt.history_idx = None;
        self.prompt.file_complete_dismissed = None;
    }
}
