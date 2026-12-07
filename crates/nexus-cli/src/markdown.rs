use crate::tui::ThemePalette;
use std::io::{self, Write};

/// Stateful line-buffered streaming markdown formatter for terminal output.
/// Handles split chunks cleanly without breaking `**bold**`, `` `code` ``, headings, or fences.
pub struct StreamingMarkdownRenderer {
    pending: String,
    in_code_block: bool,
    ansi_enabled: bool,
}

impl StreamingMarkdownRenderer {
    pub fn new(ansi_enabled: bool) -> Self {
        Self {
            pending: String::new(),
            in_code_block: false,
            ansi_enabled,
        }
    }

    pub fn push_chunk(&mut self, chunk: &str, theme: &ThemePalette) -> io::Result<()> {
        if !self.ansi_enabled {
            print!("{}", chunk);
            io::stdout().flush()?;
            return Ok(());
        }

        self.pending.push_str(chunk);
        while let Some(pos) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=pos).collect();
            let line_no_nl = line.trim_end_matches(&['\r', '\n'][..]);
            let formatted = self.format_line(line_no_nl, theme);
            println!("{}", formatted);
        }
        io::stdout().flush()
    }

    pub fn finish(&mut self, theme: &ThemePalette) -> io::Result<()> {
        if !self.ansi_enabled {
            io::stdout().flush()?;
            return Ok(());
        }
        if !self.pending.is_empty() {
            let rem = std::mem::take(&mut self.pending);
            let formatted = self.format_line(&rem, theme);
            print!("{}", formatted);
        }
        if self.in_code_block {
            self.in_code_block = false;
            print!("{}  └─{}", theme.text_dim, theme.reset);
        }
        io::stdout().flush()
    }

    fn format_line(&mut self, line: &str, theme: &ThemePalette) -> String {
        let trimmed = line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            let lang = lang.trim();
            if !self.in_code_block {
                self.in_code_block = true;
                if lang.is_empty() {
                    return format!("  {}┌─ code{}", theme.text_dim, theme.reset);
                } else {
                    return format!("  {}┌─ {}{}", theme.text_dim, lang, theme.reset);
                }
            } else {
                self.in_code_block = false;
                return format!("  {}└─{}", theme.text_dim, theme.reset);
            }
        }

        if self.in_code_block {
            return format!(
                "  {}│{} {}{}{}",
                theme.text_dim, theme.reset, theme.success, line, theme.reset
            );
        }

        // Headings
        if let Some(rest) = trimmed.strip_prefix("### ") {
            return format!(
                "{}{}{}{}",
                theme.bold,
                theme.brand_secondary,
                Self::render_inline(rest, theme),
                theme.reset
            );
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            return format!(
                "{}{}{}{}",
                theme.bold,
                theme.brand_primary,
                Self::render_inline(rest, theme),
                theme.reset
            );
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            return format!(
                "{}{}{}{}",
                theme.bold,
                theme.brand_primary,
                Self::render_inline(rest, theme),
                theme.reset
            );
        }

        // Blockquotes
        if let Some(rest) = trimmed.strip_prefix("> ") {
            return format!(
                "  {}│{} {}{}{}",
                theme.border_accent,
                theme.reset,
                theme.text_muted,
                Self::render_inline(rest, theme),
                theme.reset
            );
        }

        // Unordered list items preserving leading indentation
        let indent_len = line.len() - trimmed.len();
        let indent = &line[..indent_len];
        if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            return format!(
                "{}{}•{} {}",
                indent,
                theme.brand_secondary,
                theme.reset,
                Self::render_inline(rest, theme)
            );
        }

        Self::render_inline(line, theme)
    }

    pub fn render_inline(text: &str, theme: &ThemePalette) -> String {
        let mut out = String::with_capacity(text.len() + 16);
        let chars: Vec<char> = text.chars().collect();
        let len = chars.len();
        let mut i = 0;

        while i < len {
            // Bold (**text**)
            if i + 1 < len && chars[i] == '*' && chars[i + 1] == '*' {
                if let Some(rel_end) = chars[i + 2..].windows(2).position(|w| w == ['*', '*']) {
                    let end = i + 2 + rel_end;
                    if end > i + 2 {
                        let inner: String = chars[i + 2..end].iter().collect();
                        out.push_str(theme.bold);
                        out.push_str(&inner);
                        out.push_str(theme.reset);
                        i = end + 2;
                        continue;
                    }
                }
            }

            // Inline code (`code`)
            if chars[i] == '`' {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                    let end = i + 1 + rel_end;
                    if end > i + 1 {
                        let inner: String = chars[i + 1..end].iter().collect();
                        out.push_str(theme.info);
                        out.push_str(&inner);
                        out.push_str(theme.reset);
                        i = end + 1;
                        continue;
                    }
                }
            }

            out.push(chars[i]);
            i += 1;
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::ColorMode;

    #[test]
    fn test_inline_markdown_formatting() {
        let theme = ThemePalette::for_mode(ColorMode::Claude);
        let rendered =
            StreamingMarkdownRenderer::render_inline("Use `nexus -c` for **fast** resume.", &theme);
        assert!(rendered.contains(theme.info));
        assert!(rendered.contains("nexus -c"));
        assert!(rendered.contains(theme.bold));
        assert!(rendered.contains("fast"));
    }

    #[test]
    fn test_streaming_line_and_code_fence_split_chunks() {
        let theme = ThemePalette::for_mode(ColorMode::Claude);
        let mut r = StreamingMarkdownRenderer::new(true);
        let f1 = r.format_line("## Title", &theme);
        assert!(f1.contains("Title"));
        assert!(f1.contains(theme.brand_primary));

        let open = r.format_line("```rust", &theme);
        assert!(open.contains("rust"));
        assert!(r.in_code_block);

        let body = r.format_line("fn main() {}", &theme);
        assert!(body.contains(theme.success));

        let close = r.format_line("```", &theme);
        assert!(close.contains("└─"));
        assert!(!r.in_code_block);
    }
}
