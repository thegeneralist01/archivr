//! Small, lazy pools for request metadata queries. All SQLite work and connection
//! creation happen on blocking workers; a lease cannot escape the synchronous callback.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use archivr_core::database;
use parking_lot::Mutex;
use rusqlite::Connection;
use tokio::sync::Semaphore;

use crate::routes::ApiError;

const CONNECTIONS_PER_DATABASE: usize = 4;

type PoolKey = (PathBuf, bool);

#[derive(Default)]
pub(crate) struct DatabasePools {
    pools: Mutex<HashMap<PoolKey, Arc<Pool>>>,
}

struct Pool {
    path: PathBuf,
    auth: bool,
    slots: Arc<Semaphore>,
    idle: Mutex<Vec<Connection>>,
}

struct Lease {
    pool: Arc<Pool>,
    conn: Option<Connection>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take()
            && conn.is_autocommit()
        {
            self.pool.idle.lock().push(conn);
        }
        // Discard a connection left in a transaction (including on panic).
    }
}

impl DatabasePools {
    pub(crate) async fn archive<T: Send + 'static>(
        &self,
        path: PathBuf,
        query: impl FnOnce(&Connection) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        self.query(path, false, query).await
    }

    pub(crate) async fn auth<T: Send + 'static>(
        &self,
        path: PathBuf,
        query: impl FnOnce(&Connection) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        self.query(path, true, query).await
    }

    async fn query<T: Send + 'static>(
        &self,
        path: PathBuf,
        auth: bool,
        query: impl FnOnce(&Connection) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        // Paths come only from the mounted registry or the instance auth path.
        let pool = self
            .pools
            .lock()
            .entry((path.clone(), auth))
            .or_insert_with(|| {
                Arc::new(Pool {
                    path,
                    auth,
                    slots: Arc::new(Semaphore::new(CONNECTIONS_PER_DATABASE)),
                    idle: Mutex::new(Vec::new()),
                })
            })
            .clone();
        let permit = pool
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(anyhow::Error::from)?;
        tokio::task::spawn_blocking(move || {
            // Keep capacity reserved even if the request future is cancelled.
            let _permit = permit;
            let idle = pool.idle.lock().pop();
            let conn = match idle {
                Some(conn) => conn,
                None if pool.auth => database::open_auth_db(&pool.path)?,
                None => database::open_or_initialize(&pool.path)?,
            };
            let lease = Lease {
                pool,
                conn: Some(conn),
            };
            query(lease.conn.as_ref().unwrap())
        })
        .await
        .map_err(anyhow::Error::from)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queries_release_transactions_before_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let pools = DatabasePools::default();
        pools
            .archive(path.clone(), |conn| {
                conn.execute_batch(
                    "BEGIN IMMEDIATE; INSERT INTO users
                (user_uid,username,password_hash,status,role,created_at)
                VALUES('uncommitted','uncommitted','hash','active','user','now');",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let users = pools
            .archive(path, |conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get::<_, i64>(0))?)
            })
            .await
            .unwrap();
        assert_eq!(users, 0, "unfinished work cannot leak to the next request");
    }

    #[tokio::test]
    async fn concurrent_queries_respect_connection_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let pools = Arc::new(DatabasePools::default());
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (started, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = Vec::new();
        for _ in 0..CONNECTIONS_PER_DATABASE * 2 {
            let pools = pools.clone();
            let path = dir.path().to_path_buf();
            let (gate, active, peak, started) =
                (gate.clone(), active.clone(), peak.clone(), started.clone());
            tasks.push(tokio::spawn(async move {
                pools
                    .archive(path, move |conn| {
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(current, Ordering::SeqCst);
                        started.send(()).unwrap();
                        let (lock, wake) = &*gate;
                        let guard = lock.lock().unwrap();
                        drop(wake.wait_while(guard, |open| !*open).unwrap());
                        let count = conn
                            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get::<_, i64>(0))?;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(count)
                    })
                    .await
                    .unwrap()
            }));
        }
        for _ in 0..CONNECTIONS_PER_DATABASE {
            receiver.recv().await.unwrap();
        }
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), 0);
        }
        assert!(peak.load(Ordering::SeqCst) <= CONNECTIONS_PER_DATABASE);
    }

    #[tokio::test]
    async fn reuses_connection_and_observes_external_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let pools = DatabasePools::default();
        pools
            .archive(path.clone(), |conn| {
                conn.execute_batch(
                    "CREATE TEMP TABLE reused(value TEXT); INSERT INTO reused VALUES('warm');",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let other = database::open_or_initialize(&path).unwrap();
        database::ensure_default_user(&other).unwrap();
        let (warm, users) = pools
            .archive(path, |conn| {
                Ok((
                    conn.query_row("SELECT value FROM reused", [], |r| r.get::<_, String>(0))?,
                    conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get::<_, i64>(0))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(warm, "warm");
        assert_eq!(users, 1);
    }
}
