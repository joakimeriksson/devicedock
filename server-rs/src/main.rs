//! DeviceDock in one binary. On the host:
//!   serve (default)            the loopback web server + broker
//!   open                       mint a fresh one-time login link and open it in Chrome
//!   sandbox start|stop|clean   manage the hardened sandbox container
//!   login-codex                run `codex login` in the sandbox with the OAuth callback relay
//!   vm on [profile]|off|start|stop|status|docker-host
//!                              the optional dedicated Colima VM for the sandbox (see vm.rs; devicedock.sh vm)
//! Inside the sandbox only:
//!   tunnel                     its network path to the backend (see tunnel.rs)
//!   bridge                     the bridge service, RFC 2217 and OpenOCD endpoints: the container's main process
//!   device <cmd> ...           the `device` CLI (/usr/local/bin/device runs this)
//!   mcp                        the stdio MCP server with the device tools
//! Files live in ./.runtime relative to the working directory; a source checkout's ./apps/web is served from disk.
mod app;
mod bridge;
mod broker;
mod dap;
mod device;
mod firewall;
mod instructions;
mod mcp;
mod protocol;
mod relay;
mod rfc2217;
mod sandbox;
mod shares;
mod terminals;
mod tunnel;
mod vm;

use std::process::ExitCode;

fn port() -> u16 {
    std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(47831)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "device") {
        return ExitCode::from(device::main(&args[1..]).await);
    }
    if matches!(args.first().map(String::as_str), None | Some("serve" | "sandbox")) {
        sandbox::remember_agent_updates();
    }
    let r = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] | ["serve"] => serve().await,
        ["open"] => open().await,
        ["sandbox", "start"] => sandbox::start_sandbox().await.map(|_| println!("Sandbox started.")),
        ["sandbox", "stop"] => {
            sandbox::stop_sandbox().await.map(|_| println!("Sandbox stopped; workspace and credentials preserved."))
        }
        ["sandbox", "clean"] => sandbox::clean_sandbox()
            .await
            .map(|_| println!("Container removed. Volumes preserved. See README for explicit data removal.")),
        ["login-codex"] => relay::login_codex().await,
        ["vm", "on"] => vm::set(vm::DEFAULT_PROFILE),
        ["vm", "on", profile] => vm::set(profile),
        ["vm", "off"] => vm::set("off"),
        ["vm", "start"] => vm::ensure(true).await.map(|_| ()),
        ["vm", "stop"] => vm::stop().await,
        ["vm", "status"] => {
            println!("{}", vm::status().await);
            Ok(())
        }
        // For devicedock.sh: the DOCKER_HOST to use, or nothing when the dedicated VM is off.
        ["vm", "docker-host"] => {
            if let Some(h) = vm::docker_host() {
                println!("{h}");
            }
            Ok(())
        }
        ["tunnel"] => tunnel::run_in_sandbox().await,
        ["bridge"] => bridge::run().await,
        ["mcp"] => mcp::run().await,
        ["pipe", port] => match port.parse() {
            Ok(port) => relay::pipe(port).await,
            Err(_) => Err(format!("not a port: {port}")),
        },
        ["--version"] | ["version"] => {
            println!("devicedock {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err("usage: devicedock [serve | open | sandbox start|stop|clean | login-codex | vm on|off|start|stop|status | --version]\n\
                  in the sandbox: devicedock [bridge | device <command> ... | mcp | pipe <port>]"
            .into()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<(), String> {
    let port = port();
    // The admin token authorises `devicedock open` to mint a fresh login link without a restart. It lives only on
    // the host (mode 0600) and is never given to the container, unlike the bridge token.
    sandbox::ensure_runtime_dir().map_err(|e| e.to_string())?;
    let admin_token = match std::fs::read_to_string(".runtime/admin-token").map(|s| s.trim().to_string()) {
        Ok(t) if t.len() >= 32 => t,
        _ => {
            let t = sandbox::random_hex();
            sandbox::write_secret(".runtime/admin-token", &t).map_err(|e| e.to_string())?;
            t
        }
    };
    let bootstrap = std::env::var("DEVICEDOCK_TEST_BOOTSTRAP").ok().filter(|t| t.len() >= 32).unwrap_or_else(sandbox::random_hex);
    let test = std::env::var("DEVICEDOCK_TEST").is_ok_and(|v| v == "1");
    let app = app::App::new(app::Options { port, bootstrap: bootstrap.clone(), admin_token: Some(admin_token) });
    // Do not replace the active server's bootstrap link unless we own the port.
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            return Err(format!(
                "Port {port} is already in use. If DeviceDock is already running, use ./devicedock.sh open. Otherwise stop the process using that port and start again."
            ))
        }
        Err(e) => return Err(format!("DeviceDock could not start: {e}")),
    };
    sandbox::write_secret(".runtime/session-link", &format!("{}/#token={bootstrap}", app.origin)).map_err(|e| e.to_string())?;
    println!("DeviceDock listening on {}. Run ./devicedock.sh open to authenticate in your browser.", app.origin);
    if !test {
        app::spawn_bridge(app.clone());
        // A backend pointed at a test bridge (DEVICEDOCK_BRIDGE_PORT) never runs the tunnel into the real sandbox.
        if std::env::var_os("DEVICEDOCK_BRIDGE_PORT").is_none() {
            tokio::spawn(app.firewall.clone().run_tunnel());
        }
    }
    let router = axum::Router::new().fallback(app::handle).with_state(app.clone());
    let shutdown = {
        let app = app.clone();
        async move {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            app.close();
        }
    };
    axum::serve(listener, router).with_graceful_shutdown(shutdown).await.map_err(|e| e.to_string())
}

/// Prefer a fresh one-time link minted by the running backend (works after the first link was used or the session
/// expired, without a restart); fall back to the link written when the backend started.
async fn open() -> Result<(), String> {
    let link = match fresh_link().await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Could not get a fresh link from the backend ({e}); using the startup link.");
            std::fs::read_to_string(".runtime/session-link").map_err(|e| e.to_string())?.trim().to_string()
        }
    };
    // WebSerial needs Chrome/Edge, and the one-time link is spent by whichever browser opens it first.
    // Override with BROWSER_APP="Microsoft Edge" (macOS app name).
    let app = std::env::var("BROWSER_APP").unwrap_or_else(|_| "Google Chrome".into());
    // WSL: the browser (and the boards, through WebSerial) are on the Windows side; WSL forwards 127.0.0.1 to it.
    let candidates: Vec<(&str, Vec<&str>)> = if cfg!(target_os = "macos") {
        vec![("open", vec!["-a", &app, &link])]
    } else if is_wsl() {
        vec![("wslview", vec![&link]), ("cmd.exe", vec!["/c", "start", "", &link])]
    } else {
        vec![("xdg-open", vec![&link])]
    };
    let quiet = std::process::Stdio::null;
    for (prog, args) in &candidates {
        let r = std::process::Command::new(prog).args(args).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn();
        if r.is_ok() {
            println!("Opened a login link in {}.", if cfg!(target_os = "macos") { app.as_str() } else { "your browser" });
            return Ok(());
        }
    }
    // No way to open a browser from here (a server, a minimal WSL): show the link instead. It works once.
    println!("Open this one-time login link in Chrome or Edge:\n  {link}");
    Ok(())
}

fn is_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|s| s.to_lowercase().contains("microsoft"))
}

/// POST /admin/session-link over a raw loopback connection (no HTTP client dependency needed for one request).
async fn fresh_link() -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let token = std::fs::read_to_string(".runtime/admin-token").map_err(|e| e.to_string())?;
    let port = port();
    let fut = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| e.to_string())?;
        let req = format!(
            "POST /admin/session-link HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            token.trim()
        );
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut buf = vec![];
        s.read_to_end(&mut buf).await.map_err(|e| e.to_string())?;
        Ok::<_, String>(String::from_utf8_lossy(&buf).into_owned())
    };
    let resp = tokio::time::timeout(std::time::Duration::from_secs(4), fut).await.map_err(|_| "timeout".to_string())??;
    let status = resp.split(' ').nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!("backend refused to mint a link (HTTP {status})"));
    }
    let body = resp.split("\r\n\r\n").nth(1).unwrap_or("");
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    v["url"].as_str().map(String::from).ok_or_else(|| "no url in reply".into())
}
