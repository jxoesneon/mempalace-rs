#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mempalace_rs::mcp_server::run_mcp_server().await
}
