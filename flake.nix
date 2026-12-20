{
  description = "Archivr - An open-source archive manager";

  nixConfig = {
    extra-substituters = [
      "https://cache.thegeneralist01.com/"
      "https://cache.nixos.org/"
    ];
    extra-trusted-public-keys = [
      "cache.thegeneralist01.com:jkKcenR877r7fQuWq6cr0JKv2piqBWmYLAYsYsSJnT4="
    ];
  };

  inputs.nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
  # Rust builds with a separate, cacheable dependency derivation.
  inputs.crane.url = "github:ipetkov/crane";

  outputs =
    {
      nixpkgs,
      crane,
      self,
      ...
    }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    {
      packages = lib.genAttrs systems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          pyPkgs = pkgs.python312Packages;
          twitterApiClient = pyPkgs.buildPythonPackage rec {
            pname = "twitter-api-client";
            version = "0.10.22";
            format = "setuptools";
            src = pkgs.fetchPypi {
              pname = "twitter_api_client";
              inherit version;
              hash = "sha256-S5KzQRDIQroc2bJsPLaKR9xocHKniqd9Z055CsC5rbQ=";
            };
            nativeBuildInputs = [
              pyPkgs.setuptools
              pyPkgs.wheel
            ];
            propagatedBuildInputs = [
              pyPkgs.aiofiles
              pyPkgs."nest-asyncio"
              pyPkgs.httpx
              pyPkgs.tqdm
              pyPkgs.orjson
              pyPkgs.m3u8
              pyPkgs.websockets
              pyPkgs.uvloop
            ];
            pythonImportsCheck = [ "twitter" ];
            doCheck = false;
          };
          tweetPython = pkgs.python312.withPackages (ps: [
            twitterApiClient
          ]);
          # uBlock Origin Lite (MV3) — unpacked Chromium extension for headless ad-blocking.
          # Fetched from the uBOL-home GitHub releases; update version + hash together.
          ublockLite = pkgs.stdenv.mkDerivation {
            pname = "ublock-origin-lite";
            version = "2026.705.2152";
            src = pkgs.fetchurl {
              url = "https://github.com/uBlockOrigin/uBOL-home/releases/download/2026.705.2152/uBOLite_2026.705.2152.chromium.zip";
              hash = "sha256-4TbvDYbkOkDuVK17TeAbLDBcgf9O6f/vh2buGbLu4XQ=";
            };
            nativeBuildInputs = [ pkgs.unzip ];
            sourceRoot = ".";
            installPhase = ''
              mkdir -p $out
              cp -r . $out/
            '';
          };
          # I Still Don't Care About Cookies (MV3) — unpacked Chromium extension
          # for dismissing cookie consent banners during headless captures.
          # Fetched from GitHub releases; update version + hash together.
          isdcac = pkgs.stdenv.mkDerivation {
            pname = "istilldontcareaboutcookies";
            version = "1.1.9";
            src = pkgs.fetchurl {
              url = "https://github.com/OhMyGuus/I-Still-Dont-Care-About-Cookies/releases/download/v1.1.9/ISDCAC-chrome-source.zip";
              hash = "sha256-j3CrlHyy0nT0AiqXD13Tzs2OwCsGDgUYe++e48sYu8s=";
            };
            nativeBuildInputs = [ pkgs.unzip ];
            sourceRoot = ".";
            installPhase = ''
              test -f manifest.json || { echo "ERROR: manifest.json not at extension root; zip structure may have changed"; exit 1; }
              mkdir -p $out
              cp -r . $out/
            '';
          };
          # yt-dlp — pinned to a specific GitHub release rather than pulled through
          # nixpkgs. Rationale: YouTube frequently rotates player-signature/API
          # surfaces, and yt-dlp ships updates on a days-to-weeks cadence; even
          # nixos-unstable often lags by months. When the binary is stale,
          # captures fail with HTTP 403 on formats the old client can't
          # authenticate. Fetching the zipapp directly (a Python zipapp with a
          # `#!/usr/bin/env python3` shebang) lets us bump the version + hash in
          # one place without waiting on nixpkgs. Wrapped so `python3` and
          # `ffmpeg` — the two runtime deps for muxed downloads — are always on
          # PATH regardless of the caller's environment.
          #
          # Bumping: replace `version`, then run `nix hash file <url>` on the
          # new zipapp URL and paste the sri output into `hash`.
          ytDlp = pkgs.stdenv.mkDerivation {
            pname = "yt-dlp";
            version = "2026.12.12";
            src = pkgs.fetchurl {
              url = "https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp";
              hash = "sha256-ZNwj/NGDixwIXSC05gxjrdfYhH+TNI9Y8o3JHd+aB88=";
            };
            dontUnpack = true;
            nativeBuildInputs = [ pkgs.makeWrapper ];
            installPhase = ''
              mkdir -p $out/bin
              install -m 0755 $src $out/bin/yt-dlp
              wrapProgram $out/bin/yt-dlp \
                --prefix PATH : ${lib.makeBinPath [ pkgs.python312 pkgs.ffmpeg ]}
            '';
          };
          # Both capture paths use the reviewed CLI/core; the guard runner runs it on Node 22.
          # Fail explicitly if a nixpkgs update changes the reviewed CLI version. Not rebuilt
          # with another Node: that skips the binary cache and its checkPhase needs a
          # Chromium sandbox the Linux build sandbox lacks.
          singleFile =
            assert lib.assertMsg (pkgs.single-file-cli.version == "1.1.49")
              "Guarded capture requires single-file-cli 1.1.49";
            pkgs.single-file-cli;
          singleFileGuard = pkgs.runCommand "archivr-singlefile-guard" {
            nativeBuildInputs = [ pkgs.makeWrapper ];
          } ''
            mkdir -p $out/bin $out/lib/archivr-singlefile-guard
            cp ${./vendor/singlefile-guard/runner.mjs} $out/lib/archivr-singlefile-guard/runner.mjs
            makeWrapper ${pkgs.nodejs_22}/bin/node $out/bin/archivr-singlefile-guard \
              --add-flags $out/lib/archivr-singlefile-guard/runner.mjs \
              --set ARCHIVR_SINGLE_FILE_CLI_DIR ${singleFile}/lib/node_modules/single-file-cli
          '';
          # Frontend: per-system hash for the node_modules FOD.
          # bun installs platform-specific native binaries (esbuild, rollup),
          # so the hash differs between systems.
          # After a bun.lock/package.json change, on each system run:
          #   nix build .#frontend-deps --rebuild 2>&1 | grep "got:"
          # (plain `nix build .#frontend-deps` on a fresh checkout or system)
          # and paste the reported hash here. The "Update frontend deps hash"
          # workflow does this for every system and opens a PR.
          frontendDepsHash =
            {
              "aarch64-darwin" = "sha256-ufpDDvOsP5PBFdbrYZ/M/q8mNvCtT4ZvcVSvWCyAcmY=";
              "x86_64-linux" = "sha256-g53FcTxPNt4VY2Yx0MEmfsoOn8saFmr4wkVEdXgDfNU=";
              "aarch64-linux" = "sha256-uDVrAqKtRa4e+KevV5tAWnetSBDjO+qNHLkIfDMZyjI=";
            }
            .${system} or "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

          # FOD: fetch npm deps via bun.  Network is allowed; output is hashed.
          frontendDeps = pkgs.stdenv.mkDerivation {
            pname = "archivr-frontend-deps";
            version = "0.1.0";
            # Only the manifest and lockfile decide the fetched tree.
            src = pkgs.lib.fileset.toSource {
              root = ./apps/web;
              fileset = pkgs.lib.fileset.unions [
                ./apps/web/package.json
                ./apps/web/bun.lock
              ];
            };
            nativeBuildInputs = [ pkgs.bun ];
            buildPhase = ''
              export HOME=$TMPDIR
              bun install --frozen-lockfile
            '';
            installPhase = ''
              cp -r node_modules $out
            '';
            outputHash = frontendDepsHash;
            outputHashAlgo = "sha256";
            outputHashMode = "recursive";
          };

          # Build the Vite bundle using the pre-fetched node_modules.
          # Tracked files in apps/web/ flow through automatically; only the deps hash
          # (above) needs updating when bun.lock/package.json changes.
          frontendStatic = pkgs.stdenv.mkDerivation {
            pname = "archivr-frontend-static";
            version = "0.1.0";
            src = ./apps/web;
            nativeBuildInputs = [ pkgs.nodejs ];
            buildPhase = ''
              export HOME=$TMPDIR
              export BABEL_CACHE_PATH=$TMPDIR/babel-cache
              cp -r ${frontendDeps} node_modules
              chmod -R u+w node_modules
              node node_modules/vite/bin/vite.js build --outDir dist
            '';
            installPhase = ''
              cp -r dist $out
            '';
            dontFixup = true;
          };

          version = "0.1.0";
          # Rust inputs only, so edits under apps/ or docs/ do not rebuild the binaries.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              ./vendor/readability
            ];
          };
          craneLib = crane.mkLib pkgs;
          # One cargo build for both binaries, so shared dependencies compile once.
          # Tests are skipped here: CI's Rust job runs `cargo test --workspace --locked`
          # and the MCP job runs the end-to-end suite against these binaries.
          rustArgs = {
            pname = "archivr";
            inherit version src;
            strictDeps = true;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.openssl ];
            cargoExtraArgs = "--locked -p archivr-cli -p archivr-server";
            doCheck = false;
          };
          # Third-party crates only: crane swaps our sources for stubs, so this
          # derivation changes only with Cargo.lock or Cargo.toml dependency edits.
          # CI keeps it in its Nix store cache; ordinary code changes reuse it.
          cargoArtifacts = craneLib.buildDepsOnly (
            rustArgs
            // {
              # crane also runs `cargo check` by default; nothing here reuses its output.
              buildPhaseCargoCommand = "cargo build --profile release ${rustArgs.cargoExtraArgs}";
            }
          );
          archivr_unwrapped = craneLib.buildPackage (rustArgs // { inherit cargoArtifacts; });
          # Same derivation as archivr_unwrapped; only `nix run`'s default binary differs.
          # Plain `//` on purpose: overrideAttrs (lib.addMetaAttrs) would create a second build.
          withMainProgram =
            name:
            archivr_unwrapped
            // {
              meta = archivr_unwrapped.meta // {
                mainProgram = name;
              };
            };
          archivr_cli_unwrapped = withMainProgram "archivr";
          archivr_server_unwrapped = withMainProgram "archivr-server";
          archivr = pkgs.stdenv.mkDerivation {
            pname = "archivr-wrapped";
            version = "0.1.0";
            meta.mainProgram = "archivr";
            nativeBuildInputs = [ pkgs.makeWrapper ];
            buildInputs = [
              ytDlp
              singleFile
              tweetPython
              pkgs.deno
            ] ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.chromium ];
            phases = [ "installPhase" ];
            installPhase = ''
              mkdir -p $out/bin $out/libexec/archivr
              cp ${archivr_cli_unwrapped}/bin/archivr $out/libexec/archivr/archivr
              cp ${./vendor/twitter/scrape_user_tweet_contents.py} $out/libexec/archivr/scrape_user_tweet_contents.py
              chmod +x $out/libexec/archivr/scrape_user_tweet_contents.py
              # Pinned Deno is the fallback JS runtime for yt-dlp's YouTube challenge
              # solver; a newer state-dir copy from `archivr yt-dlp update` takes precedence.
              makeWrapper $out/libexec/archivr/archivr $out/bin/archivr \
                --set ARCHIVR_YT_DLP ${ytDlp}/bin/yt-dlp \
                --set ARCHIVR_DENO ${pkgs.deno}/bin/deno \
                --set ARCHIVR_FFMPEG ${pkgs.ffmpeg}/bin/ffmpeg \
                --set ARCHIVR_SINGLE_FILE ${singleFile}/bin/single-file \
                --set ARCHIVR_SINGLE_FILE_GUARD ${singleFileGuard}/bin/archivr-singlefile-guard \
                ${lib.optionalString pkgs.stdenv.isLinux "--set ARCHIVR_CHROME ${pkgs.chromium}/bin/chromium"} \
                --set ARCHIVR_TWEET_PYTHON ${tweetPython}/bin/python3 \
                --set ARCHIVR_TWEET_SCRAPER $out/libexec/archivr/scrape_user_tweet_contents.py \
                --set ARCHIVR_UBLOCK_EXT ${ublockLite} \
                --set ARCHIVR_COOKIE_EXT ${isdcac} \
                --prefix PATH : ${
                  lib.makeBinPath ([
                    ytDlp
                    singleFile
                    tweetPython
                    pkgs.deno
                  ] ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.chromium ])
                }
            '';
          };
          archivr_server = pkgs.stdenv.mkDerivation {
            pname = "archivr-server-wrapped";
            inherit version;
            meta.mainProgram = "archivr-server";
            nativeBuildInputs = [ pkgs.makeWrapper ];
            buildInputs = [ ytDlp tweetPython singleFile singleFileGuard pkgs.deno ] ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.chromium ];
            phases = [ "installPhase" ];
            installPhase = ''
              mkdir -p $out/bin $out/libexec/archivr-server $out/share/archivr-server/static
              cp ${archivr_server_unwrapped}/bin/archivr-server $out/libexec/archivr-server/archivr-server
              cp ${./vendor/twitter/scrape_user_tweet_contents.py} $out/libexec/archivr-server/scrape_user_tweet_contents.py
              chmod +x $out/libexec/archivr-server/scrape_user_tweet_contents.py
              cp -r ${frontendStatic}/* $out/share/archivr-server/static/
              # Pinned Deno is the fallback JS runtime for yt-dlp's YouTube challenge
              # solver; a newer state-dir copy from `archivr yt-dlp update` takes precedence.
              makeWrapper $out/libexec/archivr-server/archivr-server $out/bin/archivr-server \
                --set ARCHIVR_STATIC_DIR $out/share/archivr-server/static \
                --set ARCHIVR_YT_DLP ${ytDlp}/bin/yt-dlp \
                --set ARCHIVR_DENO ${pkgs.deno}/bin/deno \
                --set ARCHIVR_FFMPEG ${pkgs.ffmpeg}/bin/ffmpeg \
                --set ARCHIVR_SINGLE_FILE ${singleFile}/bin/single-file \
                --set ARCHIVR_SINGLE_FILE_GUARD ${singleFileGuard}/bin/archivr-singlefile-guard \
                ${lib.optionalString pkgs.stdenv.isLinux "--set ARCHIVR_CHROME ${pkgs.chromium}/bin/chromium"} \
                --set ARCHIVR_TWEET_PYTHON ${tweetPython}/bin/python3 \
                --set ARCHIVR_TWEET_SCRAPER $out/libexec/archivr-server/scrape_user_tweet_contents.py \
                --set ARCHIVR_UBLOCK_EXT ${ublockLite} \
                --set ARCHIVR_COOKIE_EXT ${isdcac} \
                --prefix PATH : ${lib.makeBinPath ([ ytDlp singleFile singleFileGuard tweetPython pkgs.deno ] ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.chromium ])}
            '';
          };
          archivr-all = pkgs.symlinkJoin {
            name = "archivr-all";
            paths = [
              archivr
              archivr_server
            ];
            meta.mainProgram = "archivr";
          };
        in
        {
          default = archivr-all;
          archivr-all = archivr-all;
          archivr = archivr;
          archivr-cli = archivr;
          archivr-cli-unwrapped = archivr_cli_unwrapped;
          archivr-unwrapped = archivr_cli_unwrapped;
          archivr-server = archivr_server;
          archivr-server-unwrapped = archivr_server_unwrapped;
          frontend-deps = frontendDeps;
          single-file-guard = singleFileGuard;
        }
      );

      nixosModules = {
        archivr-server = import ./deploy/nixos/archivr-server.nix { inherit self; };
        default = self.nixosModules.archivr-server;
      };

      devShells = lib.genAttrs systems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          pyPkgs = pkgs.python312Packages;
          twitterApiClient = pyPkgs.buildPythonPackage rec {
            pname = "twitter-api-client";
            version = "0.10.22";
            format = "setuptools";
            src = pkgs.fetchPypi {
              pname = "twitter_api_client";
              inherit version;
              hash = "sha256-S5KzQRDIQroc2bJsPLaKR9xocHKniqd9Z055CsC5rbQ=";
            };
            nativeBuildInputs = [
              pyPkgs.setuptools
              pyPkgs.wheel
            ];
            propagatedBuildInputs = [
              pyPkgs.aiofiles
              pyPkgs."nest-asyncio"
              pyPkgs.httpx
              pyPkgs.tqdm
              pyPkgs.orjson
              pyPkgs.m3u8
              pyPkgs.websockets
              pyPkgs.uvloop
            ];
            pythonImportsCheck = [ "twitter" ];
            doCheck = false;
          };
          tweetPython = pkgs.python312.withPackages (ps: [
            twitterApiClient
          ]);
        in
        {
          default = pkgs.mkShell {
            buildInputs = [
              pkgs.yt-dlp
              pkgs.nushell
              pkgs.uv
              pkgs.deno
              pkgs.ffmpeg
              tweetPython
            ];
            shellHook = ''
              export SHELL=${pkgs.nushell}/bin/nu
              echo "nushell dev shell active – yt-dlp, deno, uv, and tweet scraper Python on PATH"
              nu
            '';
          };
        }
      );
    };
}
