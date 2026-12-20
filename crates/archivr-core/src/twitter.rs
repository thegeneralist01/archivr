use anyhow::{Context, Result, bail};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread::{self, JoinHandle},
};

use crate::tweet_trace::{TraceNode, TraceSource};

/// Returns the tweet ID if `id` is non-empty and contains only ASCII digits.
pub fn parse_tweet_id(id: &str) -> Option<String> {
    if !id.is_empty() && id.chars().all(|char| char.is_ascii_digit()) {
        Some(id.to_string())
    } else {
        None
    }
}

/// Long-lived worker client communicating over JSON lines on stdin/stdout with
/// `vendor/twitter/scrape_user_tweet_contents.py --trace-worker`.
pub struct TraceWorkerClient {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    stderr_thread: Option<JoinHandle<String>>,
    finished: bool,
}

impl TraceWorkerClient {
    pub fn spawn(
        python: &OsStr,
        scraper_path: &Path,
        working_dir: &Path,
        output_dir: &Path,
        media_dir: &Path,
        credentials_file: &Path,
    ) -> Result<Self> {
        let mut cmd = Command::new(python);
        cmd.env("PYTHONDONTWRITEBYTECODE", "1")
            .current_dir(working_dir)
            .arg(scraper_path)
            .arg("--trace-worker")
            .arg("--output-dir")
            .arg(output_dir)
            .arg("--media-dir")
            .arg(media_dir)
            .arg("--download-media")
            .arg("--credentials-file")
            .arg(credentials_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn tweet trace worker at {}",
                scraper_path.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .context("tweet trace worker missing stdin pipe")?;
        let stdout = child
            .stdout
            .take()
            .context("tweet trace worker missing stdout pipe")?;
        let stderr = child.stderr.take();
        let stderr_thread = stderr.map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = String::new();
                let _ = pipe.read_to_string(&mut buf);
                buf
            })
        });

        Ok(Self {
            child,
            stdin: Some(BufWriter::new(stdin)),
            stdout: BufReader::new(stdout),
            stderr_thread,
            finished: false,
        })
    }

    fn take_stderr(&mut self) -> String {
        self.stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }

    fn request(&mut self, payload: &serde_json::Value) -> Result<serde_json::Value> {
        let line = serde_json::to_string(payload)?;
        {
            let stdin = self
                .stdin
                .as_mut()
                .context("tweet trace worker stdin already closed")?;
            writeln!(stdin, "{line}").context("failed to write request to tweet trace worker")?;
            stdin
                .flush()
                .context("failed to flush request to tweet trace worker")?;
        }

        let mut response_line = String::new();
        let read_bytes = self
            .stdout
            .read_line(&mut response_line)
            .context("failed to read response from tweet trace worker")?;
        if read_bytes == 0 {
            self.stdin.take();
            let status = self.child.wait().ok();
            let stderr = self.take_stderr();
            self.finished = true;
            let status_desc = status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown status".to_string());
            bail!(
                "Tweet trace worker exited unexpectedly ({status_desc}).\nstderr:\n{}",
                stderr.trim()
            );
        }

        let value: serde_json::Value =
            serde_json::from_str(response_line.trim()).with_context(|| {
                format!(
                    "Invalid JSON from tweet trace worker: {}",
                    response_line.trim()
                )
            })?;
        if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
            bail!("Tweet trace worker error: {err}");
        }
        Ok(value)
    }

    pub fn finish(mut self) -> Result<()> {
        self.stdin.take();
        let status = self
            .child
            .wait()
            .context("failed to wait for tweet trace worker")?;
        let stderr = self.take_stderr();
        self.finished = true;
        if !status.success() {
            bail!(
                "Tweet trace worker failed ({status}).\nstderr:\n{}",
                stderr.trim()
            );
        }
        Ok(())
    }
}

impl Drop for TraceWorkerClient {
    fn drop(&mut self) {
        if !self.finished {
            self.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = self.take_stderr();
        }
    }
}

impl TraceSource for TraceWorkerClient {
    fn fetch_node(&mut self, id: &str) -> Result<Option<TraceNode>> {
        let resp = self.request(&serde_json::json!({ "op": "node", "id": id }))?;
        if resp
            .get("missing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let node_val = resp
            .get("node")
            .context("tweet trace worker response missing 'node'")?;
        let node: TraceNode = serde_json::from_value(node_val.clone())
            .context("invalid node object from tweet trace worker")?;
        Ok(Some(node))
    }

    fn fetch_replies(&mut self, id: &str, author_id: &str) -> Result<Vec<String>> {
        let resp = self.request(&serde_json::json!({
            "op": "replies",
            "id": id,
            "author_id": author_id,
        }))?;
        let ids_val = resp
            .get("ids")
            .context("tweet trace worker response missing 'ids'")?;
        let ids: Vec<String> = serde_json::from_value(ids_val.clone())
            .context("invalid ids array from tweet trace worker")?;
        Ok(ids)
    }
}
