# Deployment

Deploy Archivr securely on NixOS or with Docker.

## Security

`archivr-server` binds to `127.0.0.1:8080` by default. Do not expose it to a public network without understanding the risks. When started on a non-loopback address the server logs a warning to stderr.

Complete [owner setup](getting-started.md#first-run-creating-the-owner) before allowing other people to reach a fresh instance.

Access rules enforced by the server:

- **Local files over the API.** A `file://` capture locator is accepted only for a file staged by an upload (under the archive's `temp/uploads/`); any other `file://` path returns 400, and so does a bare path locator (absolute, or relative to the server's working directory). The CLI still reads local paths directly.
- **Read-only tokens.** A Bearer token with `scope: read` gets 403 (`read-only token`) on any method other than GET, HEAD or OPTIONS. Cookie sessions are not affected. Bearer use updates `last_used_at`, at most once per 60 seconds.
- **Archive paths.** `GET /api/archives` returns each archive's `archive_path` to admins only. `GET /api/archives/:id/info` returns counts and sizes, never filesystem paths.
- **Account guards.** Only an owner may manage an owner or admin account. Nobody can disable or delete their own account, and the last active owner cannot be removed or demoted (409).
- **Capture jobs.** A user sees only the capture jobs they created (`created_by`); admins see all. Jobs with no recorded creator are admin-only. A run is listed when the caller is an admin, created its job, or can see at least one entry it produced.
- **Admin endpoints.** `GET /api/admin/effective-config` lists every `ARCHIVR_*` setting; secret values are shown only as `set`, and URLs lose their userinfo and query string.

The instance settings `public_index_enabled`, `public_entry_content_enabled` and `open_registration_enabled` are stored and returned by the API but no server logic reads them yet.

## Hosting on NixOS

The flake exposes `nixosModules.default`:

```nix
# flake.nix (your system flake)
{
  inputs.archivr.url = "github:thegeneralist01/archivr";

  outputs = { nixpkgs, archivr, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      modules = [
        archivr.nixosModules.default
        {
          services.archivr-server = {
            enable = true;
            # listenAddress defaults to "127.0.0.1"
            # port defaults to 8080
            archives = [
              { id = "personal"; label = "Personal"; path = "/srv/archivr/personal/.archivr"; }
              { id = "work";     label = "Work";     path = "/srv/archivr/work/.archivr"; }
            ];
          };
        }
      ];
    };
  };
}
```

The module creates an `archivr` system user and group, generates the TOML config from your options, stores the auth database at `/var/lib/archivr-server/` (persists across upgrades), and runs under a hardened systemd unit (`ProtectSystem = strict`, `NoNewPrivileges`, `PrivateTmp`). Archive directories are whitelisted for read-write access.

Set `openFirewall = true` with a non-loopback `listenAddress` only when LAN or remote access is required.

Archive directories must be owned by the `archivr` user. Initialise them with `archivr init` first, then `chown -R archivr:archivr /srv/archivr`.

The unit sets `RequiresMountsFor=` on every archive directory (and custom `storePath`), so archives on an external
drive or network share are only opened after their mount is up, and the service fails instead of writing into an empty
mount point when the mount is missing. Declare the mount in `fileSystems` so systemd knows about it. On filesystems
without Unix ownership (exFAT, some SMB/NFS exports), grant the `archivr` user read-write access through the mount
options (e.g. `uid=`/`gid=` for exFAT and CIFS) rather than `chown`.

Twitter/X captures need x.com cookies: add a cookie rule for x.com in Settings, or point the module at a cookies file
(the scraper's `creds.txt` format). Pass the path as a string so the file never enters the Nix store; it may stay
root-only, because systemd hands the service a private copy through `LoadCredential=`:

```nix
services.archivr-server.twitterCredentialsFile = "/run/secrets/archivr-twitter-cookies.txt";
```

Cookie rules in Settings take precedence over the file.

The wrappers ship nixpkgs' Deno as `ARCHIVR_DENO`, so YouTube works out of the box. `archivr yt-dlp update` downloads
the upstream (dynamically linked) Deno, which only runs on NixOS with `programs.nix-ld.enable = true`; without it,
`update` skips Deno, keeps the pinned one, and exits 0. Run `update` as the service user so it lands in
`/var/lib/archivr-server`, then restart the unit — or use Settings › Instance › yt-dlp, which runs as the service user
and needs no restart.

Extra environment (LLM providers, local transcription, storage secret references) goes through two options:

```nix
services.archivr-server = {
  environment = {
    ARCHIVR_TRANSCRIBE_ENGINES = "whisper";
    ARCHIVR_WHISPER_CLI = "${pkgs.whisper-cpp}/bin/whisper-cli";
    ARCHIVR_WHISPER_MODEL = "/var/lib/archivr-server/models/ggml-large-v3-turbo.bin";
  };
  environmentFile = "/run/secrets/archivr.env";   # KEY=value lines, e.g. API keys; kept out of the Nix store
};
```

`environment` is merged over defaults (`lib.mkDefault`) that put `HOME`, `XDG_CACHE_HOME` and `HF_HOME` under
`/var/lib/archivr-server`, so Python engines can cache weights. The unit sets no `PrivateDevices`/`DeviceAllow`;
adding them would break CUDA engines.

For remote backends, encryption keys, systemd credentials and custom writable storage paths, see
[storage deployment](storage.md#environment-and-deployment). Backend settings belong to each archive's
`.archivr/storage.toml`; they are not generated from the server registry.

## Reverse proxy, TLS and HTTP/2/HTTP/3

`archivr-server` speaks plain HTTP/1.1 on its loopback bind address. Terminate TLS at a reverse proxy on the same
host and keep the proxy → server hop on HTTP/1.1:

- **Browser ↔ proxy:** TLS with ALPN gives browsers HTTP/2 automatically; HTTP/3/QUIC is optional. HTTPS also
  provides the secure context needed for the installable app/service worker (see [Mobile and the app](mobile.md)).
- **Proxy → Archivr:** plain `http://127.0.0.1:8080` with HTTP/1.1 keep-alive. Avoid h2c between the proxy and
  Archivr: HTTP/2 flow control can slow large video/ZIP range responses.
- **Buffering:** disable proxy buffering (`proxy_buffering off` in Nginx, `flush_interval -1` in Caddy) so uploads,
  exports, range requests and SSE-like streams pass through promptly.
- **Client IPs:** `login_rate_limit` trusts the last `X-Forwarded-For` entry only when the socket peer is loopback.
  Direct non-loopback peers use their socket address and ignore `X-Forwarded-For`. Never expose the loopback-bound
  server directly to an untrusted network.

### Caddy

Caddy enables TLS, ALPN and HTTP/2 automatically, and HTTP/3 on UDP 443:

```nix
services.caddy = {
  enable = true;
  virtualHosts."archivr.example.com".extraConfig = ''
    reverse_proxy 127.0.0.1:8080 {
      flush_interval -1
    }
  '';
};
# QUIC/HTTP/3 (optional): allow UDP 443 on the firewall.
networking.firewall.allowedUDPPorts = [ 443 ];
```

### Nginx

Nginx 1.25+ uses the separate `http2 on;`/`http3 on;` directives and a QUIC listener on UDP 443:

```nginx
server {
    listen 443 ssl;
    listen [::]:443 ssl;
    listen 443 quic;
    listen [::]:443 quic;
    http2 on;
    http3 on;
    add_header Alt-Svc 'h3=":443"; ma=86400' always;

    ssl_certificate     /path/fullchain.pem;
    ssl_certificate_key /path/key.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

On NixOS, `services.nginx.virtualHosts.<name>.quic = true;` emits the QUIC listener and `http3 on;`; set
`services.nginx.enableQuicBPF = true;` and allow UDP 443 on the relevant interface. Other virtual hosts using the
same address/port share the HTTP/2 listener, so enable HTTP/2 consistently.

Plain `http://<lan-ip>:8080` access stays HTTP/1.1 and has no service-worker/PWA support. For LAN-only installs, a
proxy with a locally trusted certificate (Caddy `tls internal`, a private CA, or Tailscale HTTPS) gives HTTP/2 and a
secure context without exposing the instance publicly.

## Hosting with Docker

```sh
# 1. Configure
mkdir config
cp deploy/docker/config.example.toml config/archivr-server.toml
# Edit archivr-server.toml — set id, label, archive_path, and auth_db_path

# 2. Initialize each archive (run once per archive)
docker compose run --rm archivr archivr init \
  /data/archives/main /data/archives/main/.archivr/store \
  --name "Main Archive"

# 3. Start
docker compose up -d
```

| Mount | Purpose |
|---|---|
| `./config` (read-only) | Directory containing `archivr-server.toml` |
| `archivr-data` named volume | Auth database (`/data/archivr-auth.sqlite`) and archive directories |

> **Important:** `auth_db_path` must point to a path on the writable data volume (e.g. `/data/archivr-auth.sqlite`). The example config sets this correctly. A bare `mkdir` is not enough to initialise an archive — `archivr init` writes metadata files the server requires.

**Twitter/X archiving:** supply a cookies file inside the config volume and reference it in `docker-compose.yml`:

```yaml
environment:
  ARCHIVR_TWITTER_CREDENTIALS_FILE: /config/twitter-cookies.txt
```

**Local transcription:** the image ships no engines (it sets `ARCHIVR_FFMPEG=/usr/bin/ffmpeg`). `docker-compose.yml`
has commented `ARCHIVR_TRANSCRIBE_ENGINES`/`ARCHIVR_WHISPER_*`/`ARCHIVR_PHONON2_CLI` examples and a read-only
`./models:/models:ro` mount. For Phonon-2 on CPU, build a derived image:

```dockerfile
FROM archivr:latest
RUN python3 -m venv /opt/transcribe && \
    /opt/transcribe/bin/pip install --no-deps torch --index-url https://download.pytorch.org/whl/cpu && \
    /opt/transcribe/bin/pip install fermion-research torch safetensors soundfile scipy zstandard
ENV ARCHIVR_TRANSCRIBE_ENGINES=phonon2 ARCHIVR_PHONON2_CLI=/opt/transcribe/bin/fermion
```

Mount a cache volume at the server user's `~/.cache` so downloaded weights survive container recreation. GPU
containers need the NVIDIA container toolkit and a CUDA base image.

**Building locally:**

```sh
docker build -t archivr-server .
```

The image builds `apps/web/` with Bun and compiles the Rust binary in separate build stages; no prebuilt web assets are required. The final image contains the server, built web assets, and runtime dependencies (including Chromium, Node.js, Python, Deno, and ffmpeg).
