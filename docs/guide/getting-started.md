# Getting started

Create an archive, start Archivr, and create its owner account.

## Quick Start

### With Nix

```sh
# Create an archive
nix run github:thegeneralist01/archivr#archivr -- init ./my-archive --name "My Archive"

# Archive something
nix run github:thegeneralist01/archivr#archivr -- archive https://www.youtube.com/watch?v=dQw4w9WgXcQ

# Start the web UI (reads ./archivr-server.toml)
nix run github:thegeneralist01/archivr#archivr-server
```

Create `archivr-server.toml` next to where you run the command:

```toml
auth_db_path = "/absolute/path/to/archivr-auth.sqlite"

[[archives]]
id = "personal"
label = "Personal"
archive_path = "/absolute/path/to/my-archive/.archivr"
```

Then open `http://127.0.0.1:8080`. On the first visit you will be prompted to create the owner account (headless
hosts: see [First run](#first-run-creating-the-owner)).

### With Docker

```sh
mkdir config
cp deploy/docker/config.example.toml config/archivr-server.toml
# Edit config/archivr-server.toml

# Initialize the archive on the persistent volume (run once)
docker compose run --rm archivr archivr init \
  /data/archives/main /data/archives/main/.archivr/store \
  --name "Main Archive"

docker compose up -d
```

Open `http://localhost:8080`. See [Hosting with Docker](deployment.md#hosting-with-docker) for volume layout and Twitter/X credential setup.

## First run: creating the owner

Users, sessions, API tokens and instance settings live in the auth database at `auth_db_path` (the NixOS module pins it
to `/var/lib/archivr-server/archivr-auth.sqlite`), separate from the archives. A fresh auth database has no users,
and until an owner exists every route outside `/api/auth/*`, the page shell, static assets and `/health` answers `503`
with `{"error":"setup_required"}`.

Setup is unauthenticated: whoever completes it first becomes the owner. Create the owner yourself before the server is
reachable by anyone else: keep `listenAddress` on loopback (the default) and, on a headless host, either run the
commands below on the host or open the web UI through an SSH tunnel (`ssh -L 8080:127.0.0.1:8080 host`).

```sh
# {"setup_required":true} until an owner exists
curl -sS http://127.0.0.1:8080/api/auth/setup

# Create the owner; read the password without echoing it or saving it in shell history.
read -rs ARCHIVR_PASSWORD
jq -n --arg username owner --arg password "$ARCHIVR_PASSWORD" '{$username, $password}' |
  curl -sS -H 'Content-Type: application/json' --data-binary @- http://127.0.0.1:8080/api/auth/setup
unset ARCHIVR_PASSWORD
```

`POST /api/auth/setup` takes `{"username", "password"}` (password at least 8 characters) and returns `201` with the
new owner's `user_uid` and `username`. It does not sign you in; log in through the UI or `POST /api/auth/login`.
Once an owner exists it answers `409 already_configured`, and further accounts are created by an owner or admin in
Settings.
