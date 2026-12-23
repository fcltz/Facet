<div align="center">
  <img src="build/icon.png" alt="Facet Browsers Antidetect logo" width="120">
  <h1>Facet Browsers Antidetect</h1>
  <p>
    <strong>Many isolated browsers on your computer, one for each account.</strong><br>
    100% native Rust + Tauri v2 engine with Ungoogled Chromium, proxy, fingerprint, and optional S3 cloud sync.
  </p>
  <p>
    <a href="#install"><img alt="Windows 10 and 11, x64" src="https://img.shields.io/badge/Windows-10%20%7C%2011%20x64-5B5BF7"></a>
    <a href="#install"><img alt="Linux x64" src="https://img.shields.io/badge/Linux-x64-5B5BF7"></a>
    <a href="package.json"><img alt="Version 0.1.1" src="https://img.shields.io/badge/version-0.1.1-5B5BF7"></a>
    <a href="#features"><img alt="Português, English and Español" src="https://img.shields.io/badge/languages-PT%20%C2%B7%20EN%20%C2%B7%20ES-5B5BF7"></a>
    <a href="https://github.com/fcltz/Facet/stargazers"><img alt="GitHub stars" src="https://img.shields.io/github/stars/fcltz/Facet?label=stars&color=5B5BF7"></a>
  </p>
  <p>
    <a href="#install">Install</a> ·
    <a href="#features">Features</a> ·
    <a href="#browsers">Browsers</a> ·
    <a href="#privacy">Privacy</a> ·
    <a href="INSTALL.md">AI install guide</a> ·
    <a href="docs/ARCHITECTURE.md">Architecture</a>
  </p>
  <p><a href="README.md">Português</a> · <b>English</b> · <a href="README.es.md">Español</a></p>
</div>

Agencies, online stores, social media and QA teams need to keep many accounts on one computer without one leaking into another. Facet uses a **100% native Rust + Tauri v2 engine** (instant boot, zero Electron or Node.js in the backend) to isolate each account with its own folder, a zero-copy Tokio proxy, a fingerprint matching the IP, and **Ungoogled Chromium** managed and kept up to date automatically — running **100% locally** or, if you choose, syncing profiles between Windows and Linux via **optional S3 Cloud Sync**.

<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/profiles-dark.png">
  <img alt="Facet profile table with groups, tags, proxies with country flags, and each profile's system and browser" src="docs/images/profiles-light.png" width="100%">
</picture>
<br>
<sub>Real screenshot of the app with fictitious data. The interface is also available in Portuguese and Spanish.</sub>
</p>

## Install

| System          | Package                                                                                    | x64 | Status                              |
| --------------- | ------------------------------------------------------------------------------------------ | :-: | ----------------------------------- |
| Windows 10 / 11 | NSIS installer (`target/release/bundle/nsis/*.exe`) and binary (`target/release/Facet.exe`) | ✅  | Validated                           |
| Linux (x64)     | `.deb` / `.AppImage` packages (`target/release/bundle/`) and binary (`target/release/Facet`) | ✅  | Validated                           |
| macOS           | —                                                                                          |  —  | Base cross-platform code, no package |

Published packages live under [Releases](https://github.com/fcltz/Facet/releases). To build from source, with **Rust**, **Git** and **Node.js 24** installed:

```bash
git clone https://github.com/fcltz/Facet.git
cd Facet
npm ci          # exact dependencies from package-lock.json
npm run dist    # builds the frontend, the Rust + Tauri v2 core and generates OS packages
```

Packages are created under `target/release/bundle/nsis/` (Windows) or `target/release/bundle/deb/` and `target/release/bundle/appimage/` (Linux). On first launch, Facet automatically downloads official **Ungoogled Chromium** with **SHA-256** verification and keeps it up to date in the background.

> [!TIP]
> Asking an AI to install it on your PC? Hand it **[INSTALL.md](INSTALL.md)**: it has the step-by-step for Windows and Linux, the checks, and the precautions that keep existing profiles safe.

<details>
<summary>Requirements</summary>

- **Windows 10/11 x64** or **Linux x64**, internet access for first setup and about **3 GB free**.
- **Rust (`rustup` / `cargo`)** stable with `tauri-cli` v2 (`cargo install tauri-cli --version "^2"`).
- **Node.js 24.x** with npm (`package.json` also accepts 22.13+ and 26+) and **Git**.
- On **Windows**: WebView2 Runtime (preinstalled on Windows 10/11) and Visual Studio C++ Build Tools for Rust's MSVC toolchain. No `.NET` or `csc.exe` needed.
- On **Linux** (Debian/Ubuntu): `build-essential`, `pkg-config`, `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, `libxdo-dev` and `libssl-dev` (see the full command in [INSTALL.md](INSTALL.md)).

</details>

<details>
<summary>Run without installing</summary>

```bash
npm run dev:desktop               # launches the native Rust/Tauri app with UI live reload
npm run pack                      # builds target/release/Facet (or Facet.exe) without installer
```

- **Windows:** `.\target\release\Facet.exe`
- **Linux:** `./target/release/Facet`

</details>

<details>
<summary>Windows warned me when opening the installer</summary>

A locally built installer has no digital signature, so SmartScreen may show a warning. If you built the file yourself from this repository, use **More info → Run anyway**. Do not turn off Windows protections.

</details>

<details>
<summary>Update an installation</summary>

```bash
git pull --ff-only
npm ci
npm run dist
```

Close Facet and install over the old version. Profiles, keys and settings live in `%APPDATA%\Facet` (Windows) or `~/.config/Facet` (Linux) and are kept.

</details>

## Features

Everything a profile needs to look like a different computer, organized in a single table.

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/fingerprint-dark.png">
        <img alt="Fingerprint tab of an Android profile, with the chosen device, screen, GPU, time zone and language" src="docs/images/fingerprint-light.png" width="100%">
      </picture>
      <br><b>Desktop and mobile fingerprints</b>
      <br>Windows, macOS and Linux, or 9 Android devices and 8 iPhones, with time zone, language and location following the proxy IP.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/proxies-dark.png">
        <img alt="Proxies page with status, latency, exit IP, country, city and how many profiles use each one" src="docs/images/proxies-light.png" width="100%">
      </picture>
      <br><b>Proxies checked through the proxy itself</b>
      <br>HTTP, HTTPS and SOCKS5 with or without a password, bulk import, IP, country and latency, and IP rotation for rotating proxies.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/bulk-dark.png">
        <img alt="Bulk creation dialog preparing 25 iPhone profiles with the same prefix" src="docs/images/bulk-light.png" width="100%">
      </picture>
      <br><b>Bulk creation</b>
      <br>Up to 500 profiles at once, with system, group, tags and proxy, and a different device for each phone.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/welcome-dark.png">
        <img alt="Welcome screen with the choice between Portuguese, English and Spanish" src="docs/images/welcome-light.png" width="100%">
      </picture>
      <br><b>Guided first launch</b>
      <br>Language, light or dark theme and automatic Ungoogled Chromium download with SHA-256 verification.
    </td>
  </tr>
</table>

| Area                              | What you get                                                                                                                                                              |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Native Rust + Tauri v2 engine** | Instant boot, zero Electron/Node.js in the backend, zero-copy Tokio local proxy, parallel ZIP (`rayon`), and native SQLite (`rusqlite`).                                  |
| **Profiles**                      | Its own folder for each profile, many open at once, groups, tags, notes, colors, search, filters, bulk selection, cloning and a trash bin.                                |
| **Exclusive browser**             | **Ungoogled Chromium** downloaded on first launch and updated in the background with SHA-256 verification (with a manual path override).                                  |
| **Proxies**                       | Zero-copy Tokio local forwarder (`copy_bidirectional`) for authenticated HTTP, HTTPS (`rustls`) and SOCKS5. Assign, swap or remove in bulk.                               |
| **IP protection**                 | Refuses to open a profile if its proxy exits through your real IP. WebRTC goes through the proxy only by default.                                                         |
| **Cloud Profiles (optional)**     | S3-compatible sync (**Cloudflare R2, AWS S3, Backblaze B2, MinIO, Supabase**) with end-to-end AES-256-GCM encryption, deduplication and Windows ↔ Linux portability; 100% local when disabled. |
| **Extensions**                    | `.zip`, `.crx`, unpacked folder or Chrome Web Store link. Mark defaults for new profiles and configure them on first launch.                                              |
| **Facet extension**               | Ad and tracker blocking with the uBlock Origin lists, less wasted resources and an indicator with IP, speed and proxy usage.                                              |
| **Cookies, bundles and backup**   | JSON/Netscape cookies, `FACETENC1` bundles (`scrypt` + AES-256-GCM), manual or scheduled parallel-ZIP backups and moving the profiles folder.                             |
| **Interface**                     | Portuguese, English and Spanish, light or dark theme, and shortcuts such as <kbd>Ctrl</kbd>+<kbd>N</kbd>, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>N</kbd> and <kbd>?</kbd>. |

## Browsers

| Browser                | How it gets to Facet                                                       | Extensions                    |
| ---------------------- | -------------------------------------------------------------------------- | ----------------------------- |
| **Ungoogled Chromium** | Auto-download and background updates (6h) with SHA-256; manual path option | Loaded when the profile opens |

Facet exclusively uses **Ungoogled Chromium**, ensuring compatibility with native noise flags, isolated sessions, and zero Google background services. Your personal browser profiles are never touched: each profile opens in its own folder.

<details>
<summary>Emulation limits</summary>

- The emulated iPhone runs on Chromium, not Safari. Sites that probe the engine in depth may notice, and system fonts remain those of Windows or Linux.
- No fingerprint setting guarantees anonymity or an identity indistinguishable from a real device.
- Automatic Ungoogled Chromium updates can be disabled in **Settings → Browser** if you want to pin a specific version.

</details>

## Privacy

- **100% local by default:** profiles, proxies and settings stay on your computer (`%APPDATA%\Facet` on Windows; `~/.config/Facet` on Linux), with no required account and no telemetry.
- **Optional S3 Cloud Sync:** when enabled by you, profiles are uploaded only to your own S3-compatible bucket (R2, AWS, B2, MinIO, Supabase), with optional client-side **AES-256-GCM** end-to-end encryption before upload.
- **Native system vault:** proxy passwords, IP-rotation URLs and S3/E2E keys are encrypted with DPAPI on Windows and `AES-256-GCM` (`secret-tool` / local `0600` key) on Linux.
- **Per-profile isolation:** each profile keeps cookies, cache and site data in a separate folder.
- **Network protection:** IP and location checks of a proxy go through the proxy itself, and leak protection compares the exit IP with your real IP.
- **Official sources:** the extension indicator queries Cloudflare for IP/speed; Ungoogled Chromium is downloaded from official GitHub releases with mandatory SHA-256 verification.
- **Handle exports carefully:** exported cookies and backups grant access to accounts; keep them private or protect bundles with a strong password (`FACETENC1`).

## Development

| Command                    | Purpose                                                              |
| -------------------------- | -------------------------------------------------------------------- |
| `npm run dev:desktop`      | Open the native app (Rust + Tauri v2) with UI live reload            |
| `npm run typecheck`        | Check TypeScript types                                               |
| `npm run lint`             | Run ESLint                                                           |
| `npm test`                 | Unit and integration tests                                           |
| `npm run test:e2e`         | Test the interface with Playwright and `facet-test-server`           |
| `npm run docs:images`      | Regenerate the README images with fictitious data                    |
| `npm run build`            | Build frontend and Tauri release binary                              |
| `npm run pack`             | Build the executable binary without an installer                     |
| `npm run dist`             | Build the NSIS installer (Windows) or `.deb`/`.AppImage` (Linux)     |
| `cargo test -p facet-core` | Run the Rust unit and integration test suite                         |

**Stack:** Rust · Tauri v2 · Tokio · SQLite (`rusqlite`) · React · TypeScript · Vite · Tailwind CSS · shadcn/ui · Zustand · TanStack Table · Playwright · Vitest.

Code structure, local data and internals are described in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) (in Portuguese).

## Contributing

- Report bugs in [Issues](https://github.com/fcltz/Facet/issues) with the Facet version, OS (Windows or Linux) and the steps to reproduce.
- Remove passwords, S3 keys, cookies, tokens and personal data from screenshots and logs before sharing.
- Run `npm run typecheck`, `npm run lint`, `npm run test -- tests/unit` and `cargo test -p facet-core` before proposing a change.
- Keep texts in Portuguese, English and Spanish in `src/renderer/i18n` and `resources/facet-extension/_locales`, and keep all three READMEs in sync.
- AI agents should follow [AGENTS.md](AGENTS.md).

## License

No license has been chosen for the Facet code yet. The filter lists bundled with the extension keep their own licenses (GPL-3.0, CC BY-SA 3.0 and others), described in [NOTICE.txt](resources/facet-extension/NOTICE.txt).
