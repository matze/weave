//! Model Context Protocol server exposed at `/mcp`.
//!
//! The endpoint is only mounted when [`TOKEN_ENV`] holds a non-empty token.
//! Every request, including the SSE stream and session teardown, has to carry
//! `Authorization: Bearer <token>`.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{Json, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::Notebook;
use crate::zk::{Note, NoteExt};

pub(crate) const TOKEN_ENV: &str = "WEAVE_MCP_TOKEN";
pub(crate) const ALLOWED_HOSTS_ENV: &str = "WEAVE_MCP_ALLOWED_HOSTS";

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;

/// Read the MCP bearer token. Unset, empty, or whitespace-only disables MCP.
pub(crate) fn token_from_env() -> Option<Arc<str>> {
    let raw = std::env::var(TOKEN_ENV).ok()?;
    let token = parse_token(&raw);

    match token {
        Some(token) => {
            if token.len() < 32 {
                tracing::warn!(
                    env = TOKEN_ENV,
                    "MCP token is shorter than 32 bytes; use a high-entropy secret"
                );
            }
            Some(token)
        }
        None => {
            tracing::warn!(env = TOKEN_ENV, "MCP token is empty; MCP disabled");
            None
        }
    }
}

fn parse_token(raw: &str) -> Option<Arc<str>> {
    let token = raw.trim();
    (!token.is_empty()).then(|| Arc::from(token))
}

/// Hosts accepted by the Streamable HTTP transport's DNS-rebinding guard.
///
/// `rmcp` defaults to loopback only. `WEAVE_MCP_ALLOWED_HOSTS` extends the
/// list with comma-separated hostnames or `host:port` authorities.
pub(crate) fn allowed_hosts_from_env() -> Vec<String> {
    let configured = std::env::var(ALLOWED_HOSTS_ENV).ok();
    parse_allowed_hosts(configured.as_deref())
}

fn parse_allowed_hosts(configured: Option<&str>) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];

    if let Some(configured) = configured {
        for host in configured
            .split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            if !hosts
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(host))
            {
                hosts.push(host.to_owned());
            }
        }
    }

    hosts
}

/// Build the MCP route with bearer authentication.
pub(crate) fn router(notebook: Notebook, token: Arc<str>, allowed_hosts: Vec<String>) -> Router {
    let service = StreamableHttpService::new(
        move || Ok(McpServer::new(notebook.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_allowed_hosts(allowed_hosts),
    );

    Router::new()
        .route_service("/mcp", service)
        .route_layer(middleware::from_fn_with_state(token, require_bearer))
}

/// Merge the MCP route only when a token is configured.
pub(crate) fn mount(
    app: Router,
    notebook: Notebook,
    token: Option<Arc<str>>,
    allowed_hosts: Vec<String>,
) -> Router {
    match token {
        Some(token) => app.merge(router(notebook, token, allowed_hosts)),
        None => app,
    }
}

fn is_authorized(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, given)| {
            scheme.eq_ignore_ascii_case("Bearer")
                && bool::from(given.as_bytes().ct_eq(expected.as_bytes()))
        })
}

async fn require_bearer(State(expected): State<Arc<str>>, req: Request, next: Next) -> Response {
    if is_authorized(req.headers(), &expected) {
        next.run(req).await
    } else {
        tracing::debug!("rejected MCP request with missing or invalid bearer token");
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, r#"Bearer realm="weave""#)],
        )
            .into_response()
    }
}

#[derive(Clone)]
struct McpServer {
    notebook: Notebook,
    tool_router: ToolRouter<Self>,
}

impl McpServer {
    fn new(notebook: Notebook) -> Self {
        Self {
            notebook,
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchNotes {
    /// Text to search for. An empty query lists all notes.
    #[schemars(description = "Text to search for; empty lists all notes")]
    query: String,
    /// Only return notes carrying this tag.
    #[schemars(description = "Only return notes carrying this tag")]
    tag: Option<String>,
    /// Maximum number of notes to return (1-100).
    #[schemars(description = "Maximum number of notes to return (1-100)")]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListNotes {
    /// Only return notes carrying this tag.
    #[schemars(description = "Only return notes carrying this tag")]
    tag: Option<String>,
    /// Maximum number of notes to return (1-100).
    #[schemars(description = "Maximum number of notes to return (1-100)")]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NoteRef {
    /// Filename stem of the note, without the `.md` extension.
    #[schemars(description = "Filename stem of the note, without the .md extension")]
    stem: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateNote {
    /// Optional title. When set, a `# Title` heading is prepended.
    #[schemars(description = "Optional title; a # Title heading is prepended")]
    title: Option<String>,
    /// Markdown body of the new note.
    #[schemars(description = "Markdown body of the new note")]
    body: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateNote {
    /// Filename stem of the note to overwrite.
    #[schemars(description = "Filename stem of the note to overwrite")]
    stem: String,
    /// Full replacement Markdown body.
    #[schemars(description = "Full replacement Markdown body")]
    body: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct NoteSummary {
    stem: String,
    title: String,
    tags: Vec<String>,
    modified: String,
    snippet: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct NoteDetail {
    stem: String,
    title: String,
    tags: Vec<String>,
    created: String,
    modified: String,
    word_count: usize,
    content: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct NoteList {
    total: usize,
    notes: Vec<NoteSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct TagsResult {
    tags: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct LinksResult {
    stem: String,
    backlinks: Vec<NoteSummary>,
    outgoing: Vec<NoteSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct CreateNoteResult {
    stem: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct UpdateNoteResult {
    stem: String,
    title: String,
    modified: String,
}

impl From<&Note> for NoteSummary {
    fn from(note: &Note) -> Self {
        Self {
            stem: note.filename_stem().to_owned(),
            title: note.title().to_owned(),
            tags: note.tags().to_vec(),
            modified: note.modified().to_string(),
            snippet: note.snippet(),
        }
    }
}

impl From<&Note> for NoteDetail {
    fn from(note: &Note) -> Self {
        Self {
            stem: note.filename_stem().to_owned(),
            title: note.title().to_owned(),
            tags: note.tags().to_vec(),
            created: note.created().to_string(),
            modified: note.modified().to_string(),
            word_count: note.word_count(),
            content: note.raw_content().to_owned(),
        }
    }
}

fn limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

fn select_notes<'a>(
    notebook: &'a crate::zk::Notebook,
    query: &str,
    tag: Option<&str>,
) -> Vec<&'a Note> {
    let query = query.trim();

    if query.is_empty() {
        notebook.all_notes(tag)
    } else if let Some(tag_query) = query.strip_prefix('#') {
        notebook.search_tag(tag_query, tag)
    } else {
        notebook.search(query, tag)
    }
}

fn note_list(notes: Vec<&Note>, limit: usize) -> NoteList {
    let total = notes.len();
    let notes = notes
        .into_iter()
        .take(limit)
        .map(NoteSummary::from)
        .collect();
    NoteList { total, notes }
}

fn create_content(title: Option<&str>, body: Option<&str>) -> String {
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    let body = body.unwrap_or_default();

    match title {
        Some(title) if body.is_empty() => format!("# {title}\n"),
        Some(title) => format!("# {title}\n\n{body}\n"),
        None if body.is_empty() => "# Untitled\n".to_owned(),
        None => body.to_owned(),
    }
}

#[tool_router]
impl McpServer {
    #[tool(
        description = "Search note titles, tags, and bodies. Use a leading '#' to search by tag.",
        annotations(title = "Search notes", read_only_hint = true, open_world_hint = false)
    )]
    async fn search_notes(
        &self,
        Parameters(SearchNotes {
            query,
            tag,
            limit: requested,
        }): Parameters<SearchNotes>,
    ) -> Result<Json<NoteList>, String> {
        let limit = limit(requested);
        let list = {
            let notebook = self.notebook.lock().unwrap();
            let notes = select_notes(&notebook, &query, tag.as_deref());
            note_list(notes, limit)
        };
        Ok(Json(list))
    }

    #[tool(
        description = "List notes, optionally filtered by tag.",
        annotations(title = "List notes", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_notes(
        &self,
        Parameters(ListNotes {
            tag,
            limit: requested,
        }): Parameters<ListNotes>,
    ) -> Result<Json<NoteList>, String> {
        let limit = limit(requested);
        let list = {
            let notebook = self.notebook.lock().unwrap();
            note_list(notebook.all_notes(tag.as_deref()), limit)
        };
        Ok(Json(list))
    }

    #[tool(
        description = "Read a note's metadata and raw Markdown.",
        annotations(title = "Get note", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_note(
        &self,
        Parameters(NoteRef { stem }): Parameters<NoteRef>,
    ) -> Result<Json<NoteDetail>, String> {
        let note = self
            .notebook
            .lock()
            .unwrap()
            .note(&stem)
            .ok_or_else(|| format!("note '{stem}' not found"))?;
        Ok(Json(NoteDetail::from(&note)))
    }

    #[tool(
        description = "List all tags in the notebook.",
        annotations(title = "List tags", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_tags(&self) -> Result<Json<TagsResult>, String> {
        let tags = self.notebook.lock().unwrap().all_tags();
        Ok(Json(TagsResult { tags }))
    }

    #[tool(
        description = "Return a note's backlinks and outgoing links.",
        annotations(title = "Get links", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_links(
        &self,
        Parameters(NoteRef { stem }): Parameters<NoteRef>,
    ) -> Result<Json<LinksResult>, String> {
        let (backlinks, outgoing) = {
            let notebook = self.notebook.lock().unwrap();
            let note = notebook
                .note(&stem)
                .ok_or_else(|| format!("note '{stem}' not found"))?;
            let backlinks = notebook.backlinks(&stem, true);
            let outgoing = notebook.outgoing_links(note.outgoing_links(), true);
            (backlinks, outgoing)
        };

        Ok(Json(LinksResult {
            stem,
            backlinks: backlinks.iter().map(NoteSummary::from).collect(),
            outgoing: outgoing.iter().map(NoteSummary::from).collect(),
        }))
    }

    #[tool(
        description = "Create a note with a random 4-character stem and return that stem.",
        annotations(
            title = "Create note",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_note(
        &self,
        Parameters(CreateNote { title, body }): Parameters<CreateNote>,
    ) -> Result<Json<CreateNoteResult>, String> {
        let content = create_content(title.as_deref(), body.as_deref());
        let notebook = self.notebook.clone();

        let created = tokio::task::spawn_blocking(move || -> Result<CreateNoteResult, String> {
            let mut notebook = notebook.lock().unwrap();
            let stem = notebook
                .create_note(&content)
                .map_err(|err| format!("failed to create note: {err}"))?;
            notebook
                .reload(&stem)
                .map_err(|err| format!("failed to load created note: {err}"))?;
            Ok(CreateNoteResult { stem })
        })
        .await
        .map_err(|err| format!("failed to create note: {err}"))??;

        Ok(Json(created))
    }

    #[tool(
        description = "Replace a note's entire Markdown body.",
        annotations(
            title = "Update note",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_note(
        &self,
        Parameters(UpdateNote { stem, body }): Parameters<UpdateNote>,
    ) -> Result<Json<UpdateNoteResult>, String> {
        let notebook = self.notebook.clone();
        let target = stem.clone();

        let (title, modified) =
            tokio::task::spawn_blocking(move || -> Result<(String, String), String> {
                let mut notebook = notebook.lock().unwrap();
                let path = notebook
                    .note(&target)
                    .ok_or_else(|| format!("note '{target}' not found"))?
                    .abs_path()
                    .to_owned();

                std::fs::write(&path, body)
                    .map_err(|err| format!("failed to write note '{target}': {err}"))?;
                notebook
                    .reload(&target)
                    .map_err(|err| format!("failed to reload note '{target}': {err}"))?;

                let note = notebook
                    .note(&target)
                    .ok_or_else(|| format!("note '{target}' disappeared after reload"))?;
                Ok((note.title().to_owned(), note.modified().to_string()))
            })
            .await
            .map_err(|err| format!("failed to update note '{stem}': {err}"))??;

        Ok(Json(UpdateNoteResult {
            stem,
            title,
            modified,
        }))
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "weave",
    instructions = "Use search_notes or list_notes to find notes, get_note to read one, and create_note/update_note to edit the notebook."
)]
impl ServerHandler for McpServer {}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Method, Request};
    use axum::routing::get;
    use rmcp::handler::server::wrapper::Parameters;
    use tower::ServiceExt;

    use super::*;

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        headers
    }

    #[test]
    fn token_is_trimmed_and_empty_is_disabled() {
        assert_eq!(parse_token("  secret  ").as_deref(), Some("secret"));
        assert!(parse_token("   ").is_none());
        assert!(parse_token("").is_none());
    }

    #[test]
    fn allowed_hosts_extend_the_loopback_defaults() {
        let hosts = parse_allowed_hosts(Some("weave.example.com, localhost, 192.168.1.5:8000"));
        assert_eq!(hosts.iter().filter(|host| *host == "localhost").count(), 1);
        assert!(hosts.iter().any(|host| host == "weave.example.com"));
        assert!(hosts.iter().any(|host| host == "192.168.1.5:8000"));
    }

    #[test]
    fn bearer_header_parsing() {
        assert!(is_authorized(
            &headers("Bearer secret-token"),
            "secret-token"
        ));
        assert!(is_authorized(
            &headers("bearer secret-token"),
            "secret-token"
        ));
        assert!(!is_authorized(&headers("Bearer wrong"), "secret-token"));
        assert!(!is_authorized(
            &headers("Basic secret-token"),
            "secret-token"
        ));
        assert!(!is_authorized(&HeaderMap::new(), "secret-token"));
        assert!(!is_authorized(&headers("Bearer"), "secret-token"));
    }

    fn auth_app(token: Arc<str>) -> Router {
        Router::new()
            .route("/mcp", get(|| async { "ok" }))
            .route_layer(middleware::from_fn_with_state(token, require_bearer))
    }

    #[tokio::test]
    async fn real_router_requires_bearer_for_all_methods() {
        let test = TestNotebook::new(&[]);

        for method in [Method::POST, Method::GET, Method::DELETE] {
            let label = method.clone();
            let response = router(
                test.notebook.clone(),
                Arc::from("secret-token"),
                vec!["localhost".into()],
            )
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/mcp")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "method {label} must require the bearer token"
            );
        }
    }

    #[tokio::test]
    async fn real_router_accepts_initialize_with_bearer() {
        let test = TestNotebook::new(&[]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        });

        let response = router(
            test.notebook.clone(),
            Arc::from("secret-token"),
            vec!["localhost".into()],
        )
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("mcp-session-id"));
    }

    #[tokio::test]
    async fn mount_without_token_leaves_mcp_unmounted() {
        let test = TestNotebook::new(&[]);
        let response = mount(Router::new(), test.notebook.clone(), None, vec![])
            .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn middleware_rejects_missing_and_wrong_tokens() {
        let token: Arc<str> = Arc::from("secret-token");

        let missing = auth_app(token.clone())
            .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let wrong = auth_app(token.clone())
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        let accepted = auth_app(token)
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
    }

    struct TestNotebook {
        _dir: tempfile::TempDir,
        notebook: Notebook,
    }

    impl TestNotebook {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".zk")).unwrap();
            for (name, content) in files {
                std::fs::write(dir.path().join(name), content).unwrap();
            }

            let notebook = crate::zk::Notebook::open(dir.path().to_path_buf()).unwrap();
            Self {
                _dir: dir,
                notebook: Arc::new(Mutex::new(notebook)),
            }
        }

        fn server(&self) -> McpServer {
            McpServer::new(self.notebook.clone())
        }
    }

    fn sample_notebook() -> TestNotebook {
        TestNotebook::new(&[
            (
                "alpha.md",
                "# Alpha\n\nRust and axum notes.\n\n[Beta](beta)\n#rust\n",
            ),
            ("beta.md", "# Beta\n\nAnother rust note.\n#rust\n"),
            ("gamma.md", "# Gamma\n\nUnrelated.\n"),
        ])
    }

    #[tokio::test]
    async fn search_and_read_notes() {
        let test = sample_notebook();
        let server = test.server();

        let results = server
            .search_notes(Parameters(SearchNotes {
                query: "rust".into(),
                tag: None,
                limit: Some(1),
            }))
            .await
            .unwrap();
        assert_eq!(results.0.total, 2);
        assert_eq!(results.0.notes.len(), 1);
        assert!(matches!(results.0.notes[0].stem.as_str(), "alpha" | "beta"));

        let note = server
            .get_note(Parameters(NoteRef {
                stem: "alpha".into(),
            }))
            .await
            .unwrap();
        assert_eq!(note.0.title, "Alpha");
        assert!(note.0.content.contains("Rust and axum notes."));

        let missing = server
            .get_note(Parameters(NoteRef {
                stem: "missing".into(),
            }))
            .await
            .err()
            .expect("missing note should fail");
        assert!(missing.contains("not found"));

        let tags = server.list_tags().await.unwrap();
        assert_eq!(tags.0.tags, ["rust"]);
    }

    #[tokio::test]
    async fn update_rejects_unknown_and_traversal_stems() {
        let test = sample_notebook();
        let server = test.server();
        let before = std::fs::read_dir(test._dir.path()).unwrap().count();

        for stem in ["missing", "../../etc/passwd"] {
            let result = server
                .update_note(Parameters(UpdateNote {
                    stem: stem.into(),
                    body: "should not be written".into(),
                }))
                .await;
            assert!(result.is_err(), "stem {stem} must be rejected");
        }

        assert_eq!(std::fs::read_dir(test._dir.path()).unwrap().count(), before);
    }

    #[tokio::test]
    async fn search_tag_and_limit_clamping() {
        let test = sample_notebook();
        let server = test.server();

        let tagged = server
            .search_notes(Parameters(SearchNotes {
                query: "#rust".into(),
                tag: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert_eq!(tagged.0.total, 2);

        let whitespace = server
            .search_notes(Parameters(SearchNotes {
                query: "   ".into(),
                tag: None,
                limit: Some(0),
            }))
            .await
            .unwrap();
        assert_eq!(whitespace.0.total, 3);
        assert_eq!(whitespace.0.notes.len(), 1);

        let capped = server
            .search_notes(Parameters(SearchNotes {
                query: "rust".into(),
                tag: None,
                limit: Some(1000),
            }))
            .await
            .unwrap();
        assert_eq!(capped.0.notes.len(), 2);
    }

    #[tokio::test]
    async fn links_and_tag_filters() {
        let test = sample_notebook();
        let server = test.server();

        let links = server
            .get_links(Parameters(NoteRef {
                stem: "beta".into(),
            }))
            .await
            .unwrap();
        assert_eq!(links.0.backlinks.len(), 1);
        assert_eq!(links.0.backlinks[0].stem, "alpha");

        let tagged = server
            .list_notes(Parameters(ListNotes {
                tag: Some("rust".into()),
                limit: None,
            }))
            .await
            .unwrap();
        assert_eq!(tagged.0.total, 2);
    }

    #[tokio::test]
    async fn create_and_update_notes() {
        let test = TestNotebook::new(&[]);
        let server = test.server();

        let created = server
            .create_note(Parameters(CreateNote {
                title: Some("New note".into()),
                body: Some("Initial body".into()),
            }))
            .await
            .unwrap();
        let stem = created.0.stem;

        let note = server
            .get_note(Parameters(NoteRef { stem: stem.clone() }))
            .await
            .unwrap();
        assert_eq!(note.0.title, "New note");
        assert!(note.0.content.contains("Initial body"));

        server
            .update_note(Parameters(UpdateNote {
                stem: stem.clone(),
                body: "# Changed\n\nReplaced body.\n".into(),
            }))
            .await
            .unwrap();

        let note = server.get_note(Parameters(NoteRef { stem })).await.unwrap();
        assert_eq!(note.0.title, "Changed");
        assert!(note.0.content.contains("Replaced body."));
    }
}
