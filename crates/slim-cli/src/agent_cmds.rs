use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use slim_mcp::{run_stdio_server, SessionProvider, StaticSessionProvider};
use slim_proto::{AgentRequest, AgentResponse, ImageFormat, InputEvent, UiNode};
use slim_vmm::{AgentClient, AgentEndpoint};

pub fn make_agent_client(agent_socket: &Path) -> AgentClient {
    AgentClient::new(AgentEndpoint::from_unix_socket(agent_socket))
}

pub async fn run_mcp(agent_socket: PathBuf, adb_serial: String, lease_id: String) -> Result<()> {
    let provider: Arc<dyn SessionProvider> = Arc::new(StaticSessionProvider::new(
        lease_id,
        adb_serial,
        "direct",
        AgentEndpoint::from_unix_socket(agent_socket),
    ));
    run_stdio_server(provider).await
}

pub async fn cmd_screenshot(
    agent_socket: &Path,
    out_path: Option<&Path>,
    format: &str,
    max_dimension: Option<u32>,
) -> Result<()> {
    let fmt = match format.to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::Webp,
        _ => ImageFormat::Png,
    };
    let client = make_agent_client(agent_socket);
    match client.screenshot(fmt, max_dimension).await? {
        AgentResponse::Screenshot {
            width,
            height,
            data_base64,
            ..
        } => {
            let bytes = BASE64
                .decode(&data_base64)
                .context("failed to decode screenshot base64")?;
            if let Some(out) = out_path {
                tokio::fs::write(out, &bytes).await?;
                println!(
                    "Saved {}x{} screenshot ({} bytes) to {}",
                    width,
                    height,
                    bytes.len(),
                    out.display()
                );
            } else {
                use tokio::io::AsyncWriteExt;
                let mut stdout = tokio::io::stdout();
                stdout.write_all(&bytes).await?;
                stdout.flush().await?;
            }
            Ok(())
        }
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub async fn cmd_ui_tree(agent_socket: &Path, interactive_only: bool) -> Result<()> {
    let client = make_agent_client(agent_socket);
    match client.ui_tree(interactive_only).await? {
        AgentResponse::UiTree { nodes, .. } => {
            let nodes = if interactive_only {
                UiNode::filter_interactive(nodes)
            } else {
                nodes
            };
            println!("{}", serde_json::to_string(&nodes)?);
            Ok(())
        }
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub async fn cmd_input(agent_socket: &Path, event: InputEvent) -> Result<()> {
    let client = make_agent_client(agent_socket);
    match client.input(event).await? {
        AgentResponse::Ok => Ok(()),
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub async fn cmd_shell(agent_socket: &Path, command: &str, timeout_ms: Option<u64>) -> Result<i32> {
    let client = make_agent_client(agent_socket);
    match client.exec_shell(command, timeout_ms).await? {
        AgentResponse::ShellResult {
            exit_code,
            stdout,
            stderr,
        } => {
            if !stdout.is_empty() {
                print!("{stdout}");
            }
            if !stderr.is_empty() {
                eprint!("{stderr}");
            }
            Ok(exit_code)
        }
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub async fn cmd_logcat(agent_socket: &Path, lines: u32, filter: Option<String>) -> Result<()> {
    let client = make_agent_client(agent_socket);
    match client.call(&AgentRequest::Logcat { lines, filter }).await? {
        AgentResponse::Logcat { lines } => {
            for line in lines {
                println!("{line}");
            }
            Ok(())
        }
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub async fn cmd_network_set(agent_socket: &Path, online: bool, as_json: bool) -> Result<()> {
    let client = make_agent_client(agent_socket);
    match client.set_network_with_fallback(online, None).await? {
        AgentResponse::NetworkStatus { online, ipv4 } => {
            print_network_status(online, ipv4.as_deref(), as_json)
        }
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub async fn cmd_network_status(agent_socket: &Path, as_json: bool) -> Result<()> {
    let client = make_agent_client(agent_socket);
    match client.network_status().await? {
        AgentResponse::NetworkStatus { online, ipv4 } => {
            print_network_status(online, ipv4.as_deref(), as_json)
        }
        AgentResponse::Error { code, message } => bail!("{code}: {message}"),
        other => bail!("unexpected response: {other:?}"),
    }
}

fn print_network_status(online: bool, ipv4: Option<&str>, as_json: bool) -> Result<()> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "online": online,
                "ipv4": ipv4,
            }))?
        );
    } else if online {
        match ipv4 {
            Some(ip) => println!("online (eth0 ipv4={ip})"),
            None => println!("online (no ipv4 assigned yet)"),
        }
    } else {
        println!("offline");
    }
    Ok(())
}
