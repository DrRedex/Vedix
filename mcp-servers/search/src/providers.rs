//! Live search providers for `mcp-servers/search`:
//! - Web search (Brave Search, Tavily, DuckDuckGo Instant Answer, or custom base URL)
//! - Academic paper lookup (arXiv Atom XML API & Semantic Scholar Graph API v1)
//! - Patent & prior-art search (USPTO PatentsView API or custom base URL)

use std::time::Duration;

use harness_core::{deduplicate_citations, CitationSourceKind, NormalizedCitation};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bibtex::{bundle_bibtex, format_bibtex, generate_cite_key};

pub const DEFAULT_ARXIV_BASE_URL: &str = "https://export.arxiv.org/api/query";
pub const DEFAULT_SEMANTIC_SCHOLAR_BASE_URL: &str =
    "https://api.semanticscholar.org/graph/v1/paper/search";
pub const DEFAULT_PATENTSVIEW_BASE_URL: &str = "https://search.patentsview.org/api/v1/patent/";
pub const DEFAULT_DUCKDUCKGO_BASE_URL: &str = "https://api.duckduckgo.com/";
pub const DEFAULT_BRAVE_BASE_URL: &str = "https://api.search.brave.com/res/v1/web/search";
pub const DEFAULT_TAVILY_BASE_URL: &str = "https://api.tavily.com/search";

/// Errors raised by search providers.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("invalid tool arguments: {0}")]
    InvalidArgs(String),
    #[error("HTTP request to {provider} failed: {source}")]
    Http {
        provider: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{provider} returned HTTP status {status}: {body}")]
    HttpStatus {
        provider: String,
        status: u16,
        body: String,
    },
    #[error("failed parsing {provider} payload: {message}")]
    Parse { provider: String, message: String },
    #[error("all queried search providers failed: {message}")]
    AllProvidersFailed {
        provider_statuses: Vec<ProviderSourceStatus>,
        message: String,
    },
}

/// Environment-configurable backend endpoints & optional API keys.
#[derive(Debug, Clone)]
pub struct SearchProvidersConfig {
    pub web_base_url: Option<String>,
    pub brave_api_key: Option<String>,
    pub tavily_api_key: Option<String>,
    pub arxiv_base_url: String,
    pub semantic_scholar_base_url: String,
    pub semantic_scholar_api_key: Option<String>,
    pub patent_base_url: String,
    pub patentsview_api_key: Option<String>,
    pub request_timeout: Duration,
}

impl Default for SearchProvidersConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl SearchProvidersConfig {
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            web_base_url: env_non_empty("SEARCH_WEB_BASE_URL"),
            brave_api_key: env_non_empty("BRAVE_SEARCH_API_KEY"),
            tavily_api_key: env_non_empty("TAVILY_API_KEY"),
            arxiv_base_url: env_non_empty("SEARCH_ARXIV_BASE_URL")
                .unwrap_or_else(|| DEFAULT_ARXIV_BASE_URL.to_owned()),
            semantic_scholar_base_url: env_non_empty("SEARCH_SEMANTIC_SCHOLAR_BASE_URL")
                .unwrap_or_else(|| DEFAULT_SEMANTIC_SCHOLAR_BASE_URL.to_owned()),
            semantic_scholar_api_key: env_non_empty("SEMANTIC_SCHOLAR_API_KEY"),
            patent_base_url: env_non_empty("SEARCH_PATENT_BASE_URL")
                .unwrap_or_else(|| DEFAULT_PATENTSVIEW_BASE_URL.to_owned()),
            patentsview_api_key: env_non_empty("PATENTSVIEW_API_KEY"),
            request_timeout: Duration::from_secs(15),
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Overall health status of a search tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchStatus {
    /// Every queried upstream provider succeeded.
    Ok,
    /// At least one provider succeeded and at least one failed (partial outage).
    Degraded,
    /// All queried providers failed.
    Error,
}

/// Per-source outcome reported inside [`SearchToolOutput::provider_statuses`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatusKind {
    Ok,
    Error,
}

/// Per-provider execution telemetry for explicit degraded/error reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSourceStatus {
    pub provider: String,
    pub status: ProviderStatusKind,
    pub result_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Structured result envelope returned by all three MCP search tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchToolOutput {
    pub tool: String,
    pub query: String,
    pub status: SearchStatus,
    pub providers_queried: Vec<String>,
    pub provider_statuses: Vec<ProviderSourceStatus>,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub citations: Vec<NormalizedCitation>,
    pub bibtex_bundle: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebSearchArgs {
    pub query: String,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
    #[serde(default)]
    pub domain_filter: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AcademicSearchArgs {
    pub query: String,
    #[serde(default = "default_academic_sources")]
    pub sources: Vec<String>,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
    #[serde(default)]
    pub year_from: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PatentSearchArgs {
    pub query: String,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
    #[serde(default)]
    pub year_from: Option<u16>,
    #[serde(default)]
    pub cpc_prefix: Option<String>,
}

const fn default_max_results() -> usize {
    5
}

fn default_academic_sources() -> Vec<String> {
    vec!["arxiv".to_owned(), "semantic_scholar".to_owned()]
}

/// Async HTTP search engine backing `mcp-servers/search`.
#[derive(Debug, Clone)]
pub struct SearchEngine {
    client: Client,
    config: SearchProvidersConfig,
}

impl SearchEngine {
    pub fn new(config: SearchProvidersConfig) -> Result<Self, SearchError> {
        let client = Client::builder()
            .user_agent("engineering-harness-mcp-search/0.1.0")
            .timeout(config.request_timeout)
            .build()
            .map_err(|source| SearchError::Http {
                provider: "reqwest".to_owned(),
                source,
            })?;
        Ok(Self { client, config })
    }

    /// Executes `search_web` returning normalized citations + BibTeX.
    pub async fn search_web(&self, args: WebSearchArgs) -> Result<SearchToolOutput, SearchError> {
        let query = args.query.trim();
        if query.len() < 2 {
            return Err(SearchError::InvalidArgs(
                "query must be at least 2 characters".to_owned(),
            ));
        }
        let max_results = args.max_results.clamp(1, 20);
        let effective_query = if args.domain_filter.is_empty() {
            query.to_owned()
        } else {
            let sites = args
                .domain_filter
                .iter()
                .map(|d| format!("site:{}", d.trim()))
                .collect::<Vec<_>>()
                .join(" OR ");
            format!("{query} ({sites})")
        };

        let (provider_name, mut citations) = if let Some(brave_key) = &self.config.brave_api_key {
            let url = self
                .config
                .web_base_url
                .as_deref()
                .unwrap_or(DEFAULT_BRAVE_BASE_URL);
            let res = self
                .query_brave_or_generic_web(url, &effective_query, max_results, Some(brave_key))
                .await?;
            ("brave".to_owned(), res)
        } else if let Some(tavily_key) = &self.config.tavily_api_key {
            let url = self
                .config
                .web_base_url
                .as_deref()
                .unwrap_or(DEFAULT_TAVILY_BASE_URL);
            let res = self
                .query_tavily_web(url, &effective_query, max_results, tavily_key)
                .await?;
            ("tavily".to_owned(), res)
        } else if let Some(custom_url) = &self.config.web_base_url {
            let res = self
                .query_brave_or_generic_web(custom_url, &effective_query, max_results, None)
                .await?;
            ("custom_web".to_owned(), res)
        } else {
            let res = self
                .query_duckduckgo_web(&effective_query, max_results)
                .await?;
            ("duckduckgo".to_owned(), res)
        };

        citations = deduplicate_citations(citations);
        citations.truncate(max_results);
        let bibtex_bundle = bundle_bibtex(&citations);
        let provider_statuses = vec![ProviderSourceStatus {
            provider: provider_name.clone(),
            status: ProviderStatusKind::Ok,
            result_count: citations.len(),
            error: None,
        }];

        Ok(SearchToolOutput {
            tool: "search_web".to_owned(),
            query: query.to_owned(),
            status: SearchStatus::Ok,
            providers_queried: vec![provider_name],
            provider_statuses,
            warnings: Vec::new(),
            citations,
            bibtex_bundle,
        })
    }

    /// Executes `search_academic_papers` across arXiv and/or Semantic Scholar.
    pub async fn search_academic_papers(
        &self,
        args: AcademicSearchArgs,
    ) -> Result<SearchToolOutput, SearchError> {
        let query = args.query.trim();
        if query.len() < 2 {
            return Err(SearchError::InvalidArgs(
                "query must be at least 2 characters".to_owned(),
            ));
        }
        let max_results = args.max_results.clamp(1, 20);
        let sources = if args.sources.is_empty() {
            default_academic_sources()
        } else {
            args.sources
        };

        let mut all_citations = Vec::new();
        let mut queried = Vec::new();
        let mut provider_statuses = Vec::new();
        let mut warnings = Vec::new();

        for src in &sources {
            match src.as_str() {
                "arxiv" => {
                    queried.push("arxiv".to_owned());
                    match self.query_arxiv(query, max_results, args.year_from).await {
                        Ok(mut list) => {
                            provider_statuses.push(ProviderSourceStatus {
                                provider: "arxiv".to_owned(),
                                status: ProviderStatusKind::Ok,
                                result_count: list.len(),
                                error: None,
                            });
                            all_citations.append(&mut list);
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            provider_statuses.push(ProviderSourceStatus {
                                provider: "arxiv".to_owned(),
                                status: ProviderStatusKind::Error,
                                result_count: 0,
                                error: Some(msg.clone()),
                            });
                            warnings.push(format!("arxiv failed: {msg}"));
                        }
                    }
                }
                "semantic_scholar" => {
                    queried.push("semantic_scholar".to_owned());
                    match self
                        .query_semantic_scholar(query, max_results, args.year_from)
                        .await
                    {
                        Ok(mut list) => {
                            provider_statuses.push(ProviderSourceStatus {
                                provider: "semantic_scholar".to_owned(),
                                status: ProviderStatusKind::Ok,
                                result_count: list.len(),
                                error: None,
                            });
                            all_citations.append(&mut list);
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            provider_statuses.push(ProviderSourceStatus {
                                provider: "semantic_scholar".to_owned(),
                                status: ProviderStatusKind::Error,
                                result_count: 0,
                                error: Some(msg.clone()),
                            });
                            warnings.push(format!("semantic_scholar failed: {msg}"));
                        }
                    }
                }
                other => {
                    return Err(SearchError::InvalidArgs(format!(
                        "unsupported academic source `{other}`; expected `arxiv` or `semantic_scholar`"
                    )));
                }
            }
        }

        let failed_count = provider_statuses
            .iter()
            .filter(|s| s.status == ProviderStatusKind::Error)
            .count();

        if failed_count == provider_statuses.len() && !provider_statuses.is_empty() {
            return Err(SearchError::AllProvidersFailed {
                provider_statuses,
                message: warnings.join("; "),
            });
        }

        let status = if failed_count > 0 {
            SearchStatus::Degraded
        } else {
            SearchStatus::Ok
        };

        let citations = deduplicate_citations(all_citations);
        let bibtex_bundle = bundle_bibtex(&citations);

        Ok(SearchToolOutput {
            tool: "search_academic_papers".to_owned(),
            query: query.to_owned(),
            status,
            providers_queried: queried,
            provider_statuses,
            warnings,
            citations,
            bibtex_bundle,
        })
    }

    /// Executes `search_patents` against USPTO PatentsView (or configured patent endpoint).
    pub async fn search_patents(
        &self,
        args: PatentSearchArgs,
    ) -> Result<SearchToolOutput, SearchError> {
        let query = args.query.trim();
        if query.len() < 2 {
            return Err(SearchError::InvalidArgs(
                "query must be at least 2 characters".to_owned(),
            ));
        }
        let max_results = args.max_results.clamp(1, 20);
        let mut citations = self
            .query_patentsview(
                query,
                max_results,
                args.year_from,
                args.cpc_prefix.as_deref(),
            )
            .await?;

        citations = deduplicate_citations(citations);
        citations.truncate(max_results);
        let bibtex_bundle = bundle_bibtex(&citations);
        let provider_statuses = vec![ProviderSourceStatus {
            provider: "patentsview".to_owned(),
            status: ProviderStatusKind::Ok,
            result_count: citations.len(),
            error: None,
        }];

        Ok(SearchToolOutput {
            tool: "search_patents".to_owned(),
            query: query.to_owned(),
            status: SearchStatus::Ok,
            providers_queried: vec!["patentsview".to_owned()],
            provider_statuses,
            warnings: Vec::new(),
            citations,
            bibtex_bundle,
        })
    }

    // =========================================================================
    // Concrete HTTP Adapters
    // =========================================================================

    async fn query_brave_or_generic_web(
        &self,
        base_url: &str,
        query: &str,
        max_results: usize,
        api_key: Option<&str>,
    ) -> Result<Vec<NormalizedCitation>, SearchError> {
        let mut req = self
            .client
            .get(base_url)
            .query(&[("q", query), ("count", &max_results.to_string())]);
        if let Some(key) = api_key {
            req = req.header("X-Subscription-Token", key);
        }
        let resp = req.send().await.map_err(|source| SearchError::Http {
            provider: "web_search".to_owned(),
            source,
        })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| SearchError::Http {
            provider: "web_search".to_owned(),
            source,
        })?;
        if !status.is_success() {
            return Err(SearchError::HttpStatus {
                provider: "web_search".to_owned(),
                status: status.as_u16(),
                body,
            });
        }
        let val: Value = serde_json::from_str(&body).map_err(|err| SearchError::Parse {
            provider: "web_search".to_owned(),
            message: err.to_string(),
        })?;

        let raw_items = val
            .pointer("/web/results")
            .and_then(Value::as_array)
            .or_else(|| val.get("results").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();

        Ok(raw_items
            .into_iter()
            .enumerate()
            .filter_map(|(idx, item)| normalize_web_item(&item, idx))
            .take(max_results)
            .collect())
    }

    async fn query_tavily_web(
        &self,
        base_url: &str,
        query: &str,
        max_results: usize,
        api_key: &str,
    ) -> Result<Vec<NormalizedCitation>, SearchError> {
        let resp = self
            .client
            .post(base_url)
            .json(&json!({
                "api_key": api_key,
                "query": query,
                "max_results": max_results,
                "search_depth": "advanced"
            }))
            .send()
            .await
            .map_err(|source| SearchError::Http {
                provider: "tavily".to_owned(),
                source,
            })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| SearchError::Http {
            provider: "tavily".to_owned(),
            source,
        })?;
        if !status.is_success() {
            return Err(SearchError::HttpStatus {
                provider: "tavily".to_owned(),
                status: status.as_u16(),
                body,
            });
        }
        let val: Value = serde_json::from_str(&body).map_err(|err| SearchError::Parse {
            provider: "tavily".to_owned(),
            message: err.to_string(),
        })?;
        let raw_items = val
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        Ok(raw_items
            .into_iter()
            .enumerate()
            .filter_map(|(idx, item)| normalize_web_item(&item, idx))
            .take(max_results)
            .collect())
    }

    async fn query_duckduckgo_web(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<NormalizedCitation>, SearchError> {
        let resp = self
            .client
            .get(DEFAULT_DUCKDUCKGO_BASE_URL)
            .query(&[
                ("q", query),
                ("format", "json"),
                ("no_html", "1"),
                ("skip_disambig", "1"),
            ])
            .send()
            .await
            .map_err(|source| SearchError::Http {
                provider: "duckduckgo".to_owned(),
                source,
            })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| SearchError::Http {
            provider: "duckduckgo".to_owned(),
            source,
        })?;
        if !status.is_success() {
            return Err(SearchError::HttpStatus {
                provider: "duckduckgo".to_owned(),
                status: status.as_u16(),
                body,
            });
        }
        let val: Value = serde_json::from_str(&body).map_err(|err| SearchError::Parse {
            provider: "duckduckgo".to_owned(),
            message: err.to_string(),
        })?;

        let mut out = Vec::new();
        let abstract_text = val
            .get("AbstractText")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let abstract_url = val
            .get("AbstractURL")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let heading = val
            .get("Heading")
            .and_then(Value::as_str)
            .unwrap_or(query)
            .trim();
        if !abstract_url.is_empty() && !abstract_text.is_empty() {
            out.push(build_citation(
                CitationSourceKind::Web,
                heading.to_owned(),
                Vec::new(),
                None,
                val.get("AbstractSource")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                abstract_url.to_owned(),
                None,
                abstract_text.to_owned(),
                0.9,
            ));
        }

        if let Some(topics) = val.get("RelatedTopics").and_then(Value::as_array) {
            for (idx, topic) in topics.iter().enumerate() {
                if out.len() >= max_results {
                    break;
                }
                let text = topic.get("Text").and_then(Value::as_str).unwrap_or("").trim();
                let url = topic
                    .get("FirstURL")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !text.is_empty() && !url.is_empty() {
                    let title = text
                        .split(" - ")
                        .next()
                        .unwrap_or(text)
                        .chars()
                        .take(100)
                        .collect::<String>();
                    let score = (0.85 - (idx as f64) * 0.05).max(0.3);
                    out.push(build_citation(
                        CitationSourceKind::Web,
                        title,
                        Vec::new(),
                        None,
                        extract_host(url),
                        url.to_owned(),
                        None,
                        text.to_owned(),
                        score,
                    ));
                }
            }
        }

        Ok(out)
    }

    async fn query_arxiv(
        &self,
        query: &str,
        max_results: usize,
        year_from: Option<u16>,
    ) -> Result<Vec<NormalizedCitation>, SearchError> {
        let search_query = format!("all:{query}");
        let resp = self
            .client
            .get(&self.config.arxiv_base_url)
            .query(&[
                ("search_query", search_query.as_str()),
                ("start", "0"),
                ("max_results", &max_results.to_string()),
            ])
            .send()
            .await
            .map_err(|source| SearchError::Http {
                provider: "arxiv".to_owned(),
                source,
            })?;
        let status = resp.status();
        let xml = resp.text().await.map_err(|source| SearchError::Http {
            provider: "arxiv".to_owned(),
            source,
        })?;
        if !status.is_success() {
            return Err(SearchError::HttpStatus {
                provider: "arxiv".to_owned(),
                status: status.as_u16(),
                body: xml,
            });
        }

        let mut parsed = parse_arxiv_atom(&xml);
        if let Some(min_year) = year_from {
            parsed.retain(|c| c.year.map_or(true, |y| y >= min_year));
        }
        parsed.truncate(max_results);
        Ok(parsed)
    }

    async fn query_semantic_scholar(
        &self,
        query: &str,
        max_results: usize,
        year_from: Option<u16>,
    ) -> Result<Vec<NormalizedCitation>, SearchError> {
        let mut req = self.client.get(&self.config.semantic_scholar_base_url).query(&[
            ("query", query),
            ("limit", &max_results.to_string()),
            (
                "fields",
                "paperId,title,authors,year,venue,abstract,url,externalIds",
            ),
        ]);
        if let Some(min_year) = year_from {
            let year_filter = format!("{min_year}-");
            req = req.query(&[("year", year_filter.as_str())]);
        }
        if let Some(api_key) = &self.config.semantic_scholar_api_key {
            req = req.header("x-api-key", api_key);
        }

        let resp = req.send().await.map_err(|source| SearchError::Http {
            provider: "semantic_scholar".to_owned(),
            source,
        })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| SearchError::Http {
            provider: "semantic_scholar".to_owned(),
            source,
        })?;
        if !status.is_success() {
            return Err(SearchError::HttpStatus {
                provider: "semantic_scholar".to_owned(),
                status: status.as_u16(),
                body,
            });
        }
        let val: Value = serde_json::from_str(&body).map_err(|err| SearchError::Parse {
            provider: "semantic_scholar".to_owned(),
            message: err.to_string(),
        })?;

        let items = val
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut out = Vec::new();
        for (idx, item) in items.into_iter().enumerate() {
            let Some(title) = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let year = item
                .get("year")
                .and_then(Value::as_u64)
                .and_then(|y| u16::try_from(y).ok());
            if let (Some(min_y), Some(y)) = (year_from, year) {
                if y < min_y {
                    continue;
                }
            }
            let authors: Vec<String> = item
                .get("authors")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("name").and_then(Value::as_str))
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let venue = item
                .get("venue")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let abstract_snippet = item
                .get("abstract")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .chars()
                .take(480)
                .collect::<String>();
            let paper_id = item
                .get("paperId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let identifier = item
                .pointer("/externalIds/DOI")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| {
                    item.pointer("/externalIds/ArXiv")
                        .and_then(Value::as_str)
                        .map(|id| format!("arXiv:{id}"))
                })
                .or_else(|| paper_id.clone());
            let url = item
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    paper_id.map(|id| format!("https://www.semanticscholar.org/paper/{id}"))
                })
                .unwrap_or_else(|| "https://www.semanticscholar.org".to_owned());
            let score = (0.95 - (idx as f64) * 0.05).max(0.4);

            out.push(build_citation(
                CitationSourceKind::SemanticScholar,
                title.to_owned(),
                authors,
                year,
                venue,
                url,
                identifier,
                abstract_snippet,
                score,
            ));
        }

        Ok(out)
    }

    async fn query_patentsview(
        &self,
        query: &str,
        max_results: usize,
        year_from: Option<u16>,
        cpc_prefix: Option<&str>,
    ) -> Result<Vec<NormalizedCitation>, SearchError> {
        let mut clauses = vec![json!({ "_text_any": { "patent_abstract": query } })];
        if let Some(min_year) = year_from {
            clauses.push(json!({ "_gte": { "patent_date": format!("{min_year}-01-01") } }));
        }
        if let Some(cpc) = cpc_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            clauses.push(json!({ "_begins": { "cpc_current.cpc_group_id": cpc } }));
        }
        let q_json = if clauses.len() == 1 {
            clauses.remove(0).to_string()
        } else {
            json!({ "_and": clauses }).to_string()
        };
        let f_json = json!([
            "patent_id",
            "patent_title",
            "patent_date",
            "patent_abstract",
            "assignees.assignee_organization",
            "inventors.inventor_name_first",
            "inventors.inventor_name_last"
        ])
        .to_string();
        let o_json = json!({ "size": max_results }).to_string();

        let mut req = self.client.get(&self.config.patent_base_url).query(&[
            ("q", q_json.as_str()),
            ("f", f_json.as_str()),
            ("o", o_json.as_str()),
        ]);
        if let Some(api_key) = &self.config.patentsview_api_key {
            req = req.header("X-Api-Key", api_key);
        }

        let resp = req.send().await.map_err(|source| SearchError::Http {
            provider: "patentsview".to_owned(),
            source,
        })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| SearchError::Http {
            provider: "patentsview".to_owned(),
            source,
        })?;
        if !status.is_success() {
            return Err(SearchError::HttpStatus {
                provider: "patentsview".to_owned(),
                status: status.as_u16(),
                body,
            });
        }
        let val: Value = serde_json::from_str(&body).map_err(|err| SearchError::Parse {
            provider: "patentsview".to_owned(),
            message: err.to_string(),
        })?;

        let items = val
            .get("patents")
            .and_then(Value::as_array)
            .or_else(|| val.get("results").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();

        let mut out = Vec::new();
        for (idx, item) in items.into_iter().enumerate() {
            let patent_id = item
                .get("patent_id")
                .or_else(|| item.get("patent_number"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let title = item
                .get("patent_title")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (Some(pid), Some(title)) = (patent_id, title) else {
                continue;
            };

            let year = item
                .get("patent_date")
                .or_else(|| item.get("date"))
                .and_then(Value::as_str)
                .and_then(|d| d.get(0..4))
                .and_then(|y| y.parse::<u16>().ok());
            if let (Some(min_y), Some(y)) = (year_from, year) {
                if y < min_y {
                    continue;
                }
            }

            let assignee = item
                .get("assignees")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|a| {
                    a.get("assignee_organization")
                        .or_else(|| a.get("organization"))
                        .and_then(Value::as_str)
                })
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            let inventors: Vec<String> = item
                .get("inventors")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|inv| {
                            if let Some(full) = inv.as_str() {
                                return Some(full.trim().to_owned());
                            }
                            let first = inv
                                .get("inventor_name_first")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            let last = inv
                                .get("inventor_name_last")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            let combined = format!("{first} {last}").trim().to_owned();
                            (!combined.is_empty()).then_some(combined)
                        })
                        .collect()
                })
                .unwrap_or_default();

            let normalized_num = if pid.starts_with("US") || pid.starts_with("EP") || pid.starts_with("WO") {
                pid.to_owned()
            } else {
                format!("US{pid}")
            };
            let url = item
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("https://patents.google.com/patent/{normalized_num}"));

            let abstract_snippet = item
                .get("patent_abstract")
                .or_else(|| item.get("abstract"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .chars()
                .take(480)
                .collect::<String>();

            let score = (0.92 - (idx as f64) * 0.05).max(0.35);
            out.push(build_citation(
                CitationSourceKind::Patent,
                title.to_owned(),
                inventors,
                year,
                assignee,
                url,
                Some(normalized_num),
                abstract_snippet,
                score,
            ));
        }

        Ok(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_citation(
    source_kind: CitationSourceKind,
    title: String,
    authors: Vec<String>,
    year: Option<u16>,
    venue_or_publisher: Option<String>,
    url: String,
    identifier: Option<String>,
    abstract_snippet: String,
    relevance_score: f64,
) -> NormalizedCitation {
    let cite_key = generate_cite_key(
        &authors,
        year,
        &title,
        identifier.as_deref(),
        source_kind,
    );
    let mut cit = NormalizedCitation {
        cite_key,
        source_kind,
        title,
        authors,
        year,
        venue_or_publisher,
        url,
        identifier,
        abstract_snippet,
        bibtex: String::new(),
        relevance_score: relevance_score.clamp(0.0, 1.0),
    };
    cit.bibtex = format_bibtex(&cit);
    cit
}

fn normalize_web_item(item: &Value, idx: usize) -> Option<NormalizedCitation> {
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let url = item
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let snippet = item
        .get("description")
        .or_else(|| item.get("content"))
        .or_else(|| item.get("snippet"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(480)
        .collect::<String>();
    let year = item
        .get("age")
        .or_else(|| item.get("published_date"))
        .and_then(Value::as_str)
        .and_then(extract_year_from_str);
    let source_kind = if url.contains("github.com") || url.contains("gitlab.com") {
        CitationSourceKind::OpenSource
    } else {
        CitationSourceKind::Web
    };
    let score = item
        .get("score")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| (0.9 - (idx as f64) * 0.05).max(0.3));

    Some(build_citation(
        source_kind,
        title,
        Vec::new(),
        year,
        extract_host(&url),
        url,
        None,
        snippet,
        score,
    ))
}

fn extract_host(url: &str) -> Option<String> {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let host = without_scheme.split('/').next()?.trim();
    (!host.is_empty()).then(|| host.to_owned())
}

fn extract_year_from_str(s: &str) -> Option<u16> {
    let bytes = s.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for win in bytes.windows(4) {
        if win.iter().all(u8::is_ascii_digit) {
            if let Ok(year) = std::str::from_utf8(win).unwrap_or("").parse::<u16>() {
                if (1900..=2100).contains(&year) {
                    return Some(year);
                }
            }
        }
    }
    None
}

/// Pure-Rust Atom XML parser for arXiv API responses (`<entry>...</entry>`).
#[must_use]
pub fn parse_arxiv_atom(xml: &str) -> Vec<NormalizedCitation> {
    let mut results = Vec::new();
    let mut cursor = xml;
    let mut idx = 0usize;

    while let Some(start) = cursor.find("<entry>") {
        let rest = &cursor[start + "<entry>".len()..];
        let Some(end) = rest.find("</entry>") else {
            break;
        };
        let entry = &rest[..end];
        cursor = &rest[end + "</entry>".len()..];

        let raw_id = extract_xml_tag(entry, "id").unwrap_or_default();
        let title = normalize_ws(&unescape_xml(&extract_xml_tag(entry, "title").unwrap_or_default()));
        if title.is_empty() {
            continue;
        }
        let summary = normalize_ws(&unescape_xml(
            &extract_xml_tag(entry, "summary").unwrap_or_default(),
        ));
        let published = extract_xml_tag(entry, "published").unwrap_or_default();
        let year = published.get(0..4).and_then(|y| y.parse::<u16>().ok());
        let authors = extract_arxiv_authors(entry);

        let arxiv_id = raw_id
            .rsplit('/')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| format!("arXiv:{id}"));
        let url = if raw_id.trim().is_empty() {
            "https://arxiv.org".to_owned()
        } else {
            raw_id.trim().to_owned()
        };
        let primary_cat = extract_xml_attr(entry, "arxiv:primary_category", "term")
            .or_else(|| extract_xml_attr(entry, "category", "term"));
        let score = (0.95 - (idx as f64) * 0.04).max(0.4);
        idx += 1;

        results.push(build_citation(
            CitationSourceKind::Arxiv,
            title,
            authors,
            year,
            primary_cat,
            url,
            arxiv_id,
            summary.chars().take(480).collect(),
            score,
        ));
    }

    results
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start_open = xml.find(&open)?;
    let after_open = &xml[start_open + open.len()..];
    let gt = after_open.find('>')?;
    let body = &after_open[gt + 1..];
    let end = body.find(&close)?;
    Some(body[..end].to_owned())
}

fn extract_xml_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{tag}");
    let start = xml.find(&open)?;
    let rest = &xml[start + open.len()..];
    let gt = rest.find('>')?;
    let header = &rest[..gt];
    let needle = format!("{attr}=\"");
    let attr_start = header.find(&needle)?;
    let val_rest = &header[attr_start + needle.len()..];
    let val_end = val_rest.find('"')?;
    Some(val_rest[..val_end].to_owned())
}

fn extract_arxiv_authors(entry: &str) -> Vec<String> {
    let mut authors = Vec::new();
    let mut cursor = entry;
    while let Some(start) = cursor.find("<author>") {
        let rest = &cursor[start + "<author>".len()..];
        let Some(end) = rest.find("</author>") else {
            break;
        };
        let block = &rest[..end];
        if let Some(name) = extract_xml_tag(block, "name") {
            let cleaned = normalize_ws(&unescape_xml(&name));
            if !cleaned.is_empty() {
                authors.push(cleaned);
            }
        }
        cursor = &rest[end + "</author>".len()..];
    }
    authors
}

fn normalize_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unescape_xml(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}
