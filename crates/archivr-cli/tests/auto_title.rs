//! Runs the real `archivr` binary against a fresh archive with a fake tweet scraper and fake
//! summary-provider CLIs, so `archivr archive`'s opt-in automatic thread titles are exercised
//! end to end without network access. Each command gets its own environment (no process-wide
//! env mutation).
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SCRAPER: &str = r#"tweet_id=""
output_dir=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --tweet-ids) tweet_id="$2"; shift 2 ;;
    --output-dir) output_dir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$output_dir"
printf '{"id":"%s","full_text":"1/ Migrating my home server to NixOS.","author":{"screen_name":"alice"}}\n' "$tweet_id" > "$output_dir/tweet-$tweet_id.json"
"#;

struct Fixture {
    dir: tempfile::TempDir,
    calls: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
}

/// Writes an executable stub whose `--version` probe is a no-op, then waits out ETXTBSY
/// (a child forked by a parallel test may still hold our write fd, rust-lang/rust#114554).
fn write_stub(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        path,
        format!("#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n{body}"),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        match Command::new(path).arg("--version").output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => return,
        }
    }
    panic!("{} stayed busy", path.display());
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls.log");
        std::fs::write(dir.path().join("scraper.sh"), SCRAPER).unwrap();
        std::fs::write(dir.path().join("creds.txt"), "auth_token=x;ct0=y").unwrap();
        let claude = dir.path().join("fake-claude");
        write_stub(
            &claude,
            &format!(
                "cat >/dev/null\necho claude >> '{}'\nprintf '%s\\n' 'Migrating a home server to NixOS'\n",
                calls.display()
            ),
        );
        let codex = dir.path().join("fake-codex");
        write_stub(
            &codex,
            &format!(
                "cat >/dev/null\necho codex >> '{}'\necho 'codex down' >&2\nexit 1\n",
                calls.display()
            ),
        );
        let fixture = Self {
            dir,
            calls,
            claude,
            codex,
        };
        let init = fixture.archivr(&["init", "--name", "cli-test", "."], &[]);
        assert!(
            init.status.success(),
            "init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        fixture
    }

    /// Runs `archivr` in the archive directory with a clean provider environment plus `env`.
    fn archivr(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let root = self.dir.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_archivr"));
        cmd.current_dir(root)
            .args(args)
            .env("ARCHIVR_TWEET_PYTHON", "/bin/sh")
            .env("ARCHIVR_TWEET_SCRAPER", root.join("scraper.sh"))
            .env("ARCHIVR_TWITTER_CREDENTIALS_FILE", root.join("creds.txt"))
            .env("ARCHIVR_CLAUDE_CLI", &self.claude)
            .env("ARCHIVR_CODEX_CLI", &self.codex);
        for var in [
            "ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS",
            "ARCHIVR_ANTHROPIC_API_KEY",
            "ARCHIVR_OPENAI_API_KEY",
            "ARCHIVR_CLAUDE_TITLE_MODEL",
            "ARCHIVR_CODEX_TITLE_MODEL",
        ] {
            cmd.env_remove(var);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    /// Captures `x:thread:<id>` and returns (output, title of that thread entry or None).
    fn capture(&self, id: &str, args: &[&str], env: &[(&str, &str)]) -> (Output, Option<String>) {
        std::fs::remove_file(&self.calls).ok();
        let locator = format!("x:thread:{id}");
        let mut full = vec!["archive", locator.as_str()];
        full.extend_from_slice(args);
        let out = self.archivr(&full, env);
        (out, self.thread_title(id))
    }

    fn thread_title(&self, id: &str) -> Option<String> {
        let conn =
            rusqlite::Connection::open(self.dir.path().join(".archivr/archivr.sqlite")).unwrap();
        conn.query_row(
            "SELECT title FROM archived_entries WHERE entity_kind = 'tweet_thread' AND json_extract(source_metadata_json, '$.tweet_id') = ?1",
            [id],
            |r| r.get(0),
        )
        .ok()
    }

    /// Provider calls in order, collapsing a provider's own retry (codex's positional fallback).
    fn calls(&self) -> Vec<String> {
        let mut calls: Vec<String> = std::fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        calls.dedup();
        calls
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn archive_keeps_generic_thread_title_by_default() {
    let f = Fixture::new();
    let (out, title) = f.capture("1001", &[], &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(title.as_deref(), Some("Thread by @alice"));
    assert!(
        !text(&out.stdout).contains("Titled:"),
        "{}",
        text(&out.stdout)
    );
    assert!(
        f.calls().is_empty(),
        "providers must not run when off: {:?}",
        f.calls()
    );

    // An empty flag overrides an enabling env var.
    let (out, title) = f.capture(
        "1002",
        &["--auto-title-providers", ""],
        &[("ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS", "claude_cli")],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(title.as_deref(), Some("Thread by @alice"));
    assert!(f.calls().is_empty());
}

#[test]
fn archive_titles_threads_with_first_working_provider_in_order() {
    let f = Fixture::new();
    let (first, _) = f.capture("2001", &[], &[]);
    assert!(first.status.success());

    // Env var: codex fails, anthropic has no key (skipped without a call), claude succeeds.
    let (out, title) = f.capture(
        "2002",
        &[],
        &[(
            "ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS",
            "codex_cli,anthropic_http,claude_cli",
        )],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let expected = "Thread about Migrating a home server to NixOS — @alice";
    assert_eq!(title.as_deref(), Some(expected));
    assert_eq!(f.calls(), ["codex", "claude"]);
    assert!(
        text(&out.stdout).contains(&format!("Titled: {expected} (claude_cli)")),
        "{}",
        text(&out.stdout)
    );

    // The flag wins over the env var and its order is respected: claude first, codex never runs.
    let (out, title) = f.capture(
        "2003",
        &["--auto-title-providers", "claude_cli,codex_cli"],
        &[("ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS", "codex_cli")],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(title.as_deref(), Some(expected));
    assert_eq!(f.calls(), ["claude"]);

    // The thread archived before opting in is never retitled.
    assert_eq!(f.thread_title("2001").as_deref(), Some("Thread by @alice"));
}

#[test]
fn archive_keeps_generic_title_when_every_provider_fails() {
    let f = Fixture::new();
    let (out, title) = f.capture(
        "3001",
        &["--auto-title-providers", "codex_cli,anthropic_http"],
        &[],
    );
    assert!(
        out.status.success(),
        "capture must still succeed: {}",
        text(&out.stderr)
    );
    assert_eq!(title.as_deref(), Some("Thread by @alice"));
    assert_eq!(f.calls(), ["codex"]);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("kept capture title: every title provider failed"),
        "{stderr}"
    );
    assert!(stderr.contains("anthropic_http: unavailable"), "{stderr}");
}

#[test]
fn archive_rejects_invalid_provider_lists_before_capturing() {
    let f = Fixture::new();
    for (args, env, needle) in [
        (
            vec!["--auto-title-providers", "claude_cli,gemini"],
            vec![],
            "unknown summary provider \"gemini\"",
        ),
        (
            vec![],
            vec![(
                "ARCHIVR_AUTO_THREAD_TITLE_PROVIDERS",
                "claude_cli,claude_cli",
            )],
            "more than once",
        ),
    ] {
        let (out, title) = f.capture("4001", &args, &env);
        assert!(!out.status.success());
        let stderr = text(&out.stderr);
        assert!(stderr.contains(needle), "{stderr}");
        assert_eq!(title, None, "nothing may be archived");
    }
}

#[test]
fn archive_leaves_non_thread_captures_alone() {
    let f = Fixture::new();
    // A single tweet (not a thread) keeps its normal capture title and calls no provider.
    std::fs::remove_file(&f.calls).ok();
    let out = f.archivr(
        &["archive", "x:5001", "--auto-title-providers", "claude_cli"],
        &[],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(f.calls().is_empty());
    let conn = rusqlite::Connection::open(f.dir.path().join(".archivr/archivr.sqlite")).unwrap();
    let (kind, title): (String, String) = conn
        .query_row("SELECT entity_kind, title FROM archived_entries", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(kind, "tweet");
    assert!(
        title.ends_with("— @alice") && !title.starts_with("Thread about"),
        "{title}"
    );
}
