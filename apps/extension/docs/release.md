# Release checklist

The extension has not published a release or browser-store listing. Version 0.1.4 is an unpacked development build; a source push does not install or update browser users automatically.

## Prepare

Run commands from `apps/extension/`.

1. Review the shared UI in `../web/src` at the intended commit. Install dependencies with `bun install --frozen-lockfile`. Shared UI changes must keep both web and extension checks green.
2. Keep `manifest.json` and `package.json` versions equal, update the changelog, and review privacy/permissions and license notices.
3. Run sequentially:

   ```sh
   bun run typecheck
   bun run test:all
   bun run test:ui
   bun run zip
   ```

4. Perform the [manual checks](testing.md#manual-checks) with a disposable archive/current server. Record results and limitations; fixture checks are not live-site confirmation.
5. Validate source, `dist/manifest.json` and ZIP manifest JSON/version. Compare every ZIP file with `dist`, ensure no stale chunks, and confirm the root MIT license, React notices, four font files and two OFL notices are included. Check packaged notice links. Exclude browser profiles, credentials, local archives and generated diagnostics from source history.
6. Check documentation links and review changes for secrets, cookies and private data. Pattern scans do not guarantee that all sensitive data has been found.

## CI

The root `extension` job in [CI](../../../.github/workflows/ci.yml) builds against `apps/web/src` from the same commit and uploads `archivr-extension.zip` and `artifacts/ui/` as artifacts. Confirm the hosted result for the reviewed commit; local checks do not establish that hosted CI passed. Release packaging uses the separate tag workflow below; browser-store publication is not configured.

## Publish a release

After the manual checks and ZIP validation above, push a tag `extension-vX.Y.Z` for the reviewed commit when authorized. `X.Y.Z` must equal both `manifest.json` and `package.json` versions; otherwise the [extension release workflow](../../../.github/workflows/release-extension.yml) fails. It runs `typecheck`, `test:all`, `test:ui` and `zip`, then creates a draft GitHub release with `archivr-extension-X.Y.Z.zip` attached. A maintainer reviews the artifacts and release notes before publishing the draft.

Users extract the ZIP and load its directory through `chrome://extensions`; existing users reload the extension and affected tabs. A store submission requires a separate packaging/policy review and is not part of this workflow.

Keep generated ZIPs/previews out of version control. Preserve all bundled notices in every distributed artifact. Follow the root [contribution rules](../../../CONTRIBUTING.md) for repository operations.
