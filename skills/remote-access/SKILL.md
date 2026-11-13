---
name: remote-access
description: Mac ↔ WSL ↔ Windows fleet; use to run something on the other machine, open a URL or file in Aside, move files or clipboard between them, reach a dev server port, or when a machine, SSH or WSL is unreachable or after a crash or reboot.
---

Three machines on Tailscale. Agents run on either the Mac or WSL. Run `remote-access` commands on WSL (from the Mac, over `ssh <host>`); only `recover` needs the Mac.

- **Mac**: runs Aside and agents.
- **WSL**: runs agents; `ssh <host>` (config `host`).
- **Windows**: recovery path only; `ssh <windows.host>` on port 2222, PowerShell.

Config: `~/Library/Application Support/remote-access/config.json` (Mac), `~/.config/remote-access/config.json` (WSL).

| Command | Does |
|---|---|
| `remote-access status [--json]` | every service + Windows crash report; nonzero if one is down |
| `remote-access mac [-- COMMAND]` | Mac shell, or one command on the Mac |
| `scp -F ~/.config/remote-access/mac-ssh.conf FILE MAC:PATH` | copy to the Mac (reverse the args to copy back) |
| `remote-access open URL_OR_PATH` | URL → Aside; file → Mac `~/Downloads/WSL`, opened |
| `pbcopy` / `pbpaste` | Mac clipboard |
| `remote-access forward PORT [MAC_PORT] &` | WSL `localhost:PORT` on Mac `127.0.0.1:MAC_PORT` until killed |
| `remote-access start` / `stop` / `restart` / `logs` | Mac app tunnel (launchd) |
| `remote-access skills-sync [--prefer mac\|wsl]` | sync `~/.agents/skills` |
| `remote-access gcloud-login` / `claude-login` | logins approved on the Mac |
| `remote-access recover` (Mac) | WSL down, Windows up: crash report, restart WSL |

If Windows is unreachable too (laptop off Tailscale), a human must go to the machine; say so.

Ask before `wsl --shutdown` or restarting WSL; it kills running agents.

Never:

- run Windows sshd on port 22 (WSL's sshd owns it under mirrored networking);
- run `init`, `install`, `install-helpers` or `uninstall` unasked; they're setup.
