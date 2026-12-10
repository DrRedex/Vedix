//! Prior-Art & Literature MCP server library (`harness-mcp-search`).

pub mod bibtex;
pub mod providers;
pub mod server;

pub use bibtex::{bundle_bibtex, escape_bibtex, format_bibtex, generate_cite_key};
pub use providers::{
    parse_arxiv_atom, AcademicSearchArgs, PatentSearchArgs, ProviderSourceStatus,
    ProviderStatusKind, SearchEngine, SearchError, SearchProvidersConfig, SearchStatus,
    SearchToolOutput, WebSearchArgs,
};
pub use server::{run_stdio_server, tool_definitions, PROTOCOL_VERSION};
