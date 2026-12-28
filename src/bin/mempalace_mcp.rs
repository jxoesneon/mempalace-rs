// Dedicated `mempalace-mcp` console entry point.
// Runs the MemPalace MCP server over stdio without requiring the CLI subcommand.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mempalace_rs::mcp_server::run_mcp_server().await
}
