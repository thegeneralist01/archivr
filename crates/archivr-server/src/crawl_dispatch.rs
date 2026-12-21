//! Coalescing crawl scheduler. Only executing slices/classifier batches occupy the two slots;
//! parked crawls retain only an optional RAM browser session.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use archivr_core::{archive, browser_session::BrowserSession, crawl, database, net_guard};
use parking_lot::Mutex;
use rusqlite::OptionalExtension;
use tokio::sync::Notify;

use crate::routes::{AppState, classifier_config, mounted_archive};

type Key = (String, String);
static HUBS: LazyLock<Mutex<HashMap<PathBuf, Arc<Dispatcher>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Serializes count-and-submit across all mounted archives, not just one SQLite connection.
pub(crate) static ADMISSION: Mutex<()> = Mutex::new(());

/// Count and insert under one admission lock, including captures in other archives.
/// Core additionally enforces the limit transactionally for clients sharing one DB.
pub(crate) fn submit(
    state: &AppState,
    archive_id: &str,
    actor: Option<&str>,
    locator: &str,
    options: &crawl::CrawlOptions,
    recipe: &crawl::CaptureRecipe,
    needs_session: bool,
) -> Result<Option<String>, crate::routes::ApiError> {
    let _admission = ADMISSION.lock();
    if options.external_mode != crawl::ExternalMode::Off {
        let mut count = 0_i64;
        for archive in &state.registry.archives {
            let conn = database::open_or_initialize(&archive.archive_path)?;
            count += conn.query_row(
                "SELECT COUNT(*) FROM capture_jobs j JOIN crawl_sessions s ON s.job_uid = j.job_uid
                 WHERE j.created_by IS ?1 AND s.external_mode <> 'off'
                 AND j.crawl_state IN ('awaiting_review','paused_restart','submitted','crawling','cooling_down')",
                [actor], |row| row.get::<_, i64>(0),
            )?;
        }
        if count >= 10 {
            return Ok(None);
        }
    }
    let mounted = mounted_archive(state, archive_id)?;
    let conn = database::open_or_initialize(&mounted.archive_path)?;
    let job_uid = format!("job_{}", uuid::Uuid::new_v4().simple());
    match crawl::submit_crawl(
        &conn,
        &crawl::CrawlSubmission {
            job_uid: &job_uid,
            archive_id: Some(archive_id),
            created_by: actor,
            locator,
            options,
            recipe,
            requires_browser_session: needs_session,
        },
    ) {
        Ok(()) => {
            // Clients show `notes_json.locator` on in-progress rows, as for every capture.
            database::merge_capture_job_notes(
                &conn,
                &job_uid,
                &serde_json::json!({ "locator": locator }),
            )?;
            Ok(Some(job_uid))
        }
        // Another process (e.g. a second server on the same archive) won the race.
        Err(error)
            if error
                .downcast_ref::<crawl::TooManyWaitingCrawls>()
                .is_some() =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Default)]
struct Queue {
    ready: HashMap<Key, (AppState, Instant)>,
    active: HashSet<Key>,
    sessions: HashMap<Key, Arc<BrowserSession>>,
    manual: HashMap<Key, usize>,
    scheduling: bool,
}
#[derive(Default)]
struct Dispatcher {
    queue: Mutex<Queue>,
    changed: Notify,
}

fn dispatcher(state: &AppState) -> Arc<Dispatcher> {
    HUBS.lock()
        .entry(state.auth_db_path.as_ref().clone())
        .or_default()
        .clone()
}

pub(crate) fn supply_session(
    state: &AppState,
    archive_id: &str,
    job_uid: &str,
    session: BrowserSession,
) {
    dispatcher(state).queue.lock().sessions.insert(
        (archive_id.to_owned(), job_uid.to_owned()),
        Arc::new(session),
    );
}

pub(crate) fn forget_session(state: &AppState, archive_id: &str, job_uid: &str) {
    dispatcher(state)
        .queue
        .lock()
        .sessions
        .remove(&(archive_id.to_owned(), job_uid.to_owned()));
}

pub(crate) fn enqueue(state: &AppState, archive_id: &str, job_uid: &str) {
    schedule(
        state,
        (archive_id.to_owned(), job_uid.to_owned()),
        Instant::now(),
        0,
    );
}

pub(crate) fn classify(state: &AppState, archive_id: &str, job_uid: &str, limit: usize) {
    schedule(
        state,
        (archive_id.to_owned(), job_uid.to_owned()),
        Instant::now(),
        limit,
    );
}

fn schedule(state: &AppState, key: Key, at: Instant, manual: usize) {
    let hub = dispatcher(state);
    let start = {
        let mut queue = hub.queue.lock();
        if manual > 0 {
            // No crawl can classify more than 40 calls × 25 candidates. Coalesce pending
            // requests rather than allocating a task or queue item for each HTTP retry.
            let count = queue.manual.entry(key.clone()).or_default();
            *count = count.saturating_add(manual).min(1000);
        }
        queue
            .ready
            .entry(key)
            .and_modify(|(_, due)| *due = (*due).min(at))
            .or_insert_with(|| (state.clone(), at));
        if queue.scheduling {
            false
        } else {
            queue.scheduling = true;
            true
        }
    };
    if start {
        let runner = hub.clone();
        tokio::spawn(async move { runner.run().await });
    }
    hub.changed.notify_one();
}

impl Dispatcher {
    async fn run(self: Arc<Self>) {
        loop {
            let notified = self.changed.notified();
            let (work, next) = {
                let mut queue = self.queue.lock();
                let mut work = Vec::new();
                let now = Instant::now();
                while queue.active.len() < 2 {
                    let key = queue
                        .ready
                        .iter()
                        .filter(|(key, (_, due))| !queue.active.contains(*key) && *due <= now)
                        .min_by_key(|(_, (_, due))| *due)
                        .map(|(key, _)| key.clone());
                    let Some(key) = key else { break };
                    let (state, _) = queue.ready.remove(&key).expect("selected queued crawl");
                    let session = queue.sessions.get(&key).cloned();
                    let manual = queue.manual.remove(&key).unwrap_or_default();
                    queue.active.insert(key.clone());
                    work.push((key, state, session, manual));
                }
                if queue.active.is_empty() && queue.ready.is_empty() {
                    queue.scheduling = false;
                    return;
                }
                let next = if queue.active.len() < 2 {
                    queue
                        .ready
                        .iter()
                        .filter(|(key, _)| !queue.active.contains(*key))
                        .map(|(_, (_, due))| *due)
                        .min()
                } else {
                    None
                };
                (work, next)
            };
            for (key, state, session, manual) in work {
                let hub = self.clone();
                tokio::spawn(async move {
                    let task_state = state.clone();
                    let task_key = key.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        execute(&task_state, &task_key, session.as_deref(), manual)
                    })
                    .await;
                    let mut queue = hub.queue.lock();
                    queue.active.remove(&key);
                    match result {
                        Ok(Ok(outcome)) => {
                            let due = match outcome {
                                crawl::SliceOutcome::Continue => Some(Instant::now()),
                                crawl::SliceOutcome::CoolingDown { wake_at_unix_ms } => {
                                    let millis = (wake_at_unix_ms - unix_ms()).max(0) as u64;
                                    Some(Instant::now() + Duration::from_millis(millis))
                                }
                                crawl::SliceOutcome::Completed
                                | crawl::SliceOutcome::Cancelled
                                | crawl::SliceOutcome::Failed(_) => {
                                    queue.sessions.remove(&key);
                                    queue.manual.remove(&key);
                                    queue.ready.remove(&key);
                                    None
                                }
                                _ => None,
                            };
                            if let Some(due) = due {
                                queue
                                    .ready
                                    .entry(key)
                                    .and_modify(|(_, old)| *old = (*old).min(due))
                                    .or_insert((state, due));
                            }
                        }
                        error => {
                            eprintln!("warn: crawl slice {}: {error:?}", key.1);
                            // A transient DB/task failure must not strand a durable submission.
                            // The recovery watcher also reclaims expired leases after a crash.
                            queue
                                .ready
                                .entry(key)
                                .or_insert((state, Instant::now() + Duration::from_secs(20)));
                        }
                    }
                    drop(queue);
                    hub.changed.notify_one();
                });
            }
            match next {
                Some(at) => tokio::select! {
                    _ = notified => {},
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(at)) => {},
                },
                None => notified.await,
            }
        }
    }
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn execute(
    state: &AppState,
    key: &Key,
    session: Option<&BrowserSession>,
    manual: usize,
) -> anyhow::Result<crawl::SliceOutcome> {
    let mounted = mounted_archive(state, &key.0).map_err(|error| anyhow::anyhow!(error.message))?;
    let paths = archive::read_archive_paths(&mounted.archive_path)?;
    let conn = database::open_or_initialize(&paths.archive_path)?;
    if archive::get_capture_job(&conn, &key.1)?
        .is_some_and(|job| job.status != "pending" && job.status != "running")
    {
        return Ok(crawl::SliceOutcome::Completed);
    }
    // A finished crawl whose root (and so its session) was deleted has nothing left to run.
    let Some(seed) = conn
        .query_row(
            "SELECT seed_url FROM crawl_sessions WHERE job_uid = ?1",
            [&key.1],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(crawl::SliceOutcome::Completed);
    };
    let egress = net_guard::EgressPolicy::from_env_and_seed(&reqwest::Url::parse(&seed)?)?;
    // Re-read settings and credentials for every slice, including after a long review pause.
    let auth = database::open_auth_db(&state.auth_db_path)?;
    let cookie_rules = database::list_cookie_rules(&auth)?;
    let settings = database::get_instance_settings(&auth)?;
    let reader = archivr_storage::resolver::StorageBlobReader::new(state.storage.manager(&key.0)?)?;
    let outcome = crawl::run_slice(
        &paths,
        &reader,
        &key.1,
        &crawl::SliceDeps {
            cookie_rules: &cookie_rules,
            browser_session: session,
            egress: &egress,
        },
    )?;
    // run_slice has released its lease on every return path, so classification never runs
    // inside a crawl lease. A manual request still runs when another worker held the lease;
    // the classifier holds no transaction across provider calls.
    let terminal = matches!(
        outcome,
        crawl::SliceOutcome::Completed
            | crawl::SliceOutcome::Cancelled
            | crawl::SliceOutcome::Failed(_)
    );
    let unclaimed = matches!(
        outcome,
        crawl::SliceOutcome::NotClaimed | crawl::SliceOutcome::LeaseLost
    );
    if !terminal
        && (manual > 0 || !unclaimed)
        && let Some(config) = classifier_config(&settings)
    {
        let report = if manual > 0 {
            crawl::classify::run_llm_batch(&conn, &key.1, &config, manual)
        } else {
            crawl::classify::run_llm_auto_batch(&conn, &key.1, &config)
        };
        // Suggestions are advisory: a classifier failure must not lose the slice outcome.
        if let Err(error) = report {
            eprintln!("warn: crawl classifier for job {}: {error:#}", key.1);
        }
    }
    if let Some(coordinator) = state.storage.coordinator(&key.0) {
        coordinator.wake();
    }
    Ok(outcome)
}

/// Re-arm persisted cooldowns and reclaim expired execution leases even without a
/// process restart. Waiting and session-paused jobs intentionally do not dispatch.
pub(crate) fn start_recovery(state: AppState) {
    tokio::spawn(async move {
        loop {
            let scan_state = state.clone();
            let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Key>> {
                let mut ready = Vec::new();
                for mounted in &scan_state.registry.archives {
                    let conn = database::open_or_initialize(&mounted.archive_path)?;
                    let mut statement = conn.prepare(
                        "SELECT j.job_uid FROM capture_jobs j JOIN crawl_sessions s ON s.job_uid = j.job_uid
                         WHERE j.status IN ('pending','running')
                         AND (j.crawl_state IN ('submitted','crawling','finalizing')
                              OR (j.crawl_state = 'cooling_down' AND s.next_wakeup_at <= ?1))
                         AND (j.worker_lease_id IS NULL OR j.lease_expires_at <= ?1)",
                    )?;
                    for row in statement.query_map([unix_ms()], |row| row.get::<_, String>(0))? {
                        ready.push((mounted.id.clone(), row?));
                    }
                }
                Ok(ready)
            }).await;
            match result {
                Ok(Ok(jobs)) => {
                    for (archive, job) in jobs {
                        enqueue(&state, &archive, &job);
                    }
                }
                error => eprintln!("warn: crawl recovery scan failed: {error:?}"),
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    });
}
