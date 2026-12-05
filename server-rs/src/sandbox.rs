//! The hardened sandbox container and the health probe.
use rand::RngCore;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const CONTAINER: &str = "devicedock-sandbox";
pub const BRIDGE_PORT: u16 = 47832;
pub const IMAGE: &str = "devicedock-sandbox:local";

pub fn random_hex() -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

/// `docker`, pointed at the dedicated VM's socket when that is on (vm.rs); otherwise the user's own Docker setup.
/// Every docker command of the backend is made here (terminals.rs sets the same variable on its PTY command).
pub fn docker_command() -> Command {
    let mut c = Command::new("docker");
    if let Some(h) = crate::vm::docker_host() {
        c.env("DOCKER_HOST", h);
    }
    c
}

pub async fn docker_timeout(args: &[&str], secs: u64) -> Result<String, String> {
    let out = docker_command().args(args).stdin(Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(secs), out)
        .await
        .map_err(|_| format!("docker {} timed out", args.first().unwrap_or(&"")))?
        .map_err(|e| format!("docker: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Command failed: docker {}\n{}", args.join(" "), err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
pub async fn docker(args: &[&str]) -> Result<String, String> {
    docker_timeout(args, 120).await
}

pub async fn health() -> Value {
    let (mut docker_ok, mut container, mut agent) = (false, false, false);
    let mut error = None;
    let r: Result<(), String> = async {
        docker_timeout(&["info", "--format", "{{.ServerVersion}}"], 5).await?;
        docker_ok = true;
        container = docker(&["inspect", "--format", "{{.State.Running}}", CONTAINER]).await? == "true";
        if container {
            // A probe must never set an agent up (sandbox/agent-wrapper.sh): it only runs what is there.
            docker(&["exec", "-e", "DEVICEDOCK_AGENT_NO_INSTALL=1", CONTAINER, "codex", "--version"]).await?;
            agent = true;
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        let e = match crate::vm::profile() {
            Some(p) if !docker_ok => format!("The DeviceDock VM (colima profile {p}) is not running; start DeviceDock again. {e}"),
            _ => e,
        };
        error = Some(e.chars().take(350).collect::<String>());
    }
    let mut v = json!({"docker": docker_ok, "container": container, "agent": agent});
    if let Some(p) = crate::vm::profile() {
        v["vm"] = json!(p);
    }
    if let Some(e) = error {
        v["error"] = json!(e);
    }
    v
}

pub fn bridge_token() -> std::io::Result<String> {
    Ok(std::fs::read_to_string(".runtime/bridge-token")?.trim().to_string())
}

pub async fn verify_managed() -> Result<(), String> {
    let label = docker(&["inspect", "--format", "{{index .Config.Labels \"devicedock.managed\"}}", CONTAINER]).await?;
    if label != "true" {
        return Err("A container with this name already exists and is not managed by DeviceDock".into());
    }
    Ok(())
}

async fn sandbox_exists() -> Result<bool, String> {
    let filter = format!("name=^/{CONTAINER}$");
    let names = docker(&["container", "ls", "--all", "--filter", &filter, "--format", "{{.Names}}"]).await?;
    Ok(names.lines().any(|n| n.trim() == CONTAINER))
}

pub fn ensure_runtime_dir() -> std::io::Result<()> {
    std::fs::create_dir_all(".runtime")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(".runtime", std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes a secret file readable only by the user (mode 0600).
pub fn write_secret(path: &str, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(content.as_bytes())
}

const AGENT_UPDATES_FILE: &str = ".runtime/agent-updates";

/// DEVICEDOCK_AGENT_UPDATES=on|off in the environment is remembered in .runtime, like the firewall and share
/// settings, so that every later (re)create of the sandbox uses it: from the page, `rs` or an upgrade. Called once
/// when a command starts, not at each (re)create: a long-running backend must not bring back the value it was
/// started with after the user changed it.
pub fn remember_agent_updates() {
    if let Some(v @ ("on" | "off")) = std::env::var("DEVICEDOCK_AGENT_UPDATES").ok().as_deref() {
        if ensure_runtime_dir().and_then(|_| write_secret(AGENT_UPDATES_FILE, v)).is_err() {
            eprintln!("Could not save the agent updates setting in {AGENT_UPDATES_FILE}");
        }
    }
}

/// Whether the agents in the sandbox may update themselves. Off unless turned on.
pub fn agent_updates() -> bool {
    std::fs::read_to_string(AGENT_UPDATES_FILE).is_ok_and(|s| s.trim() == "on")
}

/// Saves the setting from the page; it takes effect when the sandbox is next created.
pub fn set_agent_updates(on: bool) -> std::io::Result<()> {
    ensure_runtime_dir()?;
    write_secret(AGENT_UPDATES_FILE, if on { "on" } else { "off" })
}

/// The setting the running sandbox was created with, or None when there is no sandbox.
pub async fn running_agent_updates() -> Option<bool> {
    let env = docker(&["inspect", "--format", "{{range .Config.Env}}{{println .}}{{end}}", CONTAINER]).await.ok()?;
    Some(env.lines().any(|l| l == "DEVICEDOCK_AGENT_UPDATES=on"))
}

pub async fn start_sandbox() -> Result<(), String> {
    ensure_runtime_dir().map_err(|e| e.to_string())?;
    let token = match bridge_token() {
        Ok(t) if !t.is_empty() => t,
        _ => {
            let t = random_hex();
            write_secret(".runtime/bridge-token", &t).map_err(|e| e.to_string())?;
            t
        }
    };
    // The dedicated VM, when on (vm.rs): started, or restarted when the shared folders changed.
    crate::vm::ensure(false).await?;
    let mut exists = sandbox_exists().await?;
    if exists && crate::vm::profile().is_some() {
        // That VM mounts only the current shared folders, so a container made for another list would not start
        // there: it is made again, which keeps the volumes, as `rs` does.
        verify_managed().await?;
        let label = docker(&["inspect", "--format", &format!("{{{{index .Config.Labels \"{}\"}}}}", crate::shares::LABEL), CONTAINER]).await?;
        let label = if label.is_empty() || label == "<no value>" { "[]".to_string() } else { label };
        let spec = crate::shares::Rules::from_env().map(|r| crate::shares::spec(&r)).unwrap_or_else(|_| "[]".into());
        if label != spec {
            docker(&["rm", "-f", CONTAINER]).await?;
            exists = false;
        }
    }
    if exists {
        verify_managed().await?;
        docker(&["start", CONTAINER]).await?;
    } else {
        docker(&["volume", "create", "devicedock-workspace"]).await?;
        docker(&["volume", "create", "devicedock-home"]).await?;
        // Images with `devicedock tunnel` (label devicedock.tunnel=1) get no network at all: the backend reaches the
        // bridge and the sandbox reaches the internet only through the tunnel, past the firewall (firewall.rs).
        // Older images keep the previous setup: open network, bridge port published on the host's loopback.
        let tunnel = docker(&["image", "inspect", "--format", "{{index .Config.Labels \"devicedock.tunnel\"}}", IMAGE]).await? == "1";
        let publish = format!("127.0.0.1:{BRIDGE_PORT}:47832");
        let mut args: Vec<&str> = vec![
            "run", "-d", "--name", CONTAINER, "--label", "devicedock.managed=true",
            "--user", "1000:1000", "--cap-drop=ALL", "--security-opt=no-new-privileges", "--cpus=2", "--memory=2g",
            "--pids-limit=256", "--read-only", "--tmpfs", "/tmp:rw,nosuid,nodev,size=256m",
            "--mount", "type=volume,src=devicedock-workspace,dst=/workspace",
            "--mount", "type=volume,src=devicedock-home,dst=/home/node",
        ];
        // Host folders chosen in the page (shares.rs), mounted at /shares/<name>.
        let share_args = match crate::shares::Rules::from_env() {
            Ok(r) => crate::shares::run_args(&r),
            Err(e) => {
                eprintln!("Shared folders skipped: {e}");
                vec![]
            }
        };
        args.extend(share_args.iter().map(String::as_str));
        if tunnel {
            args.extend(["--network", "none", "--label", "devicedock.network=tunnel"]);
            for e in crate::firewall::PROXY_ENV {
                args.extend(["--env", e]);
            }
        } else {
            eprintln!("This sandbox image has no network firewall (no `devicedock tunnel`): the sandbox gets open internet.");
            args.extend(["-p", &publish]);
        }
        // Whether the agents may update themselves (sandbox/agent-wrapper.sh); off unless the user turned it on.
        args.extend(["--env", if agent_updates() { "DEVICEDOCK_AGENT_UPDATES=on" } else { "DEVICEDOCK_AGENT_UPDATES=off" }]);
        args.push(IMAGE);
        docker(&args).await?;
    }
    // Send the token over stdin, never in command arguments or Docker environment metadata.
    let mut p = docker_command()
        .args(["exec", "-i", CONTAINER, "sh", "-c", "umask 077; cat > /home/node/.bridge-token"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = p.stdin.take().unwrap();
    stdin.write_all(token.as_bytes()).await.map_err(|e| e.to_string())?;
    drop(stdin);
    let status = p.wait().await.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("Could not provision bridge token".into());
    }
    Ok(())
}

pub async fn stop_sandbox() -> Result<(), String> {
    verify_managed().await?;
    docker(&["stop", CONTAINER]).await.map(|_| ())
}

pub async fn clean_sandbox() -> Result<(), String> {
    verify_managed().await?;
    docker(&["rm", "-f", CONTAINER]).await.map(|_| ())
}

/// Recreates the sandbox so it picks up changed settings (shared folders). The volumes /workspace and /home/node are
/// kept; running processes and /tmp are not. One at a time.
pub async fn recreate_sandbox() -> Result<(), String> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _g = LOCK.lock().await;
    if sandbox_exists().await? {
        clean_sandbox().await?;
    }
    start_sandbox().await
}
