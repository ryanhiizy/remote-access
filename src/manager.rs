use crate::Res;
use crate::config::{Config, LABEL, MAC, Paths, locations, plist, pretty, shell_quote, tunnel_args, tunnel_script};
use crate::helpers::{EARLYOOM_SETTINGS, EARLYOOM_TARGET, ZRAM_TARGET, ZRAM_UNIT};
use crate::process::{DEFAULT_TIMEOUT, Output, capture, run, strings, uid};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub fn private_write(file: &Path, text: impl AsRef<[u8]>, mode: u32) -> Res<()> {
    let fail = |error: std::io::Error| format!("{}: {error}", file.display());
    if let Some(parent) = file.parent() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(fail)?;
    }
    let temporary = PathBuf::from(format!("{}.{}.tmp", file.display(), std::process::id()));
    let mut out =
        fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&temporary).map_err(fail)?;
    out.write_all(text.as_ref()).map_err(fail)?;
    fs::rename(&temporary, file).map_err(fail)?;
    fs::set_permissions(file, fs::Permissions::from_mode(mode)).map_err(fail)
}

/// Direct SSH to WSL (not through the tunnel), for setup and status.
fn ssh(config: &Config, script: &str) -> Res<String> {
    let mut args = strings([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=10",
    ]);
    args.extend([config.host.clone(), "/bin/sh -s".into()]);
    run("/usr/bin/ssh", &args, Some(script), DEFAULT_TIMEOUT)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, byte)| n | u32::from(*byte) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { BASE64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// -EncodedCommand takes UTF-16LE base64, which avoids nested quoting.
fn encoded(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&utf16)
}

/// Windows OpenSSH runs commands in Windows PowerShell.
pub fn powershell(script: &str) -> String {
    format!("powershell -NoProfile -NonInteractive -EncodedCommand {}", encoded(script))
}

/// Full path: this WSL leaves the Windows PATH out.
const POWERSHELL: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";

pub fn windows_ssh_args(config: &Config, command: &str) -> Res<Vec<String>> {
    let windows =
        config.windows.as_ref().ok_or("Add \"windows\": {} to the config and run windows/setup.ps1 first.")?;
    let mut args = strings([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=10",
        "-p",
    ]);
    args.extend([windows.port.to_string(), windows.host.clone(), command.into()]);
    Ok(args)
}

/// Windows System log for the last 7 days, as one JSON line: last bugcheck (WER 1001),
/// unexpected shutdowns (Kernel-Power 41, EventLog 6008), planned restarts (1074),
/// last boot and GPU drivers. Newest first.
pub const CRASH_SCRIPT: &str = r#"$ProgressPreference = 'SilentlyContinue'
$events = @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; Id = 41, 1001, 1074, 6008; StartTime = (Get-Date).AddDays(-7) } -ErrorAction SilentlyContinue)
$bug = $events | Where-Object { $_.Id -eq 1001 -and $_.ProviderName -like '*WER-SystemErrorReporting' } | Select-Object -First 1
$bugcheck = if ($bug) {
  $text = "$($bug.Properties[0].Value)"
  $code = if ($text -match '0x([0-9a-fA-F]+)') { '0x{0:x}' -f [Convert]::ToInt64($Matches[1], 16) } else { $text }
  [ordered]@{ time = $bug.TimeCreated.ToString('s'); code = $code }
}
$report = [ordered]@{
  lastBoot = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToString('s')
  bugcheck = $bugcheck
  unexpected = @($events | Where-Object { $_.Id -in 41, 6008 } | Select-Object -First 10 | ForEach-Object { [ordered]@{ time = $_.TimeCreated.ToString('s'); event = $_.Id } })
  restarts = @($events | Where-Object Id -eq 1074 | Select-Object -First 5 | ForEach-Object {
    [ordered]@{ time = $_.TimeCreated.ToString('s'); process = ("$($_.Properties[0].Value)" -replace ' \(.*$' | Split-Path -Leaf); reason = "$($_.Properties[2].Value)" } })
  gpu = @(Get-CimInstance Win32_VideoController | ForEach-Object { [ordered]@{ name = $_.Name; driver = $_.DriverVersion } })
}
ConvertTo-Json -InputObject $report -Depth 3 -Compress
"#;

/// The report's JSON line, or an error object when Windows answered but it did not parse.
fn parse_crash(output: &Output) -> Value {
    // trim_end drops the \r of Windows line endings.
    let line = output.stdout.lines().map(str::trim_end).rev().find(|line| line.starts_with('{')).unwrap_or("");
    serde_json::from_str(line).unwrap_or_else(|_| {
        let detail = output.stderr.trim();
        json!({ "error": if detail.is_empty() { "unreadable crash report" } else { detail } })
    })
}

/// Mac: over Windows SSH; None when it is down.
pub fn crash_report(config: &Config) -> Option<Value> {
    let args = windows_ssh_args(config, &powershell(CRASH_SCRIPT)).ok()?;
    let output = capture("/usr/bin/ssh", &args, None, Duration::from_secs(30)).ok()?;
    if output.timed_out || output.status == Some(255) {
        return None;
    }
    Some(parse_crash(&output))
}

/// WSL: through interop, which runs it as the signed-in Windows user. None without interop.
fn local_crash_report() -> Option<Value> {
    let mut args = strings(["-NoProfile", "-NonInteractive", "-EncodedCommand"]);
    args.push(encoded(CRASH_SCRIPT));
    let output = capture(POWERSHELL, &args, None, Duration::from_secs(30)).ok()?;
    (!output.timed_out).then(|| parse_crash(&output))
}

/// A few lines for people; the JSON keeps every field.
pub fn crash_text(crash: &Value) -> Vec<String> {
    let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
    if let Some(error) = crash["error"].as_str() {
        return vec![format!("crash report: {error}")];
    }
    let mut lines = vec![format!("last boot: {}", text(&crash["lastBoot"]))];
    if crash["bugcheck"].is_object() {
        lines.push(format!("bugcheck: {} at {}", text(&crash["bugcheck"]["code"]), text(&crash["bugcheck"]["time"])));
    }
    if let Some(events) = crash["unexpected"].as_array().filter(|events| !events.is_empty()) {
        let count = |id: u64| events.iter().filter(|event| event["event"] == id).count();
        lines.push(format!(
            "unexpected shutdowns (7d): 41×{} 6008×{}, last {}",
            count(41),
            count(6008),
            events.iter().map(|event| text(&event["time"])).max().unwrap_or_default()
        ));
    }
    if let Some(restart) = crash["restarts"].as_array().and_then(|restarts| restarts.first()) {
        lines.push(format!(
            "last restart: {} by {}: {}",
            text(&restart["time"]),
            text(&restart["process"]),
            text(&restart["reason"])
        ));
    }
    if let Some(gpus) = crash["gpu"].as_array().filter(|gpus| !gpus.is_empty()) {
        let gpus: Vec<String> =
            gpus.iter().map(|gpu| format!("{} {}", text(&gpu["name"]), text(&gpu["driver"]))).collect();
        lines.push(format!("gpu: {}", gpus.join(", ")));
    }
    lines
}

/// Last crash dump, keep-alive state and distro states, then restart the keep-alive task.
/// WSL starts from Task Scheduler, outside this SSH session's job, so it survives the
/// session closing (Windows sshd kills the processes a session starts).
pub const RECOVER_SCRIPT: &str = r#"$f = Get-ChildItem "$env:LOCALAPPDATA\Temp\wsl-crashes" -File -ErrorAction SilentlyContinue | Sort-Object LastWriteTime | Select-Object -Last 1
if ($f) { "last crash: $($f.Name) $($f.LastWriteTime.ToString('s'))" } else { 'last crash: none' }
$i = Get-ScheduledTaskInfo -TaskName 'WSL keep-alive' -ErrorAction SilentlyContinue
if ($i) { "keep-alive: last run $($i.LastRunTime.ToString('s')), result 0x$($i.LastTaskResult.ToString('X'))" } else { 'keep-alive: task missing; run windows/setup.ps1' }
$env:WSL_UTF8 = '1'
wsl.exe -l -v | Where-Object { $_.Trim() }
Enable-ScheduledTask -TaskName 'WSL keep-alive' | Out-Null
Start-ScheduledTask -TaskName 'WSL keep-alive'
"#;

fn tcp_ready(port: u16, timeout: Duration) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), timeout).is_ok()
}

/// Runs on WSL, so every check crosses the tunnel the way agents use it. Checks run
/// in parallel, so a down service costs its own timeout, not the sum.
pub fn probe_script(config: &Config) -> String {
    let mut checks = Vec::new();
    if let Some(app) = &config.app {
        checks.push(format!(
            "{{ code=$(curl -s -o /dev/null -w '%{{http_code}}' --max-time 3 http://127.0.0.1:{}/ || true)
case \"$code\" in [1-5][0-9][0-9]) echo 'app ready';; *) echo 'app unavailable';; esac; }} &",
            app.remote_port
        ));
    }
    if let Some(login) = &config.mac_login {
        checks.push(format!(
            "{{ if timeout 8 ssh -F \"$HOME/.config/remote-access/mac-ssh.conf\" {} uname -s 2>/dev/null | grep -qx Darwin; then echo 'macLogin ready'; else echo 'macLogin unavailable'; fi; }} &",
            shell_quote(&login.address)
        ));
    }
    // install-helpers prints its root commands when sudo would prompt, so an unrun step or a hand
    // edit leaves WSL without the swap and OOM settings that keep it from freezing.
    checks.push(format!(
        "{{ if systemctl is-active --quiet zram-swap && systemctl is-active --quiet earlyoom && printf %s {} | cmp -s - {ZRAM_TARGET} && printf %s {} | cmp -s - {EARLYOOM_TARGET}; then echo 'memoryGuard ready'; else echo 'memoryGuard drifted'; fi; }} &",
        shell_quote(ZRAM_UNIT),
        shell_quote(EARLYOOM_SETTINGS)
    ));
    checks.push("wait".into());
    checks.join("\n")
}

fn launchctl(args: &[String]) -> Res<String> {
    run("/bin/launchctl", args, None, DEFAULT_TIMEOUT)
}

/// Read only enough of the tunnel log to recover the last 30 complete lines.
pub fn recent_log(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let end = file.metadata()?.len();
    let mut window = 8192;
    let mut bytes = Vec::new();
    loop {
        let offset = end.saturating_sub(window);
        file.seek(SeekFrom::Start(offset))?;
        bytes.resize((end - offset) as usize, 0);
        file.read_exact(&mut bytes)?;
        // The first fragment may start in the middle of a UTF-8 code point.
        let lines = if offset == 0 {
            Some(&bytes[..])
        } else {
            bytes.iter().position(|b| *b == b'\n').map(|i| &bytes[i + 1..])
        };
        if let Some(lines) = lines {
            let text = std::str::from_utf8(lines).map_err(io::Error::other)?;
            let mut tail: Vec<_> = text.trim_end().lines().rev().take(30).collect();
            if offset == 0 || tail.len() == 30 {
                tail.reverse();
                return Ok(tail.join("\n"));
            }
        }
        window = window.saturating_mul(2);
    }
}

fn agent_state(name: &str) -> &'static str {
    match launchctl(&[String::from("print"), format!("gui/{}/{name}", uid())]) {
        Ok(output) if output.contains("state = running") => "running",
        Ok(_) => "restarting",
        Err(_) => "not loaded",
    }
}

pub struct Report {
    pub json: Value,
    pub healthy: bool,
}

pub fn status(config: &Config) -> Report {
    let probe = probe_script(config);
    // Separates "Windows down" (laptop off or offline) from "WSL down" (recover).
    let (windows, local_crash, tunnel, output) = thread::scope(|scope| {
        let tunnel = MAC.then(|| scope.spawn(|| agent_state(LABEL)));
        let windows = (MAC && config.windows.is_some()).then(|| scope.spawn(|| crash_report(config)));
        let local_crash = (!MAC).then(|| scope.spawn(local_crash_report));
        let output =
            if MAC { ssh(config, &probe) } else { run("/bin/sh", &strings(["-s"]), Some(&probe), DEFAULT_TIMEOUT) };
        let join = |check: thread::ScopedJoinHandle<_>| check.join().unwrap_or(None);
        (windows.map(join), local_crash.and_then(join), tunnel.map(|t| t.join().unwrap_or("not loaded")), output)
    });
    let found: Vec<(&str, &str)> =
        output.as_deref().unwrap_or("").lines().filter_map(|line| line.split_once(' ')).collect();
    let mut services = Map::new();
    for name in config.service_names().into_iter().chain(["memoryGuard"]) {
        let state = found.iter().find(|(found, _)| *found == name).map_or("unavailable", |(_, state)| *state);
        services.insert(name.into(), state.into());
    }
    let mut healthy = services.values().all(|state| state == "ready" || state == "available");
    let mut report = json!({ "side": if MAC { "mac" } else { "wsl" }, "host": config.host, "services": services });
    if let Some(tunnel) = tunnel {
        healthy &= tunnel == "running";
        report["agents"] = json!({ "tunnel": tunnel });
    }
    if let Some(crash) = windows {
        healthy &= crash.is_some();
        report["windows"] = (if crash.is_some() { "ready" } else { "unavailable" }).into();
        if let Some(crash) = crash {
            report["crash"] = crash;
        }
    }
    if let Some(crash) = local_crash {
        report["crash"] = crash;
    }
    if let Err(error) = output {
        report["error"] = error.into();
    }
    Report { json: report, healthy }
}

/// Human-readable status, with what to do when WSL is down.
pub fn status_text(report: &Value) -> String {
    let mut lines =
        vec![format!("{} → {}", report["side"].as_str().unwrap_or(""), report["host"].as_str().unwrap_or(""))];
    for group in ["agents", "services"] {
        if let Some(states) = report[group].as_object() {
            lines.extend(states.iter().map(|(name, state)| format!("  {name}: {}", state.as_str().unwrap_or(""))));
        }
    }
    if report["services"]["memoryGuard"] == "drifted" {
        lines.push("  memoryGuard drifted: run remote-access install-helpers and any sudo commands it prints".into());
    }
    let windows = report["windows"].as_str();
    if let Some(windows) = windows {
        lines.push(format!("  windows: {windows}"));
    }
    if report["crash"].is_object() {
        if windows.is_none() {
            lines.push("  windows crash report:".into());
        }
        lines.extend(crash_text(&report["crash"]).iter().map(|line| format!("    {line}")));
    }
    if let Some(error) = report["error"].as_str() {
        lines.push(format!("  error: {error}"));
        if let Some(windows) = windows {
            lines.push(format!(
                "  {}",
                if windows == "ready" {
                    "WSL down, Windows up: run remote-access recover"
                } else {
                    "Windows unreachable too: laptop off, asleep or offline"
                }
            ));
        }
    }
    lines.join("\n")
}

fn ssh_public_key(text: &str) -> String {
    text.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

/// authorized_keys with any old line for this key replaced by a Tailscale-only entry. Reverse
/// forwards (WSL forward) may listen only on the Mac's loopback.
fn authorize(existing: &[u8], key: &str) -> Vec<u8> {
    let mut text: Vec<u8> = existing
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty() && !line.windows(key.len()).any(|window| window == key.as_bytes()))
        .flat_map(|line| line.iter().copied().chain(*b"\n"))
        .collect();
    let options = "from=\"100.64.0.0/10\",no-agent-forwarding,no-X11-forwarding,permitlisten=\"127.0.0.1:*\"";
    text.extend(format!("{options} {key} remote-access-mac\n").as_bytes());
    text
}

fn provision_mac_login(config: &Config, home: &Path) -> Res<()> {
    let Some(login) = &config.mac_login else { return Ok(()) };
    // The private key lives only on WSL. Pin the Mac's host key rather than trusting on first use.
    let host_key = ssh_public_key(
        &fs::read_to_string("/etc/ssh/ssh_host_ed25519_key.pub").map_err(|error| format!("Mac host key: {error}"))?,
    );
    let key = ssh_public_key(&ssh(
        config,
        r#"set -eu
umask 077; mkdir -p "$HOME/.config/remote-access"
key="$HOME/.config/remote-access/mac_ed25519"
[ -f "$key" ] || ssh-keygen -q -t ed25519 -N '' -C remote-access-mac -f "$key"
cat "$key.pub"
"#,
    )?);
    let valid = key
        .strip_prefix("ssh-ed25519 ")
        .is_some_and(|body| !body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)));
    if !valid {
        return Err("WSL returned an invalid SSH public key.".into());
    }
    // WSL connects only over Tailscale (100.64.0.0/10).
    let authorized = home.join(".ssh/authorized_keys");
    // Kept as bytes so other keys survive whatever encoding their comments use.
    let existing = match fs::read(&authorized) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("{}: {error}; not changing it.", authorized.display())),
    };
    private_write(&authorized, authorize(&existing, &key), 0o600)?;
    // Connection reuse turns each helper call's ~0.2s handshake into ~0.03s.
    let mac_config = format!(
        "Host {0}\n  HostName {0}\n  User {1}\n  IdentityFile ~/.config/remote-access/mac_ed25519\n  IdentitiesOnly yes\n  BatchMode yes\n  StrictHostKeyChecking yes\n  UserKnownHostsFile ~/.config/remote-access/mac_known_hosts\n  ConnectTimeout 5\n  ControlMaster auto\n  ControlPath ~/.config/remote-access/cm-%C\n  ControlPersist 10m\n",
        login.address, login.user
    );
    ssh(
        config,
        &format!(
            "set -eu; umask 077; cd \"$HOME/.config/remote-access\"\nprintf %s {} > mac-ssh.conf\nprintf '%s\\n' {} > mac_known_hosts\n",
            shell_quote(&mac_config),
            shell_quote(&format!("{} {host_key}", login.address))
        ),
    )?;
    Ok(())
}

fn domain() -> String {
    format!("gui/{}", uid())
}

fn plist_file(paths: &Paths) -> PathBuf {
    paths.agents.join(format!("{LABEL}.plist"))
}

fn loaded() -> bool {
    launchctl(&[String::from("print"), format!("{}/{LABEL}", domain())]).is_ok()
}

fn pause(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

/// bootout returns before launchd finishes unloading; wait so a following bootstrap does not fail.
pub fn stop() -> Res<()> {
    if loaded() {
        launchctl(&[String::from("bootout"), format!("{}/{LABEL}", domain())])?;
        for _ in 0..40 {
            if !loaded() {
                break;
            }
            pause(250);
        }
    }
    Ok(())
}

/// launchd can still answer "Bootstrap failed: 5" briefly after an unload.
pub fn start(home: &Path) -> Res<()> {
    let file = plist_file(&locations(home, true));
    if !file.exists() || loaded() {
        return Ok(());
    }
    let args = [String::from("bootstrap"), domain(), file.display().to_string()];
    for attempt in 0.. {
        match launchctl(&args) {
            Ok(_) => break,
            Err(error) if attempt < 10 && error.contains(": 5:") => pause(500),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn install(config: &Config, home: &Path) -> Res<Value> {
    if !MAC {
        return Err("Install on your Mac.".into());
    }
    let paths = locations(home, true);
    ssh(config, "true\n")?;
    if config.mac_login.is_some() && !tcp_ready(22, Duration::from_secs(2)) {
        return Err("Enable Mac Remote Login in System Settings → General → Sharing, then retry.".into());
    }
    provision_mac_login(config, home)?;
    stop()?;

    let saved = format!("{}\n", pretty(&config.to_json()));
    private_write(&paths.config, &saved, 0o600)?;
    let log = paths.directory.join("tunnel.log").display().to_string();
    private_write(&paths.tunnel, tunnel_script(&tunnel_args(config)), 0o755)?;
    let program = [paths.tunnel.display().to_string()];
    private_write(&plist_file(&paths), plist(LABEL, &program, &log), 0o644)?;
    start(home)?;

    let ready = (0..40).any(|_| {
        pause(500);
        agent_state(LABEL) == "running"
            && config.app.as_ref().is_none_or(|app| tcp_ready(app.local_port, Duration::from_secs(2)))
    });
    if !ready {
        return Err(format!("Tunnel not ready. See {log}."));
    }

    ssh(
        config,
        &format!(
            "set -eu; umask 077; cd \"$HOME/.config/remote-access\"\nprintf %s {} > config.json\n",
            shell_quote(&saved)
        ),
    )?;
    let report = status(config).json;
    if report["services"]["macLogin"] == "unavailable" {
        return Err("Mac SSH from WSL failed; check Remote Login allows this account.".into());
    }
    Ok(report)
}

pub fn recover(config: &Config, timeout: Duration) -> Res<()> {
    let crash = crash_report(config).ok_or("Windows SSH unreachable; the laptop is off, asleep or offline.")?;
    crash_text(&crash).iter().for_each(crate::say);
    let args = windows_ssh_args(config, &powershell(RECOVER_SCRIPT))?;
    let output = capture("/usr/bin/ssh", &args, None, Duration::from_secs(60));
    // ssh exits 255 for its own failures; any other nonzero status is the script's.
    let output = match output {
        Ok(output) if output.status != Some(255) && !output.timed_out => output,
        failed => {
            let detail = match failed {
                Ok(output) if output.timed_out => "timed out".into(),
                Ok(output) => output.stderr.trim().to_owned(),
                Err(error) => error.to_string(),
            };
            return Err(format!("Windows SSH unreachable ({detail}); the laptop is off, asleep or offline."));
        }
    };
    if !output.stdout.trim().is_empty() {
        crate::say(output.stdout.trim());
    }
    if output.status != Some(0) {
        let detail = match output.stderr.trim() {
            "" => format!("exit {}", output.status.map_or("signal".into(), |code| code.to_string())),
            stderr => stderr.into(),
        };
        return Err(format!("Recover script failed on Windows: {detail}"));
    }
    let started = Instant::now();
    while ssh(config, "true\n").is_err() {
        if started.elapsed() > timeout {
            return Err(format!("WSL SSH still down after {}s.", timeout.as_secs()));
        }
        pause(3000);
    }
    crate::say(format!("WSL SSH: ready after {}s", started.elapsed().as_secs_f64().round()));
    Ok(())
}

/// A WSL dev server on the Mac's loopback. The target is localhost so WSL's sshd tries
/// both 127.0.0.1 and ::1, whichever the server bound.
pub fn forward_args(config: &Config, port: u16, local: u16) -> Vec<String> {
    let mut args = strings([
        "-N",
        "-T",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
    ]);
    args.extend(["-L".into(), format!("127.0.0.1:{local}:localhost:{port}"), config.host.clone()]);
    args
}

pub fn uninstall(home: &Path) -> Res<()> {
    stop()?;
    let paths = locations(home, true);
    for file in [plist_file(&paths), paths.tunnel] {
        match fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("{}: {error}", file.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::validate;

    fn config(extra: Value) -> Config {
        let mut input = json!({ "version": 1, "host": "laptop.ts.net", "services": {
            "app": { "localPort": 8080, "remotePort": 8080 }, "macLogin": { "user": "me", "address": "mac" } } });
        input["windows"] = extra;
        validate(&input).unwrap()
    }

    #[test]
    fn base64_matches_known_answers() {
        for (input, expected) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn recover_runs_an_encoded_powershell_script_against_the_windows_port() {
        // "A" in UTF-16LE is 41 00.
        assert_eq!(powershell("A"), "powershell -NoProfile -NonInteractive -EncodedCommand QQA=");
        assert!(RECOVER_SCRIPT.contains(r"Temp\wsl-crashes"));
        // A disabled task makes Start-ScheduledTask fail, so enable it first.
        assert!(RECOVER_SCRIPT.contains(
            "Enable-ScheduledTask -TaskName 'WSL keep-alive' | Out-Null\nStart-ScheduledTask -TaskName 'WSL keep-alive'"
        ));
        let command = powershell(RECOVER_SCRIPT);
        let args = windows_ssh_args(&config(json!({})), &command).unwrap();
        assert_eq!(args[args.len() - 4..], ["-p".into(), "2222".into(), "laptop.ts.net".into(), command]);
        assert!(args.contains(&"BatchMode=yes".into()));
        assert!(windows_ssh_args(&config(Value::Null), "exit").is_err());
    }

    #[test]
    fn probe_runs_checks_in_parallel_and_reports_one_line_each() {
        let script = probe_script(&config(Value::Null));
        assert_eq!(script.matches("} &").count(), 3);
        assert!(script.contains("echo 'memoryGuard ready'; else echo 'memoryGuard drifted'"));
        assert!(script.ends_with("\nwait"));
        let output = run("/bin/sh", &strings(["-n"]), Some(&script), DEFAULT_TIMEOUT);
        assert!(output.is_ok(), "{output:?}");
    }

    #[test]
    fn status_text_points_at_recover_only_when_windows_is_up() {
        let report = json!({ "side": "mac", "host": "wsl", "services": { "app": "unavailable" },
            "agents": { "tunnel": "running" }, "windows": "ready", "error": "ssh failed: timeout" });
        assert_eq!(
            status_text(&report),
            "mac → wsl\n  tunnel: running\n  app: unavailable\n  windows: ready\n  error: ssh failed: timeout\n  WSL down, Windows up: run remote-access recover"
        );
        let drifted = json!({ "side": "wsl", "host": "wsl", "services": { "memoryGuard": "drifted" } });
        assert!(
            status_text(&drifted)
                .ends_with("memoryGuard drifted: run remote-access install-helpers and any sudo commands it prints")
        );
    }

    #[test]
    fn forward_binds_mac_loopback_to_wsl_localhost() {
        let args = forward_args(&config(Value::Null), 5173, 3000);
        assert_eq!(args[args.len() - 3..], ["-L", "127.0.0.1:3000:localhost:5173", "laptop.ts.net"]);
        assert!(args.contains(&"ExitOnForwardFailure=yes".into()) && !args.contains(&"ClearAllForwardings=yes".into()));
    }

    #[test]
    fn crash_script_reads_the_system_log_and_crash_text_stays_short() {
        for needle in ["Id = 41, 1001, 1074, 6008", "AddDays(-7)", "WER-SystemErrorReporting", "Win32_VideoController"]
        {
            assert!(CRASH_SCRIPT.contains(needle), "{needle}");
        }
        let crash = json!({ "lastBoot": "2026-10-28T17:44:28", "bugcheck": { "time": "2026-10-28T17:09:51", "code": "0x116" },
            "unexpected": [{ "time": "2026-10-28T17:09:38", "event": 41 }, { "time": "2026-10-28T17:09:52", "event": 6008 }],
            "restarts": [{ "time": "2026-10-23T10:29:08", "process": "MoUsoCoreWorker.exe", "reason": "Operating System: Service pack (Planned)" }],
            "gpu": [{ "name": "NVIDIA GeForce RTX 5070", "driver": "32.0.16.2101" }, { "name": "Intel(R) Graphics", "driver": "32.0.101.8724" }] });
        assert_eq!(
            crash_text(&crash),
            [
                "last boot: 2026-10-28T17:44:28",
                "bugcheck: 0x116 at 2026-10-28T17:09:51",
                "unexpected shutdowns (7d): 41×1 6008×1, last 2026-10-28T17:09:52",
                "last restart: 2026-10-23T10:29:08 by MoUsoCoreWorker.exe: Operating System: Service pack (Planned)",
                "gpu: NVIDIA GeForce RTX 5070 32.0.16.2101, Intel(R) Graphics 32.0.101.8724",
            ]
        );
        let quiet = json!({ "lastBoot": "b", "bugcheck": null, "unexpected": [], "restarts": [], "gpu": [] });
        assert_eq!(crash_text(&quiet), ["last boot: b"]);
        assert_eq!(crash_text(&json!({ "error": "x" })), ["crash report: x"]);
        let output = Output {
            status: Some(0),
            stdout: "noise\r\n{\"lastBoot\":\"b\"}\r\n".into(),
            stderr: String::new(),
            timed_out: false,
        };
        assert_eq!(parse_crash(&output), json!({ "lastBoot": "b" }));
        let wsl = json!({ "side": "wsl", "host": "h", "services": { "app": "ready" }, "crash": quiet });
        assert_eq!(status_text(&wsl), "wsl → h\n  app: ready\n  windows crash report:\n    last boot: b");
    }

    #[test]
    fn authorize_keeps_other_keys_byte_for_byte_and_replaces_this_one() {
        let existing = b"ssh-rsa AAA caf\xe9\nold ssh-ed25519 KEY remote-access-mac\n\nssh-ed25519 OTHER";
        let text = authorize(existing, "ssh-ed25519 KEY");
        let expected: &[u8] = b"ssh-rsa AAA caf\xe9\nssh-ed25519 OTHER\nfrom=\"100.64.0.0/10\",no-agent-forwarding,no-X11-forwarding,permitlisten=\"127.0.0.1:*\" ssh-ed25519 KEY remote-access-mac\n";
        assert_eq!(text, expected);
    }

    #[test]
    fn private_write_replaces_atomically_with_the_given_mode() {
        let file = std::env::temp_dir().join(format!("remote-access-test-{}/nested/file", std::process::id()));
        private_write(&file, "one", 0o600).unwrap();
        private_write(&file, "two", 0o644).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o644);
        fs::remove_dir_all(file.parent().unwrap().parent().unwrap()).unwrap();
    }
}
