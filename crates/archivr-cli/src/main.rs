use anyhow::{Context, Result, bail};
use archivr_core::{
    archive,
    capture::{CaptureConfig, locator_supports_crawl},
    crawl::{self, CrawlOptions, CrawlScope},
    downloader::ytdlp_tools::{ToolCandidate, tools_status, update_tools},
    export::{self, ExportFormat, ExportLayout, ExportOptions},
    store_transfer::{
        self, CollectionPolicy, DatePolicy, IdPolicy, ImportOptions, TagPolicy, VisibilityPolicy,
    },
    thread_title,
};
use clap::{Parser, Subcommand};
use std::{
    env,
    path::{Path, PathBuf},
    process,
};

mod storage_cmd;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// Archive directory (or its .archivr directory); otherwise search from the current directory
    #[arg(long, global = true, value_name = "PATH")]
    archive: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Manage remote storage, integrity and database snapshots
    Storage {
        #[command(subcommand)]
        subcmd: storage_cmd::StorageCommand,
    },
    /// Archive the specified file or directory
    Archive {
        /// URL or Path to archive
        path: String,
        /// Optional purpose explaining why this is being archived or which part matters (max 4000 chars)
        #[arg(long, alias = "note", value_name = "TEXT")]
        purpose: Option<String>,
        /// Skip downloading YouTube subtitles
        #[arg(long)]
        no_subtitles: bool,
        /// Title newly archived X threads with these summary providers, tried in order
        /// (comma-separated: anthropic_http, openai_compatible, claude_cli, codex_cli).
        /// Defaults to ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS; empty = off (the default)
        #[arg(long, value_name = "PROVIDERS")]
        auto_title_providers: Option<String>,
        /// Also archive the in-scope pages and files the web page links to
        #[arg(long)]
        crawl: bool,
        /// How many links deep to follow from the start page (1-10)
        #[arg(long, value_name = "N", default_value_t = crawl::DEFAULT_CRAWL_MAX_DEPTH, requires = "crawl")]
        crawl_depth: u32,
        /// Maximum number of pages and files to archive (1-1000)
        #[arg(long, value_name = "N", default_value_t = crawl::DEFAULT_CRAWL_MAX_PAGES, requires = "crawl")]
        crawl_max_pages: u32,
        /// Follow links within the start page's section or the whole host
        #[arg(long, value_enum, default_value_t = CrawlScopeArg::Prefix, requires = "crawl")]
        crawl_scope: CrawlScopeArg,
        /// Crawl paths that robots.txt disallows
        #[arg(long, requires = "crawl")]
        ignore_robots: bool,
        /// Do not archive linked files (PDFs, images, archives …)
        #[arg(long, requires = "crawl")]
        crawl_no_files: bool,
        /// Skip linked files larger than this many MiB (0 = no limit)
        #[arg(long, value_name = "N", default_value_t = 0, requires = "crawl")]
        crawl_max_file_mib: u32,
        /// Outside links: off or preapprove-all (interactive review uses the web UI or MCP)
        #[arg(long, default_value = "off", value_name = "MODE", requires = "crawl", value_parser = parse_external_links)]
        external_links: crawl::ExternalMode,
        /// Maximum pages per outside host (0 = only the global page limit)
        #[arg(long, default_value_t = crawl::DEFAULT_MAX_PAGES_PER_EXTERNAL_HOST, value_name = "N", requires = "crawl", value_parser = clap::value_parser!(u32).range(0..=1000))]
        crawl_max_pages_per_external_host: u32,
    },
    Init {
        /// Path to initialize the archive in
        #[arg(default_value = ".")]
        path: String,

        /// Store path - path to store the archived files in.
        /// Structure will be:
        /// store_path/
        ///   temp/
        ///     ...
        ///   raw/
        ///     ...
        ///   raw_tweets/
        ///     ...
        ///   structured/
        ///     ...
        #[arg(default_value = "./.archivr/store")]
        store_path: String,

        /// Name of the archive
        #[arg(short, long)]
        name: String,

        /// Wipe existing .archivr repository data
        #[arg(long = "force-with-info-removal")]
        force_with_info_removal: bool,
    },
    /// Export entries as a shareable HTML or Markdown bundle
    Export {
        /// Entry UIDs to export, in output order
        #[arg(required = true)]
        entries: Vec<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = ExportFormatArg::Html)]
        format: ExportFormatArg,
        /// Export each entry as its own file instead of one combined document
        #[arg(long)]
        separate: bool,
        /// Omit the "Preserved with archivr" credit
        #[arg(long)]
        no_credit: bool,
        /// Directory to write the export into
        #[arg(short, long, default_value = ".")]
        output_dir: String,
    },
    /// Export or import the whole archive store as an archivr-store ZIP
    Transfer {
        #[command(subcommand)]
        subcmd: TransferCmd,
    },
    /// Inspect or update the yt-dlp binary and the JavaScript runtime (Deno) archivr runs
    #[command(name = "yt-dlp")]
    YtDlp {
        #[command(subcommand)]
        subcmd: YtDlpCmd,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum CrawlScopeArg {
    /// The start page's directory, e.g. /en/latest/
    Prefix,
    /// The whole host
    Host,
}

impl From<CrawlScopeArg> for CrawlScope {
    fn from(a: CrawlScopeArg) -> Self {
        match a {
            CrawlScopeArg::Prefix => CrawlScope::Prefix,
            CrawlScopeArg::Host => CrawlScope::Host,
        }
    }
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum ExportFormatArg {
    Html,
    Markdown,
}

impl From<ExportFormatArg> for ExportFormat {
    fn from(a: ExportFormatArg) -> Self {
        match a {
            ExportFormatArg::Html => ExportFormat::Html,
            ExportFormatArg::Markdown => ExportFormat::Markdown,
        }
    }
}

#[derive(Subcommand, Debug)]
enum TransferCmd {
    /// Export the whole archive to an archivr-store ZIP
    Export {
        /// Directory to write the bundle into
        #[arg(short, long, default_value = ".")]
        output_dir: String,
    },
    /// Import an archivr-store ZIP into this archive
    Import {
        /// Bundle ZIP path
        bundle: String,
        /// Keep original entry/collection dates or stamp the import time
        #[arg(long, value_enum, default_value_t = DatePolicyArg::Preserve)]
        dates: DatePolicyArg,
        /// Recreate source collections or merge them by slug
        #[arg(long, value_enum, default_value_t = CollectionPolicyArg::New)]
        collections: CollectionPolicyArg,
        /// Merge tags by path or skip tags
        #[arg(long, value_enum, default_value_t = TagPolicyArg::Merge)]
        tags: TagPolicyArg,
        /// Preserve source visibility or force imported entries private
        #[arg(long, value_enum, default_value_t = VisibilityPolicyArg::Preserve)]
        visibility: VisibilityPolicyArg,
        /// Preserve source entry UIDs (skipping existing) or assign new ones
        #[arg(long, value_enum, default_value_t = IdPolicyArg::Preserve)]
        ids: IdPolicyArg,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum DatePolicyArg {
    Preserve,
    Now,
}

impl From<DatePolicyArg> for DatePolicy {
    fn from(value: DatePolicyArg) -> Self {
        match value {
            DatePolicyArg::Preserve => Self::Preserve,
            DatePolicyArg::Now => Self::Now,
        }
    }
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum CollectionPolicyArg {
    New,
    Merge,
}

impl From<CollectionPolicyArg> for CollectionPolicy {
    fn from(value: CollectionPolicyArg) -> Self {
        match value {
            CollectionPolicyArg::New => Self::New,
            CollectionPolicyArg::Merge => Self::Merge,
        }
    }
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum TagPolicyArg {
    Merge,
    Skip,
}

impl From<TagPolicyArg> for TagPolicy {
    fn from(value: TagPolicyArg) -> Self {
        match value {
            TagPolicyArg::Merge => Self::Merge,
            TagPolicyArg::Skip => Self::Skip,
        }
    }
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum VisibilityPolicyArg {
    Preserve,
    Private,
}

impl From<VisibilityPolicyArg> for VisibilityPolicy {
    fn from(value: VisibilityPolicyArg) -> Self {
        match value {
            VisibilityPolicyArg::Preserve => Self::Preserve,
            VisibilityPolicyArg::Private => Self::Private,
        }
    }
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum IdPolicyArg {
    Preserve,
    New,
}

impl From<IdPolicyArg> for IdPolicy {
    fn from(value: IdPolicyArg) -> Self {
        match value {
            IdPolicyArg::Preserve => Self::Preserve,
            IdPolicyArg::New => Self::New,
        }
    }
}

#[derive(Subcommand, Debug)]
enum YtDlpCmd {
    /// Download the latest yt-dlp zipapp and Deno into archivr's state directory
    Update {
        /// Install this exact yt-dlp release tag instead of the latest (e.g. 2026.09.15);
        /// applies to yt-dlp only — Deno always installs the latest release
        #[arg(long)]
        version: Option<String>,
    },
    /// Show every yt-dlp and JS runtime candidate, its version, and which one wins
    Status,
}

fn main() -> Result<()> {
    let args = Args::parse();

    match args.command {
        Command::Storage { subcmd } => storage_cmd::run(subcmd, args.archive.as_deref()),
        Command::Archive {
            ref path,
            ref purpose,
            no_subtitles,
            ref auto_title_providers,
            crawl,
            crawl_depth,
            crawl_max_pages,
            crawl_scope,
            ignore_robots,
            crawl_no_files,
            crawl_max_file_mib,
            external_links,
            crawl_max_pages_per_external_host,
        } => {
            // Validated before capturing so a typo fails fast instead of after the download.
            let title_kinds = auto_title_kinds(auto_title_providers.as_deref())?;
            let note = archivr_core::entry_note::normalize(purpose.as_deref())?;
            let crawl_options = if crawl {
                if let Err(message) =
                    crawl::check_crawl_limits(crawl_depth, crawl_max_pages, crawl_max_file_mib)
                {
                    eprintln!("{message}");
                    process::exit(2);
                }
                if !locator_supports_crawl(path) {
                    eprintln!("Crawling is only supported for web page URLs.");
                    process::exit(2);
                }
                Some(CrawlOptions {
                    max_depth: crawl_depth,
                    max_pages: crawl_max_pages,
                    scope: crawl_scope.into(),
                    respect_robots: !ignore_robots,
                    include_files: !crawl_no_files,
                    max_file_mib: crawl_max_file_mib,
                    external_mode: external_links,
                    max_pages_per_external_host: crawl_max_pages_per_external_host,
                    classify_external: false,
                })
            } else {
                None
            };
            let archive_path = find_cli_archive(args.archive.as_deref())?;
            let archive_paths = archive::read_archive_paths(&archive_path)?;
            archivr_core::ingest::migrate_raw_tweets_v1(&archive_paths)?;
            let config = CaptureConfig {
                download_subtitles: !no_subtitles,
                crawl: crawl_options,
                note,
                ..CaptureConfig::default()
            };
            let reader = blob_reader(&archive_paths)?;
            // Crawls run as durable slices until terminal (core `crawl::perform_crawl`).
            let result = archivr_core::capture::perform_capture(
                &archive_paths,
                reader.as_ref(),
                path,
                None,
                None,
                &config,
            )?;
            println!("Archived: run {}", result.run_uid);
            if crawl {
                println!("Crawl: {} entries archived", result.completed_child_count);
            }
            if !title_kinds.is_empty() {
                auto_title_threads(
                    &archive_paths,
                    reader.as_ref(),
                    &result.run_uid,
                    &title_kinds,
                );
            }
            Ok(())
        }

        Command::Init {
            path: ref archive_path_string,
            store_path: ref store_path_string,
            name: ref archive_name,
            force_with_info_removal,
        } => {
            let archive_parent = Path::new(&archive_path_string);
            let store_path = if Path::new(&store_path_string).is_relative() {
                env::current_dir()
                    .context("failed to read current working directory")?
                    .join(store_path_string)
            } else {
                Path::new(store_path_string).to_path_buf()
            };

            let paths = archive::initialize_archive(
                archive_parent,
                &store_path,
                archive_name,
                force_with_info_removal,
            )?;

            println!(
                "Initialized empty archive in {}",
                paths.archive_path.display()
            );

            Ok(())
        }

        Command::Export {
            entries,
            format,
            separate,
            no_credit,
            output_dir,
        } => {
            let archive_path = find_cli_archive(args.archive.as_deref())?;
            let paths = archive::read_archive_paths(&archive_path)?;
            let options = ExportOptions {
                format: ExportFormat::from(format),
                layout: if separate {
                    ExportLayout::Separate
                } else {
                    ExportLayout::Together
                },
                include_credit: !no_credit,
                caller_bits: u32::MAX,
            };
            let dest = std::path::Path::new(&output_dir);
            let reader = blob_reader(&paths)?;
            let export_file = export::export_entries(&paths, reader.as_ref(), &entries, &options)?;
            let dest_path = export_file.persist_into(dest)?;
            println!("Exported: {}", dest_path.display());
            Ok(())
        }

        Command::Transfer { subcmd } => match subcmd {
            TransferCmd::Export { output_dir } => {
                let archive_path = find_cli_archive(args.archive.as_deref())?;
                let paths = archive::read_archive_paths(&archive_path)?;
                let reader = blob_reader(&paths)?;
                let export_file = store_transfer::export_store(&paths, reader.as_ref())?;
                let dest_path = export_file.persist_into(Path::new(&output_dir))?;
                println!("Exported store: {}", dest_path.display());
                Ok(())
            }
            TransferCmd::Import {
                bundle,
                dates,
                collections,
                tags,
                visibility,
                ids,
            } => {
                let archive_path = find_cli_archive(args.archive.as_deref())?;
                let paths = archive::read_archive_paths(&archive_path)?;
                let options = ImportOptions {
                    dates: dates.into(),
                    collections: collections.into(),
                    tags: tags.into(),
                    visibility: visibility.into(),
                    ids: ids.into(),
                };
                let report = store_transfer::import_store(&paths, Path::new(&bundle), &options)?;
                println!(
                    "Imported {} entries ({} skipped), {} artifacts, {} blobs ({} reused), {} summaries",
                    report.entries_imported,
                    report.entries_skipped,
                    report.artifacts_imported,
                    report.blobs_imported,
                    report.blobs_reused,
                    report.summaries_imported
                );
                for warning in &report.warnings {
                    eprintln!("warn: {warning}");
                }
                Ok(())
            }
        },

        Command::YtDlp { subcmd } => match subcmd {
            YtDlpCmd::Update { version } => yt_dlp_update(version.as_deref()),
            YtDlpCmd::Status => yt_dlp_status(),
        },
    }
}

fn parse_external_links(raw: &str) -> std::result::Result<crawl::ExternalMode, String> {
    match raw {
        "off" => Ok(crawl::ExternalMode::Off),
        "preapprove-all" => Ok(crawl::ExternalMode::PreapproveAll),
        "prompt" => Err(
            "prompt mode requires the web UI or MCP; the local CLI supports off or preapprove-all"
                .into(),
        ),
        _ => Err("external links must be off or preapprove-all".into()),
    }
}

fn blob_reader(
    paths: &archive::ArchivePaths,
) -> Result<std::sync::Arc<dyn archivr_core::blob_reader::BlobReader>> {
    let manager = archivr_storage::manager::StorageManager::open(
        &paths.archive_path,
        std::sync::Arc::new(archivr_storage::config::NoAuthDb),
    )?;
    Ok(std::sync::Arc::new(
        archivr_storage::resolver::StorageBlobReader::new(std::sync::Arc::new(manager))?,
    ))
}

fn find_cli_archive(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let path = if path.file_name().is_some_and(|name| name == ".archivr") {
            path.to_path_buf()
        } else {
            path.join(".archivr")
        };
        archive::read_archive_paths(&path)?;
        return Ok(path);
    }
    archive::find_archive_path()?.context("Not in an archive. Use 'archivr init' to create one.")
}

/// Ordered auto-title providers: `--auto-title-providers` if given, else
/// `ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS`; empty (the default) turns the feature off.
fn auto_title_kinds(flag: Option<&str>) -> Result<Vec<String>> {
    let (raw, source) = match flag {
        Some(raw) => (raw.to_string(), "--auto-title-providers"),
        None => (
            env::var(thread_title::AUTO_TITLE_PROVIDERS_ENV).unwrap_or_default(),
            thread_title::AUTO_TITLE_PROVIDERS_ENV,
        ),
    };
    thread_title::parse_title_provider_kinds(&raw).with_context(|| format!("invalid {source}"))
}

/// Titles the X threads the capture run created (shared core code, same as the server). Every
/// failure keeps the capture title and only warns: the capture itself already succeeded.
fn auto_title_threads(
    paths: &archive::ArchivePaths,
    reader: &dyn archivr_core::blob_reader::BlobReader,
    run_uid: &str,
    kinds: &[String],
) {
    let providers = thread_title::title_providers_from_env(kinds, |_| None, None);
    match thread_title::auto_title_run_threads(paths, reader, run_uid, &providers) {
        Ok(outcomes) => {
            for outcome in outcomes {
                if let thread_title::AutoTitleOutcome::Titled {
                    title, provider, ..
                } = outcome
                {
                    println!("Titled: {title} ({provider})");
                }
            }
        }
        Err(e) => eprintln!("warn: auto thread title for run {run_uid}: {e:#}"),
    }
}

/// Formats one `status` row: `role\tlocation\tversion\tchosen`. Missing candidates and
/// unknown versions show an em dash.
fn format_status_row(
    role: &str,
    location: Option<&str>,
    version: Option<&str>,
    chosen: bool,
) -> String {
    match location {
        Some(loc) => {
            let version = version.unwrap_or("—");
            let star = if chosen { "*" } else { "" };
            format!("{role}\t{loc}\t{version}\t{star}")
        }
        None => format!("{role}\t—\t—\t"),
    }
}

/// Renders one candidate row; an invalid override or a candidate whose `--version`
/// probe fails shows its reason in the version column.
fn candidate_row(c: &ToolCandidate) -> String {
    match &c.invalid {
        Some(reason) => format_status_row(
            c.label,
            c.path.as_deref(),
            Some(&format!("invalid: {reason}")),
            c.chosen,
        ),
        None => format_status_row(c.label, c.path.as_deref(), c.version.as_deref(), c.chosen),
    }
}

fn yt_dlp_status() -> Result<()> {
    let s = tools_status();

    println!("role\tpath\tversion\tchosen");
    for c in &s.yt_dlp {
        println!("{}", candidate_row(c));
    }
    if let Some(target) = s.yt_dlp_target.as_deref().filter(|_| !s.yt_dlp_installed) {
        println!("\nNo state-dir install yet; `archivr yt-dlp update` would write to {target}");
    }

    println!("\nJS runtime (passed to yt-dlp as --js-runtimes)");
    println!("role\tpath\tversion\tchosen");
    for c in &s.js_runtime {
        println!("{}", candidate_row(c));
    }
    if s.js_runtime_chosen.is_none() {
        println!(
            "\nNo JS runtime resolved — YouTube downloads may fail with HTTP 403; run `archivr yt-dlp update`"
        );
    }
    if let Some(slot) = s.deno_target.as_deref().filter(|_| !s.deno_installed) {
        println!("\nNo state-dir deno yet; `archivr yt-dlp update` would write to {slot}");
    }
    Ok(())
}

/// Installs yt-dlp and Deno independently: a Deno failure never blocks the yt-dlp
/// update (and vice versa). Both outcomes are reported; any failure exits non-zero.
fn yt_dlp_update(requested_version: Option<&str>) -> Result<()> {
    let report = update_tools(
        requested_version,
        concat!("archivr-cli/", env!("CARGO_PKG_VERSION")),
        false,
        &mut |l| println!("{l}"),
    )?;

    println!("\nSummary:");
    match &report.yt_dlp {
        Ok(_) => println!("  yt-dlp: ok"),
        Err(e) => println!("  yt-dlp: FAILED: {e:#}"),
    }
    match &report.deno {
        Ok(msg) => println!("  deno: {msg}"),
        Err(e) => println!("  deno: FAILED: {e:#}"),
    }

    let failed = report.failed_components();
    if !failed.is_empty() {
        bail!("update failed for: {}", failed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Args, Command, candidate_row, crawl, format_status_row};
    use archivr_core::downloader::ytdlp::{
        YT_DLP_FORCE_ENV, forced_yt_dlp, probe_version, resolve_yt_dlp_uncached,
    };
    use archivr_core::downloader::ytdlp_tools::ToolCandidate;
    use clap::Parser;
    use std::path::Path;

    /// Writes an executable script to `path` (callers must use a fresh path each time), then
    /// waits until it can be exec'd. A child forked by a parallel test while our write fd was
    /// open keeps a copy of it until that child execs, so our own exec can fail with ETXTBSY
    /// (rust-lang/rust#114554). One exec that isn't ETXTBSY proves no writer is left, and none
    /// can appear later because our fd is already closed.
    #[cfg(unix)]
    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..200 {
            match std::process::Command::new(path).arg("--version").output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                _ => return,
            }
        }
        panic!("{} stayed busy (ETXTBSY)", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn forced_candidate_is_rendered_and_selected() {
        let tmp = tempfile::tempdir().unwrap();
        let forced = tmp.path().join("forced/yt-dlp");
        write_script(&forced, "#!/bin/sh\necho 2020.01.01\n");
        unsafe { std::env::set_var(YT_DLP_FORCE_ENV, &forced) };

        let candidate = forced_yt_dlp();
        assert_eq!(candidate.as_deref(), Some(forced.as_path()));
        let chosen = resolve_yt_dlp_uncached();
        assert_eq!(chosen, forced);
        let version = probe_version(&forced);
        assert_eq!(
            format_status_row(
                "force (ARCHIVR_YT_DLP_FORCE)",
                Some(&forced.display().to_string()),
                version.as_deref(),
                chosen == forced,
            ),
            format!(
                "force (ARCHIVR_YT_DLP_FORCE)\t{}\t2020.01.01\t*",
                forced.display()
            )
        );

        unsafe { std::env::remove_var(YT_DLP_FORCE_ENV) };
    }

    #[test]
    fn missing_candidate_renders_dashes() {
        assert_eq!(
            format_status_row("state-dir", None, Some("2.9.7"), true),
            "state-dir\t—\t—\t"
        );
    }

    #[test]
    fn unknown_version_renders_dash() {
        assert_eq!(
            format_status_row("path (deno)", Some("/bin/deno"), None, false),
            "path (deno)\t/bin/deno\t—\t"
        );
    }

    #[test]
    fn invalid_override_row_shows_reason_and_is_not_chosen() {
        assert_eq!(
            format_status_row(
                "force (ARCHIVR_JS_RUNTIME)",
                Some("python"),
                Some("invalid: unknown runtime python (expected deno, node, bun or quickjs)"),
                false,
            ),
            "force (ARCHIVR_JS_RUNTIME)\tpython\tinvalid: unknown runtime python \
             (expected deno, node, bun or quickjs)\t"
        );
    }

    #[test]
    fn external_crawl_flags_require_crawl_and_prompt_points_to_remote_review() {
        for flags in [
            vec!["--external-links", "preapprove-all"],
            vec!["--crawl-max-pages-per-external-host", "30"],
        ] {
            let mut args = vec!["archivr", "archive", "https://example.com/"];
            args.extend(flags);
            assert!(Args::try_parse_from(args).is_err());
        }
        let error = Args::try_parse_from([
            "archivr",
            "archive",
            "https://example.com/",
            "--crawl",
            "--external-links",
            "prompt",
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("web UI or MCP"), "{error}");
        let args = Args::try_parse_from([
            "archivr",
            "archive",
            "https://example.com/",
            "--crawl",
            "--external-links",
            "preapprove-all",
            "--crawl-max-pages-per-external-host",
            "0",
        ])
        .unwrap();
        let Command::Archive {
            external_links,
            crawl_max_pages_per_external_host,
            ..
        } = args.command
        else {
            panic!("expected archive command")
        };
        assert_eq!(external_links, crawl::ExternalMode::PreapproveAll);
        assert_eq!(crawl_max_pages_per_external_host, 0);
        assert!(
            Args::try_parse_from([
                "archivr",
                "archive",
                "https://example.com/",
                "--crawl",
                "--crawl-max-pages-per-external-host",
                "1001",
            ])
            .is_err()
        );
    }

    #[test]
    fn candidate_row_renders_invalid_override() {
        let c = ToolCandidate {
            role: "force",
            label: "force (ARCHIVR_JS_RUNTIME)",
            path: Some("python".into()),
            version: None,
            chosen: false,
            invalid: Some("unknown runtime python (expected deno, node, bun or quickjs)".into()),
        };
        assert_eq!(
            candidate_row(&c),
            "force (ARCHIVR_JS_RUNTIME)\tpython\tinvalid: unknown runtime python \
             (expected deno, node, bun or quickjs)\t"
        );
    }
}
