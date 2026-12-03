use remote_ssh_brige_lib::{mcp, state::AppState};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().ok_or_else(|| {
        anyhow::anyhow!("Usage: remote-ssh-brige-headless <data-directory> [port] [listen-ip]")
    })?;
    let port = args.next().unwrap_or_else(|| "18920".into()).parse()?;
    let host = args.next().unwrap_or_else(|| "127.0.0.1".into());
    let state = AppState::open(dir.into())?;
    // Test harnesses inject a token via REMOTE_SSH_BRIGE_MCP_TOKEN to stay
    // independent of the system credential store; other processes would
    // otherwise block on keychain access prompts (e.g. macOS CI).
    match std::env::var("REMOTE_SSH_BRIGE_MCP_TOKEN") {
        Ok(token) if !token.trim().is_empty() => mcp::apply_token(&state, token.trim()),
        _ => mcp::init_token(&state)?,
    }
    let status = mcp::start_on(state.clone(), port, &host).await?;
    eprintln!("{}", serde_json::to_string(&status)?);
    tokio::signal::ctrl_c().await?;
    state.exec_sessions.close_all();
    state.transfers.cancel_all();
    state.tunnels.stop_all();
    mcp::stop(state).await?;
    Ok(())
}
