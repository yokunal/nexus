use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum SearchError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid search path: {0}")]
    InvalidPath(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepMatch {
    pub path: String,
    pub line_number: usize,
    pub line_text: String,
}

fn should_skip_dir(name: &str, pattern_hint: &str) -> bool {
    if name == ".git" || name == "target" || name == "node_modules" {
        return true;
    }
    if name == ".nexus" && !pattern_hint.contains(".nexus") {
        return true;
    }
    false
}

/// Expands single-level `{a,b}` brace groups into pattern alternatives.
fn expand_braces(pattern: &str) -> Vec<String> {
    if let (Some(open), Some(close)) = (pattern.find('{'), pattern.find('}')) {
        if open < close {
            let prefix = &pattern[..open];
            let suffix = &pattern[close + 1..];
            let inner = &pattern[open + 1..close];
            let mut out = Vec::new();
            for alt in inner.split(',') {
                let candidate = format!("{}{}{}", prefix, alt.trim(), suffix);
                out.extend(expand_braces(&candidate));
            }
            return out;
        }
    }
    vec![pattern.to_string()]
}

/// Glob matcher supporting `*`, `**`, `?`, and `{a,b}` alternatives over POSIX-normalized paths.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let norm_path = path.replace('\\', "/");
    let norm_path = norm_path.trim_start_matches("./");
    let t_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();

    for alt in expand_braces(pattern) {
        let p = alt.replace('\\', "/");
        let p = p.trim_start_matches("./");
        if !p.contains('/') {
            let file_name = t_segs.last().copied().unwrap_or("");
            if seg_match(p, file_name) {
                return true;
            }
        } else {
            let p_segs: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
            if match_segments(&p_segs, &t_segs) {
                return true;
            }
        }
    }
    false
}

fn match_segments(p_segs: &[&str], t_segs: &[&str]) -> bool {
    let m = p_segs.len();
    let n = t_segs.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;

    for i in 1..=m {
        if p_segs[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=n {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=n {
                dp[i][j] = dp[i - 1][j - 1] && seg_match(p_segs[i - 1], t_segs[j - 1]);
            }
        }
    }
    dp[m][n]
}

fn seg_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let m = p.len();
    let n = t.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
        for j in 1..=n {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => c == t[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[m][n]
}

/// Walks workspace directory respecting skips and returns matching relative file paths.
pub fn execute_glob(
    workspace_root: &Path,
    search_root: &Path,
    pattern: &str,
    limit: usize,
) -> Result<(Vec<String>, bool), SearchError> {
    if !search_root.exists() {
        return Err(SearchError::InvalidPath(format!(
            "Directory does not exist: {}",
            search_root.display()
        )));
    }
    let cap = if limit == 0 { 200 } else { limit.min(500) };
    let mut matches = Vec::new();
    let mut truncated = false;
    collect_glob_files(
        workspace_root,
        search_root,
        pattern,
        cap,
        &mut matches,
        &mut truncated,
    );
    matches.sort();
    Ok((matches, truncated))
}

fn collect_glob_files(
    workspace_root: &Path,
    dir: &Path,
    pattern: &str,
    cap: usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if out.len() >= cap {
            *truncated = true;
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        if path.is_dir() {
            if should_skip_dir(&name, pattern) {
                continue;
            }
            collect_glob_files(workspace_root, &path, pattern, cap, out, truncated);
        } else if let Ok(rel) = path.strip_prefix(workspace_root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if glob_matches(pattern, &rel_str) {
                out.push(rel_str);
            }
        }
    }
}

/// Searches workspace files for lines matching `query`, skipping binary files and noise dirs.
pub fn execute_grep(
    workspace_root: &Path,
    target_path: &Path,
    query: &str,
    file_glob: Option<&str>,
    case_insensitive: bool,
    limit: usize,
) -> Result<(Vec<GrepMatch>, bool), SearchError> {
    if query.is_empty() {
        return Err(SearchError::InvalidPath("Empty search query".to_string()));
    }
    if !target_path.exists() {
        return Err(SearchError::InvalidPath(format!(
            "Target path does not exist: {}",
            target_path.display()
        )));
    }
    let cap = if limit == 0 { 100 } else { limit.min(300) };
    let needle = if case_insensitive {
        query.to_lowercase()
    } else {
        query.to_string()
    };

    let mut matches = Vec::new();
    let mut truncated = false;

    if target_path.is_file() {
        grep_single_file(
            workspace_root,
            target_path,
            &needle,
            case_insensitive,
            cap,
            &mut matches,
            &mut truncated,
        );
    } else {
        collect_grep_dir(
            workspace_root,
            target_path,
            &needle,
            file_glob,
            case_insensitive,
            cap,
            &mut matches,
            &mut truncated,
        );
    }

    Ok((matches, truncated))
}

fn collect_grep_dir(
    workspace_root: &Path,
    dir: &Path,
    needle: &str,
    file_glob: Option<&str>,
    case_insensitive: bool,
    cap: usize,
    out: &mut Vec<GrepMatch>,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if *truncated {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        if path.is_dir() {
            if should_skip_dir(&name, file_glob.unwrap_or("")) {
                continue;
            }
            collect_grep_dir(
                workspace_root,
                &path,
                needle,
                file_glob,
                case_insensitive,
                cap,
                out,
                truncated,
            );
        } else if path.is_file() {
            if let Some(pat) = file_glob {
                let rel_str = path
                    .strip_prefix(workspace_root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| name.clone());
                if !glob_matches(pat, &rel_str) {
                    continue;
                }
            }
            grep_single_file(
                workspace_root,
                &path,
                needle,
                case_insensitive,
                cap,
                out,
                truncated,
            );
        }
    }
}

fn grep_single_file(
    workspace_root: &Path,
    path: &Path,
    needle: &str,
    case_insensitive: bool,
    cap: usize,
    out: &mut Vec<GrepMatch>,
    truncated: &mut bool,
) {
    // Skip very large files (> 2MB) or binary files
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > 2 * 1024 * 1024 {
            return;
        }
    }
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    let sample_len = bytes.len().min(512);
    if bytes[..sample_len].contains(&0) {
        return;
    }
    let Ok(content) = String::from_utf8(bytes) else {
        return;
    };

    let rel_str = path
        .strip_prefix(workspace_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string());

    for (idx, line) in content.lines().enumerate() {
        let hit = if case_insensitive {
            line.to_lowercase().contains(needle)
        } else {
            line.contains(needle)
        };
        if hit {
            if out.len() >= cap {
                *truncated = true;
                return;
            }
            let mut snippet: String = line.trim().chars().take(180).collect();
            if line.trim().chars().count() > 180 {
                snippet.push_str("...");
            }
            out.push(GrepMatch {
                path: rel_str.clone(),
                line_number: idx + 1,
                line_text: snippet,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_matching_and_workspace_scan() {
        assert!(glob_matches("**/*.rs", "crates/core/src/lib.rs"));
        assert!(glob_matches("**/*.rs", "main.rs"));
        assert!(glob_matches("*.{rs,toml}", "Cargo.toml"));
        assert!(!glob_matches("*.rs", "Cargo.toml"));

        let temp_dir =
            std::env::temp_dir().join(format!("nexus_glob_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(temp_dir.join("src/nested")).unwrap();
        fs::create_dir_all(temp_dir.join("target/debug")).unwrap();
        fs::write(temp_dir.join("src/lib.rs"), "pub fn a() {}").unwrap();
        fs::write(temp_dir.join("src/nested/mod.rs"), "pub fn b() {}").unwrap();
        fs::write(temp_dir.join("target/debug/skip.rs"), "skip").unwrap();

        let (found, truncated) = execute_glob(&temp_dir, &temp_dir, "**/*.rs", 50).unwrap();
        assert!(!truncated);
        assert_eq!(
            found,
            vec!["src/lib.rs".to_string(), "src/nested/mod.rs".to_string()]
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_grep_search_filters_and_skips_binary() {
        let temp_dir =
            std::env::temp_dir().join(format!("nexus_grep_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(temp_dir.join("src")).unwrap();
        fs::write(
            temp_dir.join("src/app.rs"),
            "fn hello() {}\n// FailoverRouter ready\n",
        )
        .unwrap();
        fs::write(temp_dir.join("src/notes.md"), "failoverrouter guide").unwrap();
        fs::write(temp_dir.join("src/bin.dat"), b"\x00\x01FailoverRouter").unwrap();

        let (rs_only, _) = execute_grep(
            &temp_dir,
            &temp_dir,
            "failoverrouter",
            Some("*.rs"),
            true,
            50,
        )
        .unwrap();
        assert_eq!(rs_only.len(), 1);
        assert_eq!(rs_only[0].path, "src/app.rs");
        assert_eq!(rs_only[0].line_number, 2);

        let (all_hits, _) =
            execute_grep(&temp_dir, &temp_dir, "failoverrouter", None, true, 50).unwrap();
        assert_eq!(all_hits.len(), 2);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
