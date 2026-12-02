pub mod arch;
pub mod ask;
pub mod cli;
pub mod hook;
pub mod impact;
pub mod ledger;
pub mod map;
pub mod project;
pub mod status;

use thiserror::Error;

use colored::Colorize;

use crate::cli::{Cli, Command, HookCommand};

#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Time(#[from] jiff::Error),
    #[error("ledger: {0}")]
    Ledger(String),
}

#[allow(clippy::too_many_lines)] // CLI dispatch — flat match arms, not deep nesting
pub fn run(cli: Cli) -> Result<(), AppError> {
    match cli.command {
        Command::Scan { check, all, path } => {
            if all {
                return scan_all(path);
            }
            let project_root = if let Some(p) = path {
                let abs = if p.is_relative() {
                    std::env::current_dir()?.join(p)
                } else {
                    p
                };
                project::find_root(&abs).unwrap_or(abs)
            } else {
                resolve_project_root()?
            };
            let wp_dir = project::ensure_initialized(&project_root)?;

            if check {
                let output = map::scan::scan_project(&project_root)?;
                let mut existing = map::read_map(&wp_dir)?;
                // Enrich with stored hashes from SQLite so check_staleness
                // can use content_hash for exact change detection
                map::index::enrich_metadata(&wp_dir, &mut existing)?;

                let report = map::check_staleness(&output.entries, &existing);
                if report.is_stale() {
                    eprintln!("Map is stale: {report}");
                    std::process::exit(1);
                }
                println!("Map is up to date ({} files)", existing.len());
            } else {
                let output = map::scan::scan_project(&project_root)?;
                let count = output.entries.len();
                let sym_count = output.symbols.len();
                let imp_count = output.imports.len();
                let call_count = output.calls.len();
                map::write_scan(&wp_dir, &output)?;
                println!(
                    "Scanned {count} files, {sym_count} symbols, {imp_count} imports, {call_count} calls → .waypoint/map.md"
                );
            }
            Ok(())
        }

        Command::Gain { global } => {
            let (label, stats) = if global {
                ("all projects".to_string(), ledger::gain_stats(None)?)
            } else {
                let project_root = resolve_project_root()?;
                let label = project_root.display().to_string();
                (
                    label,
                    ledger::gain_stats(Some(&project_root.to_string_lossy()))?,
                )
            };

            println!(
                "{} {} {}",
                "Waypoint Gain".bold(),
                "—".dimmed(),
                label.cyan()
            );
            print!("{stats}");
            Ok(())
        }

        Command::Status { all } => {
            let project_root = resolve_project_root()?;
            if all {
                status::run_all(&project_root)
            } else {
                status::run(&project_root)
            }
        }

        Command::Find {
            query,
            limit,
            context,
        } => {
            // WHY: agents often send `find payment model` unquoted; rejecting the extra words
            // costs them a turn to re-quote.
            let query = query.join(" ");
            let limit = limit.max(1);
            let project_root = project::resolve_with_context(context.as_deref())?;
            let wp_dir = project::require_waypoint_dir(&project_root)?;
            let mut results = map::index::find_symbols(&wp_dir, &query, limit)?;
            if results.is_empty() {
                // Symbol-name miss — try file paths, so symbol-less files (markdown,
                // manifests, jq) are findable by name, then declaration text as the last
                // name-based lookup: a path holding the name beats a constant quoting it.
                let file_hits = map::index::find_files(&wp_dir, &query, limit)?;
                if !file_hits.is_empty() {
                    let _ = ledger::record_event(
                        ledger::EventKind::FindHit,
                        project_root.to_string_lossy().as_ref(),
                        0,
                    );
                    for path in &file_hits {
                        println!("  {:6}  {path}", "file");
                    }
                    return Ok(());
                }
                results = map::index::find_signatures(&wp_dir, &query, limit)?;
            }
            if results.is_empty() {
                if query.split_whitespace().nth(1).is_some() {
                    // Agents send `find` phrases ("auto-review unattended mode") far more
                    // often than they call `ask`, so a phrase miss answers with ranked
                    // candidate files, labelled so a lead is never mistaken for the answer.
                    print_phrase_candidates(&wp_dir, &project_root, &query, limit)?;
                } else {
                    let _ = ledger::record_event(
                        ledger::EventKind::FindMiss,
                        project_root.to_string_lossy().as_ref(),
                        0,
                    );
                    println!("No symbols found: {query}");
                    print_miss_scope_hint(&project_root, &query);
                }
                return Ok(());
            }
            let _ = ledger::record_event(
                ledger::EventKind::FindHit,
                project_root.to_string_lossy().as_ref(),
                0,
            );
            let files_unreached_by_symbols: Vec<String> =
                map::index::find_named_files(&wp_dir, &query)?
                    .into_iter()
                    .filter(|path| !results.iter().any(|row| &row.file_path == path))
                    .take(limit.min(NAMED_FILES_ABOVE_SYMBOLS))
                    .collect();
            for path in &files_unreached_by_symbols {
                println!("  {:6}  {path}", "file");
            }
            results.truncate(limit - files_unreached_by_symbols.len());
            if results.is_empty() {
                return Ok(());
            }
            for row in &results {
                println!(
                    "  {:6}  {:<30}  {}:{}",
                    row.kind, row.name, row.file_path, row.line_start
                );
            }
            for (file_path, siblings) in map::index::find_siblings(&wp_dir, &results)? {
                let listing = siblings
                    .iter()
                    .map(|s| format!("{} {}:{}", s.kind, s.name, s.line_start))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("\nsee also ({file_path}):\n  {listing}");
            }
            Ok(())
        }

        Command::Ask {
            query,
            limit,
            explain,
            json,
            context,
        } => {
            // Clamp to 1 rather than reject — returning nothing for --limit 0
            // is less useful than returning the single best match.
            let limit = limit.max(1);
            let project_root = project::resolve_with_context(context.as_deref())?;
            let wp_dir = project::require_waypoint_dir(&project_root)?;
            let results = ask::ask(&wp_dir, &query, limit)?;
            // JSON is the eval harness's interface; it records no ledger event so eval runs
            // never count as usage.
            if json {
                println!("{}", serde_json::to_string(&results)?);
                return Ok(());
            }
            if results.is_empty() {
                let _ = ledger::record_event(
                    ledger::EventKind::AskMiss,
                    project_root.to_string_lossy().as_ref(),
                    0,
                );
                println!("No relevant files found for: {query}");
            } else {
                let _ = ledger::record_event(
                    ledger::EventKind::AskHit,
                    project_root.to_string_lossy().as_ref(),
                    0,
                );
                // Find max path length for alignment
                let max_path = results.iter().map(|r| r.path.len()).max().unwrap_or(0);
                for r in &results {
                    if explain {
                        println!(
                            "  {:<max_path$}  {:.2}  matched={}  {}",
                            r.path,
                            r.score,
                            r.matched_terms.join(","),
                            r.reason,
                        );
                    } else {
                        println!("  {:<max_path$}  {:.2}  {}", r.path, r.score, r.reason);
                    }
                }
            }
            Ok(())
        }

        Command::Impact { base, context } => {
            let project_root = project::resolve_with_context(context.as_deref())?;
            let wp_dir = project::require_waypoint_dir(&project_root)?;
            impact::run(&project_root, &wp_dir, base.as_deref())?;
            let _ = ledger::record_event(
                ledger::EventKind::ImpactRun,
                project_root.to_string_lossy().as_ref(),
                0,
            );
            Ok(())
        }

        Command::Callers { symbol, context } => {
            let project_root = project::resolve_with_context(context.as_deref())?;
            let wp_dir = project::require_waypoint_dir(&project_root)?;
            let results = map::index::find_importers(&wp_dir, &symbol, None)?;
            if results.is_empty() {
                let _ = ledger::record_event(
                    ledger::EventKind::CallersMiss,
                    project_root.to_string_lossy().as_ref(),
                    0,
                );
                println!("No importers found for: {symbol}");
            } else {
                let _ = ledger::record_event(
                    ledger::EventKind::CallersHit,
                    project_root.to_string_lossy().as_ref(),
                    0,
                );
                // Group by file, show lines per file, count unique files
                let mut by_file: std::collections::BTreeMap<&str, Vec<i64>> =
                    std::collections::BTreeMap::new();
                for (file, line) in &results {
                    by_file.entry(file).or_default().push(*line);
                }
                println!("{} file(s) import {symbol}:", by_file.len());
                for (file, lines) in &by_file {
                    let line_list: Vec<String> = lines.iter().map(ToString::to_string).collect();
                    println!("  {file}:{}", line_list.join(","));
                }
            }
            Ok(())
        }

        Command::Arch { context } => {
            let project_root = project::resolve_with_context(context.as_deref())?;
            let wp_dir = project::waypoint_dir(&project_root);
            if !wp_dir.exists() {
                println!(
                    "{}",
                    arch::summary_guidance(&project_root, arch::ArchSummaryState::Missing)
                );
                return Ok(());
            }

            let summary = map::index::get_arch_summary(&wp_dir)?;
            let stale = arch::summary_is_stale(&wp_dir, &project_root);

            match (summary, stale) {
                (Some(summary), false) => println!("{}", arch::format_summary(&summary)),
                (Some(_), true) => println!(
                    "{}",
                    arch::summary_guidance(&project_root, arch::ArchSummaryState::Stale)
                ),
                (None, _) => println!(
                    "{}",
                    arch::summary_guidance(&project_root, arch::ArchSummaryState::Missing)
                ),
            }
            Ok(())
        }

        Command::Hook { command } => match command {
            HookCommand::PostWrite => hook::post_write::run(),
            HookCommand::SessionStart => hook::session_start::run(),
            HookCommand::SubagentStart => hook::subagent_start::run(),
        },
    }
}

/// Cap on `file` lines `find` prints above symbol hits, so a directory named like the query
/// (`src/hook/`) cannot push the symbols off screen. Files already holding a listed symbol
/// are skipped: the symbol line already points there. File lines count toward `--limit`.
const NAMED_FILES_ABOVE_SYMBOLS: usize = 3;

/// Last line of every `find` miss: the index that was searched and where to look instead.
// WHY: Codex sessions started in neb-polaris ran `find` for code in other repos and for skill
// files in plugin caches; 92% of those finds missed (2026-11-15 transcripts), each costing a
// full round trip. Naming the index and the `-C` escape lets the next call land.
fn print_miss_scope_hint(project_root: &std::path::Path, query: &str) {
    let name = project_root.file_name().map_or_else(
        || project_root.to_string_lossy(),
        std::ffi::OsStr::to_string_lossy,
    );
    println!(
        "Searched only the {name} index. Another indexed repo: waypoint find -C <repo> {query:?}. \
         Plugin caches and ~/.codex are not indexed; use rg there."
    );
}

/// `find`'s answer to a multi-word query matching no symbol or path: up to 3 labelled
/// candidate files, or a miss line pointing to `rg`.
fn print_phrase_candidates(
    wp_dir: &std::path::Path,
    project_root: &std::path::Path,
    query: &str,
    limit: usize,
) -> Result<(), AppError> {
    let candidates = ask::candidates(wp_dir, query, limit)?;
    let event = match candidates.first() {
        None => ledger::EventKind::FindMiss,
        Some(top) if top.label == ask::Label::Strong => ledger::EventKind::FindRanked,
        Some(_) => ledger::EventKind::FindPossible,
    };
    let _ = ledger::record_event(event, project_root.to_string_lossy().as_ref(), 0);

    // WHY: no cross-repo leads here. Sibling-repo leads (v0.27) were opened after 8% of misses
    // and right on under half of labelled ones (2026-11-01), and a wrong lead sends the agent
    // into another repo, which costs more than this pointer to `rg`.
    if candidates.is_empty() {
        println!("No match for {query:?}: no file matched enough of these words. Use rg.");
        print_miss_scope_hint(project_root, query);
        return Ok(());
    }
    println!("No symbol or file named {query:?}. Files ranked by matching words:");
    for candidate in &candidates {
        let location = match candidate.line {
            Some(line) => format!("{}:{line}", candidate.path),
            None => candidate.path.clone(),
        };
        println!(
            "  {:<8}  {location}  {}  matched: {}",
            candidate.label.as_str(),
            candidate.evidence,
            candidate.matched_words.join(", ")
        );
    }
    Ok(())
}

fn scan_all(path: Option<std::path::PathBuf>) -> Result<(), AppError> {
    let base = match path {
        Some(p) => {
            if p.is_relative() {
                std::env::current_dir()?.join(p)
            } else {
                p
            }
        }
        None => std::env::current_dir()?,
    };

    let projects = project::discover_projects(&base)?;
    if projects.is_empty() {
        eprintln!("No git repos found under {}", base.display());
        std::process::exit(1);
    }

    eprintln!(
        "Scanning projects under {} ...",
        base.display().to_string().cyan()
    );

    let mut scanned = 0u32;
    let mut errored = 0u32;

    for root in &projects {
        let name = root.file_name().map_or_else(
            || root.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );

        match scan_one_project(root) {
            Ok((files, symbols, initialized)) => {
                let init_note = if initialized { " (initialized)" } else { "" };
                eprintln!(
                    "  {} {:<24} ({files} files, {symbols} symbols{init_note})",
                    "✓".green(),
                    name,
                );
                scanned += 1;
            }
            Err(e) => {
                eprintln!("  {} {:<24} ({e})", "✗".red(), name);
                errored += 1;
            }
        }
    }

    let total = projects.len();
    let summary = format!("{total} repos found, {scanned} scanned");
    let summary = if errored > 0 {
        format!("{summary}, {errored} errored")
    } else {
        summary
    };
    eprintln!("\n{summary}");

    if errored > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Scan a single project: ensure initialized, scan files, write map + symbols.
fn scan_one_project(root: &std::path::Path) -> Result<(usize, usize, bool), AppError> {
    let initialized = !root.join(".waypoint").exists();
    let wp_dir = project::ensure_initialized(root)?;
    let output = map::scan::scan_project(root)?;
    let files = output.entries.len();
    let symbols = output.symbols.len();
    map::write_scan(&wp_dir, &output)?;
    Ok((files, symbols, initialized))
}

fn resolve_project_root() -> Result<std::path::PathBuf, AppError> {
    let cwd = std::env::current_dir()?;
    Ok(project::find_root(&cwd).unwrap_or(cwd))
}
