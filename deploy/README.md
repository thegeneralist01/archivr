# Deployment

| Path | Purpose |
| --- | --- |
| `docker/config.example.toml` | Annotated server config; copy to `./config/archivr-server.toml` for the root `docker-compose.yml` |
| `nixos/archivr-server.nix` | NixOS module (`services.archivr-server`), exported by the root `flake.nix` as `nixosModules.default` |

The `Dockerfile` and `docker-compose.yml` stay at the repository root because the image builds from the whole
workspace. Setup steps for both targets are in the [deployment guide](../docs/guide/deployment.md).
