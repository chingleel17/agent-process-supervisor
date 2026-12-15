# agent-proc

> The dev servers your AI agents start shouldn't become processes nobody owns.

[繁體中文](README.md) | English

<p>
  <a href="https://github.com/chingleel17/agent-process-supervisor/actions/workflows/rust.yml"><img src="https://img.shields.io/github/actions/workflow/status/chingleel17/agent-process-supervisor/rust.yml?branch=main&style=for-the-badge&label=CI" alt="CI status"></a>
  <img src="https://img.shields.io/badge/version-0.1.0-2563eb?style=for-the-badge" alt="Version 0.1.0">
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-475569?style=for-the-badge" alt="Platform Windows, Linux, macOS">
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-16a34a?style=for-the-badge" alt="License MIT OR Apache-2.0"></a>
  <img src="https://img.shields.io/badge/stack-Rust%20%2B%20SQLite-f97316?style=for-the-badge" alt="Stack Rust and SQLite">
</p>

## Why this project exists

AI coding agents often start Vite, an API, or a watcher on their own. Once is harmless. With several agents working across several projects, things change:

- A service is already running, but another agent starts a second copy and ports begin to clash.
- Service output spills into the agent conversation and buries what matters.
- Agents exit and leave processes behind, with no hint of who started them or for which project.
- Cleaning up means guessing from a port or process name, so it is easy to kill the wrong thing.

The obvious answer is to stop an agent's services when the agent exits. But that service may be open in your browser, or in use by another agent. **An agent finishing its work does not mean its services can stop.**

That is why `agent-proc` exists. It separates services from the agent lifecycle and keeps track of them in one shared local supervisor, so you and all your agents see the same list.

## What it solves

| Before | With agent-proc |
| --- | --- |
| Every agent starts its own copy | Existing services are found first and reused if running |
| Services may vanish when an agent or terminal closes | Services keep running until you ask them to stop |
| No idea what is still running or who started it | One list of services, status, and logs across projects |
| Guessing by port or process name, then force-killing | Preview the impact, then stop only after verifying process identity |

## What it looks like

The first agent starts the frontend:

```text
agent-proc ensure frontend --port 5173 -- npm run dev
結果：STARTED
```

Later, another agent makes the same request in the same project and gets the same service, not a second copy:

```text
agent-proc ensure frontend --port 5173 -- npm run dev
結果：REUSED_EXISTING
```

The service is still running after both agents exit. When you no longer need it, you stop it yourself:

```text
agent-proc stop frontend
```

You rarely need to type these commands. With the bundled Skill installed, OpenCode and Claude Code know to look first, then reuse or start. CLI messages are currently in Traditional Chinese (「結果」 means "result"); status codes and JSON field names are in English.

## Principles

- **Stopping is always a human decision**: An offline agent, a timeout, or an unhealthy service never triggers an automatic stop or restart.
- **When unsure, do nothing**: If process identity cannot be verified, the stop is refused. It never falls back to guessing by port or name.
- **Look, but don't touch**: Services you started yourself can be discovered and reused, but are never taken over or stopped.
- **Install once**: No per-project setup and no service registration.
- **Data stays local**: No telemetry, remote management, or HTTP interface.

It is not a production process manager or a container orchestrator. It focuses on the local development environment you share with AI agents.

## Getting started

You need [rustup](https://rustup.rs/) and a C compiler:

```text
git clone https://github.com/chingleel17/agent-process-supervisor.git
cd agent-process-supervisor
cargo install --path crates/cli --locked
agent-proc init
```

`agent-proc init` opens a menu where you choose which agents get the Skill. See the [usage guide](docs/usage.en.md) for all commands, the Herdr App panel, and configuration.

## Project status

The project is under development with no official release yet, so commands and data formats may change. Windows 11 is the primary acceptance platform. The basic workflow is verified on Linux; macOS builds, but the latest version is not fully verified. See the [platform acceptance matrix](docs/platform-matrix.md) (in Traditional Chinese).

## Learn more

- [Usage guide](docs/usage.en.md): commands, agent Skill, Herdr App panel, data locations, and environment variables
- [Project specification](docs/planning/agent-process-supervisor-project-spec.md) (in Traditional Chinese): design decisions, safety model, and later phases
- [Contributing guide](CONTRIBUTING.md) (in Traditional Chinese): development setup, project structure, and quality checks
- [Security policy](SECURITY.md): report vulnerabilities privately

If you have run into the same problems, share your use case or report an issue on [GitHub Issues](https://github.com/chingleel17/agent-process-supervisor/issues), in Chinese or English.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
