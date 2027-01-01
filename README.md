# Guild Foundry AI

AI-native personal assistant, multi-model collaboration studio, and developer workstation for the Linux desktop. Built with **Tauri 2** (Rust backend) + **React + TypeScript + Vite** (frontend) + **SQLite** + in-process **llama.cpp / whisper.cpp / Kokoro ONNX**.

## Download & Install (Out of the Box — No Building Required)

Grab the latest pre-built Linux installer from the **Releases** page on GitHub:

- **Debian / Ubuntu / Zorin OS (`.deb` — recommended):**
  Download `guild-foundry-ai_*.deb` and double-click it (or run `sudo apt install ./guild-foundry-ai_*.deb`).
- **Any Linux Distro (`.AppImage`):**
  Download `guild-foundry-ai_*.AppImage`, run `chmod +x guild-foundry-ai_*.AppImage`, and double-click to launch.

*(Optional runtime extras for desktop tools: `sudo apt install -y bubblewrap libreoffice ffmpeg wl-clipboard grim` on Wayland, or `xclip gnome-screenshot` on X11.)*

## Highlights

- **Personal Agent:** Streaming chat, multi-conversation sidebar, Vision image input, native tool calling, collapsible reasoning traces, Live Artifacts Preview (HTML/SVG/Mermaid/Localhost), reusable `/slash` Skills, Privacy/Failover Autopilot, Quick Ask (`Ctrl+Shift+Space`), and Full-Duplex Live Voice (VAD + sentence-streamed Kokoro TTS + barge-in).
- **Strict Local-Only Computer Control + Agent's Own Computer:** Dedicated LibreOffice (`system.libreoffice`), local app launcher (`system.run_program`), package manager (`system.package`), disk cleanup, screen capture, clipboard, and Twilio phone/SMS tools — all strictly local-only and express-permission-gated — plus an isolated `bubblewrap` sandbox computer (`computer.*` & `code.run_python`) for the agent's own workspace.
- **Conference Room & Blind Arena:** 1–4 concurrent models debating, voting, and synthesizing answers, with Blind Arena Mode, a SQLite Personal Leaderboard, and one-click **Ship in App Builder →** handoff.
- **App Builder Studio & Projects IDE:** Multi-agent DAG orchestrator, Monaco editor, sandboxed terminal, Git + worktrees, checkpoints, and templates.
- **Offline Memory & Local Document Vault (RAG):** Model-isolated semantic memory plus an offline folder-indexing Document Vault with file/chunk citations (`rag.search_docs`).
- **MCP 2025-11-25 Gateway & Official Registry:** Streamable HTTP, legacy SSE, stdio, OAuth 2.1 + PKCE + DCR, built-in Official MCP Registry search, and 1-click presets (Playwright, GitHub, Context7, DBHub, Sequential Thinking, Memory, Brave, Tavily, Firecrawl).

Full specification: `docs/Guild_Foundry_AI_Zorin_OS_Master_Prompt.pdf`
Build progress: `CHECKLIST.md`

## Architecture rule

The Rust layer owns **all** privileged operations: filesystem, processes,
credentials (system keyring), notifications, tray, window management,
subprocesses, terminal, local database, OS detection, permissions. The web
frontend owns presentation and application state only. The frontend never
receives unrestricted filesystem / shell / credential / process capabilities.

## Prerequisites (build machine)

- Rust toolchain (rustup): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- Node.js 22+
- Tauri 2 Linux dependencies (Debian/Ubuntu family):

```sh
sudo apt update
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev patchelf libsecret-1-dev libglib2.0-dev pkg-config
```

**Important**: The `libsecret-1-dev` and related system packages are required for
OS keyring access (credential storage). Without them, provider API keys and
other secrets cannot be stored securely.

**Native engines (local models + offline voice):** the app compiles llama.cpp
(local GGUF inference) and whisper.cpp (offline transcription) from source:

```sh
sudo apt install cmake clang libclang-dev
# optional, only for local speech OUTPUT (Kokoro ONNX):
sudo apt install espeak-ng
```

## Develop

```sh
npm install
python3 scripts/gen_icons.py   # regenerate PNG/ICO icons (not committed)
npm run tauri:dev
```

Frontend-only (browser / PWA preview):

```sh
npm run dev
```

## Build

```sh
npm run tauri:build        # produces .deb and .AppImage (bundle.targets)
```

## Verify

```sh
npm ci                       # install (needs a filesystem with exec bits — see below)
npm run typecheck            # TypeScript, renderer
npm run build:frontend       # Vite production bundle

cd src-tauri                 # there is no Cargo.toml at the repo root
cargo check --all-targets
cargo test
cargo clippy --all-targets
```

Rust **1.80+** is required (`rust-version` in `src-tauri/Cargo.toml` is
authoritative). CI runs all of the above on every push.

> **Building from a flash drive?** exFAT/NTFS/FAT32 cannot store Unix execute
> bits, so `npm run typecheck` fails with `sh: tsc: Permission denied` and
> `chmod` is a silent no-op. Copy the checkout to a real filesystem first — see
> [`docs/linux-quickstart.md`](docs/linux-quickstart.md) §3a.

Status is tracked in `CHECKLIST.md`: **COMPILE-VERIFIED** items build, lint and
pass `cargo test`; **NOT VERIFIED** items still need a native run with live
provider keys or an MCP server.

## PWA fallback

The same frontend bundle runs as a browser PWA (`public/manifest.webmanifest`,
`public/sw.js`). Native-only capabilities are never faked: the UI displays
**"Desktop Capability Required"** instead of failing silently.

## License

Apache License 2.0 — see [LICENSE](LICENSE).
