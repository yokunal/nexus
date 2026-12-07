use clap::Parser;
use nexus_core::agent::{AgentDiscovery, AgentSource};
use nexus_core::config::{ColorMode, DisplayMode, NexusConfig};
use nexus_core::context::{ContextBudget, InterruptedOutputManager, MacroCompactor};
use nexus_core::events::NexusEvent;
use nexus_core::git::{GitSnapshotManager, TurnSnapshot};
use nexus_core::gstack::{GStackEngine, GStackReviewMode};
use nexus_core::memory::MemoryStore;
use nexus_core::plugins::PluginManager;
use nexus_core::polyglot::{PolyglotDetector, PolyglotDoctor};
use nexus_core::provider::anthropic::AnthropicProvider;
use nexus_core::provider::failover::FailoverProvider;
use nexus_core::provider::gemini::GeminiProvider;
use nexus_core::provider::LlmProvider;
use nexus_core::rea::ReaBridge;
use nexus_core::sandbox::Sandbox;
use nexus_core::session::{Message, SessionStore};
use nexus_core::skills::{SkillManager, SkillWatcher};
use nexus_core::tools::{ToolManager, ToolResult};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

mod input;
mod markdown;
mod tui;
use input::{read_prompt_line, PromptOutcome};
use markdown::StreamingMarkdownRenderer;
use tui::{ThemePalette, TuiRenderer};

fn build_provider_bundle(
    config: &NexusConfig,
    final_key: &str,
    fallback_model_name: Option<&str>,
) -> (Arc<dyn LlmProvider>, Option<Arc<FailoverProvider>>) {
    let is_gemini = final_key.starts_with("AIzaSy")
        || final_key.starts_with("AQ.")
        || config.model.contains("gemini")
        || config
            .base_url
            .as_deref()
            .unwrap_or("")
            .contains("googleapis.com");

    let base_provider: Arc<dyn LlmProvider> = if is_gemini {
        let model_target = if config.model == "claude-3-7-sonnet-20250219" {
            "gemini-2.5-flash".to_string()
        } else {
            config.model.clone()
        };
        let mut gemini_builder = GeminiProvider::new(final_key.to_string(), Some(model_target));
        if let Some(ref b) = config.base_url {
            gemini_builder = gemini_builder.with_base_url(b.clone());
        }
        Arc::new(gemini_builder)
    } else {
        let mut provider_builder =
            AnthropicProvider::new(final_key.to_string(), Some(config.model.clone()));
        if let Some(ref b) = config.base_url {
            provider_builder = provider_builder.with_base_url(b.clone());
        }
        Arc::new(provider_builder)
    };

    if let Some(fb_name) = fallback_model_name {
        if !fb_name.trim().is_empty() && fb_name != config.model {
            if let Some(fb_provider) = base_provider.with_model(fb_name) {
                let fp = Arc::new(FailoverProvider::new(base_provider, fb_provider, fb_name));
                return (fp.clone(), Some(fp));
            }
        }
    }

    (base_provider, None)
}

fn confirm_shell_execution(
    cmd: &str,
    shell_always_allow: &mut bool,
    theme: &ThemePalette,
) -> bool {
    if *shell_always_allow {
        return true;
    }
    if !io::stdin().is_terminal() {
        return false;
    }
    print!(
        "{}│{}  {}Allow `{}`?{} [{}y{}]es / [{}n{}]o / [{}a{}]lways: ",
        theme.border_accent,
        theme.reset,
        theme.warning,
        cmd,
        theme.reset,
        theme.success,
        theme.reset,
        theme.error,
        theme.reset,
        theme.info,
        theme.reset
    );
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    match answer.trim().to_lowercase().as_str() {
        "y" | "yes" => true,
        "a" | "always" => {
            *shell_always_allow = true;
            true
        }
        _ => false,
    }
}

pub type Theme = ThemePalette;

#[derive(Parser, Debug)]
#[command(
    name = "nexus",
    about = "Nexus: High-Throughput Polyglot & Rust AI Coding Harness"
)]
struct Cli {
    /// Resume a conversation by 7-char hash (e.g. 8f2a1b) or UUID
    #[arg(short = 'r', long, alias = "conversation")]
    resume: Option<String>,

    /// Continue the most recent conversation
    #[arg(short = 'c', long)]
    continue_session: bool,

    /// Working directory for the workspace (defaults to current dir)
    #[arg(short, long)]
    workspace: Option<PathBuf>,

    /// Model to use for generation
    #[arg(long, default_value = "claude-3-7-sonnet-20250219")]
    model: String,

    /// Optional fallback model for automatic dual-model failover on errors/rate-limits
    #[arg(long)]
    fallback_model: Option<String>,

    /// Automatically approve all tool execution requests
    #[arg(long)]
    dangerously_skip_permissions: bool,

    /// Maximum tool execution steps allowed per turn (default: 50)
    #[arg(long, alias = "max-turns")]
    max_steps: Option<usize>,

    /// Run in unattended autonomous mode
    #[arg(short = 'a', long)]
    autonomous: bool,

    /// Search cross-session memory and exit
    #[arg(short = 's', long)]
    search: Option<String>,

    /// Launch interactive setup wizard (theme, text mode, provider)
    #[arg(long)]
    setup: bool,

    /// Expand tool execution output (show full stdout/stderr instead of collapsed background)
    #[arg(long, alias = "verbose")]
    expand: bool,

    /// Expose extra developer/inspection tools (REA binary inspection & skill synthesis) in prompts
    #[arg(long)]
    dev_tools: bool,

    /// Run a single non-interactive turn and exit (also reads piped stdin if present)
    #[arg(short = 'p', long)]
    print: bool,

    /// Optional one-shot prompt (e.g. `nexus "explain this error"` or `git diff | nexus "review"`)
    #[arg(value_name = "PROMPT")]
    prompt: Vec<String>,
}

#[cfg(windows)]
fn trim_working_set() {
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSize(
            hProcess: isize,
            dwMinimumWorkingSetSize: usize,
            dwMaximumWorkingSetSize: usize,
        ) -> i32;
    }
    unsafe {
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(target_os = "linux")]
fn init_linux_allocator() {
    extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }
    unsafe {
        // M_ARENA_MAX (-8): 1 arena forces 100% of allocations into main arena, eliminating secondary thread-arena creep
        mallopt(-8, 1);
        // M_TRIM_THRESHOLD (-1): Eagerly return free memory to kernel whenever 16KB is freed
        mallopt(-1, 16384);
        // M_MMAP_THRESHOLD (-3): Allocate >= 64KB via mmap so they are unmapped immediately on drop
        mallopt(-3, 65536);
    }
}

#[cfg(not(target_os = "linux"))]
fn init_linux_allocator() {}

#[cfg(target_os = "linux")]
fn trim_working_set() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn trim_working_set() {}

fn get_process_memory_kb() -> Option<usize> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct PROCESS_MEMORY_COUNTERS {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }

        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(
                hProcess: isize,
                ppsmemCounters: *mut PROCESS_MEMORY_COUNTERS,
                cb: u32,
            ) -> i32;
        }

        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) != 0 {
                Some(counters.working_set_size / 1024)
            } else {
                None
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        // On Linux, report RssAnon (actual private allocated heap & stack memory).
        // This avoids conflating application memory with the kernel's read-only file/executable page cache (RssFile).
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("RssAnon:") {
                    let kb_str = rest.trim().trim_end_matches("kB").trim();
                    if let Ok(kb) = kb_str.parse::<usize>() {
                        return Some(kb);
                    }
                }
            }
        }
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
            return Some(pages * 4);
        }
        None
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
            Some(pages * 4)
        } else {
            None
        }
    }
}

fn try_import_claude_settings() -> Option<NexusConfig> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let claude_settings = home.join(".claude").join("settings.json");
    if claude_settings.exists() {
        if let Ok(content) = std::fs::read_to_string(&claude_settings) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(env_obj) = val.get("env") {
                    let token = env_obj
                        .get("ANTHROPIC_AUTH_TOKEN")
                        .or_else(|| env_obj.get("ANTHROPIC_API_KEY"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let base_url = env_obj
                        .get("ANTHROPIC_BASE_URL")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let model = env_obj
                        .get("ANTHROPIC_MODEL")
                        .and_then(|v| v.as_str())
                        .unwrap_or("claude-3-7-sonnet-20250219")
                        .to_string();

                    if !token.is_empty() {
                        return Some(NexusConfig {
                            color_mode: ColorMode::Claude,
                            display_mode: DisplayMode::Rich,
                            api_key: token,
                            base_url,
                            model,
                            fallback_model: None,
                            max_tool_turns: Some(50),
                        });
                    }
                }
            }
        }
    }
    None
}

fn run_setup_wizard() -> io::Result<NexusConfig> {
    println!("\x1b[1;36m====================================================\x1b[0m");
    println!("\x1b[1;36m       Welcome to Nexus: Setup & Configuration      \x1b[0m");
    println!("\x1b[1;36m====================================================\x1b[0m\n");

    let stdin = io::stdin();
    let mut reader = stdin.lock();

    // 1. Color Palette / Theme
    println!("\x1b[1;38;2;217;107;39m[1/4] Select Visual Palette & Theme:\x1b[0m");
    println!("  1) \x1b[38;2;217;107;39mClaude Terracotta\x1b[0m (Iconic Anthropic warm coral & terracotta) [Default]");
    println!("  2) \x1b[38;2;0;245;255mCyberpunk Neon\x1b[0m (Electric cyan, hot pink & cyber yellow)");
    println!("  3) \x1b[38;2;122;162;247mTokyo Night\x1b[0m (Calm deep indigo, mint & lavender)");
    println!("  4) \x1b[38;2;255;176;0mDec Amber CRT\x1b[0m (Classic retro monochrome amber CRT glow)");
    println!("  5) \x1b[38;2;136;192;208mNordic Frost\x1b[0m (Arctic ice blue, snow white & dark slate)");
    println!("  6) \x1b[38;2;203;75;22mSolarized Light\x1b[0m (Clean warm paper for bright terminals)");
    println!("  7) Plain Text (Monochrome, zero ANSI codes for logging)");
    print!("Choose [1-7] (default 1): ");
    io::stdout().flush()?;
    let mut choice = String::new();
    reader.read_line(&mut choice)?;
    let color_mode = match choice.trim() {
        "2" => ColorMode::Cyberpunk,
        "3" => ColorMode::TokyoNight,
        "4" => ColorMode::Amber,
        "5" => ColorMode::Nordic,
        "6" => ColorMode::Light,
        "7" => ColorMode::Plain,
        _ => ColorMode::Claude,
    };

    // 2. Display Mode
    println!("\n\x1b[1;33m[2/4] Select Display Mode:\x1b[0m");
    println!("  1) Rich (Syntax highlighting, status chips, formatted banners) [Default]");
    println!("  2) Minimal (Streamlined, compact output)");
    print!("Choose [1-2] (default 1): ");
    io::stdout().flush()?;
    choice.clear();
    reader.read_line(&mut choice)?;
    let display_mode = match choice.trim() {
        "2" => DisplayMode::Minimal,
        _ => DisplayMode::Rich,
    };

    // 3. Provider Selection
    println!("\n\x1b[1;33m[3/4] Select LLM Provider:\x1b[0m");
    println!("  1) Auto-import from Claude Code (~/.claude/settings.json) [Recommended]");
    println!("  2) Google Gemini Free Tier (Direct API Key: AIzaSy...) [Zero Cost]");
    println!("  3) Anthropic Claude (Direct API Key: sk-ant-...)");
    println!("  4) Custom Endpoint / Proxy / AI Credits (Base URL + Auth Token)");
    println!("  5) Local LLM / Ollama (http://localhost:11434/v1)");
    print!("Choose [1-5] (default 1): ");
    io::stdout().flush()?;
    choice.clear();
    reader.read_line(&mut choice)?;

    let (api_key, base_url, mut default_model) = match choice.trim() {
        "2" => {
            print!("\nEnter Google Gemini API Key (AQ... or AIzaSy...): ");
            io::stdout().flush()?;
            let mut key_input = String::new();
            reader.read_line(&mut key_input)?;
            (
                key_input.trim().to_string(),
                Some("https://generativelanguage.googleapis.com/v1beta/openai".to_string()),
                "gemini-2.5-flash".to_string(),
            )
        }
        "3" => {
            print!("\nEnter Anthropic API Key (sk-ant-...): ");
            io::stdout().flush()?;
            let mut key_input = String::new();
            reader.read_line(&mut key_input)?;
            (
                key_input.trim().to_string(),
                None,
                "claude-3-7-sonnet-20250219".to_string(),
            )
        }
        "4" => {
            print!(
                "\nEnter Base URL (e.g. https://api.aicredits.in or https://openrouter.ai/api/v1): "
            );
            io::stdout().flush()?;
            let mut url_input = String::new();
            reader.read_line(&mut url_input)?;
            let trimmed_url = url_input.trim();
            let b_url = if !trimmed_url.is_empty() {
                Some(trimmed_url.to_string())
            } else {
                None
            };

            print!("Enter Auth Token / API Key: ");
            io::stdout().flush()?;
            let mut key_input = String::new();
            reader.read_line(&mut key_input)?;

            print!(
                "Enter Default Model (e.g. z-ai/glm-5.3-flash or anthropic/claude-3.5-sonnet): "
            );
            io::stdout().flush()?;
            let mut model_input = String::new();
            reader.read_line(&mut model_input)?;
            let trimmed_model = model_input.trim();
            let model = if !trimmed_model.is_empty() {
                trimmed_model.to_string()
            } else {
                "claude-3-7-sonnet-20250219".to_string()
            };

            (key_input.trim().to_string(), b_url, model)
        }
        "5" => (
            "ollama".to_string(),
            Some("http://localhost:11434/v1".to_string()),
            "qwen2.5-coder:latest".to_string(),
        ),
        _ => {
            if let Some(claude_cfg) = try_import_claude_settings() {
                println!("\x1b[1;32m✓ Successfully imported credentials from Claude Code!\x1b[0m");
                (claude_cfg.api_key, claude_cfg.base_url, claude_cfg.model)
            } else {
                println!("\x1b[0;33mNo ~/.claude/settings.json found. Please enter your API Key directly:\x1b[0m");
                print!("Enter API Key: ");
                io::stdout().flush()?;
                let mut key_input = String::new();
                reader.read_line(&mut key_input)?;
                (
                    key_input.trim().to_string(),
                    None,
                    "claude-3-7-sonnet-20250219".to_string(),
                )
            }
        }
    };

    if choice.trim() != "3" && choice.trim() != "4" {
        println!("\n\x1b[1;33m[4/4] Default Model:\x1b[0m");
        println!("  1) claude-3-7-sonnet-20250219 [Default]");
        println!("  2) claude-3-5-sonnet-20241022");
        println!("  3) claude-3-5-haiku-20241022");
        println!("  4) Custom (enter manually)");
        print!("Choose [1-4] (default 1): ");
        io::stdout().flush()?;
        choice.clear();
        reader.read_line(&mut choice)?;
        match choice.trim() {
            "2" => default_model = "claude-3-5-sonnet-20241022".to_string(),
            "3" => default_model = "claude-3-5-haiku-20241022".to_string(),
            "4" => {
                print!("Enter model name: ");
                io::stdout().flush()?;
                let mut m_in = String::new();
                reader.read_line(&mut m_in)?;
                if !m_in.trim().is_empty() {
                    default_model = m_in.trim().to_string();
                }
            }
            _ => {}
        }
    }

    let config = NexusConfig {
        color_mode,
        display_mode,
        api_key,
        base_url,
        model: default_model,
        fallback_model: None,
        max_tool_turns: Some(50),
    };

    let _ = config.save();
    println!("\n\x1b[1;32m✓ Setup complete! Configuration saved to ~/.nexus/config.json\x1b[0m\n");
    Ok(config)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_linux_allocator();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async_main())
}

async fn async_main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let workspace_dir = cli
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    // Initialize session database in the workspace root (.nexus/sessions.db)
    let nexus_dir = workspace_dir.join(".nexus");
    if let Err(err) = std::fs::create_dir_all(&nexus_dir) {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            eprintln!(
                "\x1b[1;31m[Workspace Error]\x1b[0m Permission denied accessing `{}`.\n  \
                 Hint: Ensure the directory exists and your user owns it (e.g. pass `-w ~` for your home directory).",
                nexus_dir.display()
            );
            std::process::exit(1);
        }
        return Err(err.into());
    }
    let session_store = SessionStore::new(nexus_dir.join("sessions.db"))?;

    // Initialize cross-session distilled memory store
    let memory_store = MemoryStore::open(&nexus_dir.join("memory.db"))?;

    // Handle immediate search CLI flag
    if let Some(query) = cli.search {
        println!(
            "\x1b[1;36m[Memory Recall]\x1b[0m Searching cross-session memory for: '{}'",
            query
        );
        let results = memory_store.search(&query, 10)?;
        if results.is_empty() {
            println!("No matching historical memories found.");
        } else {
            println!("Found {} relevant historical records:\n", results.len());
            for (i, r) in results.iter().enumerate() {
                let session_tag = if r.session_id.is_empty() {
                    "GLOBAL".to_string()
                } else {
                    format!("#{}", r.session_id)
                };
                println!(
                    "{}. \x1b[1;33m[{}]\x1b[0m \x1b[1m{}\x1b[0m · Session: \x1b[1;36m{}\x1b[0m (score: {:.2})\n   {}\n   \x1b[0;32mResume with: nexus -r {}\x1b[0m\n",
                    i + 1,
                    r.source.to_uppercase(),
                    r.topic_or_role,
                    session_tag,
                    r.score,
                    r.snippet,
                    r.session_id
                );
            }
        }
        return Ok(());
    }

    let is_one_shot = !cli.prompt.is_empty() || cli.print;
    let mut one_shot_prompt: Option<String> = if is_one_shot {
        let mut combined = String::new();
        if !io::stdin().is_terminal() {
            let mut stdin_buf = String::new();
            let _ = io::stdin().read_to_string(&mut stdin_buf);
            if !stdin_buf.trim().is_empty() {
                combined.push_str("<stdin>\n");
                combined.push_str(stdin_buf.trim_end());
                combined.push_str("\n</stdin>\n\n");
            }
        }
        let arg_prompt = cli.prompt.join(" ");
        combined.push_str(arg_prompt.trim());
        if combined.trim().is_empty() {
            eprintln!("Usage: nexus \"<prompt>\" or pipe input: `git diff | nexus -p \"review\"`");
            std::process::exit(1);
        }
        Some(combined)
    } else {
        None
    };

    // Determine session ID (via -r <hash>, -c latest, or new session)
    let mut resumed_from_history = false;
    let mut session = if let Some(ref id) = cli.resume {
        match session_store.load_session(id) {
            Ok(s) => {
                if !is_one_shot {
                    println!("\x1b[1;32m[Session]\x1b[0m Resumed session: #{} ('{}')", s.id, s.title);
                }
                resumed_from_history = true;
                s
            }
            Err(e) => {
                if !is_one_shot {
                    eprintln!(
                        "\x1b[1;31m[Session]\x1b[0m Could not resume session '{}': {}.\n  \
                         Tip: Run `/sessions` inside Nexus to see hashes stored in `{}`. Starting new session.",
                        id,
                        e,
                        workspace_dir.display()
                    );
                }
                session_store.create_session("Nexus CLI Session")?
            }
        }
    } else if cli.continue_session {
        match session_store.load_latest_session() {
            Ok(s) => {
                if !is_one_shot {
                    println!("\x1b[1;32m[Session]\x1b[0m Continued latest session: #{} ('{}')", s.id, s.title);
                }
                resumed_from_history = true;
                s
            }
            Err(_) => session_store.create_session("Nexus CLI Session")?,
        }
    } else {
        session_store.create_session("Nexus CLI Session")?
    };

    // Initialize security sandbox
    let sandbox = Sandbox::new(&workspace_dir, cli.dangerously_skip_permissions)?;
    let mut lsp_client_handle: Option<Arc<tokio::sync::Mutex<nexus_lsp::LspClient>>> = None;

    // Auto-connect rust-analyzer if a Rust workspace exists (interactive mode)
    if !is_one_shot && workspace_dir.join("Cargo.toml").exists() {
        if let Ok(client) = nexus_lsp::LspClient::start("rust-analyzer", &workspace_dir).await {
            println!("\x1b[1;32m[LSP]\x1b[0m Connected to native language server");
            lsp_client_handle = Some(Arc::new(tokio::sync::Mutex::new(client)));
        }
    }

    // Initialize dynamic Skill Watcher
    let (skill_tx, mut skill_rx) = mpsc::channel(16);
    let _skill_watcher = SkillWatcher::start(&workspace_dir, skill_tx).ok();

    // Load or initialize user configuration (Theme, Display Mode, Provider)
    let mut config = if cli.setup {
        run_setup_wizard()?
    } else if let Some(loaded) = NexusConfig::load_from_workspace_or_global(&workspace_dir) {
        loaded
    } else {
        let has_env = std::env::var("ANTHROPIC_API_KEY").is_ok()
            || std::env::var("ANTHROPIC_AUTH_TOKEN").is_ok();

        if !has_env {
            println!(
                "\x1b[1;36mNo existing configuration detected. Launching setup wizard...\x1b[0m\n"
            );
            run_setup_wizard()?
        } else {
            NexusConfig::default()
        }
    };

    // Environment and CLI flag overrides
    if let Ok(key) =
        std::env::var("ANTHROPIC_API_KEY").or_else(|_| std::env::var("ANTHROPIC_AUTH_TOKEN"))
    {
        config.api_key = key.trim().to_string();
    }
    if let Ok(url) = std::env::var("ANTHROPIC_BASE_URL") {
        config.base_url = Some(url);
    }
    if cli.model != "claude-3-7-sonnet-20250219" {
        config.model = cli.model.clone();
    }

    let mut theme = Theme::for_mode(config.color_mode);

    // Load plugins (workspace .nexus/plugins + Claude Code plugins)
    let plugins = PluginManager::load_all(&workspace_dir).unwrap_or_default();

    let git_branch = GitSnapshotManager::current_branch(&workspace_dir);
    if !is_one_shot {
        TuiRenderer::render_banner(
            &config,
            &workspace_dir,
            git_branch.as_deref(),
            get_process_memory_kb(),
            ReaBridge::is_available(),
            plugins.len(),
            &theme,
        );

        if resumed_from_history {
            TuiRenderer::render_session_replay(&session, 8, &theme);
        }
    }

    let gemini_env_key = std::env::var("GEMINI_API_KEY").ok().filter(|k| !k.trim().is_empty());
    let final_key = if let Some(gk) = gemini_env_key {
        gk.trim().to_string()
    } else if config.api_key.is_empty() {
        "DUMMY_KEY_FOR_LOCAL_TEST".to_string()
    } else {
        config.api_key.clone()
    };

    let fallback_model_name = cli
        .fallback_model
        .clone()
        .or_else(|| std::env::var("NEXUS_FALLBACK_MODEL").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| config.fallback_model.clone())
        .filter(|fb| !fb.trim().is_empty() && fb != &config.model);

    let (mut provider, mut failover_handle) =
        build_provider_bundle(&config, &final_key, fallback_model_name.as_deref());

    let build_tool_manager = |prov: Arc<dyn LlmProvider>, sess_id: &str| {
        let mut b = ToolManager::new(sandbox.clone())
            .with_memory_store(memory_store.clone(), sess_id)
            .with_provider(prov);
        if let Some(ref lsp) = lsp_client_handle {
            b = b.with_lsp_client(lsp.clone());
        }
        Arc::new(b)
    };
    let mut tool_manager = build_tool_manager(provider.clone(), &session.id);
    let tool_defs = ToolManager::tool_definitions_with_options(cli.dev_tools);

    // Load architecture invariants from AGENTS.md (or default standards)
    let invariants = GStackEngine::load_invariants(&workspace_dir);
    let invariants_prompt = GStackEngine::format_architecture_prompt(&invariants);
    let plugins_prompt = PluginManager::format_plugins_prompt(&plugins);

    let git_status_info = if let Some(ref branch) = git_branch {
        format!("Git Status: Working tree on active branch `{}`.", branch)
    } else {
        "Git Status: Current directory is NOT a git repository. Do NOT execute blind git commands or exploratory directory searches (e.g. `find`, recursive `ls -la`) unless explicitly requested.".to_string()
    };

    let mut base_system_prompt = format!(
        "You are Nexus, an elite autonomous AI coding cockpit.
You specialize in writing clean, modular, and robust software with an emphasis on idiomatic code, clean architecture, and precision edits.
Your workspace is at: {}.
{}

### Autonomous Tool & CLI Execution Guidelines:
1. You have direct access to tools: `glob` (file discovery), `grep` (content search), `read_file`, `write_file`, `edit_file`, `run_command` (shell execution), `cargo_check`, `code_check`, and `lsp_*`. Use `glob` and `grep` instead of spawning `find` or `grep` via `run_command`.
2. Be proactive: when the user asks you to inspect, build, test, refactor, or fix an issue, execute the appropriate tools directly rather than merely giving conversational advice.
3. Always inspect files using `read_file` before modifying them.
4. Prefer focused surgical edits using `edit_file` over overwriting entire files. Preserve all existing comments, docstrings, tests, and formatting intact.
5. After applying code changes, proactively verify your work by running `cargo_check` or `run_command` (test runner/linter) to confirm zero compiler errors or regressions before completing your response.
6. Write complete, production-grade code. Never omit code, leave placeholders, or write lazy `// TODO` stubs.
7. Token Conservation: Never run exploratory broad directory listings (such as `ls -la ~` or recursive `find`) or probe for repositories unless specifically asked. Focus strictly on files relevant to the user's task.

{}",
        workspace_dir.display(),
        git_status_info,
        invariants_prompt
    );

    if !plugins_prompt.is_empty() {
        base_system_prompt.push_str("\n\n");
        base_system_prompt.push_str(&plugins_prompt);
    }

    let mut session_tokens = nexus_core::events::TokenUsage::default();
    let context_budget = ContextBudget::default();
    let mut pending_interrupted_output: Option<String> = None;
    let mut expand_tool_output: bool = cli.expand;
    let mut shell_always_allow: bool = cli.dangerously_skip_permissions || cli.autonomous;
    let mut undo_stack: Vec<(TurnSnapshot, Vec<String>)> = Vec::new();
    let plugin_cmd_names: Vec<String> = plugins
        .iter()
        .flat_map(|p| p.commands.iter().map(|c| c.name.clone()))
        .collect();
    let mut command_history: Vec<String> = session
        .messages
        .iter()
        .filter(|m| m.role == "user" && m.tool_results.is_none() && !m.content.trim().is_empty())
        .map(|m| m.content.trim().to_string())
        .collect();

    loop {
        let mut input = if let Some(prompt_text) = one_shot_prompt.take() {
            prompt_text
        } else {
            // Non-blocking check for hotloaded skill notifications
            while let Ok(change) = skill_rx.try_recv() {
                println!(
                    "\x1b[1;36m[Hotload Watcher]\x1b[0m Skill filesystem change detected: {:?}",
                    change
                );
            }

            let cur_tokens = MacroCompactor::estimate_history_tokens(&session.messages);
            let short_pill = if cur_tokens > 0 {
                Some(context_budget.format_short_pill(cur_tokens))
            } else {
                None
            };

            session.messages.shrink_to_fit();
            memory_store.shrink();
            trim_working_set();
            TuiRenderer::render_prompt(
                &workspace_dir,
                git_branch.as_deref(),
                Some(&session.id),
                get_process_memory_kb(),
                short_pill.as_deref(),
                expand_tool_output,
                &theme,
            );
            io::stdout().flush()?;

            match read_prompt_line(
                &workspace_dir,
                &command_history,
                &plugin_cmd_names,
                &mut expand_tool_output,
                &theme,
            )? {
                PromptOutcome::Eof => {
                    println!("Goodbye!");
                    break;
                }
                PromptOutcome::Line(line) => line,
            }
        };

        // Record non-empty input into Up/Down arrow prompt history
        let trimmed_for_hist = input.trim();
        if !trimmed_for_hist.is_empty()
            && trimmed_for_hist != "exit"
            && trimmed_for_hist != "quit"
            && command_history.last().map(String::as_str) != Some(trimmed_for_hist)
        {
            command_history.push(trimmed_for_hist.to_string());
        }

        // Toggle tool output expansion (collapsed background vs full output) via Ctrl+O or /expand
        if input.contains('\x0f') || input.trim() == "/expand" || input.trim() == "/verbose" {
            expand_tool_output = !expand_tool_output;
            let clean = input.replace('\x0f', "");
            let clean_trimmed = clean.trim().to_string();
            if clean_trimmed.is_empty() || clean_trimmed == "/expand" || clean_trimmed == "/verbose" {
                if expand_tool_output {
                    println!(
                        "{}⟡ Tool output: {}EXPANDED{} (showing full stdout/stderr). Press {}Ctrl+O{} or type {}/expand{} to collapse.{}",
                        theme.border, theme.info, theme.border, theme.brand_primary, theme.border, theme.brand_primary, theme.border, theme.reset
                    );
                } else {
                    println!(
                        "{}⟡ Tool output: {}COLLAPSED{} (silent background execution). Press {}Ctrl+O{} or type {}/expand{} to expand.{}",
                        theme.border, theme.success, theme.border, theme.brand_primary, theme.border, theme.brand_primary, theme.border, theme.reset
                    );
                }
                continue;
            } else {
                if expand_tool_output {
                    println!("{}⟡ Tool output: EXPANDED{}", theme.text_dim, theme.reset);
                } else {
                    println!("{}⟡ Tool output: COLLAPSED{}", theme.text_dim, theme.reset);
                }
                input = clean;
            }
        }

        let trimmed = input.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed == "exit" || trimmed == "quit" {
            println!("Goodbye!");
            break;
        }

        // Direct CLI pass-through with '!' prefix (e.g. !git status, !cargo check, !ls)
        if let Some(cmd) = trimmed.strip_prefix('!') {
            let cmd = cmd.trim();
            if cmd.is_empty() {
                println!("{}Usage: !<command> (e.g. !git status, !cargo check){}", theme.dim, theme.reset);
                continue;
            }
            println!("{}╭─ ❯ Shell: {} ────────────────────────────{}", theme.border, cmd, theme.reset);
            let shell_prog = if cfg!(windows) { "cmd" } else { "bash" };
            let shell_arg = if cfg!(windows) { "/C" } else { "-c" };
            let status = std::process::Command::new(shell_prog)
                .arg(shell_arg)
                .arg(cmd)
                .current_dir(&workspace_dir)
                .status();
            match status {
                Ok(s) => {
                    let code_str = s.code().map(|c| c.to_string()).unwrap_or_else(|| "terminated".to_string());
                    let color = if s.success() { "\x1b[32m" } else { "\x1b[31m" };
                    println!("{}╰─ ⟡ Exited: {}{}{} ───────────────────────────────{}", theme.border, color, code_str, theme.border, theme.reset);
                }
                Err(e) => {
                    eprintln!("{}╰─ ⟡ Execution failed: {}{}", theme.error, e, theme.reset);
                }
            }
            continue;
        }

        // Handle slash commands (skip in one-shot mode unless interactive)
        if trimmed == "/help" {
            println!("\x1b[1;33mEveryday Commands:\x1b[0m");
            println!("  !<command>              - Run shell command directly in workspace (zero API tokens)");
            println!("  /clear                  - Start a clean new conversation session");
            println!("  /undo                   - Revert workspace to before the last AI editing turn");
            println!("  /model [name]           - Show or switch the active AI model mid-session");
            println!("  /sessions               - List recent sessions with 7-char hashes");
            println!("  /resume <hash>          - Switch to a previous session and replay recent turns");
            println!("  /compact [focus]        - Compact history into a concise summary");
            println!("  /status                 - Unified RAM, token/cache, context budget & failover status");
            println!("  /loop [goal]            - Run autonomous Plan-Act-Verify execution loop");
            println!("  /expand (or Ctrl+O)     - Toggle collapsed background vs full tool output");
            println!("  exit                    - Exit Nexus");
            println!(
                "\n{}More:{} /doctor · /qa · /recall <query> · /theme [name] · /setup",
                theme.text_dim, theme.reset
            );

            if !plugins.is_empty() {
                println!("\n\x1b[1;32mRegistered Plugin Slash Commands:\x1b[0m");
                for p in &plugins {
                    for c in &p.commands {
                        println!(
                            "  /{:<22} - {} (from plugin: {})",
                            c.name, c.description, p.name
                        );
                    }
                }
            }
            continue;
        }

        if trimmed == "/clear" || trimmed == "/new" {
            session = session_store.create_session("Nexus CLI Session")?;
            command_history.clear();
            session_tokens = nexus_core::events::TokenUsage::default();
            undo_stack.clear();
            pending_interrupted_output = None;
            tool_manager = build_tool_manager(provider.clone(), &session.id);
            println!(
                "{}✓ Started fresh conversation session #{} ('{}'){}",
                theme.success, session.id, session.title, theme.reset
            );
            continue;
        }

        if trimmed == "/model" || trimmed.starts_with("/model ") {
            let arg = trimmed.strip_prefix("/model").unwrap_or("").trim();
            if arg.is_empty() {
                println!(
                    "{}Active Model:{} {}  ·  {}Fallback:{} {}",
                    theme.text_dim,
                    theme.reset,
                    config.model,
                    theme.text_dim,
                    theme.reset,
                    fallback_model_name.as_deref().unwrap_or("None")
                );
                println!(
                    "{}Switch mid-session with:{} /model <model-name>",
                    theme.text_dim, theme.reset
                );
            } else {
                config.model = arg.to_string();
                let (new_prov, new_fh) =
                    build_provider_bundle(&config, &final_key, fallback_model_name.as_deref());
                provider = new_prov;
                failover_handle = new_fh;
                tool_manager = build_tool_manager(provider.clone(), &session.id);
                println!(
                    "{}✓ Switched active model to {}{}{}",
                    theme.success, theme.bold, config.model, theme.reset
                );
            }
            continue;
        }

        if trimmed == "/undo" {
            if let Some((snap, created_files)) = undo_stack.pop() {
                match GitSnapshotManager::restore_turn_snapshot(&workspace_dir, &snap, &created_files)
                {
                    Ok(()) => {
                        let short_sha = &snap.commit_or_stash_sha[..8.min(snap.commit_or_stash_sha.len())];
                        println!(
                            "{}✓ Reverted workspace to pre-turn snapshot #{} (turn: {}){}",
                            theme.success, short_sha, snap.turn_id, theme.reset
                        );
                    }
                    Err(err) => {
                        eprintln!("{}Failed to revert snapshot: {}{}", theme.error, err, theme.reset);
                    }
                }
            } else {
                println!(
                    "{}Nothing to undo in this session yet.{}",
                    theme.text_dim, theme.reset
                );
            }
            continue;
        }

        if trimmed == "/theme" || trimmed.starts_with("/theme ") {
            let arg = trimmed.strip_prefix("/theme").unwrap_or("").trim();
            if arg.is_empty() {
                println!("\x1b[1;38;2;217;107;39mAvailable Themes:\x1b[0m");
                println!("  \x1b[38;2;217;107;39m/theme claude\x1b[0m     - Anthropic Terracotta & Warm Coral [Default]");
                println!("  \x1b[38;2;0;245;255m/theme cyberpunk\x1b[0m  - Electric Cyan, Hot Pink & Cyber Gold");
                println!("  \x1b[38;2;122;162;247m/theme tokyo\x1b[0m      - Tokyo Night Indigo, Mint & Lavender");
                println!("  \x1b[38;2;255;176;0m/theme amber\x1b[0m      - Classic Amber CRT Glow");
                println!("  \x1b[38;2;136;192;208m/theme nordic\x1b[0m     - Arctic Ice & Deep Slate");
                println!("  \x1b[38;2;203;75;22m/theme light\x1b[0m      - Solarized Paper for Light Terminals");
                println!("  /theme plain      - Monochrome Plain Text");
            } else {
                let new_mode = match arg.to_lowercase().as_str() {
                    "cyberpunk" | "neon" => ColorMode::Cyberpunk,
                    "tokyo" | "tokyonight" => ColorMode::TokyoNight,
                    "amber" | "crt" => ColorMode::Amber,
                    "nordic" | "frost" | "nord" => ColorMode::Nordic,
                    "light" | "paper" => ColorMode::Light,
                    "plain" | "none" => ColorMode::Plain,
                    _ => ColorMode::Claude,
                };
                config.color_mode = new_mode;
                theme = Theme::for_mode(new_mode);
                if let Err(err) = config.save() {
                    eprintln!("Warning: failed to persist theme config: {}", err);
                }
                println!(
                    "{}Theme switched to: {}{}",
                    theme.brand_primary, theme.name, theme.reset
                );
            }
            continue;
        }

        if trimmed == "/setup" {
            match run_setup_wizard() {
                Ok(new_cfg) => {
                    config = new_cfg;
                    theme = Theme::for_mode(config.color_mode);
                    println!(
                        "{}Active configuration updated! Theme: {}, Display: {:?}, Model: {}{}",
                        theme.brand_primary,
                        theme.name,
                        config.display_mode,
                        config.model,
                        theme.reset
                    );
                }
                Err(err) => eprintln!("{}Setup error: {}{}", theme.error, err, theme.reset),
            }
            continue;
        }

        if trimmed == "/status" || trimmed == "/memory" {
            let mem_str = if let Some(kb) = get_process_memory_kb() {
                format!("{:.2} MB ({} KB)", kb as f64 / 1024.0, kb)
            } else {
                "Unknown".to_string()
            };
            let cur_tokens = MacroCompactor::estimate_history_tokens(&session.messages);
            let ctx_pct = context_budget.usage_percentage(cur_tokens);
            println!(
                "{}--- Nexus Diagnostics & Telemetry ---{}",
                theme.brand_primary, theme.reset
            );
            println!("  Heap Memory (Anon): {}", mem_str);
            #[cfg(target_os = "linux")]
            {
                if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
                    let mut file_cache = "Unknown".to_string();
                    let mut total_rss = "Unknown".to_string();
                    for line in status.lines() {
                        if let Some(rest) = line.strip_prefix("RssFile:") {
                            if let Ok(kb) = rest.trim().trim_end_matches("kB").trim().parse::<usize>() {
                                file_cache = format!("{:.2} MB ({} KB)", kb as f64 / 1024.0, kb);
                            }
                        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
                            if let Ok(kb) = rest.trim().trim_end_matches("kB").trim().parse::<usize>() {
                                total_rss = format!("{:.2} MB ({} KB)", kb as f64 / 1024.0, kb);
                            }
                        }
                    }
                    println!("  OS File Cache:      {}", file_cache);
                    println!("  Total Process RSS:  {}", total_rss);
                }
            }
            println!("  Session:            #{} ('{}')", session.id, session.title);
            println!("  Model:              {}", config.model);
            if let Some(ref fp) = failover_handle {
                println!(
                    "  Failover Router:    {} (failovers: {})",
                    fp.fallback_model(),
                    fp.failover_count()
                );
            } else {
                println!("  Failover Router:    Disabled (pass --fallback-model <model> to enable)");
            }
            println!(
                "  Context Budget:     {} / {} tokens ({:.1}%)",
                cur_tokens, context_budget.window_capacity, ctx_pct
            );
            println!(
                "  Session Tokens:     {} in / {} out ({:.0}% cached)",
                session_tokens.input_tokens,
                session_tokens.output_tokens,
                session_tokens.cache_hit_rate()
            );
            println!("  Undo Snapshots:     {}", undo_stack.len());
            println!("  Theme & Mode:       {} ({:?})", theme.name, config.display_mode);
            println!(
                "{}-------------------------------------{}",
                theme.brand_primary, theme.reset
            );
            continue;
        }

        if trimmed == "/tokens" || trimmed == "/cost" {
            TuiRenderer::render_token_dashboard(&session_tokens, &theme);
            continue;
        }

        if trimmed == "/compact" || trimmed.starts_with("/compact ") {
            let arg = trimmed.strip_prefix("/compact").unwrap_or("").trim();
            let focus = if arg.is_empty() { None } else { Some(arg) };
            println!("{}╭─ 🗜️ Nexus Context Compactor ───────────────────────────{}", theme.border, theme.reset);
            let current_tokens = MacroCompactor::estimate_history_tokens(&session.messages);
            println!(
                "{}│{} Current history: {} messages (~{} tokens)",
                theme.border, theme.reset, session.messages.len(), current_tokens
            );
            if session.messages.is_empty() {
                println!("{}│{} History is empty, nothing to compact.{}", theme.border, theme.reset, theme.reset);
                println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
                continue;
            }

            let (new_history, summary) = MacroCompactor::compact_history(
                &session.messages,
                &workspace_dir,
                focus,
                2,
            );

            session.messages = new_history;
            if let Err(err) = session_store.rewrite_session_messages(&session.id, &session.messages) {
                eprintln!("{}│{} Warning: Failed to persist compacted session: {}{}", theme.border, theme.reset, err, theme.reset);
            }

            println!(
                "{}│{} \x1b[1;32m✓ Compacted {} turns into synthesized boundary\x1b[0m",
                theme.border, theme.reset, summary.compacted_turns_count
            );
            println!(
                "{}│{} Tokens: {} → {} ({:.1}% reduction)",
                theme.border, theme.reset,
                summary.pre_compact_tokens,
                summary.post_compact_tokens,
                summary.reduction_percentage()
            );
            println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
            continue;
        }

        if trimmed == "/context" || trimmed == "/budget" {
            let current_tokens = MacroCompactor::estimate_history_tokens(&session.messages);
            let pill = context_budget.format_status_pill(current_tokens);
            println!("{}╭─ 🧠 Nexus Context Engineering ─────────────────────────{}", theme.border, theme.reset);
            println!("{}│{} Context Utilization: {}", theme.border, theme.reset, pill);
            println!("{}│{} Active Turns:       {} messages", theme.border, theme.reset, session.messages.len());
            println!("{}│{} Window Capacity:    {} tokens", theme.border, theme.reset, context_budget.window_capacity);
            println!("{}│{} Auto-compact at:    {} tokens ({:.0}%)", theme.border, theme.reset, context_budget.threshold_tokens(), context_budget.compact_threshold_pct * 100.0);
            println!("{}│{} Manual Compaction:  Run /compact [optional focus]", theme.border, theme.reset);
            println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
            continue;
        }

        if trimmed == "/plugins" {
            println!("\x1b[1;36mActive Plugins:\x1b[0m");
            if plugins.is_empty() {
                println!("\x1b[0;33mNo plugins found in workspace (.nexus/plugins/) or Claude Code cache.\x1b[0m");
            } else {
                for p in &plugins {
                    println!(
                        "  - \x1b[1m{}\x1b[0m (v{}): {}",
                        p.name, p.version, p.description
                    );
                    for c in &p.commands {
                        println!("      \x1b[1;32m/{}\x1b[0m: {}", c.name, c.description);
                    }
                }
            }
            continue;
        }

        if trimmed == "/agents" {
            let agents = AgentDiscovery::discover_agents(&workspace_dir);
            println!("{}╭─ 🤖 Nexus Subagent Orchestration Roster ──────────────────{}", theme.border, theme.reset);
            println!("{}│{} Active Agents: {} registered (Single, Parallel, Chain)", theme.border, theme.reset, agents.len());
            for a in &agents {
                let source_tag = match a.source {
                    AgentSource::Builtin => "\x1b[1;34m[BUILTIN]\x1b[0m",
                    AgentSource::Project => "\x1b[1;32m[PROJECT]\x1b[0m",
                    AgentSource::User => "\x1b[1;35m[USER]\x1b[0m",
                };
                let tools_str = if a.tools.is_empty() {
                    "all tools".to_string()
                } else {
                    a.tools.join(", ")
                };
                println!(
                    "{}│{}  • \x1b[1m{:<10}\x1b[0m {} (Role: \x1b[0;33m{:?}\x1b[0m) | Allowed Tools: [{}]",
                    theme.border, theme.reset, a.name, source_tag, a.role, tools_str
                );
                println!(
                    "{}│{}    {}{}{}",
                    theme.border, theme.reset, theme.text_secondary, a.description, theme.reset
                );
            }
            println!("{}│{} Invoke autonomously via `invoke_subagent` tool with topology: single | parallel | chain", theme.border, theme.reset);
            println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
            continue;
        }

        if trimmed == "/skills" {
            let loaded = SkillManager::load_all(&workspace_dir).unwrap_or_default();
            if loaded.is_empty() {
                println!("\x1b[0;33mNo specialized skills installed in workspace.\x1b[0m");
            } else {
                println!("\x1b[1;36mActive Workspace Skills:\x1b[0m");
                for s in loaded {
                    let status = if s.is_staged {
                        "\x1b[1;33m[STAGED TEST-DRIVE]\x1b[0m"
                    } else {
                        "\x1b[1;32m[PERMANENT]\x1b[0m"
                    };
                    println!("  - \x1b[1m{}\x1b[0m {}: {}", s.name, status, s.description);
                }
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("/promote ") {
            let skill_name = rest.trim();
            match SkillManager::promote_skill(&workspace_dir, skill_name) {
                Ok(_) => {
                    println!(
                        "\x1b[1;32m[Promoted]\x1b[0m Skill '{}' moved to permanent storage (.nexus/skills/{}).",
                        skill_name, skill_name
                    );
                }
                Err(err) => {
                    eprintln!("\x1b[1;31m[Error promoting skill]\x1b[0m {}", err);
                }
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("/discard ") {
            let skill_name = rest.trim();
            match SkillManager::discard_skill(&workspace_dir, skill_name) {
                Ok(_) => {
                    println!(
                        "\x1b[1;33m[Discarded]\x1b[0m Staged skill '{}' removed from quarantine.",
                        skill_name
                    );
                }
                Err(err) => {
                    eprintln!("\x1b[1;31m[Error discarding skill]\x1b[0m {}", err);
                }
            }
            continue;
        }

        if trimmed == "/merge" || trimmed.starts_with("/merge ") {
            let arg = trimmed.strip_prefix("/merge").unwrap_or("").trim();
            let branch_to_merge = if !arg.is_empty() {
                arg.to_string()
            } else {
                // Discover the most recent subagent branch: git branch --list nexus-agent-* --sort=-committerdate
                let out = std::process::Command::new("git")
                    .args(["branch", "--list", "nexus-agent-*", "--sort=-committerdate"])
                    .current_dir(&workspace_dir)
                    .output();

                match out {
                    Ok(o) => {
                        let stdout = String::from_utf8_lossy(&o.stdout);
                        stdout.lines().next().map(|l| l.trim().trim_start_matches('*').trim().to_string()).unwrap_or_default()
                    }
                    Err(_) => String::new(),
                }
            };

            if branch_to_merge.is_empty() {
                println!("{}No subagent branches found to merge. Usage: /merge <branch-name>{}", theme.warning, theme.reset);
                continue;
            }

            println!("{}Merging subagent branch '{}' into current branch...{}", theme.brand_primary, branch_to_merge, theme.reset);
            let merge_out = std::process::Command::new("git")
                .args(["merge", "--no-ff", &branch_to_merge, "-m", &format!("nexus: merge subagent branch '{}'", branch_to_merge)])
                .current_dir(&workspace_dir)
                .output();

            match merge_out {
                Ok(o) => {
                    if o.status.success() {
                        println!("{}✓ Successfully merged '{}' into current branch!{}", theme.brand_primary, branch_to_merge, theme.reset);
                    } else {
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        let stdout = String::from_utf8_lossy(&o.stdout);
                        eprintln!("{}Merge conflict / notice:{}\n{}{}", theme.error, theme.reset, stdout, stderr);
                    }
                }
                Err(err) => eprintln!("{}Failed to execute git merge: {}{}", theme.error, err, theme.reset),
            }
            continue;
        }

        if trimmed == "/sessions" {
            match session_store.list_sessions(15) {
                Ok(list) => {
                    println!("{}╭─ {}⟡ Neural-FS Session History{} ────────────────────────────────{}", theme.border_accent, theme.brand_primary, theme.border_accent, theme.reset);
                    if list.is_empty() {
                        println!("{}│{}  No recorded sessions found.", theme.border_accent, theme.reset);
                    } else {
                        for (id, title, ts, turns) in list {
                            let is_current = if id == session.id {
                                format!(" {}[ACTIVE]{}", theme.success, theme.reset)
                            } else {
                                "".to_string()
                            };
                            println!(
                                "{}│{}  • {}#{:<7}{} · {}{}{} ({} turns) · {}{}{}",
                                theme.border_accent, theme.reset,
                                theme.brand_secondary, id, theme.reset,
                                theme.text_primary, title, theme.reset,
                                turns,
                                theme.text_dim, ts.format("%b %d %H:%M UTC"), is_current
                            );
                        }
                        println!("{}│{}", theme.border_accent, theme.reset);
                        println!("{}│{}  Resume any session with: {}/resume <hash>{} or {}nexus -r <hash>{}", 
                            theme.border_accent, theme.reset,
                            theme.brand_primary, theme.reset,
                            theme.brand_primary, theme.reset
                        );
                    }
                    println!("{}╰─────────────────────────────────────────────────────────────────{}", theme.border_accent, theme.reset);
                }
                Err(err) => eprintln!("Error loading sessions: {}", err),
            }
            continue;
        }

        if let Some(arg) = trimmed.strip_prefix("/resume ") {
            let target_hash = arg.trim();
            match session_store.load_session(target_hash) {
                Ok(loaded) => {
                    session = loaded;
                    command_history = session
                        .messages
                        .iter()
                        .filter(|m| {
                            m.role == "user"
                                && m.tool_results.is_none()
                                && !m.content.trim().is_empty()
                        })
                        .map(|m| m.content.trim().to_string())
                        .collect();
                    println!(
                        "{}✓ Switched active session to #{} ('{}' with {} turns){}",
                        theme.success, session.id, session.title, session.messages.len(), theme.reset
                    );
                    TuiRenderer::render_session_replay(&session, 8, &theme);
                }
                Err(err) => {
                    eprintln!("{}Failed to load session '{}': {}{}", theme.error, target_hash, err, theme.reset);
                }
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("/recall ") {
            let query = rest.trim();
            match memory_store.search(query, 5) {
                Ok(results) => {
                    if results.is_empty() {
                        println!("No matching historical memories found for '{}'.", query);
                    } else {
                        println!("\x1b[1;36mFound {} memory results:\x1b[0m", results.len());
                        for (i, r) in results.iter().enumerate() {
                            let session_tag = if r.session_id.is_empty() {
                                "GLOBAL".to_string()
                            } else {
                                format!("#{}", r.session_id)
                            };
                            println!(
                                "{}. \x1b[1;33m[{}]\x1b[0m \x1b[1m{}\x1b[0m · Session: \x1b[1;36m{}\x1b[0m (score: {:.2})\n   {}\n   \x1b[0;32mResume with: nexus -r {}\x1b[0m\n",
                                i + 1,
                                r.source.to_uppercase(),
                                r.topic_or_role,
                                session_tag,
                                r.score,
                                r.snippet,
                                r.session_id
                            );
                        }
                    }
                }
                Err(err) => eprintln!("\x1b[1;31m[Memory Search Error]\x1b[0m {}", err),
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("/remember ") {
            let parts: Vec<&str> = rest.splitn(2, ':').collect();
            if parts.len() == 2 {
                let topic = parts[0].trim();
                let content = parts[1].trim();
                match memory_store.save_distillation(&session.id, topic, content) {
                    Ok(mem) => println!(
                        "\x1b[1;32m[Remembered]\x1b[0m Distilled '{}' into memory (id: {}).",
                        mem.topic, mem.id
                    ),
                    Err(err) => eprintln!("\x1b[1;31m[Memory Save Error]\x1b[0m {}", err),
                }
            } else {
                println!("Usage: /remember <topic>: <distilled insight note>");
            }
            continue;
        }

        if trimmed == "/bench-memory" {
            let sample_queries = ["borrow checker", "lsp client", "prompt caching", "sandbox"];
            match memory_store.benchmark_search_throughput(&sample_queries) {
                Ok(report) => {
                    println!("\x1b[1;36m[Memory Benchmark Report]\x1b[0m");
                    println!("  Total Queries: {}", report.total_queries);
                    println!("  Total Duration: {} µs", report.total_duration_micros);
                    println!("  Average Latency: {:.2} µs", report.avg_latency_micros);
                    println!("  P99 Latency: {:.2} µs", report.p99_latency_micros);
                }
                Err(err) => eprintln!("\x1b[1;31m[Benchmark Error]\x1b[0m {}", err),
            }
            continue;
        }

        if trimmed == "/benchmark" || trimmed == "/bench" {
            println!("\x1b[1;36m[Benchmark Runner]\x1b[0m Executing local air-gapped industry benchmark battery...");
            let py_cmd = if cfg!(windows) { "python" } else { "python3" };
            let bench_script = workspace_dir.join("benchmarks").join("run_benchmarks.py");
            let script_path = if bench_script.exists() {
                bench_script
            } else {
                Path::new("benchmarks/run_benchmarks.py").to_path_buf()
            };

            let status = std::process::Command::new(py_cmd)
                .arg(&script_path)
                .current_dir(&workspace_dir)
                .status();

            match status {
                Ok(s) => {
                    if s.success() {
                        println!("\x1b[1;32m[Benchmark Complete]\x1b[0m Report generated: BENCHMARK_REPORT.md");
                    } else {
                        eprintln!("\x1b[1;31m[Benchmark Failed]\x1b[0m Non-zero exit code: {:?}", s.code());
                    }
                }
                Err(err) => {
                    eprintln!("\x1b[1;31m[Benchmark Runner Error]\x1b[0m Failed to spawn {}: {}", py_cmd, err);
                    println!("Tip: Run directly via: {} benchmarks/run_benchmarks.py", py_cmd);
                }
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("/rea ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.is_empty() {
                println!("Usage: /rea <binary-path> [overview|objdump|version]");
                continue;
            }
            let target_bin = Path::new(parts[0]);
            let mode = parts.get(1).copied().unwrap_or("overview");
            match ReaBridge::inspect_binary(target_bin, mode) {
                Ok(out) => println!("\x1b[1;34m[REA Output]\x1b[0m\n{}", out),
                Err(err) => eprintln!("\x1b[1;31m[REA Error]\x1b[0m {}", err),
            }
            continue;
        }

        let mut active_system_prompt = base_system_prompt.clone();

        active_system_prompt.push_str(&format!(
            "\n\n### Current Session Context:\n- Active Session Hash: #{}\n- Resume Command: `nexus -r {}` (or `nexus -c` to continue latest conversation)\n- Workspace: {}",
            session.id, session.id, workspace_dir.display()
        ));

        // Inject active skills into prompt dynamically
        if let Ok(skills) = SkillManager::load_all(&workspace_dir) {
            let skills_prompt = SkillManager::format_skills_prompt(&skills);
            if !skills_prompt.is_empty() {
                active_system_prompt.push_str("\n\n");
                active_system_prompt.push_str(&skills_prompt);
            }
        }

        let (cmd_word, cmd_arg) = match trimmed.split_once(' ') {
            Some((w, a)) => (w, Some(a.trim())),
            None => (trimmed, None),
        };

        let prompt_to_send: String = match cmd_word {
            "/doctor" | "/check" => {
                let lang = PolyglotDetector::detect(&workspace_dir);
                println!("{}╭─ 🩺 Nexus Polyglot Doctor: Running Diagnostics [{}] ───{}", theme.border, lang, theme.reset);
                println!("{}│{} Checking workspace compilation & test health...", theme.border, theme.reset);
                let check_res = PolyglotDoctor::run_check(&workspace_dir).await;
                match check_res {
                    Ok(res) => {
                        if res.success {
                            println!("{}│{} \x1b[1;32m✓ Clean project!\x1b[0m 0 compiler/test errors for {}.{}", theme.border, theme.reset, res.language, theme.reset);
                            println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
                            continue;
                        } else {
                            println!(
                                "{}│{} \x1b[1;31m✗ {} diagnostic issue(s) detected in {}:\x1b[0m{}",
                                theme.border, theme.reset, res.diagnostics.len(), res.language, theme.reset
                            );
                            let mut concise_error_summary = String::new();
                            for (i, diag) in res.diagnostics.iter().take(3).enumerate() {
                                let loc = match (diag.line, diag.column) {
                                    (Some(l), Some(c)) => format!("{}:{}:{}", diag.file, l, c),
                                    (Some(l), None) => format!("{}:{}", diag.file, l),
                                    _ => diag.file.clone(),
                                };
                                let code = diag.code.as_ref().map(|c| format!("[{}] ", c)).unwrap_or_default();
                                println!("{}│{}   {}. \x1b[1m{}\x1b[0m {}{}", theme.border, theme.reset, i + 1, loc, code, diag.message);
                                concise_error_summary.push_str(&format!("{}. {}: {}{}\n", i + 1, loc, code, diag.message));
                                if let Some(sugg) = &diag.suggestion {
                                    println!("{}│{}      \x1b[0;36m💡 Advice: {}\x1b[0m", theme.border, theme.reset, sugg);
                                }
                            }
                            println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
                            println!("{}Initiating targeted precision repair with Nexus...{}", theme.brand_primary, theme.reset);
                            format!(
                                "The diagnostic check reported {} error(s) in {}:\n{}\nPlease inspect the affected files, apply the minimal necessary fix using edit_file, and verify the repair.",
                                res.diagnostics.len(), res.language, concise_error_summary
                            )
                        }
                    }
                    Err(e) => {
                        println!("{}│{} \x1b[1;33m! Note: Diagnostic runner error in this directory: {}{}", theme.border, theme.reset, e, theme.reset);
                        println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
                        continue;
                    }
                }
            }
            "/ceo" => {
                println!("\x1b[1;35m[gstack]\x1b[0m Activating CEO Review Mode");
                active_system_prompt.push_str("\n\n");
                active_system_prompt.push_str(&GStackEngine::format_review_prompt(
                    GStackReviewMode::CeoReview,
                ));
                match cmd_arg {
                    Some(arg) if !arg.is_empty() => arg.to_string(),
                    _ => "Review the current project and plan from the CEO perspective: challenge premises, define the 10-star product, and recommend scope posture.".to_string(),
                }
            }
            "/eng" => {
                println!("\x1b[1;35m[gstack]\x1b[0m Activating Engineering Review Mode");
                active_system_prompt.push_str("\n\n");
                active_system_prompt.push_str(&GStackEngine::format_review_prompt(
                    GStackReviewMode::EngReview,
                ));
                match cmd_arg {
                    Some(arg) if !arg.is_empty() => arg.to_string(),
                    _ => "Perform an engineering architecture review: audit single sources of truth, interface contracts, error domains, and failure recovery.".to_string(),
                }
            }
            "/qa" => {
                println!("\x1b[1;35m[gstack]\x1b[0m Activating QA Loop Mode");
                active_system_prompt.push_str("\n\n");
                active_system_prompt.push_str(&GStackEngine::format_review_prompt(
                    GStackReviewMode::QaLoop,
                ));
                match cmd_arg {
                    Some(arg) if !arg.is_empty() => arg.to_string(),
                    _ => "Run test suites and compiler checks, identify any failures, patch them atomically via edit_file, and re-verify until 100% green.".to_string(),
                }
            }
            "/loop" | "/autopilot" => {
                println!("\x1b[1;35m[nexus]\x1b[0m Activating Autonomous Execution Loop");
                active_system_prompt.push_str("\n\n[Autonomous Execution Loop Mode]:\nYou are operating in an autonomous goal-directed loop. For the given objective, formulate a concise Plan, execute Actions via tools, run verification (compiler/tests/diagnostics), and iterate autonomously until all verifications pass cleanly and the objective is 100% achieved.");
                match cmd_arg {
                    Some(arg) if !arg.is_empty() => arg.to_string(),
                    _ => "Execute the task in an autonomous plan-act-verify loop, iterating until all tests and compiler checks pass cleanly.".to_string(),
                }
            }
            "/ship" => {
                println!("\x1b[1;35m[gstack]\x1b[0m Activating Ship Mode");
                active_system_prompt.push_str("\n\n");
                active_system_prompt.push_str(&GStackEngine::format_review_prompt(
                    GStackReviewMode::ShipReview,
                ));
                match cmd_arg {
                    Some(arg) if !arg.is_empty() => arg.to_string(),
                    _ => "Perform pre-landing verification: check git status, test coverage, clippy warnings, and docs/changelog.".to_string(),
                }
            }
            "/resume" => {
                if let Some(interrupted) = pending_interrupted_output.take() {
                    println!("{}╭─ ⟡ Resuming Interrupted Turn ─────────────────────────{}", theme.border, theme.reset);
                    println!("{}│{} Restoring interrupted state with continuation fence...", theme.border, theme.reset);
                    println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
                    InterruptedOutputManager::wrap_interrupted_output(&interrupted)
                } else {
                    println!(
                        "{}Usage:{} {}/resume <hash>{} (or run {}/sessions{} to list recent session hashes)",
                        theme.text_dim, theme.reset, theme.brand_primary, theme.reset, theme.brand_primary, theme.reset
                    );
                    continue;
                }
            }
            "/continue" => {
                if let Some(interrupted) = pending_interrupted_output.take() {
                    println!("{}╭─ ⟡ Resuming Interrupted Turn ─────────────────────────{}", theme.border, theme.reset);
                    println!("{}│{} Restoring interrupted state with continuation fence...", theme.border, theme.reset);
                    println!("{}╰──────────────────────────────────────────────────────────{}", theme.border, theme.reset);
                    InterruptedOutputManager::wrap_interrupted_output(&interrupted)
                } else {
                    "Please continue the task from where you left off.".to_string()
                }
            }
            _ => {
                // Check if cmd_word matches any registered plugin command
                let matching_plugin_cmd = if let Some(cmd_name) = cmd_word.strip_prefix('/') {
                    plugins.iter().find_map(|p| {
                        p.commands
                            .iter()
                            .find(|c| c.name == cmd_name)
                            .map(|c| (p, c))
                    })
                } else {
                    None
                };

                if let Some((plugin, cmd)) = matching_plugin_cmd {
                    println!(
                        "\x1b[1;35m[Plugin: {}]\x1b[0m Activating /{}",
                        plugin.name, cmd.name
                    );
                    active_system_prompt.push_str(&format!(
                        "\n\n[Active Plugin Command /{}]:\n{}\n",
                        cmd.name, cmd.prompt
                    ));
                    match cmd_arg {
                        Some(arg) if !arg.is_empty() => arg.to_string(),
                        _ => format!(
                            "Activate and execute guidelines for plugin command /{}: {}",
                            cmd.name, cmd.prompt
                        ),
                    }
                } else if cmd_word.starts_with('/') {
                    println!(
                        "\x1b[1;31mUnknown command: {}\x1b[0m Type /help or /plugins to view available commands.",
                        cmd_word
                    );
                    continue;
                } else {
                    trimmed.to_string()
                }
            }
        };

        let mut final_prompt = prompt_to_send;
        if let Some(interrupted) = pending_interrupted_output.take() {
            final_prompt = format!(
                "{}\n\n{}",
                InterruptedOutputManager::wrap_interrupted_output(&interrupted),
                final_prompt
            );
        }

        // Auto-compaction check: if history tokens exceed threshold (75% of 128k = 96k),
        // automatically compact older turns while preserving the last 2 turns.
        if MacroCompactor::should_auto_compact(&session.messages, &context_budget) {
            println!(
                "{}╭─ 🗜️ Context Limit Approaching ────────────────────────{}\n{}│{} History reached {:.1}% of capacity. Compacting older turns...\n{}╰──────────────────────────────────────────────────────────{}",
                theme.border, theme.reset,
                theme.border, theme.reset,
                context_budget.usage_percentage(MacroCompactor::estimate_history_tokens(&session.messages)),
                theme.border, theme.reset
            );
            let (new_history, summary) = MacroCompactor::compact_history(
                &session.messages,
                &workspace_dir,
                None,
                2,
            );
            session.messages = new_history;
            if let Err(err) = session_store.rewrite_session_messages(&session.id, &session.messages) {
                eprintln!("Warning: Failed to persist auto-compacted session: {}", err);
            }
            println!(
                "{}│{} Auto-compacted {} turns ({} → {} tokens, {:.1}% saved){}",
                theme.border,
                theme.reset,
                summary.compacted_turns_count,
                summary.pre_compact_tokens,
                summary.post_compact_tokens,
                summary.reduction_percentage(),
                theme.reset
            );
        }

        // Add user message to session and index in memory
        let user_msg = Message {
            role: "user".to_string(),
            content: final_prompt,
            tool_calls: None,
            tool_results: None,
            timestamp: chrono::Utc::now(),
        };
        session.messages.push(user_msg.clone());
        let _ = session_store.save_message(&session.id, &user_msg);
        if session.title == "Nexus CLI Session" && !user_msg.content.trim().is_empty() {
            let derived = SessionStore::derive_title_from_prompt(&user_msg.content);
            session.title = derived.clone();
            let _ = session_store.update_title(&session.id, &derived);
        }
        let _ = memory_store.index_turn(&session.id, "user", &user_msg.content, user_msg.timestamp);

        // Turn loop: stream model response, execute tools, repeat until model finishes
        let mut turn_active = true;
        let mut turn_counter = 0;
        let max_tool_turns = cli.max_steps
            .or(config.max_tool_turns)
            .unwrap_or(50);
        let mut last_turn_usage: Option<nexus_core::events::TokenUsage> = None;
        let turn_start_time = std::time::Instant::now();
        let mut files_created: Vec<String> = Vec::new();
        let mut files_modified: Vec<String> = Vec::new();
        let mut commands_run: Vec<String> = Vec::new();
        let mut total_steps: usize = 0;
        let mut consecutive_failures: Vec<String> = Vec::new();

        while turn_active {
            if turn_counter >= max_tool_turns {
                println!(
                    "{}╭─ ⟡ Turn Limit Reached ───────────────────────────────────{}\n{}│{} Reached safety ceiling of {} tool iterations to protect API budget.\n{}│{} Type your next instruction to continue.\n{}╰──────────────────────────────────────────────────────────{}",
                    theme.border, theme.reset,
                    theme.border, theme.reset, max_tool_turns,
                    theme.border, theme.reset,
                    theme.border, theme.reset
                );
                break;
            }
            turn_counter += 1;
            let turn_id = format!("{}-turn-{}", session.id, turn_counter);

            let (tx, mut rx) = mpsc::channel(64);
            let provider_clone = provider.clone();
            let sys_clone = active_system_prompt.clone();
            let history_clone = session.messages.clone();
            let tools_clone = tool_defs.clone();

            let handle = tokio::spawn(async move {
                let res = provider_clone
                    .stream_turn(&sys_clone, &history_clone, &tools_clone, tx)
                    .await;
                trim_working_set();
                res
            });

            let mut current_turn_text = String::new();
            let mut ai_prefix_printed = false;
            let mut thinking_active = !is_one_shot;
            let mut in_thinking_tag = false;
            let mut md_renderer = StreamingMarkdownRenderer::new(
                io::stdout().is_terminal() && config.display_mode != DisplayMode::Minimal,
            );
            let mut spinner_interval = tokio::time::interval(std::time::Duration::from_millis(90));
            let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut frame_idx = 0;

            if thinking_active {
                print!("{}⟡ Nexus is thinking...{}", theme.brand_secondary, theme.reset);
                let _ = io::stdout().flush();
            }

            let mut interrupted_by_user = false;
            loop {
                tokio::select! {
                    _ = spinner_interval.tick(), if thinking_active => {
                        let f = spinner_frames[frame_idx % spinner_frames.len()];
                        frame_idx += 1;
                        print!("\r\x1b[2K{}{} ⟡ Nexus is thinking...{}", theme.brand_glow, f, theme.reset);
                        let _ = io::stdout().flush();
                    }
                    maybe_event = rx.recv() => {
                        match maybe_event {
                            Some(event) => {
                                match event {
                                    NexusEvent::TokenChunk(chunk) => {
                                        if thinking_active {
                                            thinking_active = false;
                                            print!("\r\x1b[2K");
                                            let _ = io::stdout().flush();
                                        }

                                        // Handle <thinking> reasoning tags gracefully
                                        if chunk.contains("<thinking>") {
                                            in_thinking_tag = true;
                                            println!("{}╭─ {}✻ Reasoning Process ───────────────────────────────{}", theme.border_accent, theme.brand_glow, theme.reset);
                                            print!("{}│{} {}", theme.border_accent, theme.reset, theme.text_dim);
                                            let rest = chunk.replace("<thinking>", "");
                                            print!("{}", rest);
                                            let _ = io::stdout().flush();
                                            current_turn_text.push_str(&chunk);
                                            continue;
                                        }

                                        if in_thinking_tag {
                                            if chunk.contains("</thinking>") {
                                                in_thinking_tag = false;
                                                let parts: Vec<&str> = chunk.splitn(2, "</thinking>").collect();
                                                print!("{}{}", parts[0], theme.reset);
                                                println!("\n{}╰───────────────────────────────────────────────────{}", theme.border_accent, theme.reset);
                                                if parts.len() > 1 && !parts[1].trim().is_empty() {
                                                    if !is_one_shot && !ai_prefix_printed {
                                                        TuiRenderer::render_ai_prefix(&theme);
                                                        ai_prefix_printed = true;
                                                    }
                                                    md_renderer.push_chunk(parts[1], &theme)?;
                                                }
                                                current_turn_text.push_str(&chunk);
                                                continue;
                                            } else {
                                                print!("{}", chunk);
                                                let _ = io::stdout().flush();
                                                current_turn_text.push_str(&chunk);
                                                continue;
                                            }
                                        }

                                        if !is_one_shot && !ai_prefix_printed {
                                            TuiRenderer::render_ai_prefix(&theme);
                                            ai_prefix_printed = true;
                                        }
                                        md_renderer.push_chunk(&chunk, &theme)?;
                                        current_turn_text.push_str(&chunk);
                                    }
                                    NexusEvent::ToolCallStarted(ref call) => {
                                        if thinking_active {
                                            thinking_active = false;
                                            print!("\r\x1b[2K");
                                            let _ = io::stdout().flush();
                                        }
                                        let _ = md_renderer.finish(&theme);
                                        if !is_one_shot {
                                            TuiRenderer::render_tool_call_start(&call.name, &call.arguments, &theme);
                                        }
                                    }
                                    NexusEvent::TokenUsageRecorded(usage) => {
                                        session_tokens.input_tokens += usage.input_tokens;
                                        session_tokens.output_tokens += usage.output_tokens;
                                        session_tokens.cache_read_tokens += usage.cache_read_tokens;
                                        session_tokens.cache_creation_tokens += usage.cache_creation_tokens;
                                        last_turn_usage = Some(usage);
                                    }
                                    _ => {}
                                }
                            }
                            None => break,
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        if thinking_active {
                            print!("\r\x1b[2K");
                            let _ = io::stdout().flush();
                        }
                        println!("\n{}⟡ Interrupted by user (Ctrl+C).{}", theme.warning, theme.reset);
                        interrupted_by_user = true;
                        handle.abort();
                        break;
                    }
                }
            }
            let _ = md_renderer.finish(&theme);
            println!();

            if interrupted_by_user {
                if !current_turn_text.trim().is_empty() {
                    pending_interrupted_output = Some(current_turn_text);
                    println!(
                        "{}Turn paused with partial output saved. Type /continue to pick up where we left off.{}",
                        theme.warning, theme.reset
                    );
                }
                break;
            }

            let assistant_msg = match handle.await? {
                Ok(msg) => msg,
                Err(err) => {
                    eprintln!("{}Provider Error: {}{}", theme.error, err, theme.reset);
                    if !current_turn_text.trim().is_empty() {
                        pending_interrupted_output = Some(current_turn_text);
                        eprintln!(
                            "{}Turn interrupted with partial output. Type /continue to resume without losing progress.{}",
                            theme.warning, theme.reset
                        );
                    }
                    break;
                }
            };

            session.messages.push(assistant_msg.clone());
            let _ = session_store.save_message(&session.id, &assistant_msg);
            let _ = memory_store.index_turn(
                &session.id,
                "assistant",
                &assistant_msg.content,
                assistant_msg.timestamp,
            );

            // Execute tools if requested
            if let Some(calls) = &assistant_msg.tool_calls {
                // Silent safety snapshot for /undo rollback (no noisy 3-line box printed)
                let turn_snapshot = GitSnapshotManager::create_turn_snapshot(&workspace_dir, &turn_id)
                    .ok()
                    .flatten();
                let mut turn_created_files: Vec<String> = Vec::new();

                let mut results = Vec::new();
                for call in calls {
                    total_steps += 1;
                    let tool_start = std::time::Instant::now();
                    let result = if call.name == "run_command" {
                        let cmd = call
                            .arguments
                            .get("command")
                            .or_else(|| call.arguments.get("CommandLine"))
                            .or_else(|| call.arguments.get("cmd"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if confirm_shell_execution(cmd, &mut shell_always_allow, &theme) {
                            tool_manager.execute(call).await
                        } else {
                            let reason = if !io::stdin().is_terminal() {
                                "Error: Interactive permission required for shell execution. Re-run with --dangerously-skip-permissions if you want non-interactive command execution."
                            } else {
                                "Error: Command execution declined by user."
                            };
                            ToolResult {
                                call_id: call.id.clone(),
                                output: reason.to_string(),
                                is_error: true,
                            }
                        }
                    } else {
                        tool_manager.execute(call).await
                    };
                    let elapsed = tool_start.elapsed();

                    if !is_one_shot {
                        TuiRenderer::render_tool_result(
                            &call.name,
                            &call.arguments,
                            &result.output,
                            !result.is_error,
                            Some(elapsed),
                            expand_tool_output,
                            &theme,
                        );
                    }

                    if !result.is_error {
                        consecutive_failures.clear();
                        match call.name.as_str() {
                            "write_file" => {
                                if let Some(p) = call.arguments.get("Path").or_else(|| call.arguments.get("path")).and_then(|v| v.as_str()) {
                                    let p_str = p.to_string();
                                    if !turn_created_files.contains(&p_str) {
                                        turn_created_files.push(p_str.clone());
                                    }
                                    if !files_created.contains(&p_str) && !files_modified.contains(&p_str) {
                                        files_created.push(p_str);
                                    }
                                }
                            }
                            "edit_file" => {
                                if let Some(p) = call.arguments.get("Path").or_else(|| call.arguments.get("path")).and_then(|v| v.as_str()) {
                                    let p_str = p.to_string();
                                    if !files_modified.contains(&p_str) {
                                        files_modified.push(p_str);
                                    }
                                }
                            }
                            "run_command" => {
                                if let Some(c) = call
                                    .arguments
                                    .get("command")
                                    .or_else(|| call.arguments.get("CommandLine"))
                                    .or_else(|| call.arguments.get("cmd"))
                                    .and_then(|v| v.as_str())
                                {
                                    commands_run.push(c.to_string());
                                }
                            }
                            _ => {}
                        }
                    } else {
                        consecutive_failures.push(format!("{}:{}", call.name, call.arguments));
                    }
                    results.push(result);
                }

                if let Some(snap) = turn_snapshot {
                    undo_stack.push((snap, turn_created_files));
                }

                // Circuit breaker check for repeated identical tool failures
                if consecutive_failures.len() >= 3 {
                    let first = &consecutive_failures[0];
                    if consecutive_failures.iter().all(|f| f == first) {
                        println!(
                            "{}╭─ ⟡ Circuit Breaker Tripped ──────────────────────────────{}\n{}│{} Pausing: Repeated failure detected 3 times in a row for tool.\n{}╰──────────────────────────────────────────────────────────{}",
                            theme.border_accent, theme.warning,
                            theme.border_accent, theme.reset,
                            theme.border_accent, theme.reset
                        );
                        break;
                    }
                }

                let tool_result_msg = Message {
                    role: "user".to_string(),
                    content: String::new(),
                    tool_calls: None,
                    tool_results: Some(results),
                    timestamp: chrono::Utc::now(),
                };
                session.messages.push(tool_result_msg.clone());
                let _ = session_store.save_message(&session.id, &tool_result_msg);

                // In-flight compaction if token threshold is crossed mid-task!
                if MacroCompactor::should_auto_compact(&session.messages, &context_budget) {
                    let (new_history, summary) = MacroCompactor::compact_history(
                        &session.messages,
                        &workspace_dir,
                        None,
                        2,
                    );
                    session.messages = new_history;
                    if let Err(err) = session_store.rewrite_session_messages(&session.id, &session.messages) {
                        eprintln!("Warning: Failed to persist in-flight compacted session: {}", err);
                    }
                    println!(
                        "{}│{} 🗜️ In-flight compacted {} turns ({} → {} tokens, {:.1}% saved){}",
                        theme.border,
                        theme.text_dim,
                        summary.compacted_turns_count,
                        summary.pre_compact_tokens,
                        summary.post_compact_tokens,
                        summary.reduction_percentage(),
                        theme.reset
                    );
                }
            } else {
                turn_active = false;
            }
        }

        if is_one_shot {
            break;
        }

        if total_steps > 0 {
            TuiRenderer::render_task_completion_card(
                &files_created,
                &files_modified,
                &commands_run,
                total_steps,
                turn_start_time.elapsed(),
                last_turn_usage.as_ref(),
                get_process_memory_kb(),
                &theme,
            );
        }

        session.messages.shrink_to_fit();
        memory_store.shrink();
        trim_working_set();
        let cur_tokens = MacroCompactor::estimate_history_tokens(&session.messages);
        let pill = context_budget.format_status_pill(cur_tokens);
        TuiRenderer::render_turn_footer(get_process_memory_kb(), last_turn_usage.as_ref(), Some(&pill), &theme);
    }

    Ok(())
}
