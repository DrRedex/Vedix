//! Stdio entrypoint for `mcp-servers/search` (`harness-mcp-search`).

use std::sync::Arc;

use harness_mcp_search::{run_stdio_server, SearchEngine, SearchProvidersConfig};

#[tokio::main]
async fn main() {
    let config = SearchProvidersConfig::from_env();
    let engine = match SearchEngine::new(config) {
        Ok(engine) => Arc::new(engine),
        Err(err) => {
            eprintln!("harness-mcp-search: fatal init error: {err}");
            std::process::exit(1);
        }
    };

    if let Err(err) = run_stdio_server(engine).await {
        eprintln!("harness-mcp-search: stdio loop terminated with error: {err}");
        std::process::exit(1);
    }
}
