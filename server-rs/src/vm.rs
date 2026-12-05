//! Optional dedicated VM for the sandbox (macOS with Colima): `devicedock.sh vm on`.
//!
//! On macOS Docker runs in a Linux VM, and Colima, Docker Desktop and OrbStack all share the whole home folder (or
//! /Users) into that VM by default, read-write. A container escape would land in a VM that can read ~/.ssh. With the
//! dedicated VM, DeviceDock runs the sandbox in its own Colima profile (`devicedock`) that mounts nothing from the Mac
//! except the folders shared in the page (read-only where the share is) and an empty placeholder, so an escape lands
//! in an (almost) empty VM.
//!
//! The setting is the file .runtime/vm: a Colima profile name turns it on, `off` (or no file) leaves DeviceDock on the
//! Docker the user already has. When it is on, every `docker` command of the backend and of devicedock.sh goes to the
//! VM's own socket through DOCKER_HOST (`docker_host`); the user's default Docker context is never changed.
//!
//! Colima (Apple's Virtualization framework) attaches folders only when the VM boots, so a change of shared folders
//! restarts the VM (`ensure`, called when the sandbox is created). Volumes live on the VM's disk and survive that.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const FILE: &str = ".runtime/vm";
/// The `--mount` list the VM was last started with, to tell whether a restart is needed.
const MOUNTS_FILE: &str = ".runtime/vm-mounts";
pub const DEFAULT_PROFILE: &str = "devicedock";
/// Always mounted, read-only: Colima mounts the whole home folder read-write when the mount list is empty, and a list
/// saved as empty (`--mount none`) reads back as empty. macOS's own empty, root-owned folder keeps the list non-empty.
pub const PLACEHOLDER: &str = "/private/var/empty";

/// A Colima profile name we accept: never `default` (the user's own VM), short, lowercase letters, digits and '-'.
pub fn valid_profile(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 32
        && p != "default"
        && p != "off"
        && p.starts_with(|c: char| c.is_ascii_lowercase())
        && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn parse(setting: &str) -> Option<String> {
    let p = setting.trim();
    valid_profile(p).then(|| p.to_string())
}

/// The Colima profile the sandbox runs in, or None when the dedicated VM is off. Read once per process.
pub fn profile() -> Option<&'static str> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| std::fs::read_to_string(FILE).ok().as_deref().and_then(parse)).as_deref()
}

/// Colima's own folder: $COLIMA_HOME, else ~/.colima, else ~/.config/colima (what Colima itself picks).
fn colima_home() -> PathBuf {
    if let Some(h) = std::env::var_os("COLIMA_HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let dot = home.join(".colima");
    if dot.exists() {
        return dot;
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()).map(PathBuf::from).unwrap_or(home.join(".config"));
    let x = xdg.join("colima");
    if x.exists() {
        x
    } else {
        dot
    }
}

/// DOCKER_HOST for the VM: Colima forwards the VM's Docker socket to <colima home>/<profile>/docker.sock.
pub fn docker_host() -> Option<String> {
    static H: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    H.get_or_init(|| profile().map(|p| format!("unix://{}", colima_home().join(p).join("docker.sock").display()))).clone()
}

/// Colima `--mount` values: the placeholder, then each shared folder at its own path (so the container's bind mounts
/// find it at the same path in the VM), writable only when the share is.
pub fn mount_args(shares: &[(PathBuf, bool)]) -> Vec<String> {
    let mut m = vec![PLACEHOLDER.to_string()];
    for (path, readonly) in shares {
        m.push(format!("{}{}", path.display(), if *readonly { "" } else { ":w" }));
    }
    m
}

/// `colima start` arguments. Settings that matter for isolation are passed every time, so an edited profile is put
/// back: no Docker context switch, no ~/.ssh/config entry, no SSH agent forwarding, no Kubernetes, no template (the
/// user's template may mount the home folder or add provisioning). Size and VM type only when the VM is created.
pub fn start_args(profile: &str, mounts: &[String], create: bool) -> Vec<String> {
    let mut a: Vec<String> = ["start", "--profile", profile, "--runtime", "docker", "--activate=false", "--ssh-config=false"]
        .into_iter()
        .chain(["--ssh-agent=false", "--kubernetes=false", "--template=false"])
        .map(String::from)
        .collect();
    if create {
        let env = |k: &str, d: &str| std::env::var(k).ok().filter(|v| v.parse::<u32>().is_ok_and(|n| n > 0)).unwrap_or(d.into());
        a.extend(["--vm-type", "vz", "--mount-type", "virtiofs"].map(String::from));
        a.extend(["--cpus".into(), env("DEVICEDOCK_VM_CPUS", "2")]);
        a.extend(["--memory".into(), env("DEVICEDOCK_VM_MEMORY", "4")]);
        a.extend(["--disk".into(), env("DEVICEDOCK_VM_DISK", "100")]);
    }
    for m in mounts {
        a.extend(["--mount".into(), m.clone()]);
    }
    a
}

/// The shared folders the VM must carry now: the same list the container gets (shares.rs).
fn wanted_mounts() -> Vec<String> {
    let shares = crate::shares::Rules::from_env().map(|r| crate::shares::mountable_paths(&r)).unwrap_or_else(|e| {
        eprintln!("Shared folders skipped: {e}");
        vec![]
    });
    mount_args(&shares)
}

async fn colima(args: &[String], interactive: bool, secs: u64) -> Result<String, String> {
    let mut c = Command::new("colima");
    c.args(args).stdin(Stdio::null()).kill_on_drop(true);
    if interactive {
        // From the console: show Colima's progress (creating a VM downloads its disk image).
        let s = c.status().await.map_err(|e| format!("colima: {e} (install it: brew install colima docker)"))?;
        return if s.success() { Ok(String::new()) } else { Err(format!("colima {} failed", args.first().map_or("", |s| s.as_str()))) };
    }
    let out = tokio::time::timeout(Duration::from_secs(secs), c.output())
        .await
        .map_err(|_| format!("colima {} timed out", args.first().map_or("", |s| s.as_str())))?
        .map_err(|e| format!("colima: {e} (install it: brew install colima docker)"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.trim().lines().rev().take(4).collect();
        return Err(format!("colima {} failed: {}", args.join(" "), tail.into_iter().rev().collect::<Vec<_>>().join("\n")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn running(profile: &str) -> bool {
    colima(&["status".into(), "--profile".into(), profile.into()], false, 30).await.is_ok()
}

fn exists(profile: &str) -> bool {
    colima_home().join(profile).join("colima.yaml").exists()
}

/// Makes sure the VM runs with the mounts the shares need: starts it, creating it the first time, or restarts it when
/// the shared folders changed. Returns whether it (re)started. Nothing to do when the dedicated VM is off.
pub async fn ensure(interactive: bool) -> Result<bool, String> {
    let Some(p) = profile() else { return Ok(false) };
    if !Path::new(PLACEHOLDER).is_dir() {
        return Err(format!("{PLACEHOLDER} is missing; it is mounted instead of the home folder. The dedicated VM is for macOS."));
    }
    let want = wanted_mounts();
    let up = running(p).await;
    if up && std::fs::read_to_string(MOUNTS_FILE).is_ok_and(|m| m == want.join("\n")) {
        return Ok(false);
    }
    // Forget the old list first: if the start fails half-way, the next call tries again.
    let _ = std::fs::remove_file(MOUNTS_FILE);
    if up {
        if interactive {
            println!("Restarting the DeviceDock VM (colima profile {p}) so it mounts the current shared folders");
        }
        colima(&["stop".into(), "--profile".into(), p.into()], interactive, 120).await?;
    } else if interactive {
        println!("Starting the DeviceDock VM (colima profile {p})");
    }
    let create = !exists(p);
    colima(&start_args(p, &want, create), interactive, if create { 1800 } else { 300 }).await?;
    crate::sandbox::write_secret(MOUNTS_FILE, &want.join("\n")).map_err(|e| e.to_string())?;
    Ok(true)
}

pub async fn stop() -> Result<(), String> {
    let Some(p) = profile() else { return Ok(()) };
    if running(p).await {
        colima(&["stop".into(), "--profile".into(), p.into()], true, 120).await?;
    }
    Ok(())
}

/// Saves the setting (`devicedock vm on [profile]` / `vm off`); devicedock.sh restarts what needs it.
pub fn set(setting: &str) -> Result<(), String> {
    if setting != "off" && !valid_profile(setting) {
        return Err(format!("not a usable Colima profile name: {setting} (lowercase letters, digits, '-'; not 'default')"));
    }
    crate::sandbox::ensure_runtime_dir().map_err(|e| e.to_string())?;
    crate::sandbox::write_secret(FILE, setting).map_err(|e| e.to_string())
}

pub async fn status() -> String {
    let Some(p) = profile() else {
        return "off: the sandbox runs in the Docker you already have (on macOS its VM usually sees your whole home folder)".into();
    };
    let state = if running(p).await { "running" } else { "stopped" };
    let mounts = std::fs::read_to_string(MOUNTS_FILE).unwrap_or_default();
    let mut s = format!("on: colima profile {p}, {state}\ndocker  : {}\nmounts  :", docker_host().unwrap_or_default());
    if mounts.is_empty() {
        s.push_str(" (set when the VM next starts)");
    }
    for m in mounts.lines() {
        let (path, rw) = m.strip_suffix(":w").map_or((m, "read-only"), |x| (x, "read-write"));
        let note = if path == PLACEHOLDER { "  (empty placeholder)" } else { "" };
        s.push_str(&format!("\n  {path} ({rw}){note}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names() {
        assert!(valid_profile("devicedock"));
        assert!(valid_profile("dd-2"));
        for bad in ["", "default", "off", "Devicedock", "2dd", "-x", "a b", "a/b", "../x", &"x".repeat(33)] {
            assert!(!valid_profile(bad), "{bad}");
        }
        assert_eq!(parse("devicedock\n").as_deref(), Some("devicedock"));
        assert_eq!(parse("off"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn mounts_never_empty_and_readonly_by_default() {
        assert_eq!(mount_args(&[]), [PLACEHOLDER]);
        let m = mount_args(&[(PathBuf::from("/Users/u/work/a"), true), (PathBuf::from("/Users/u/b c"), false)]);
        assert_eq!(m, [PLACEHOLDER, "/Users/u/work/a", "/Users/u/b c:w"]);
    }

    #[test]
    fn start_arguments() {
        let m = mount_args(&[(PathBuf::from("/Users/u/p"), false)]);
        let a = start_args("devicedock", &m, false).join(" ");
        assert_eq!(
            a,
            "start --profile devicedock --runtime docker --activate=false --ssh-config=false --ssh-agent=false \
             --kubernetes=false --template=false --mount /private/var/empty --mount /Users/u/p:w"
        );
        let c = start_args("devicedock", &m, true).join(" ");
        assert!(c.contains("--vm-type vz --mount-type virtiofs --cpus "), "{c}");
        assert!(c.contains(" --memory ") && c.contains(" --disk "), "{c}");
    }
}
