# Application Updater

WhisperTube uses the Tauri v2 updater. The updater reads a static latest.json
manifest from the stable GitHub Release and verifies each artifact with the
embedded updater public key before installation.
Tauri requires the authenticated version in the signature to match the
manifest version. The release workflow checks this version against the Git
tag before publishing the manifest.

The app streams the package to a private temporary file and limits the
transfer to 256 MiB and 15 minutes. It verifies the mapped file with the
embedded Minisign key before handing it to Tauri's platform installer.
The manifest check and package download use the same platform certificate
trust and system proxy support. Package downloads require HTTPS.
The same size limit applies when the server omits Content-Length. On macOS,
the updater swaps bundles or preserves the old bundle when publication fails.
The pinned updater includes a local macOS patch that preserves the backup when
another entry occupies the install path during rollback.
On Linux, AppImage updates flush the staged executable before atomically
replacing the installed image in its directory. If the final directory flush
fails after replacement, the app logs a durability warning and still restarts.
On Windows, startup may clear installer packages at least 24 hours old
whose paths match the updater's staging convention. Cleanup uses the verified
file handle and preserves other files in the staging directory. An incomplete
package or failed signature verification blocks installation.

## Application release flow

1. Set the same application version in package.json,
   src-tauri/tauri.conf.json, and src-tauri/Cargo.toml.
2. Commit the versioned application changes on the intended release branch,
   normally main.
3. Push a new `vX.Y.Z` application tag matching all three version manifests. Never reuse an existing tag.
4. Run frontend/Rust checks and dependency audits locally before pushing.
   build-application-bundles.yml builds the native bundles and collects
   checksums and updater signatures. A hash-verified real CPU inference check
   must pass before artifacts are collected. There are no separate CI audit or
   quality-gate workflows.
5. The workflow validates that the tag version matches all three version
   files, generates latest.json, and publishes the GitHub Release.
6. The application checks the updater endpoint, presents the available update,
   verifies the signature, and downloads and installs the update.

Pushing a `v*` tag triggers a signed public application release. Manual runs
produce QA artifacts, including when a tag is selected as the ref.

## Updater artifact formats

The workflow uses the native Tauri updater formats:

- Windows: an .exe installer with an accompanying .exe.sig file;
- Linux AppImage: an .AppImage with an accompanying .AppImage.sig file;
- Linux Debian: a .deb with an accompanying .deb.sig file;
- macOS: an .app.tar.gz archive with an accompanying .app.tar.gz.sig file.

The two macOS runners add -x64 and -arm64 to the collected archive names so
the Intel and Apple Silicon artifacts remain distinct in the manifest.

The published application release also contains the NSIS, DMG, Debian, and
AppImage installers plus SHA-256 sidecar files. The manifest publishes separate
linux-x86_64-appimage and linux-x86_64-deb targets with their respective signed
payloads. The generic linux-x86_64 target remains an AppImage fallback. The
pinned Tauri updater 2.14.1 looks for the installed bundle's specific target
before the generic target: a Debian installation uses the .deb updater path,
while an AppImage installation uses the AppImage path. On Debian, the installed
system binary receives the package through a pipe after authorization, checks
its signature and version again, then gives dpkg a staging file owned by root.
It confirms the requested version in the package database before restarting.
A prerelease can update to the stable release with the same major, minor,
and patch numbers while it is installed or its configuration is incomplete,
even when Debian sorts the prerelease as a higher package revision.
For an update left in the `unpacked` or `half-configured` state, the updater
can retry that signed version while the release feed still offers it.
The privileged helper rechecks the exact version and package status while
holding the dpkg frontend lock. If APT or another package manager holds the
lock, wait for it to finish and retry the update in WhisperTube. If the
installed version changed, restart WhisperTube before trying again.
Closing the polkit dialog cancels the attempt. If `pkexec` is missing, the updater
uses `sudo`, which can ask for a password when WhisperTube has a controlling
terminal. For desktop sessions without an available authorization prompt, the
official .deb can be installed through the system package manager.

On macOS, installations update in place when permissions allow it. For
`/Applications/WhisperTube.app` owned by root, the application obtains
administrator authorization before installing. For a bundle owned by a member
of the macOS `admin` group, it asks for authorization if an in-place update is
denied. The application copies the verified archive into private root staging.
The launcher checks the copy against the authorized archive digest before
running its installer helper. The helper verifies the signature and version
again before replacing the bundle as root. This layout
supports `/Applications` writable by the macOS `admin` group. Use the official
DMG for other layouts that require administrator access.

## Updater endpoint

The endpoint configured in src-tauri/tauri.conf.json is:

    https://github.com/mOdrA40/WhisperTube/releases/latest/download/latest.json

The releases/latest endpoint follows the stable GitHub Release and does not
select a prerelease. Until a stable application release is published, the
endpoint may legitimately return no manifest.

## Signing key and repository secret

The updater keypair must remain stable for the lifetime of installed builds.
Changing the key after users install the application requires a deliberately
planned key migration.

Configure this repository secret:

- TAURI_SIGNING_PRIVATE_KEY: the complete updater private key in the format
  expected by the Tauri signer.

Never commit the private key, put it in a workflow log, or include it in a
public issue. The public key belongs in src-tauri/tauri.conf.json.

The current release workflow does not map a signing-key password. If the
private key is changed to a password-protected key, add the matching
TAURI_SIGNING_PRIVATE_KEY_PASSWORD secret and map it into both native build
jobs before creating a release.

## Local builds

A normal Windows installer build does not create updater artifacts:

    .\scripts\build-windows.ps1

The build scripts accept an external private-key path when updater artifacts
are deliberately enabled. Keep the path outside the repository:

    $env:TAURI_CREATE_UPDATER_ARTIFACTS = 'true'
    $env:TAURI_SIGNING_PRIVATE_KEY_PATH = '<absolute path outside the repository>'
    .\scripts\build-windows.ps1

The macOS and Linux build scripts accept the same variables. The scripts pass
the key path to Tauri when `TAURI_SIGNING_PRIVATE_KEY` is unset. An explicit
`TAURI_SIGNING_PRIVATE_KEY` takes precedence. Clear the environment variables
after the test build and do not paste the private key itself into a command or
log.

## GPU smoke tests for releases

Application releases run the CPU smoke tests as part of the native builds.
The CUDA smoke test runs on demand. Accelerator release tags still require
Metal smoke tests. Set the following variables to repository runner labels.

| Variable | Runner |
| --- | --- |
| `WHISPERTUBE_CUDA_RUNNER` | Windows x64 with an NVIDIA GPU, driver, `nvidia-smi`, PowerShell 7, and Node.js 22+ |
| `WHISPERTUBE_METAL_ARM64_RUNNER` | macOS arm64 with a Metal device, Xcode command-line tools, and Node.js 22+ |
| `WHISPERTUBE_METAL_X64_RUNNER` | macOS x64 with a Metal device, Xcode command-line tools, and Node.js 22+ |

`Build application bundles` tests the checksum-pinned upstream CUDA archive when
a manual run enables `gpu_smoke`. The test exposes a physical NVIDIA UUID to
the CLI and verifies that Whisper selects ordinal `0`. It also hides all CUDA
devices and checks the initialization diagnostic and CPU fallback.

`Build accelerator packs` tests both Metal archives produced by the build on
`accelerators-v*` tags. Each test verifies Metal inference, CPU fallback for an
invalid ordinal, and the CLI's initialization error when a test-only dynamic
library makes Metal command queue creation fail. The library is built after the
pack is downloaded for testing and is excluded from the release.

To test Metal without publishing, run `Build accelerator packs` on a branch
with `gpu_smoke` enabled. Missing runner configuration fails a requested GPU
job.

## Accelerator releases are separate

Accelerator packs use build-accelerator-packs.yml and tags matching
accelerators-v*. They are not application updater artifacts and must not use
the v* application tag namespace.

If a new accelerator pack is referenced by the application catalog, publish
the accelerator release first, synchronize its verified hashes into the
application source, and then produce a new application release. Published
accelerator assets must remain immutable for the lifetime of the application
build that references their hashes.

## Important limitations

- An installation created before updater support needs one manual installation
  of a build that includes the updater.
- The updater replaces the application bundle. User models and downloaded
  runtimes remain in application data and are managed separately.
- On Windows, the installer may request UAC and the application closes before
  installation completes.
- Updater signatures do not replace Windows Authenticode signing or Apple
  Developer ID signing and notarization.
