# Usage guide

[繁體中文](usage.md) | English | [Back to README](../README.en.md)

## Use with agents

With the Skill installed, agents check for existing services before deciding whether to reuse or start one. Preview the installation with `--dry-run` first:

```text
agent-proc init --global --platform opencode,claudecode --dry-run
agent-proc init --global --platform opencode,claudecode
```

| Platform | Global install path |
| --- | --- |
| `opencode` | `~/.config/opencode/skills/agent-proc/SKILL.md` |
| `claudecode` | `~/.claude/skills/agent-proc/SKILL.md` |
| `agents` | `~/.agents/skills/agent-proc/SKILL.md` |

- Running `agent-proc init` alone opens an interactive menu. Use `--project <path>` to install into a single project.
- Custom root directories are supported through `XDG_CONFIG_HOME` (OpenCode) and `CLAUDE_CONFIG_DIR` (Claude Code); both must be absolute paths.
- Platform settings, `CLAUDE.md`, and `AGENTS.md` are never modified. An existing file with different content is reported as a conflict, and is backed up and replaced only with `--force`.
- Restart your agent session after installation to load the Skill.

## Commands

| Command | Purpose |
| --- | --- |
| `ensure <name> -- <argv...>` | Start a service, or reuse it if it is already running. |
| `list [--all] [--history] [--refresh]` | List services in the current project; `--all` covers every project and `--history` includes stopped records. |
| `inspect <scope> [--refresh]` | Show the process tree, process boundary, and reuse evidence. |
| `logs <scope> [--lines <n>] [--bytes <n>] [--follow]` | Read or follow logs; Ctrl+C only stops following. |
| `stop <scope> [--dry-run]` | Preview or stop a single service. |
| `discover --project <path>` | List external services in a project, read-only. |
| `doctor` | Diagnose the daemon, database, platform limits, and suspicious records. |
| `surfaces` | Show where services can run, and why. |
| `daemon start\|status\|stop` | Manage the daemon; stopping it does not stop services. |
| `init` | Install the agent Skill. |
| `mod install`, `mod open --split` | Install or open the Herdr App panel. |

Run `agent-proc --help` for all options. Agents and scripts should add `--json`; rely on `process_status` and `cleanup.complete` to confirm a stop.

### Foreground mode

`ensure` and `start` run services in the background by default. For manual use, add `--foreground` (or `-f`) to keep showing logs:

```text
agent-proc ensure frontend -f --port 5173 -- npm run dev
```

In this mode, pressing Ctrl+C or closing the terminal window **stops the service**, even if it was originally started from another terminal. Foreground mode cannot be combined with `--json` and is not meant for agents or scripts. If the CLI is force-killed, the service may keep running in the background; use `stop` to stop it.

## Herdr App panel

After installing the panel, choose "agent-proc 服務" from the Herdr App command palette, or open it from the command line:

```text
agent-proc mod install
agent-proc mod open --split
```

The panel shows services and recent logs for the current project or all projects, starts a service from a single command, and stops one after you preview and confirm the affected processes. The command field does not support pipes, redirection, variable expansion, or chained commands. After updating the CLI, run `agent-proc mod install --force` to back up and update the panel.

To show the number of running services in the status bar, add this to the status bar `row` in your personal layout:

```json
{ "id": "agent-proc", "type": "block", "size": { "px": 80 },
  "content": { "mod": "agent-proc-services", "props": { "role": "status" } } }
```

The panel manages services that the daemon runs in the background. Starting services directly in a Herdr terminal pane (`--surface herdr`) is not available yet and currently returns `SURFACE_UNAVAILABLE`.

## Data and privacy

All data stays on your machine. `agent-proc` has no telemetry, remote management, or HTTP interface. The CLI and daemon communicate over a named pipe (Windows) or a Unix socket.

| Platform | Data directory |
| --- | --- |
| Windows | `%LOCALAPPDATA%\agent-proc` |
| Linux | `$XDG_STATE_HOME/agent-proc`, defaulting to `~/.local/state/agent-proc` |
| macOS | `~/Library/Application Support/agent-proc` |

The directory contains a SQLite database and service logs. Common secret fields in launch arguments are masked before being saved, but logs are the raw output of each service and may contain sensitive information that the service prints. Review them before sharing.

### Environment variables

The daemon reads these settings when it starts:

| Variable | Purpose |
| --- | --- |
| `AGENT_PROC_STATE_DIR` | Custom data directory. |
| `AGENT_PROC_HEALTH_INTERVAL_SECONDS` | Health check interval; 15 seconds by default, `0` to disable. |
| `AGENT_PROC_LOG_WARN_BYTES` | Log size warning threshold; 100 MiB by default. |
| `AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS`, `AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES` | Clean up old logs of stopped services; enabled only when both are set. |

