use crate::FilePriority;
use serde::{Deserialize, Serialize};
use slipstream_protocol::TorrentFileEntry;
use std::collections::HashSet;

/// Recommended dangerous/junk filename patterns commonly excluded from torrents.
pub const RECOMMENDED_EXCLUDED_PATTERNS: &[&str] = &[
    "*.lnk",
    "*.scr",
    "*.pif",
    "*.bat",
    "*.cmd",
    "*.vbs",
    "*.js",
    "*.jse",
    "*.hta",
    "Thumbs.db",
    "desktop.ini",
    ".DS_Store",
];

/// Result of evaluating a single torrent file against [`ExcludedFilePatterns`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileExclusionEvaluation {
    pub index: usize,
    pub relative_path: String,
    pub excluded_by_pattern: bool,
    pub matched_pattern: Option<String>,
    pub selected: bool,
    pub priority: FilePriority,
}

fn default_case_insensitive() -> bool {
    cfg!(windows)
}

/// Glob/wildcard filename exclusion matcher supporting `*`, `**`, and `?`.
///
/// Patterns without a path separator match against the file's basename (final
/// path component) as well as single-component relative paths. Patterns
/// containing `/` or `\` match against the normalized relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedFilePatterns {
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default = "default_case_insensitive")]
    case_insensitive: bool,
}

impl Default for ExcludedFilePatterns {
    fn default() -> Self {
        Self {
            patterns: Vec::new(),
            case_insensitive: default_case_insensitive(),
        }
    }
}

impl ExcludedFilePatterns {
    /// Creates a matcher from an iterator of glob patterns, normalizing whitespace,
    /// skipping empty entries, and preserving order without duplicates.
    pub fn new<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = Vec::new();
        let mut seen = HashSet::new();
        for raw in patterns {
            if let Some(pat) = normalize_pattern(raw.as_ref()) {
                let key = if cfg!(windows) {
                    pat.to_ascii_lowercase()
                } else {
                    pat.clone()
                };
                if seen.insert(key) {
                    normalized.push(pat);
                }
            }
        }
        Self {
            patterns: normalized,
            case_insensitive: default_case_insensitive(),
        }
    }

    /// Parses newline-separated patterns, ignoring empty lines and `#` comments.
    pub fn from_multiline(text: &str) -> Self {
        let lines = text.lines().filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                None
            } else {
                Some(trimmed)
            }
        });
        Self::new(lines)
    }

    /// Returns a matcher populated with [`RECOMMENDED_EXCLUDED_PATTERNS`].
    pub fn recommended() -> Self {
        Self::new(RECOMMENDED_EXCLUDED_PATTERNS)
    }

    /// Overrides case-sensitivity (defaults to case-insensitive on Windows).
    pub fn with_case_insensitive(mut self, case_insensitive: bool) -> Self {
        self.case_insensitive = case_insensitive;
        self
    }

    pub fn is_case_insensitive(&self) -> bool {
        self.case_insensitive
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn len(&self) -> usize {
        self.patterns.len()
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Merges two pattern sets, preserving order and avoiding duplicates.
    pub fn merged_with(&self, other: &Self) -> Self {
        let case_insensitive = self.case_insensitive || other.case_insensitive;
        let mut merged = Vec::with_capacity(self.patterns.len() + other.patterns.len());
        let mut seen = HashSet::new();
        for pat in self.patterns.iter().chain(other.patterns.iter()) {
            let key = if case_insensitive {
                pat.to_ascii_lowercase()
            } else {
                pat.clone()
            };
            if seen.insert(key) {
                merged.push(pat.clone());
            }
        }
        Self {
            patterns: merged,
            case_insensitive,
        }
    }

    /// Returns `true` if `relative_path` matches any configured exclusion pattern.
    pub fn is_excluded(&self, relative_path: &str) -> bool {
        self.matched_pattern(relative_path).is_some()
    }

    /// Returns the first configured pattern that matches `relative_path`.
    pub fn matched_pattern(&self, relative_path: &str) -> Option<&str> {
        if self.patterns.is_empty() {
            return None;
        }
        let path = normalize_candidate_path(relative_path)?;
        let basename = path.rsplit('/').next().unwrap_or(path.as_str());
        for pattern in &self.patterns {
            if pattern_matches(pattern, &path, basename, self.case_insensitive) {
                return Some(pattern.as_str());
            }
        }
        None
    }

    /// Evaluates a list of torrent files and returns per-file exclusion decisions.
    pub fn evaluate_files(&self, files: &[TorrentFileEntry]) -> Vec<FileExclusionEvaluation> {
        files
            .iter()
            .map(|file| {
                let matched = self.matched_pattern(&file.relative_path).map(str::to_owned);
                let excluded = matched.is_some();
                let selected = file.selected && !excluded;
                let priority = if selected {
                    FilePriority::Normal
                } else {
                    FilePriority::Skip
                };
                FileExclusionEvaluation {
                    index: file.index,
                    relative_path: file.relative_path.clone(),
                    excluded_by_pattern: excluded,
                    matched_pattern: matched,
                    selected,
                    priority,
                }
            })
            .collect()
    }

    /// Marks matching files in `files` as unselected (`selected = false`) and returns
    /// the sorted list of excluded file indices.
    pub fn apply_to_file_entries(&self, files: &mut [TorrentFileEntry]) -> Vec<usize> {
        let mut excluded = Vec::new();
        if self.patterns.is_empty() {
            return excluded;
        }
        for file in files {
            if self.is_excluded(&file.relative_path) {
                file.selected = false;
                excluded.push(file.index);
            }
        }
        excluded.sort_unstable();
        excluded.dedup();
        excluded
    }
}

fn normalize_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced.trim_start_matches("./").trim_start_matches('/');
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_owned())
}

fn normalize_candidate_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_owned())
}

fn pattern_matches(pattern: &str, path: &str, basename: &str, case_insensitive: bool) -> bool {
    if pattern.contains('/') {
        let pat_segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
        let path_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        match_path_segments(&pat_segments, &path_segments, case_insensitive)
    } else {
        match_segment_glob(pattern, basename, case_insensitive)
    }
}

/// Polynomial-time segment-level glob matcher supporting `**` across directories.
fn match_path_segments(pat: &[&str], path: &[&str], case_insensitive: bool) -> bool {
    let p_len = pat.len();
    let t_len = path.len();
    let mut prev = vec![false; t_len + 1];
    let mut curr = vec![false; t_len + 1];
    prev[0] = true;

    for p_seg in pat.iter().take(p_len) {
        curr.fill(false);
        if *p_seg == "**" {
            // `**` matches 0 or more path segments.
            let mut any = false;
            for j in 0..=t_len {
                any |= prev[j];
                curr[j] = any;
            }
        } else {
            for j in 1..=t_len {
                if prev[j - 1] && match_segment_glob(p_seg, path[j - 1], case_insensitive) {
                    curr[j] = true;
                }
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[t_len]
}

/// Iterative, ReDoS-safe single-segment wildcard matcher supporting `*` and `?`.
fn match_segment_glob(pattern: &str, text: &str, case_insensitive: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            // Collapse consecutive `*` characters.
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < p.len() && (p[pi] == '?' || chars_equal(p[pi], t[ti], case_insensitive)) {
            pi += 1;
            ti += 1;
        } else if let Some(saved_pi) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = saved_pi;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn chars_equal(a: char, b: char, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return a == b;
    }
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(&b)
    } else {
        a.to_lowercase().eq(b.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_common_basename_and_wildcard_patterns() {
        let patterns = ExcludedFilePatterns::new(["*.lnk", "*.exe", "*.scr", "Thumbs.db"])
            .with_case_insensitive(true);

        assert!(patterns.is_excluded("shortcut.lnk"));
        assert!(patterns.is_excluded("nested/dir/SHORTCUT.LNK"));
        assert!(patterns.is_excluded("tools\\Setup.EXE"));
        assert!(patterns.is_excluded("screensaver.scr"));
        assert!(patterns.is_excluded("Album/thumbs.db"));
        assert!(patterns.is_excluded("Thumbs.db"));

        assert!(!patterns.is_excluded("movie.mkv"));
        assert!(!patterns.is_excluded("readme.txt"));
        assert!(!patterns.is_excluded("executable.txt"));
        assert!(!patterns.is_excluded("thumbs.db.bak"));
    }

    #[test]
    fn respects_case_sensitivity_configuration() {
        let ci = ExcludedFilePatterns::new(["Thumbs.db", "*.EXE"]).with_case_insensitive(true);
        assert!(ci.is_excluded("thumbs.db"));
        assert!(ci.is_excluded("app.exe"));

        let cs = ExcludedFilePatterns::new(["Thumbs.db", "*.EXE"]).with_case_insensitive(false);
        assert!(cs.is_excluded("Thumbs.db"));
        assert!(!cs.is_excluded("thumbs.db"));
        assert!(cs.is_excluded("app.EXE"));
        assert!(!cs.is_excluded("app.exe"));
    }

    #[test]
    fn matches_relative_paths_and_double_star_globs() {
        let patterns = ExcludedFilePatterns::new([
            "Sample/*.mkv",
            "**/Thumbs.db",
            "extras/**",
            "docs/read?.txt",
        ])
        .with_case_insensitive(true);

        assert!(patterns.is_excluded("Sample/clip.mkv"));
        assert!(!patterns.is_excluded("Season1/Sample/clip.mkv"));
        assert!(!patterns.is_excluded("clip.mkv"));

        assert!(patterns.is_excluded("Thumbs.db"));
        assert!(patterns.is_excluded("a/b/c/Thumbs.db"));

        assert!(patterns.is_excluded("extras/bonus.mp4"));
        assert!(patterns.is_excluded("extras/nested/poster.jpg"));
        assert!(!patterns.is_excluded("main/extras/bonus.mp4"));

        assert!(patterns.is_excluded("docs/read1.txt"));
        assert!(!patterns.is_excluded("docs/read12.txt"));
    }

    #[test]
    fn parses_multiline_ignores_comments_and_merges_without_duplicates() {
        let global = ExcludedFilePatterns::from_multiline(
            "# Dangerous extensions\n*.lnk\n\n  *.exe  \n# OS junk\nThumbs.db\n",
        );
        let folder = ExcludedFilePatterns::new(["*.EXE", "*.scr"]);
        let merged = global.merged_with(&folder);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged.matched_pattern("a/b/foo.scr"), Some("*.scr"));
        assert_eq!(merged.matched_pattern("a/b/foo.exe"), Some("*.exe"));
    }

    #[test]
    fn evaluates_and_applies_to_torrent_file_entries() {
        let patterns =
            ExcludedFilePatterns::new(["*.lnk", "*.exe", "Thumbs.db"]).with_case_insensitive(true);
        let mut files = vec![
            TorrentFileEntry {
                index: 0,
                relative_path: "video/movie.mkv".into(),
                size_bytes: 1000,
                downloaded_bytes: 0,
                selected: true,
            },
            TorrentFileEntry {
                index: 1,
                relative_path: "video/ClickMe.lnk".into(),
                size_bytes: 50,
                downloaded_bytes: 0,
                selected: true,
            },
            TorrentFileEntry {
                index: 2,
                relative_path: "Thumbs.db".into(),
                size_bytes: 100,
                downloaded_bytes: 0,
                selected: true,
            },
        ];

        let eval = patterns.evaluate_files(&files);
        assert!(!eval[0].excluded_by_pattern);
        assert!(eval[0].selected);
        assert_eq!(eval[0].priority, FilePriority::Normal);

        assert!(eval[1].excluded_by_pattern);
        assert_eq!(eval[1].matched_pattern.as_deref(), Some("*.lnk"));
        assert!(!eval[1].selected);
        assert_eq!(eval[1].priority, FilePriority::Skip);

        assert!(eval[2].excluded_by_pattern);
        assert_eq!(eval[2].matched_pattern.as_deref(), Some("Thumbs.db"));
        assert!(!eval[2].selected);
        assert_eq!(eval[2].priority, FilePriority::Skip);

        let excluded_indices = patterns.apply_to_file_entries(&mut files);
        assert_eq!(excluded_indices, vec![1, 2]);
        assert!(files[0].selected);
        assert!(!files[1].selected);
        assert!(!files[2].selected);
    }

    #[test]
    fn resists_catastrophic_wildcard_backtracking() {
        let pattern = ExcludedFilePatterns::new(["*a*a*a*a*a*a*a*a*a*a*b"]);
        let candidate = "a".repeat(200);
        assert!(!pattern.is_excluded(&candidate));
    }

    #[test]
    fn basename_only_globs_do_not_match_across_directory_separators() {
        let patterns = ExcludedFilePatterns::new(["sample*", "a?b"]).with_case_insensitive(true);

        // Basename matches still work for root and nested files.
        assert!(patterns.is_excluded("sample.mkv"));
        assert!(patterns.is_excluded("extras/SampleClip.mkv"));
        assert!(patterns.is_excluded("axb"));
        assert!(patterns.is_excluded("nested/a1b"));

        // Slash-less patterns must NEVER match across `/` directory boundaries.
        assert!(!patterns.is_excluded("sample/movie.mkv"));
        assert!(!patterns.is_excluded("Sample/nested/feature.mkv"));
        assert!(!patterns.is_excluded("a/b"));
        assert!(!patterns.is_excluded("dir/a/b"));
    }
}
