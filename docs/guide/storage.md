# Remote and tiered storage

Keep an archive on local disk, an external or network drive, an SSH host, or an S3-compatible bucket.
Configure an archive in **Settings → Storage** (admin); encryption setup requires the owner role.
The server registry still only mounts archives: storage policy and backend settings belong to each archive's
`.archivr/storage.toml`, not `archivr-server.toml`.
Without that file, an archive stays local-only.

## Choose a storage mode

| Mode | Local copies | Remote copies |
|---|---|---|
| `local_only` | Keep all blobs | No automatic offload; use this when the archive must stay local |
| `remote_primary` | Remove eligible copies after verified sync | Remote backends hold the durable copies |
| `tiered` | Keep recent content within `max_local_bytes`; older eligible blobs can leave local disk | Synced copies remain remote |
| `replicated` | Keep all blobs | Also sync to enabled remote backends |

Captures always land on local disk first. They can succeed while a remote is offline, until the local free-space
floor is reached. Sync retries when the backend returns. Local copies are never offloaded before their required
remote copies are verified. Mark each backend that must hold a copy as `required_for_eviction`; if none is marked,
at least one enabled remote must hold a verified copy. No remote means no offload.

**Keep small files local** defaults to **1 MiB** (`keep_local_below_bytes = 1048576`). Thumbnails, text, tweet JSON,
fonts and subtitles at or below that size remain locally available, while still being synced. Set it to `0` to
allow offloading every non-empty eligible blob. **Pin Locally** in an entry's details keeps its blobs locally;
pinning a remote-only entry queues a download. **Allow Offload** removes the pin and applies the storage policy;
it does not discard the only copy.

The local spool (default `store/temp`) is working space for captures and backups. It must be on local disk with
room for in-flight work. The bounded read cache (default `store/cache`) is disposable, not another replica;
removing it does not delete archived content. Do not remove the spool while work is running.

## Add a backend

Use **Add Backend**, then **Test Connection**. Backend priority controls the preferred read source (lower first).
Use a separate prefix per archive; the default is `archives/<archive_uid>`. Sharing a bucket does not share blobs
or encryption keys between archives. Do not reuse a prefix for unrelated archives.

### Directory, USB disk, SMB or NFS

Mount the destination on the machine running Archivr and give the service user read/write access. Initialize it:

```sh
archivr storage init-directory /mnt/archive-disk
```

Use the printed `expected_uuid` with the directory backend's `path`. The web UI can initialize a new destination
when adding it. Archivr checks `.archivr-backend.json` against that UUID, so an unplugged disk or absent mount
is treated as offline rather than writing into an empty mount point. Do not copy another disk's sentinel to make
a different destination appear to be the original.

For NixOS mounts and writable paths outside the archive, see [Deployment](deployment.md#hosting-on-nixos) and the
storage deployment notes below.

### SSH/SFTP: Linux, NixOS, macOS or Windows

Enable the host's OpenSSH/SFTP service, create an account with access to the destination, and enter its hostname,
port (default 22), username and root directory. A Windows OpenSSH root can be `D:/archivr`.
Authentication supports an OpenSSH private key (optional passphrase), SSH agent, password, or `none` where the
SSH service explicitly supports it (for example a suitable Tailscale SSH setup).

Click **Probe Host Key** to obtain the fingerprint, independently compare it with the host's trusted fingerprint,
then explicitly pin it. The CLI equivalent is:

```sh
archivr storage probe-host-key pc.example.ts.net --port 22
```

A probe discovers a key; it does not establish that the host is trustworthy. A changed pinned key blocks access.
Verify a legitimate host-key rotation out of band before replacing the pin. Do not disable pinning to clear an error.
For agent authentication, the server process must have access to the intended agent socket.

### S3-compatible buckets

Create a private bucket and a dedicated credential restricted to the archive's bucket/prefix. It needs to list,
read, write and delete objects for sync, restore, backup retention and cleanup. Enter the bucket, region, endpoint
and addressing style, then test the connection. Keep TLS enabled. `allow_http = true` is an explicit exception for
controlled local testing, not a way to resolve certificate failures. For a private CA, set `custom_ca_cert_path`
to a PEM certificate readable by the server.

| Service | Endpoint and region | Addressing / setup |
|---|---|---|
| Garage | Your Garage S3 API URL; region matching Garage's configured region | `path_style = true`; create a bucket separately and grant its dedicated key read/write access |
| MinIO | Your MinIO S3 API URL (not its console); configured region, often `us-east-1` | `path_style = true`; create a bucket and a scoped service-account policy |
| Cloudflare R2 | `https://<account-id>.r2.cloudflarestorage.com`; region `auto` | `path_style = true`; use an R2 S3 access key pair scoped to the bucket, not a general Cloudflare API token |
| Backblaze B2 | Bucket's S3 endpoint, e.g. `https://s3.us-west-004.backblazeb2.com`; matching region | Use a bucket-scoped application key with S3 access and list/read/write/delete permissions; `path_style = true` |
| AWS S3 | AWS endpoint for your bucket's region (or omit the override); actual AWS region | `path_style = false` for virtual-host addressing; use a scoped IAM access key pair |

Choose a prefix that remains available for the lifetime of the archive. External lifecycle rules must not expire
live `blobs/` objects or the snapshots you intend to retain. Encryption does not replace bucket access controls.

## Encryption and recovery

The owner can enable client-side **ARCHENC1** encryption in Settings → Storage. Remote encryption uses
AES-256-GCM in authenticated chunks, supporting seekable media without downloading the whole object first.
The local authoritative store, spool and read cache are not encrypted by this setting; use disk encryption to
protect the server itself. Backend credentials and the server's authentication database also need separate protection.

Save the recovery key and download the **Recovery Kit** before confirming setup. The key is displayed only once.
Keep an offline copy somewhere other than the archive or its remote backend. The kit contains the recovery key,
key ID, archive identity and backend connection locations, but **not** backend passwords/access keys.
You need both the key and working backend access to restore encrypted data on a fresh machine.

**Losing every copy of the master/recovery key makes encrypted blobs and encrypted database backups permanently
unreadable. A password reset, a new key, or access to the bucket cannot recover them.** Do not enable encryption
until the kit is saved and checked. Keep the existing key reference available when moving servers; generating a
replacement key is not a recovery procedure. Enabling encryption is not a promise to rewrite older remote copies.

Secrets never belong inline in `storage.toml`. Secret fields contain references:

- `env:VARIABLE_NAME`: resolve from the server/CLI process environment.
- `file:/absolute/path`: read a protected local file. Passwords and recovery keys are trimmed single-line text;
  SSH private keys retain their original format. On Unix use mode `0600` and a service-readable owner.
- `auth_db:SECRET_ID`: managed by the web UI in the server's separate authentication database. The CLI cannot
  resolve these references; use `env:` or `file:` for CLI remote access, including encrypted exports and restore.

The UI never returns saved secret values. Leaving a secret blank/unchanged is distinct from explicitly clearing it.
Do not put a recovery key in an MCP tool call or transcript. MCP intentionally exposes maintenance and placement,
not backend CRUD, secret management or encryption setup.

## Backup and fresh-machine restore

Blob replication is not a database backup. Enable scheduled backups and choose target backends to preserve entry
metadata, tags, collections and blob placement as well. A snapshot includes a consistent archive database and
non-secret archive/storage configuration. It does **not** include server accounts, sessions, API tokens or stored
backend secrets from the authentication database. Back up that database separately, with appropriate protection.

A snapshot can mention newly captured blobs that have not yet synced. Check **only-local** counts and sync lag;
for a portable recovery point, sync first and ensure required copies are present before taking a backup.
A backup does not turn an unsynced local blob into a remote one.

Commands can run from the archive directory or use global `--archive <path>`:

```sh
archivr --archive /srv/archivr/personal storage status
archivr --archive /srv/archivr/personal storage sync --evict
archivr --archive /srv/archivr/personal storage backup
```

On a fresh machine, provide a source backend configuration plus its credentials. For encrypted snapshots also
provide a protected file containing the recovery key. Choose an empty destination, not a running archive:

```sh
archivr storage restore --config /secure/restore-storage.toml --backend cold \
  --dest /srv/archivr/restored --recovery-key-file /secure/archivr-recovery.key --hydrate-small
```

The restore config uses the `storage.toml` format below; select the backend holding the snapshots. Use `env:` or
`file:` references rather than server-only `auth_db:` references. Omit the recovery-key flag for plaintext
snapshots. `--snapshot <id>` selects an older snapshot; otherwise restore uses the latest completed one.
`--hydrate-small` downloads small blobs for offline use; without it the restored archive can use remote blobs
on demand. Restore verifies the database, clears old local-machine placement/leases, and reports missing or
unflushed blobs. It cannot recover blobs that never reached the backend. Mount the restored `.archivr` directory
in the server registry, restore credentials separately, and check its status before deleting old data.

## Offline behavior and maintenance

Local and already-cached content can remain readable when a backend is offline. Uncached remote-only content
needs a reachable healthy copy and, when encrypted, the correct key. The UI shows an offline storage warning
with Retry instead of treating an unreachable backend as a deleted entry. Captures continue locally subject to
free space; a full spool/store stops new ingest with insufficient-storage advice rather than deleting the only copy.

- **Sync Now** uploads pending blobs and applies offload policy after verification.
- **Fast Scrub** checks existence and stored size. **Deep Scrub** reads content and checks integrity; use sampling
  when a full pass would be expensive. A healthy replica can repair a missing/corrupt copy.
- **Orphan Blob Cleanup** removes unreferenced blobs after a grace period (manual default 900 seconds, minimum 60).
  Local deletion is immediate; remote deletions are queued durably even while a backend is offline. It refuses to
  run during captures or subtitle fetches.
- **Reconcile** finds untracked files/objects, distinct from database-driven cleanup. Inspect its dry run before
  deleting; its default grace is 24 hours. Never share an archive's prefix with unrelated objects.

```sh
archivr --archive /srv/archivr/personal storage scrub --backend cold --mode fast
archivr --archive /srv/archivr/personal storage reconcile --backend cold
```

Review recent jobs and backend errors in Settings → Storage. Removing a backend that holds the only copy is
refused unless forced; forcing it can make entries unreadable. Migrate and verify copies before removal.

## `storage.toml` reference

This example uses an initialized mounted directory and no encryption. Replace the UUID with the value printed
by `init-directory` and the prefix with this archive's stable UID. The file lives at `.archivr/storage.toml`:

```toml
schema_version = 1

[local]
mode = "tiered"
keep_local_below_bytes = 1048576
max_local_bytes = 10737418240       # 10 GiB; required for tiered mode
min_local_age_hours = 168
min_free_disk_bytes = 2147483648
read_cache_max_bytes = 2147483648
read_cache_small_threshold_bytes = 4194304

[encryption]
enabled = false
algorithm = "archenc1"
chunk_size = 65536

[backup]
enabled = true
target_backends = ["cold"]
interval_minutes = 360
retain_count = 14
encrypt = false

[[backends]]
id = "cold"
label = "Archive disk"
kind = "directory"
enabled = true
priority = 10
required_for_eviction = true
encrypt = false
prefix = "archives/550e8400-e29b-41d4-a716-446655440000"
path = "/mnt/archive-disk"
expected_uuid = "c7d2e8a1-9b4f-41c2-a3e1-8f01a2b3c4d5"
```

| Section | Fields and defaults |
|---|---|
| Root | `schema_version = 1`; `backends` is an array, empty by default |
| `local` | `mode = "local_only"`; `keep_local_below_bytes = 1048576`; `max_local_bytes` unset except for tiered mode; `min_local_age_hours = 168`; `min_free_disk_bytes = 2147483648`; `read_cache_max_bytes = 2147483648`; `read_cache_small_threshold_bytes = 4194304` |
| `encryption` | `enabled = false`, `algorithm = "archenc1"`, `chunk_size = 65536`; enabled encryption requires a `key_id` and `key_ref` supplied during setup |
| `backup` | Disabled by default; `target_backends = []`, `interval_minutes = 360`, `retain_count = 14`; `encrypt` follows archive encryption when omitted |
| All backends | Unique `id` (`local` is reserved), `label`, `kind`, `enabled`, `priority` (default 10), `required_for_eviction`, `encrypt`, isolated `prefix` |
| Directory | `path`, sentinel `expected_uuid` |
| SFTP | `host`, `port` (22), `username`, `root`, pinned `host_key_sha256`, `auth_method` (`key`, `agent`, `password`, `none`), `pool_size` (3; 1–8), applicable `private_key_ref`, `passphrase_ref`, `password_ref` |
| S3 | `bucket`, `region`, optional `endpoint`, `path_style`, `allow_http`, optional `custom_ca_cert_path`, `access_key_id_ref`, `secret_access_key_ref` |

Kind-specific fields are directly in `[[backends]]` in TOML; the HTTP API nests them under `config`.
For complete multi-backend examples and the portable format, see the
[remote storage design](../design/2026-12-19-remote-storage.md).

### Environment and deployment

| Variable | Default | Meaning |
|---|---|---|
| `ARCHIVR_STORAGE_SPOOL_DIR` | `<store_path>/temp` | Local staging directory override |
| `ARCHIVR_STORAGE_CACHE_DIR` | `<store_path>/cache` | Disposable local read cache override |
| `ARCHIVR_STORAGE_GC_GRACE_SECONDS` | `86400` | Automatic cleanup grace period in seconds |
| `ARCHIVR_STORAGE_SYNC_CONCURRENCY` | `4` | Bounded upload concurrency per backend |
| `ARCHIVR_STORAGE_ALLOW_INSECURE_PERMS` | `false` | Allow overly readable secret files; leave off (explicit opt-in `1`) |

Any other variable named by an `env:` reference is supplied by you; it is not an automatic Archivr setting.
In Docker, persist `.archivr` and the store, mount directory backends explicitly, and pass credentials through
container environment or read-only secret files. Paths in `storage.toml` are paths **inside** the container.
Keep spool/cache local; a cache may be recreated, but unsynced local blobs must persist across restarts.

On NixOS, put secret values in `services.archivr-server.environmentFile`, not the Nix `environment` attribute
(which enters the Nix store). Alternatively add a `storage-key:/run/secrets/archivr-master.key` entry to
`systemd.services.archivr-server.serviceConfig.LoadCredential` and set `key_ref` to
`file:/run/credentials/archivr-server.service/storage-key`. Use string paths, not Nix file literals for secrets.
Allow writable directory backends and custom spool/cache roots through the unit's `ReadWritePaths`; include
mount dependencies for external disks. See [Deployment](deployment.md) for the module and container setup.
