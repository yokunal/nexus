use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use crate::tui::ThemePalette;

const BUILTIN_COMMANDS: &[&str] = &[
    "/help",
    "/clear",
    "/undo",
    "/model",
    "/expand",
    "/sessions",
    "/resume",
    "/compact",
    "/status",
    "/loop",
    "/doctor",
    "/theme",
    "/setup",
    "/continue",
];

const ARG_COMMANDS: &[&str] = &[
    "/model",
    "/resume",
    "/theme",
    "/compact",
    "/loop",
];

/// RAII guard guaranteeing terminal raw mode is restored even on panic or early return.
struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let _ = execute!(io::stdout(), EnableBracketedPaste);
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();
    }
}

/// Unicode-safe cursor buffer for single/multi-line prompt editing.
#[derive(Debug, Default)]
pub struct LineBuffer {
    chars: Vec<char>,
    cursor: usize,
}

impl LineBuffer {
    pub fn as_string(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn set(&mut self, s: &str) {
        self.chars = s.chars().collect();
        self.cursor = self.chars.len();
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    pub fn insert(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    #[cfg(test)]
    pub fn insert_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.insert(ch);
        }
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
            true
        } else {
            false
        }
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
            true
        } else {
            false
        }
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    pub fn move_right(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.chars.len();
    }

    pub fn kill_to_end(&mut self) {
        self.chars.truncate(self.cursor);
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut idx = self.cursor;
        while idx > 0 && self.chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !self.chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        self.chars.drain(idx..self.cursor);
        self.cursor = idx;
    }

    /// Returns display columns from the start of the active line up to the cursor.
    fn current_line_cursor_cols(&self) -> usize {
        let mut col = 0;
        for &c in &self.chars[..self.cursor] {
            if c == '\n' {
                col = 0;
            } else {
                col += 1;
            }
        }
        col
    }
}

pub enum PromptOutcome {
    Line(String),
    Eof,
}

/// Computes the longest common prefix across candidate strings.
pub fn longest_common_prefix(candidates: &[String]) -> String {
    if candidates.is_empty() {
        return String::new();
    }
    let first: Vec<char> = candidates[0].chars().collect();
    let mut prefix_len = first.len();
    for s in &candidates[1..] {
        let chars: Vec<char> = s.chars().collect();
        prefix_len = prefix_len.min(chars.len());
        for i in 0..prefix_len {
            if first[i] != chars[i] {
                prefix_len = i;
                break;
            }
        }
    }
    first[..prefix_len].iter().collect()
}

/// Autocompletes slash commands (`/` prefix) including dynamic plugin commands.
pub fn find_slash_completions(prefix: &str, plugin_cmds: &[String]) -> Vec<String> {
    let mut matches: Vec<String> = BUILTIN_COMMANDS
        .iter()
        .map(|s| s.to_string())
        .chain(plugin_cmds.iter().map(|c| {
            if c.starts_with('/') {
                c.clone()
            } else {
                format!("/{}", c)
            }
        }))
        .filter(|cmd| cmd.starts_with(prefix))
        .collect();
    matches.sort();
    matches.dedup();
    matches
}

/// Finds workspace file/directory completions for an `@<partial>` mention (max depth 3, skips .git/target).
pub fn find_at_file_completions(workspace: &Path, partial: &str, limit: usize) -> Vec<String> {
    let mut results = Vec::new();
    collect_workspace_paths(workspace, workspace, partial, 0, 3, &mut results, limit);
    results.sort();
    results
}

fn collect_workspace_paths(
    root: &Path,
    dir: &Path,
    partial: &str,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<String>,
    limit: usize,
) {
    if depth > max_depth || out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == "target" || name_str == "node_modules" {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            let mut rel_str = rel.to_string_lossy().replace('\\', "/");
            let is_dir = path.is_dir();
            if is_dir {
                rel_str.push('/');
            }
            if rel_str != partial && (rel_str.starts_with(partial) || name_str.starts_with(partial)) {
                out.push(rel_str);
            }
            if is_dir {
                collect_workspace_paths(root, &path, partial, depth + 1, max_depth, out, limit);
            }
        }
    }
}

fn redraw_prompt_line(buf: &LineBuffer, theme: &ThemePalette) -> io::Result<()> {
    let text = buf.as_string();
    let prompt_visible_cols = 4; // "╰─❯ "

    if let Some(last_nl) = text.rfind('\n') {
        let active_segment = &text[last_nl + 1..];
        print!("\r\x1b[2K{}  ·{} {}", theme.text_dim, theme.reset, active_segment);
        let cursor_col = 4 + buf.current_line_cursor_cols();
        let line_len = 4 + active_segment.chars().count();
        if line_len > cursor_col {
            print!("\x1b[{}D", line_len - cursor_col);
        }
    } else {
        print!("\r\x1b[2K{}╰─❯{} {}", theme.brand_primary, theme.reset, text);
        let total_cols = prompt_visible_cols + text.chars().count();
        let cursor_cols = prompt_visible_cols + buf.current_line_cursor_cols();
        if total_cols > cursor_cols {
            print!("\x1b[{}D", total_cols - cursor_cols);
        }
    }
    io::stdout().flush()
}

/// Reads a prompt line using crossterm raw mode when attached to an interactive TTY,
/// or falls back cleanly to standard line-buffered stdin when piped.
pub fn read_prompt_line(
    workspace: &Path,
    history: &[String],
    plugin_cmds: &[String],
    expand_tool_output: &mut bool,
    theme: &ThemePalette,
) -> io::Result<PromptOutcome> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(PromptOutcome::Eof);
        }
        return Ok(PromptOutcome::Line(line));
    }

    let _raw = RawModeGuard::enter()?;
    let mut buf = LineBuffer::default();
    let mut history_idx: Option<usize> = None;
    let mut draft = String::new();

    loop {
        match event::read()? {
            Event::Paste(pasted) => {
                let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n");
                let line_count = normalized.lines().count().max(1);
                for ch in normalized.chars() {
                    buf.insert(ch);
                }
                if normalized.contains('\n') {
                    print!(
                        "\r\x1b[2K{}  [📋 Pasted {} line(s) · Enter to submit · Ctrl+U to clear]{}\r\n",
                        theme.info, line_count, theme.reset
                    );
                }
                redraw_prompt_line(&buf, theme)?;
            }
            Event::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }

        match (key.code, key.modifiers) {
            // Instant Ctrl+O toggle without pressing Enter
            (KeyCode::Char('o'), m) if m.contains(KeyModifiers::CONTROL) => {
                *expand_tool_output = !*expand_tool_output;
                let state_badge = if *expand_tool_output {
                    format!("{}EXPANDED{} (full stdout/stderr)", theme.info, theme.reset)
                } else {
                    format!("{}COLLAPSED{} (silent background)", theme.success, theme.reset)
                };
                print!("\r\x1b[2K{}⟡ Tool output: {}\r\n", theme.border, state_badge);
                redraw_prompt_line(&buf, theme)?;
            }
            // Ctrl+C clears current buffer or reminds how to quit cleanly
            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                if !buf.is_empty() {
                    buf.clear();
                    history_idx = None;
                    print!("^C\r\n");
                    redraw_prompt_line(&buf, theme)?;
                } else {
                    print!(
                        "\r\x1b[2K{}⟡ Press Ctrl+D or type 'exit' to quit.{}\r\n",
                        theme.text_dim, theme.reset
                    );
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            // Ctrl+D on empty buffer exits cleanly
            (KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => {
                if buf.is_empty() {
                    print!("\r\n");
                    io::stdout().flush()?;
                    return Ok(PromptOutcome::Eof);
                } else if buf.delete() {
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            // Ctrl+L clears screen
            (KeyCode::Char('l'), m) if m.contains(KeyModifiers::CONTROL) => {
                print!("\x1b[2J\x1b[H");
                redraw_prompt_line(&buf, theme)?;
            }
            // Ctrl+A / Home
            (KeyCode::Char('a'), m) if m.contains(KeyModifiers::CONTROL) => {
                buf.move_home();
                redraw_prompt_line(&buf, theme)?;
            }
            (KeyCode::Home, _) => {
                buf.move_home();
                redraw_prompt_line(&buf, theme)?;
            }
            // Ctrl+E / End
            (KeyCode::Char('e'), m) if m.contains(KeyModifiers::CONTROL) => {
                buf.move_end();
                redraw_prompt_line(&buf, theme)?;
            }
            (KeyCode::End, _) => {
                buf.move_end();
                redraw_prompt_line(&buf, theme)?;
            }
            // Ctrl+U clears entire line
            (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                buf.clear();
                redraw_prompt_line(&buf, theme)?;
            }
            // Ctrl+K kills from cursor to end
            (KeyCode::Char('k'), m) if m.contains(KeyModifiers::CONTROL) => {
                buf.kill_to_end();
                redraw_prompt_line(&buf, theme)?;
            }
            // Ctrl+W deletes previous word
            (KeyCode::Char('w'), m) if m.contains(KeyModifiers::CONTROL) => {
                buf.delete_word_back();
                redraw_prompt_line(&buf, theme)?;
            }
            // Enter submits (unless Shift/Alt held or trailing '\' continuation)
            (KeyCode::Enter, m) => {
                let current = buf.as_string();
                if m.contains(KeyModifiers::ALT) || m.contains(KeyModifiers::SHIFT) {
                    buf.insert('\n');
                    print!("\r\n");
                    redraw_prompt_line(&buf, theme)?;
                } else if current.ends_with('\\') {
                    buf.backspace();
                    buf.insert('\n');
                    print!("\r\n");
                    redraw_prompt_line(&buf, theme)?;
                } else {
                    print!("\r\n");
                    io::stdout().flush()?;
                    return Ok(PromptOutcome::Line(current));
                }
            }
            // Tab autocompletes slash commands or @file paths
            (KeyCode::Tab, _) => {
                let current = buf.as_string();
                if current.starts_with('/') && !current.contains(' ') {
                    let matches = find_slash_completions(&current, plugin_cmds);
                    if matches.len() == 1 {
                        let mut completed = matches[0].clone();
                        if ARG_COMMANDS.contains(&completed.as_str()) {
                            completed.push(' ');
                        }
                        buf.set(&completed);
                        redraw_prompt_line(&buf, theme)?;
                    } else if matches.len() > 1 {
                        let lcp = longest_common_prefix(&matches);
                        if lcp.len() > current.len() {
                            buf.set(&lcp);
                        } else {
                            print!("\r\n{}  {}{}\r\n", theme.text_dim, matches.join("  "), theme.reset);
                        }
                        redraw_prompt_line(&buf, theme)?;
                    }
                } else if let Some(at_pos) = current.rfind('@') {
                    let partial = &current[at_pos + 1..];
                    if !partial.contains(' ') {
                        let matches = find_at_file_completions(workspace, partial, 24);
                        if matches.len() == 1 {
                            let prefix = &current[..=at_pos];
                            let mut next = format!("{}{}", prefix, matches[0]);
                            if !matches[0].ends_with('/') {
                                next.push(' ');
                            }
                            buf.set(&next);
                            redraw_prompt_line(&buf, theme)?;
                        } else if matches.len() > 1 {
                            let lcp = longest_common_prefix(&matches);
                            if lcp.len() > partial.len() {
                                let prefix = &current[..=at_pos];
                                buf.set(&format!("{}{}", prefix, lcp));
                            } else {
                                let preview: Vec<&str> = matches.iter().take(10).map(String::as_str).collect();
                                print!("\r\n{}  {}{}\r\n", theme.text_dim, preview.join("  "), theme.reset);
                            }
                            redraw_prompt_line(&buf, theme)?;
                        }
                    }
                }
            }
            // Up arrow: walk backward in history
            (KeyCode::Up, _) => {
                if !history.is_empty() {
                    let next_idx = match history_idx {
                        None => {
                            draft = buf.as_string();
                            history.len() - 1
                        }
                        Some(0) => 0,
                        Some(i) => i - 1,
                    };
                    history_idx = Some(next_idx);
                    buf.set(&history[next_idx]);
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            // Down arrow: walk forward in history
            (KeyCode::Down, _) => {
                if let Some(i) = history_idx {
                    if i + 1 < history.len() {
                        let next_idx = i + 1;
                        history_idx = Some(next_idx);
                        buf.set(&history[next_idx]);
                    } else {
                        history_idx = None;
                        buf.set(&draft);
                    }
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            (KeyCode::Left, _) => {
                if buf.move_left() {
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            (KeyCode::Right, _) => {
                if buf.move_right() {
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            (KeyCode::Backspace, _) => {
                if buf.backspace() {
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            (KeyCode::Delete, _) => {
                if buf.delete() {
                    redraw_prompt_line(&buf, theme)?;
                }
            }
            (KeyCode::Char(ch), m) if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) => {
                buf.insert(ch);
                redraw_prompt_line(&buf, theme)?;
            }
            (KeyCode::Char(ch), m) if m == (KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                // AltGr characters on international keyboards
                buf.insert(ch);
                redraw_prompt_line(&buf, theme)?;
            }
                _ => {}
            }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_line_buffer_unicode_and_editing() {
        let mut buf = LineBuffer::default();
        buf.insert_str("hello 🚀");
        assert_eq!(buf.as_string(), "hello 🚀");
        assert!(buf.move_left());
        buf.insert(' ');
        assert_eq!(buf.as_string(), "hello  🚀");
        assert!(buf.backspace());
        assert_eq!(buf.as_string(), "hello 🚀");
        buf.move_end();
        buf.delete_word_back();
        assert_eq!(buf.as_string(), "hello ");
        buf.move_home();
        buf.kill_to_end();
        assert!(buf.is_empty());
    }

    #[test]
    fn test_slash_and_prefix_autocomplete() {
        let plugins = vec!["custom-audit".to_string()];
        let matches = find_slash_completions("/res", &plugins);
        assert_eq!(matches, vec!["/resume".to_string()]);

        let multi = find_slash_completions("/co", &plugins);
        assert_eq!(
            multi,
            vec!["/compact".to_string(), "/continue".to_string()]
        );
        assert_eq!(longest_common_prefix(&multi), "/co".to_string());

        assert_eq!(find_slash_completions("/un", &plugins), vec!["/undo".to_string()]);
        assert_eq!(find_slash_completions("/mo", &plugins), vec!["/model".to_string()]);
        assert_eq!(find_slash_completions("/cl", &plugins), vec!["/clear".to_string()]);

        let plugin_match = find_slash_completions("/cus", &plugins);
        assert_eq!(plugin_match, vec!["/custom-audit".to_string()]);
    }

    #[test]
    fn test_at_file_completion_skips_git_and_target() {
        let temp_dir = std::env::temp_dir().join(format!("nexus_input_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(temp_dir.join("src")).unwrap();
        std::fs::create_dir_all(temp_dir.join("target")).unwrap();
        std::fs::write(temp_dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(temp_dir.join("target/debug_bin"), "bin").unwrap();

        let matches = find_at_file_completions(&temp_dir, "src/", 10);
        assert_eq!(matches, vec!["src/main.rs".to_string()]);

        let target_matches = find_at_file_completions(&temp_dir, "target", 10);
        assert!(target_matches.is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
