//! Standalone storage administration. No server auth database is opened by the CLI.
use anyhow::{Context, Result, bail};
use archivr_core::{
    database::{placement, storage_ops},
    storage_config::{self, BackendConfig, BackendKindConfig, SecretRef, SftpAuthMethod},
};
use archivr_storage::{
    backup::{self, RestoreOptions},
    blocking::BlockingStorage,
    config::NoAuthDb,
    coordinator::ScrubMode,
    crypto::MasterKey,
    manager::StorageManager,
    workers,
};
use clap::{Args, Subcommand, ValueEnum};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Subcommand)]
pub enum StorageCommand {
    /// Show local disk usage, backend health, sync lag and pending deletions
    Status,
    /// Initialize a directory backend's mount-identity sentinel
    InitDirectory {
        /// Directory or mount point to initialize
        path: PathBuf,
    },
    /// Print an SSH server's host-key fingerprint for explicit pinning
    ProbeHostKey {
        /// SSH server hostname or IP address
        host: String,
        /// SSH port
        #[arg(long, default_value_t = 22)]
        port: u16,
    },
    /// Generate a recovery key and print its non-secret key id
    Keygen {
        /// Write the recovery key to a new owner-readable file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Upload pending blobs, attempting every selected backend
    Sync {
        /// Sync only this backend; otherwise sync all enabled backends
        #[arg(long)]
        backend: Option<String>,
        /// Run the archive's local eviction policy after syncing
        #[arg(long)]
        evict: bool,
    },
    /// Remove policy-eligible local replicas already verified on required remotes
    Evict {
        /// Report eligible blobs without removing files or placement rows
        #[arg(long)]
        dry_run: bool,
    },
    /// Create a consistent database snapshot and upload it to backup targets
    Backup {
        /// Back up only to this backend instead of the configured target list
        #[arg(long)]
        backend: Option<String>,
    },
    /// Restore a remote snapshot into a new directory without copying secrets
    Restore(Box<RestoreArgs>),
    /// Verify local or remote blob integrity and optionally repair damaged replicas
    Scrub {
        /// Backend id, or local for the local store
        #[arg(long)]
        backend: String,
        /// Fast checks existence/size; deep checks plaintext SHA3 and encrypted chunk tags
        #[arg(long,value_enum,default_value_t=Mode::Fast)]
        mode: Mode,
        /// Percentage of blobs sampled in deep mode
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u8).range(1..=100))]
        sample: u8,
        /// Repair missing or corrupt replicas from another verified source
        #[arg(long)]
        heal: bool,
    },
    /// Find remote or local objects not referenced by archive placement or deletion rows
    Reconcile {
        /// Backend id, or local for the local store
        #[arg(long)]
        backend: String,
        /// Delete confirmed orphans; without this flag only report them
        #[arg(long)]
        delete: bool,
        /// Minimum orphan age before reporting or deleting it
        #[arg(long, default_value_t = 24)]
        grace_hours: u64,
    },
    /// Copy and verify source replicas on another backend
    Migrate {
        /// Source backend id, or local
        #[arg(long)]
        from: String,
        /// Destination backend id, or local
        #[arg(long)]
        to: String,
        /// Remove the source only after destination placement is verified
        #[arg(long)]
        delete_source: bool,
    },
}
#[derive(Debug, Copy, Clone, ValueEnum)]
pub enum Mode {
    /// Check object existence and stored size
    Fast,
    /// Check full plaintext SHA3 and authenticated encryption
    Deep,
}
#[derive(Debug, Copy, Clone, ValueEnum)]
pub enum Kind {
    /// A mounted directory guarded by a sentinel
    Directory,
    /// SSH File Transfer Protocol
    Sftp,
    /// S3 or an S3-compatible object store
    S3,
}
#[derive(Debug, Args)]
pub struct RestoreArgs {
    /// New destination directory; it must not already exist
    #[arg(long)]
    dest: PathBuf,
    /// Source storage.toml, including credential references and an optional encryption key reference
    #[arg(long, conflicts_with = "kind")]
    config: Option<PathBuf>,
    /// Backend kind when supplying connection flags instead of --config
    #[arg(long, value_enum, required_unless_present = "config")]
    kind: Option<Kind>,
    /// Backend id from the original archive; required with connection flags
    #[arg(long)]
    backend: Option<String>,
    /// Original archive object prefix, such as archives/ARCHIVE_UID
    #[arg(long)]
    prefix: Option<String>,
    /// Directory backend's root or mount point
    #[arg(long)]
    path: Option<PathBuf>,
    /// UUID from the directory backend's .archivr-backend.json sentinel
    #[arg(long)]
    expected_uuid: Option<String>,
    /// SSH server hostname or IP address
    #[arg(long)]
    host: Option<String>,
    /// SSH port
    #[arg(long, default_value_t = 22)]
    port: u16,
    /// SSH login username
    #[arg(long)]
    username: Option<String>,
    /// Absolute SFTP storage directory on the SSH server
    #[arg(long)]
    root: Option<String>,
    /// Pinned SSH host-key fingerprint, SHA256:...
    #[arg(long)]
    host_key_sha256: Option<String>,
    /// SSH authentication method
    #[arg(long,default_value="key",value_parser=["key","agent","password","none"])]
    auth_method: String,
    /// SSH private key reference, using file: or env:
    #[arg(long)]
    private_key_ref: Option<String>,
    /// SSH key passphrase reference, using file: or env:
    #[arg(long)]
    passphrase_ref: Option<String>,
    /// SSH password reference, using file: or env:
    #[arg(long)]
    password_ref: Option<String>,
    /// S3 bucket name
    #[arg(long)]
    bucket: Option<String>,
    /// S3 signing region
    #[arg(long, default_value = "auto")]
    region: String,
    /// S3-compatible API endpoint URL
    #[arg(long)]
    endpoint: Option<String>,
    /// Address S3 buckets as hostnames instead of URL path segments
    #[arg(long)]
    virtual_hosted_style: bool,
    /// Explicitly allow a non-TLS S3 endpoint
    #[arg(long)]
    allow_http: bool,
    /// PEM certificate authority for a private S3 endpoint
    #[arg(long)]
    custom_ca_cert_path: Option<PathBuf>,
    /// S3 access-key id reference, using file: or env:
    #[arg(long)]
    access_key_id_ref: Option<String>,
    /// S3 secret access-key reference, using file: or env:
    #[arg(long)]
    secret_access_key_ref: Option<String>,
    /// External recovery-key file; the archive retains this reference, never a copy of the key
    #[arg(long)]
    recovery_key_file: Option<PathBuf>,
    /// Snapshot id to restore instead of snapshots/latest.json
    #[arg(long)]
    snapshot: Option<String>,
    /// Also restore blobs at or below the local keep-small threshold
    #[arg(long)]
    hydrate_small: bool,
}
fn secret(value: Option<String>) -> Result<Option<SecretRef>> {
    value
        .map(|v| {
            let value = SecretRef::try_from(v)?;
            if matches!(value, SecretRef::AuthDb(_)) {
                bail!("CLI credentials must use env: or file: references")
            }
            Ok(value)
        })
        .transpose()
}
fn required<T>(value: Option<T>, flag: &str) -> Result<T> {
    value.with_context(|| format!("{flag} is required for this backend"))
}
impl RestoreArgs {
    fn restore_key(&self) -> Result<(Option<String>, Option<SecretRef>)> {
        if let Some(path) = &self.recovery_key_file {
            let path = std::fs::canonicalize(path)?;
            let key = std::fs::read_to_string(&path)?;
            return Ok((Some(key.trim().to_owned()), Some(SecretRef::File(path))));
        }
        if let Some(path) = &self.config {
            let config = storage_config::parse(&std::fs::read_to_string(path)?)?;
            let key = archivr_storage::config::load_master_key(&config.encryption, &NoAuthDb)?;
            return Ok((key.map(|key| key.recovery_key()), config.encryption.key_ref));
        }
        Ok((None, None))
    }

    fn backend(&self) -> Result<BackendConfig> {
        if let Some(path) = &self.config {
            let config = storage_config::parse(&std::fs::read_to_string(path)?)?;
            let backend = if let Some(id) = &self.backend {
                config.backends.iter().find(|b| b.id == *id)
            } else if config.backends.len() == 1 {
                config.backends.first()
            } else {
                None
            };
            return backend.cloned().context("select a source with --backend");
        }
        let kind = match self.kind.context("--kind or --config is required")? {
            Kind::Directory => BackendKindConfig::Directory {
                path: required(self.path.clone(), "--path")?,
                expected_uuid: required(self.expected_uuid.clone(), "--expected-uuid")?,
            },
            Kind::Sftp => BackendKindConfig::Sftp {
                host: required(self.host.clone(), "--host")?,
                port: self.port,
                username: required(self.username.clone(), "--username")?,
                root: required(self.root.clone(), "--root")?,
                host_key_sha256: required(self.host_key_sha256.clone(), "--host-key-sha256")?,
                auth_method: match self.auth_method.as_str() {
                    "agent" => SftpAuthMethod::Agent,
                    "password" => SftpAuthMethod::Password,
                    "none" => SftpAuthMethod::None,
                    _ => SftpAuthMethod::Key,
                },
                private_key_ref: secret(self.private_key_ref.clone())?,
                passphrase_ref: secret(self.passphrase_ref.clone())?,
                password_ref: secret(self.password_ref.clone())?,
                pool_size: 3,
            },
            Kind::S3 => BackendKindConfig::S3 {
                bucket: required(self.bucket.clone(), "--bucket")?,
                region: self.region.clone(),
                endpoint: self.endpoint.clone(),
                path_style: !self.virtual_hosted_style,
                allow_http: self.allow_http,
                custom_ca_cert_path: self.custom_ca_cert_path.clone(),
                access_key_id_ref: secret(self.access_key_id_ref.clone())?,
                secret_access_key_ref: secret(self.secret_access_key_ref.clone())?,
            },
        };
        Ok(BackendConfig {
            id: required(self.backend.clone(), "--backend")?,
            label: "Restore source".into(),
            enabled: true,
            priority: 10,
            required_for_eviction: true,
            encrypt: self.recovery_key_file.is_some(),
            prefix: Some(required(self.prefix.clone(), "--prefix")?),
            kind,
        })
    }
}
fn storage_error(error: impl std::fmt::Display) -> archivr_storage::StorageError {
    archivr_storage::StorageError::Transient(error.to_string())
}
fn report(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).expect("JSON value")
    );
}
fn usage(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => usage(&entry.path()),
            Ok(meta) if meta.is_file() => meta.len(),
            _ => 0,
        })
        .sum()
}

pub fn run(command: StorageCommand, archive: Option<&Path>) -> Result<()> {
    let blocking = BlockingStorage::new();
    match command {
        StorageCommand::InitDirectory { path } => {
            let sentinel =
                blocking.block_on(archivr_storage::backend::directory::init_directory(&path))?;
            println!("expected_uuid = \"{sentinel}\"");
            return Ok(());
        }
        StorageCommand::ProbeHostKey { host, port } => {
            let key =
                blocking.block_on(archivr_storage::backend::sftp::probe_host_key(&host, port))?;
            println!("host_key_sha256 = \"{}\"\nkey_type = \"{}\"", key.0, key.1);
            return Ok(());
        }
        StorageCommand::Keygen { out } => {
            let key = MasterKey::generate()?;
            let recovery = key.recovery_key();
            if let Some(path) = out {
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                use std::io::Write;
                let mut file = options.open(path)?;
                writeln!(file, "{recovery}")?;
                file.sync_all()?;
            } else {
                println!("{recovery}");
            }
            println!("key_id = \"{}\"", key.key_id()?);
            return Ok(());
        }
        StorageCommand::Restore(args) => {
            let backend = args.backend()?;
            let (recovery_key, recovery_key_ref) = args.restore_key()?;
            let result = blocking.block_on(backup::restore_archive(
                RestoreOptions {
                    dest: args.dest,
                    backend,
                    snapshot: args.snapshot,
                    recovery_key,
                    recovery_key_ref,
                    hydrate_small: args.hydrate_small,
                },
                Arc::new(NoAuthDb),
            ))?;
            report(&serde_json::to_value(result)?);
            return Ok(());
        }
        _ => {}
    }
    let path = super::find_cli_archive(archive)?;
    let manager = Arc::new(StorageManager::open(&path, Arc::new(NoAuthDb))?);
    if matches!(command, StorageCommand::Status) {
        let conn = manager.open_db()?;
        let (_, blob_count, _) = storage_ops::snapshot_counts(&conn)?;
        let statuses = placement::list_backend_status(&conn)?;
        println!(
            "archive\t{}\npolicy\t{}\nblobs\t{}\nlocal_bytes\t{}\ncache_bytes\t{}\nspool_bytes\t{}",
            manager.archive_uid(),
            manager.config().local.mode.as_str(),
            blob_count,
            storage_ops::local_bytes(&conn)?,
            usage(&manager.paths().cache_path),
            usage(&manager.paths().spool_path)
        );
        if let Some(disk) = archivr_core::ingest::disk_space(&manager.paths().store_path)? {
            println!(
                "disk_free_bytes\t{}\ndisk_total_bytes\t{}",
                disk.free, disk.total
            );
        }
        println!("backend\tstatus\tpending_blobs\tpending_bytes\tpending_deletions\tlast_backup");
        for backend in &manager.config().backends {
            let (pending_count, pending_bytes) =
                storage_ops::backend_pending_upload_stats(&conn, &backend.id)?;
            let status = statuses
                .iter()
                .find(|status| status.backend_id == backend.id);
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                backend.id,
                status.map_or("unknown", |status| status.status.as_str()),
                pending_count,
                pending_bytes,
                storage_ops::backend_pending_deletion_count(&conn, &backend.id)?,
                status
                    .and_then(|status| status.last_backup_at.as_deref())
                    .unwrap_or("—")
            );
        }
        return Ok(());
    }
    let (kind, backend) = match &command {
        StorageCommand::Sync { backend, .. } => ("sync", backend.as_deref()),
        StorageCommand::Evict { .. } => ("evict", None),
        StorageCommand::Backup { backend } => ("backup", backend.as_deref()),
        StorageCommand::Scrub { backend, .. } => ("scrub", Some(backend.as_str())),
        StorageCommand::Reconcile { backend, .. } => ("reconcile", Some(backend.as_str())),
        StorageCommand::Migrate { to, .. } => ("migrate", Some(to.as_str())),
        _ => unreachable!(),
    };
    let id = placement::insert_storage_job(&manager.open_db()?, kind, backend)?;
    let result = blocking.block_on(async {
        let summary = match command {
            StorageCommand::Sync { backend, evict } => {
                let mut report =
                    workers::sync_backends(manager.clone(), backend.as_deref(), true).await?;
                if evict {
                    report["eviction"] = serde_json::to_value(
                        workers::evict_local(manager.clone(), false, None).await?,
                    )
                    .map_err(storage_error)?;
                }
                return Ok(report);
            }
            StorageCommand::Evict { dry_run } => {
                workers::evict_local(manager.clone(), dry_run, None).await?
            }
            StorageCommand::Backup { backend } => {
                return backup::backup_archive(manager.clone(), backend.as_deref()).await;
            }
            StorageCommand::Scrub {
                backend,
                mode,
                sample,
                heal,
            } => {
                workers::scrub_backend(
                    manager.clone(),
                    &backend,
                    match mode {
                        Mode::Fast => ScrubMode::Fast,
                        Mode::Deep => ScrubMode::Deep,
                    },
                    sample,
                    heal,
                )
                .await?
            }
            StorageCommand::Reconcile {
                backend,
                delete,
                grace_hours,
            } => {
                workers::reconcile_backend(
                    manager.clone(),
                    &backend,
                    delete,
                    grace_hours.saturating_mul(3600),
                )
                .await?
            }
            StorageCommand::Migrate {
                from,
                to,
                delete_source,
            } => workers::migrate_backend(manager.clone(), &from, &to, delete_source).await?,
            _ => unreachable!(),
        };
        serde_json::to_value(summary).map_err(storage_error)
    });
    match result {
        Ok(summary) if summary["failed_backends"].as_u64().unwrap_or(0) > 0 => {
            placement::finish_storage_job(
                &manager.open_db()?,
                id,
                "failed",
                &summary.to_string(),
                Some("one or more storage backends failed"),
            )?;
            report(&summary);
            bail!("one or more storage backends failed; see per-backend results");
        }
        Ok(summary) => {
            placement::finish_storage_job(
                &manager.open_db()?,
                id,
                "completed",
                &summary.to_string(),
                None,
            )?;
            report(&summary);
            Ok(())
        }
        Err(error) => {
            placement::finish_storage_job(
                &manager.open_db()?,
                id,
                "failed",
                "{}",
                Some(&error.to_string()),
            )?;
            Err(error.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    #[test]
    fn storage_subcommands_parse() {
        for args in [
            vec!["storage", "status"],
            vec!["storage", "init-directory", "/tmp/disk"],
            vec!["storage", "probe-host-key", "host", "--port", "2222"],
            vec!["storage", "keygen", "--out", "key"],
            vec!["storage", "sync", "--backend", "cold", "--evict"],
            vec!["storage", "evict", "--dry-run"],
            vec!["storage", "backup"],
            vec![
                "storage",
                "restore",
                "--dest",
                "new",
                "--config",
                "storage.toml",
                "--hydrate-small",
            ],
            vec![
                "storage",
                "scrub",
                "--backend",
                "cold",
                "--mode",
                "deep",
                "--sample",
                "25",
                "--heal",
            ],
            vec!["storage", "reconcile", "--backend", "cold", "--delete"],
            vec![
                "storage",
                "migrate",
                "--from",
                "local",
                "--to",
                "cold",
                "--delete-source",
            ],
        ] {
            let mut full = vec!["archivr", "--archive", "archive"];
            full.extend(args);
            assert!(super::super::Args::try_parse_from(full).is_ok());
        }
    }
    #[test]
    fn invalid_sample_rejected() {
        assert!(
            super::super::Args::try_parse_from([
                "archivr",
                "storage",
                "scrub",
                "--backend",
                "cold",
                "--sample",
                "101"
            ])
            .is_err()
        );
    }
}
