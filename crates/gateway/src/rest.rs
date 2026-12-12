//! Stock client read routes over this gateway's profile and canonical transcript.
use super::*;
use auth::{Access, error, protected};
use axum::extract::Path as RoutePath;
use hermes_library::{ArchiveFilter, SessionQuery, SessionSource};

pub(super) fn profile_matches(shared: &Shared, profile: Option<&str>, allow_all: bool) -> bool {
    profile.is_none_or(|name| {
        matches!(name, "" | "current")
            || name == shared.profile_name
            || name == shared.profile_id
            || (allow_all && name == "all")
    })
}

pub(super) async fn profiles(access: Access, State(shared): State<Arc<Shared>>) -> Response {
    let revision = match profile_admission(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    // Counted as the profile list counts it: installed skills that are not turned off.
    let skill_count = hermes_engine::skill_catalog::status(shared.library.root())
        .map_or(0, |skills| skills.installed.difference(&skills.disabled).count());
    let provider = shared.provider();
    protected_read(&shared, access.member(), revision, json!({"profiles":[{
        "name":shared.profile_name,"path":shared.library.root(),"is_default":shared.profile_name=="default",
        "model":provider.model,"provider":provider_label(&provider),
        "has_env":!provider.api_key.is_empty(),"skill_count":skill_count,"gateway_running":true,
        "description":"","description_auto":false,"display_name":"","bot_title":"","ui_meta":{},
        "distribution_name":null,"distribution_version":null,"distribution_source":null,"has_alias":false
    }]}))
}

pub(super) async fn active(access: Access, State(shared): State<Arc<Shared>>) -> Response {
    let revision = match profile_admission(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    protected_read(&shared, access.member(), revision, json!({"active":shared.profile_name,"current":shared.profile_name}))
}

fn refusal() -> Response {
    error(StatusCode::FORBIDDEN, "This account cannot access that operation")
}

use crate::teams::general_scope;
use reliquary_governance::PolicyRevision;

fn profile_admission(shared: &Shared, access: &Access) -> Result<Option<PolicyRevision>, Response> {
    access.member().map(|actor| shared.member_scope_access(
        &actor, general_scope(actor.profile()), &["view_profile"],
    ).map_err(|_| refusal())).transpose()
}

fn member_revision(shared: &Shared, access: &Access) -> Result<Option<PolicyRevision>, Response> {
    access.member().map(|actor| shared.auth.teams.current(&actor).map_err(|_| refusal())).transpose()
}

fn protected_read(
    shared: &Shared, actor: Option<teams::PolicyActor>, revision: Option<PolicyRevision>, value: Value,
) -> Response {
    let Some(actor) = actor else { return protected(value) };
    shared.auth.teams.publish(&actor, &[], |current| {
        if Some(current) == revision { protected(value) } else { refusal() }
    }).unwrap_or_else(|_| refusal())
}

#[derive(Clone, Default, Deserialize)]
pub(super) struct ListQuery {
    profile: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    min_messages: Option<i64>,
    archived: Option<String>,
    order: Option<String>,
    source: Option<String>,
    sources: Option<String>,
    exclude_sources: Option<String>,
    cwd_prefix: Option<String>,
}

fn csv(value: Option<&str>) -> impl Iterator<Item = &str> {
    value
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn source_for(summary: &SessionSummary, settings: &Settings) -> String {
    // Stock clients name scheduled-job chats `cron`: the cron sidebar selects them by that name,
    // and recents leave them out by it.
    if settings.source == "scheduled" {
        "cron".into()
    } else if settings.source.is_empty() {
        match &summary.source {
            SessionSource::Hermes { .. } => "hermes",
            SessionSource::Native | SessionSource::LegacyRust => "rust",
        }
        .into()
    } else {
        settings.source.clone()
    }
}

/// A listed conversation before its transcript is read: everything the filters
/// and paging need comes from the catalog and its settings.
struct Candidate {
    summary: hermes_library::SessionSummary,
    settings: Settings,
    source: String,
    cwd: Option<PathBuf>,
    // Weak, so a listing never makes a chat look in use to close or delete.
    live: Option<std::sync::Weak<LiveSession>>,
}

/// Filter the catalog, then let `render` choose which candidates to show. Only
/// those transcripts are read, so a page costs its own rows, not the whole catalog.
async fn with_candidates(
    shared: &Arc<Shared>,
    query: &ListQuery,
    archive: ArchiveFilter,
    recent: bool,
    member: Option<teams::PolicyActor>,
    render: impl FnOnce(&Shared, Vec<Candidate>) -> Value + Send + 'static,
) -> Result<Value> {
    let live: HashMap<_, _> = shared.sessions.lock().await.iter()
        .map(|(id, session)| (id.clone(), Arc::downgrade(session)))
        .collect();
    let shared = Arc::clone(shared);
    let query = query.clone();
    tokio::task::spawn_blocking(move || {
        let candidates = candidates(&shared, &query, archive, recent, live, member)?;
        Ok(render(&shared, candidates))
    }).await?
}

fn candidates(
    shared: &Shared,
    query: &ListQuery,
    archive: ArchiveFilter,
    recent: bool,
    mut live: HashMap<String, std::sync::Weak<LiveSession>>,
    member: Option<teams::PolicyActor>,
) -> Result<Vec<Candidate>> {
    let project_paths: HashMap<_, _> = shared
        .library
        .projects()?
        .into_iter()
        .map(|project| (project.id, project.path))
        .collect();
    let mut catalog = shared.library.list_sessions(&SessionQuery {
        archive,
        ..Default::default()
    })?;
    // The catalog already preserves pin ordering. Use a stable sort within the unpinned partition.
    if !recent {
        catalog.sort_by(|left, right| {
            right.pinned.cmp(&left.pinned).then_with(|| {
                if left.pinned && right.pinned {
                    std::cmp::Ordering::Equal
                } else {
                    right.created_at.cmp(&left.created_at)
                }
            })
        });
    }
    let sources: Vec<_> = csv(query.sources.as_deref()).collect();
    let excluded: Vec<_> = csv(query.exclude_sources.as_deref()).collect();
    let min_messages = query.min_messages.unwrap_or(0).max(0) as usize;
    let mut rows = Vec::new();
    for summary in catalog {
        if member.is_some_and(|actor| !shared.member_views_session(&actor, &summary)) {
            continue;
        }
        // One unreadable conversation is left out rather than failing the whole listing.
        let Ok(settings) = Settings::read(&summary.directory) else {
            continue;
        };
        let source = source_for(&summary, &settings);
        let source_match = if let Some(exact) = query.source.as_deref().filter(|s| !s.is_empty()) {
            exact == source
        } else {
            sources.is_empty() || sources.contains(&source.as_str())
        };
        if !source_match || excluded.contains(&source.as_str()) {
            continue;
        }
        let cwd = summary
            .project_id
            .as_ref()
            .and_then(|id| project_paths.get(id))
            .cloned()
            .or(settings.cwd.clone());
        if query
            .cwd_prefix
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|prefix| cwd.as_ref().is_none_or(|cwd| !cwd.starts_with(prefix)))
        {
            continue;
        }
        let live = live.remove(&summary.id);
        let session = live.as_ref().and_then(std::sync::Weak::upgrade);
        // Every turn is at least one message, so "any messages" needs only the turn count.
        let enough = match (min_messages, &session) {
            (0, _) => true,
            (_, Some(session)) => message_count(&lock(&session.view).history) >= min_messages,
            (1, None) => hermes_engine::conversation_turns(&summary.directory).is_ok_and(|turns| turns > 0),
            (_, None) => read_history(&summary.directory).is_ok_and(|history| message_count(&history) >= min_messages),
        };
        if enough {
            drop(session);
            rows.push(Candidate { summary, settings, source, cwd, live });
        }
    }
    Ok(rows)
}

/// The listing row for one candidate. A chat whose transcript cannot be read is listed as
/// unavailable: left out, it would make a page shorter than its total says and hide the chats after it.
fn row(shared: &Shared, candidate: &Candidate) -> Value {
    let Candidate { summary, settings, source, cwd, live } = candidate;
    let (history, running, unavailable) = match live.as_ref().and_then(std::sync::Weak::upgrade) {
        Some(session) => {
            let view = lock(&session.view);
            (view.history.clone(), view.running, false)
        }
        None => match read_history(&summary.directory) {
            Ok(history) => (history, false, false),
            Err(_) => (History::default(), false, true),
        },
    };
    let preview = history.turns.first().map(|t| shorten(&t.prompt, 160));
    let last_reply = history
        .turns
        .iter()
        .rev()
        .flat_map(|turn| turn.entries.iter().rev())
        .find_map(|entry| match entry {
            Entry::Assistant { text, .. } if !text.is_empty() => Some(shorten(text, 160)),
            _ => None,
        });
    let tool_call_count = history
        .turns
        .iter()
        .flat_map(|turn| &turn.entries)
        .map(|entry| match entry {
            Entry::Assistant { calls, .. } => calls.len(),
            _ => 0,
        })
        .sum::<usize>();
    json!({
        "id":summary.id,"title":summary.title,"source":source,"profile":shared.profile_name,"unavailable":unavailable,
        "project_id":summary.project_id,"is_default_profile":shared.profile_name=="default",
        "started_at":epoch_time(&summary.created_at),"last_active":epoch_time(summary.recency()),
        "ended_at":null,"message_count":message_count(&history),"tool_call_count":tool_call_count,
        "preview":preview,"last_reply_preview":last_reply,"model":settings.model.clone().unwrap_or_else(|| shared.provider().model),
        "cwd":cwd,"is_active":running,"archived":summary.archived,"pinned":summary.pinned
    })
}

fn rows<'a>(shared: &Shared, page: impl IntoIterator<Item = &'a Candidate>) -> Vec<Value> {
    page.into_iter().map(|candidate| row(shared, candidate)).collect()
}

async fn list(shared: Arc<Shared>, query: ListQuery, aggregated: bool, access: Access) -> Response {
    let revision = match member_revision(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    let member = access.member();
    if !profile_matches(&shared, query.profile.as_deref(), aggregated) {
        return error(
            StatusCode::FORBIDDEN,
            "This gateway serves a different profile",
        );
    }
    let limit = query.limit.unwrap_or(20);
    if limit > if aggregated { 500 } else { 100 } {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Limit exceeds the maximum for this route",
        );
    }
    let offset = query.offset.unwrap_or(0);
    let archive = match query.archived.as_deref().unwrap_or("exclude") {
        "exclude" => ArchiveFilter::Active,
        "only" => ArchiveFilter::Archived,
        "include" => ArchiveFilter::All,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "archived must be one of: exclude, only, include",
            );
        }
    };
    let recent =
        match query
            .order
            .as_deref()
            .unwrap_or(if aggregated { "recent" } else { "created" })
        {
            "recent" => true,
            "created" => false,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "order must be one of: created, recent",
                );
            }
        };
    let listed = with_candidates(&shared, &query, archive, recent, member, move |shared, candidates| {
        let all: Vec<_> = candidates.iter().collect();
        json!({"total":all.len(),"sessions":rows(shared, pinned_page(&all, offset, limit))})
    }).await;
    let Ok(listed) = listed else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
    };
    let total = listed["total"].clone();
    let mut page = listed["sessions"].as_array().cloned().unwrap_or_default();
    if archive == ArchiveFilter::Archived {
        let pins = with_candidates(&shared, &query, ArchiveFilter::Active, recent, member, |shared, candidates| {
            json!(rows(shared, candidates.iter().filter(|candidate| candidate.summary.pinned)))
        }).await;
        let Ok(pins) = pins else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
        };
        page.extend(pins.as_array().cloned().unwrap_or_default());
    }
    let mut result =
        json!({"sessions":page,"total":total,"limit":limit,"offset":offset,"storage":{}});
    if aggregated {
        result["profile_totals"] = json!({&shared.profile_name:total});
        result["errors"] = json!([]);
    }
    protected_read(&shared, member, revision, result)
}

/// A page, plus the pinned rows just past its end on the first page.
fn pinned_page<'a>(rows: &[&'a Candidate], offset: usize, limit: usize) -> Vec<&'a Candidate> {
    let mut page: Vec<_> = rows.iter().skip(offset).take(limit).copied().collect();
    if offset == 0 && limit > 0 {
        page.extend(
            rows.iter()
                .skip(limit)
                .take_while(|row| row.summary.pinned)
                .copied(),
        );
    }
    page
}
pub(super) async fn sessions(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ListQuery>,
) -> Response {
    list(shared, query, false, access).await
}

pub(super) async fn profile_sessions(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ListQuery>,
) -> Response {
    list(shared, query, true, access).await
}

#[derive(Deserialize)]
pub(super) struct SidebarQuery {
    profile: Option<String>,
    recents_profile: Option<String>,
    recents_limit: Option<i64>,
    recents_exclude: Option<String>,
    cron_limit: Option<i64>,
    messaging_limit: Option<i64>,
    messaging_exclude: Option<String>,
}

pub(super) async fn sidebar(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<SidebarQuery>,
) -> Response {
    if !profile_matches(&shared, query.profile.as_deref(), true)
        || !profile_matches(&shared, query.recents_profile.as_deref(), true)
    {
        return error(
            StatusCode::FORBIDDEN,
            "This gateway serves a different profile",
        );
    }
    let q = ListQuery {
        min_messages: Some(1),
        ..Default::default()
    };
    let recents_excluded: Vec<String> = csv(query.recents_exclude.as_deref()).map(str::to_owned).collect();
    let messaging_excluded: Vec<String> = csv(query.messaging_exclude.as_deref()).map(str::to_owned).collect();
    let recents_limit = query.recents_limit.unwrap_or(20).clamp(1, 500) as usize;
    let cron_limit = query.cron_limit.unwrap_or(50).clamp(1, 500) as usize;
    let messaging_limit = query.messaging_limit.unwrap_or(100).clamp(1, 500) as usize;
    let revision = match member_revision(&shared, &access) {
        Ok(revision) => revision,
        Err(response) => return response,
    };
    let member = access.member();
    let sidebar = with_candidates(&shared, &q, ArchiveFilter::Active, true, member, move |shared, candidates| {
        let bucket = |keep: &dyn Fn(&str) -> bool| -> Vec<&Candidate> {
            candidates.iter().filter(|c| keep(&c.source)).collect()
        };
        let recents = bucket(&|source| !recents_excluded.iter().any(|s| s == source));
        let cron = bucket(&|source| source == "cron");
        let messaging = bucket(&|source| !messaging_excluded.iter().any(|s| s == source));
        // The buckets overlap. Render each selected session once so its snapshot
        // is consistent across the response and its transcript is only read once.
        let mut rendered = HashMap::new();
        let mut render = |page: Vec<&Candidate>| -> Vec<Value> {
            page.into_iter().map(|candidate| {
                rendered.entry(candidate.summary.id.clone())
                    .or_insert_with(|| row(shared, candidate)).clone()
            }).collect()
        };
        let recent_rows = render(pinned_page(&recents, 0, recents_limit));
        let cron_rows = render(pinned_page(&cron, 0, cron_limit));
        let messaging_rows = render(pinned_page(&messaging, 0, messaging_limit));
        json!({
            "recents":{"sessions":recent_rows,
                "profiles_truncated":{&shared.profile_name:recents.len()>=recents_limit},"profiles_usage":{}},
            "cron":{"sessions":cron_rows},
            "messaging":{"sessions":messaging_rows,
                "total":messaging.len()},"errors":[],"storage":{}
        })
    }).await;
    match sidebar {
        Ok(sidebar) => protected_read(&shared, member, revision, sidebar),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable"),
    }
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    profile: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    order: Option<String>,
    before_cursor: Option<String>,
    include_compacted: Option<bool>,
}

pub(super) async fn history(
    access: Access,
    State(shared): State<Arc<Shared>>,
    RoutePath(requested): RoutePath<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if !profile_matches(&shared, query.profile.as_deref(), false) {
        return error(
            StatusCode::FORBIDDEN,
            "This gateway serves a different profile",
        );
    }
    let order = query.order.as_deref().unwrap_or(if query.limit.is_some() {
        "oldest"
    } else {
        "latest"
    });
    if !matches!(order, "oldest" | "latest") {
        return error(
            StatusCode::BAD_REQUEST,
            "order must be one of: oldest, latest",
        );
    }
    let member = access.member();
    let summary = if let Ok(summary) = shared.library.session(&requested) {
        summary
    } else {
        let Ok(rows) = shared.library.list_sessions(&SessionQuery {
            archive: ArchiveFilter::All,
            ..Default::default()
        }) else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable");
        };
        let mut matches = rows
            .into_iter()
            .filter(|row| row.id.starts_with(&requested) && member.is_none_or(|actor| shared.member_views_session(&actor, row)));
        match (matches.next(), matches.next()) {
            (Some(row), None) => row,
            _ => return error(StatusCode::NOT_FOUND, "Session not found"),
        }
    };
    let revision = if let Some(actor) = member {
        match shared.authorize_member_session(&actor, &summary, &["view_session"]) {
            Ok(revision) => Some(revision),
            Err(_) => return error(StatusCode::NOT_FOUND, "Session not found"),
        }
    } else { None };
    let id = summary.id;
    let live = shared.sessions.lock().await.get(&id).cloned();
    let messages = if let Some(session) = live {
        let view = lock(&session.view);
        transcript(&id, &view.history, Some(&view.authority))
    } else {
        let result = shared.library.session_dir(&id).and_then(|directory| {
            read_record(&directory)
                .map(|record| transcript(&id, &record.history, record.authority.as_ref()))
        });
        match result {
            Ok(messages) => messages,
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "Session store unavailable"),
        }
    };
    let limit = query.limit.unwrap_or(500).min(500);
    let offset = query.offset.unwrap_or(0);
    let scope = transcript_page::Scope {
        profile: &shared.profile_name,
        session: &id,
        // Reads without a view flag have always included compacted rows.
        view: transcript_page::View::from_include_compacted(query.include_compacted.unwrap_or(true)),
    };
    let mut messages = messages;
    if scope.view == transcript_page::View::Active {
        messages.retain(|row| row["compacted"] == 0);
    }
    let request = transcript_page::Request {
        latest: order == "latest",
        limit,
        offset,
        before_cursor: query.before_cursor.as_deref(),
    };
    let transcript_page::Window { start, end, has_more, next_cursor } =
        match transcript_page::window(&messages, scope, request) {
            Ok(window) => window,
            Err(detail) => return error(StatusCode::BAD_REQUEST, detail),
        };
    let page: Vec<_> = messages
        .into_iter()
        .skip(start)
        .take(end - start)
        .map(|mut message| {
            message["id"] = message["row_id"].clone();
            message["session_id"] = json!(id);
            message["message_uid"] = message["message_id"].clone();
            message["active"] = json!(1);
            if message.get("timestamp").is_none() {
                message["timestamp"] = json!(epoch_time(&summary.created_at));
            }
            if let Some(name) = message.get("name").cloned() {
                message["tool_name"] = name;
            }
            message
        })
        .collect();
    protected_read(
        &shared, member, revision, json!({"session_id":id,"profile":shared.profile_name,"messages":page,
        "pagination":{"limit":limit,"offset":offset,"order":order,"returned":end-start,
            "has_more":has_more,"next_cursor":next_cursor}}),
    )
}

#[cfg(test)]
mod listing_tests {
    use super::*;

    #[tokio::test]
    async fn profile_counts_compacted_turns_and_unavailable_rows_remain_visible() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let good = library.create_session(None,Some("Earlier healthy chat")).unwrap();
        let history = json!({"version":1,"turns":[turn("first"),turn("second")],"summary":{"through":1,"text":"first turn"}});
        hermes_engine::restore_conversation(&good.directory,history).unwrap();
        let later = library.create_session(None,Some("Latest chat")).unwrap();
        hermes_engine::restore_conversation(&later.directory,json!({"version":1,"turns":[turn("latest")]})).unwrap();
        library.set_session_flags(&later.id,None,Some(true)).unwrap();
        let config = || GatewayConfig::new(root.path(), Config { base_url:"http://127.0.0.1:1/v1".into(), model:"test".into(),api_key:String::new(), ..Default::default() });
        let gateway = Gateway::start(config()).await.unwrap();
        let get = async |path: &str| reqwest::Client::new().get(format!("{}{path}", gateway.http_url()))
            .bearer_auth(gateway.token()).send().await.unwrap().json::<Value>().await.unwrap();
        let profile = get("/api/profiles").await;
        assert!(library.profiles().unwrap()[0].skill_count > 0);
        assert_eq!(profile["profiles"][0]["skill_count"],library.profiles().unwrap()[0].skill_count);
        let rows = get(&format!("/api/sessions/{}/messages",good.id)).await;
        assert_eq!(rows["messages"].as_array().unwrap().len(),4);
        assert_eq!(rows["messages"].as_array().unwrap().iter().filter(|row|row["compacted"]==1).count(),2);
        let active = format!("/api/sessions/{}/messages?limit=1&order=latest&include_compacted=false", good.id);
        let newest = get(&active).await;
        let cursor = newest["pagination"]["next_cursor"].as_str().unwrap();
        let earlier = get(&format!("{active}&before_cursor={cursor}")).await;
        assert_eq!(earlier["messages"][0]["row_id"], 3);
        assert_eq!(earlier["pagination"]["has_more"], false);
        assert_eq!(get(&format!("{active}&offset=2")).await["messages"], json!([]));
        let db=hermes_engine::db::open(root.path()).unwrap();
        let key = format!("sessions/{}",later.id);
        assert_eq!(db.execute("UPDATE conversations SET summary='{' WHERE id=?1",[key]).unwrap(),1);
        drop(db);
        let page = get("/api/sessions?limit=1").await;
        assert_eq!(page["total"],2);
        assert_eq!(page["sessions"][0]["id"],later.id);
        assert_eq!(page["sessions"][0]["unavailable"],true);
        assert_eq!(get("/api/sessions?limit=1&offset=1").await["sessions"][0]["id"],good.id);
        gateway.shutdown().await.unwrap();
    }

    fn turn(prompt: &str) -> hermes_engine::Turn {
        hermes_engine::Turn { message_times: vec![],
            prompt: prompt.into(), context: String::new(), attachments: vec![], model: "fixture".into(),
            entries: vec![Entry::Assistant { continuation: None, text: format!("re: {prompt}"), calls: vec![] }],
            status: hermes_engine::Status::Complete,
        }
    }

    #[tokio::test]
    async fn stock_sqlite_import_preserves_visible_rows_and_original_message_dates() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("source.db");
        let source = rusqlite::Connection::open(&source_path).unwrap();
        source.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL); INSERT INTO sessions VALUES ('original','cli',1600000000); CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL, tool_calls TEXT, tool_call_id TEXT, display_metadata TEXT, display_identity BLOB);").unwrap();
        for (id, role, content, timestamp) in [
            (1, "user", "Original question", Some(1_600_000_000.25)),
            (2, "assistant", "Checking", Some(1_600_000_001.5)),
            (3, "tool", "Recorded result", Some(1_600_000_002.75)),
            (4, "assistant", "Original answer", Some(1_600_000_003.0)),
            (5, "user", "Merged model context", Some(1_600_000_004.0)),
            (6, "user", "Next question", Some(1_700_000_000.125)),
            (7, "assistant", "Next answer", Some(1_700_000_001.875)),
            (8, "user", "Unknown date", None),
            (9, "assistant", "Unknown reply", Some(-1.0)),
        ] {
            source.execute("INSERT INTO messages(id,session_id,role,content,timestamp,display_identity) VALUES (?1,'original',?2,?3,?4,CAST(?3 AS BLOB))",
                rusqlite::params![id, role, content, timestamp]).unwrap();
        }
        let calls = json!([{"id":"call","type":"function","function":{"name":"clock","arguments":"{}"}}]).to_string();
        source.execute("UPDATE messages SET tool_calls=?1 WHERE id=2", [calls]).unwrap();
        source.execute("UPDATE messages SET tool_call_id='call' WHERE id=3", []).unwrap();
        let hidden = serde_json::to_string(&json!({"model_only":true})).unwrap();
        source.execute("UPDATE messages SET display_metadata=?1 WHERE id=5", [serde_json::to_string(&hidden).unwrap()]).unwrap();
        drop(source);
        let library = Library::open(root.path().join("native")).unwrap();
        let imported = library.import_hermes(&hermes_library::HermesHistory::open(&source_path).unwrap(), "original", None).unwrap();
        assert_eq!(imported.imported_messages, 8);
        let fallback = epoch_time(&imported.session.created_at);
        let gateway = Gateway::start(GatewayConfig::new(library.root(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let response = reqwest::Client::new()
            .get(format!("{}/api/sessions/{}/messages", gateway.http_url(), imported.session.id))
            .bearer_auth(gateway.token()).send().await.unwrap();
        assert!(response.status().is_success());
        let rows = response.json::<Value>().await.unwrap();
        let messages = rows["messages"].as_array().unwrap();
        let times: Vec<_> = messages.iter().map(|row| row["timestamp"].as_f64().unwrap()).collect();
        assert_eq!(times, [
            1_600_000_000.25, 1_600_000_001.5, 1_600_000_002.75, 1_600_000_003.0,
            1_700_000_000.125, 1_700_000_001.875, fallback, fallback,
        ]);
        assert_eq!(messages.iter().map(|row| row["content"].as_str().unwrap()).collect::<Vec<_>>(), [
            "Original question", "Checking", "Recorded result", "Original answer",
            "Next question", "Next answer", "Unknown date", "Unknown reply",
        ]);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_restored_chat_shows_when_each_message_was_sent_and_a_damaged_one_blocks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let library = hermes_library::Library::open(dir.path()).unwrap();
        let restored = library.create_session(None, Some("Restored")).unwrap();
        let mut history = serde_json::to_value(History::default()).unwrap();
        history["turns"] = json!([turn("earlier"), turn("later")]);
        history["authority"] = json!({"version":1,"generation":0,"receipts":[],"restored_times":{"0":1_600_000_000_000_000_000_i64,"1":1_700_000_000_000_000_000_i64}});
        hermes_engine::restore_conversation(&restored.directory, history).unwrap();
        // A chat whose gateway state cannot be read must not stop the gateway from starting.
        let damaged = library.create_session(None, Some("Damaged")).unwrap();
        let mut broken = serde_json::to_value(History::default()).unwrap();
        broken["authority"] = json!({"version":1,"generation":0,"receipts":"unreadable"});
        hermes_engine::restore_conversation(&damaged.directory, broken).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), hermes_engine::Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let url = format!("{}/api/sessions/{}/messages", gateway.http_url(), restored.id);
        let rows = reqwest::Client::new().get(url).bearer_auth(gateway.token()).send().await.unwrap().json::<Value>().await.unwrap();
        let times: Vec<_> = rows["messages"].as_array().unwrap().iter().map(|row| row["timestamp"].as_f64().unwrap()).collect();
        assert_eq!(times, [1_600_000_000.0, 1_600_000_000.0, 1_700_000_000.0, 1_700_000_000.0], "{rows}");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stock_clients_page_a_stored_chat_backward_by_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let store = |directory: &Path, turns: usize, prefix: &str| {
            let mut history = History::default();
            history.turns.extend((0..turns).map(|n| turn(&format!("{prefix} {n}"))));
            hermes_engine::restore_conversation(directory, serde_json::to_value(&history).unwrap()).unwrap();
        };
        let chat = library.create_session(None, Some("Long")).unwrap();
        store(&chat.directory, 4, "prompt");
        let other = library.create_session(None, Some("Other")).unwrap();
        store(&other.directory, 4, "prompt");
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        })).await.unwrap();
        let read = async |session: &str, query: &str| {
            let url = format!("{}/api/sessions/{session}/messages?limit=3&order=latest&include_compacted=true{query}", gateway.http_url());
            let response = reqwest::Client::new().get(url).bearer_auth(gateway.token()).send().await.unwrap();
            (response.status(), response.json::<Value>().await.unwrap())
        };
        let texts = |page: &Value| page["messages"].as_array().unwrap().iter()
            .map(|row| row["content"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let (_, newest) = read(&chat.id, "").await;
        assert_eq!(texts(&newest), ["re: prompt 2", "prompt 3", "re: prompt 3"], "{newest}");
        assert_eq!(newest["pagination"]["has_more"], true);
        let cursor = newest["pagination"]["next_cursor"].as_str().unwrap().to_owned();
        store(&chat.directory, 5, "prompt");
        let (_, middle) = read(&chat.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(texts(&middle), ["prompt 1", "re: prompt 1", "prompt 2"], "{middle}");
        let cursor = middle["pagination"]["next_cursor"].as_str().unwrap().to_owned();
        let (_, oldest) = read(&chat.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(texts(&oldest), ["prompt 0", "re: prompt 0"]);
        assert_eq!(oldest["pagination"]["has_more"], false);
        assert_eq!(oldest["pagination"]["next_cursor"], Value::Null);
        let (status, refused) = read(&other.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        store(&chat.directory, 5, "replacement");
        let (status, _) = read(&chat.id, &format!("&before_cursor={cursor}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "same positions can hold rewritten turns");
        let (status, _) = read(&chat.id, "&offset=3").await;
        assert_eq!(status, StatusCode::OK, "offset paging still works for clients without cursors");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn listings_filter_and_page_without_reading_every_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let library = hermes_library::Library::open(dir.path()).unwrap();
        let mut ids = Vec::new();
        for (title, turns) in [("one", 1), ("empty", 0), ("two", 2), ("three", 1)] {
            let chat = library.create_session(None, Some(title)).unwrap();
            let mut history = History::default();
            history.turns.extend((0..turns).map(|n| turn(&format!("{title} {n}"))));
            hermes_engine::restore_conversation(&chat.directory, serde_json::to_value(&history).unwrap()).unwrap();
            ids.push(chat.id);
        }
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), hermes_engine::Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
        })).await.unwrap();
        let get = |path: &str| {
            let url = format!("{}{path}", gateway.http_url());
            let token = gateway.token().to_owned();
            async move { reqwest::Client::new().get(url).bearer_auth(token).send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let page = get("/api/sessions?min_messages=1&limit=2").await;
        assert_eq!(page["total"], 3, "the empty chat is left out: {page}");
        let listed: Vec<_> = page["sessions"].as_array().unwrap().iter().map(|row| row["title"].as_str().unwrap().to_owned()).collect();
        assert_eq!(listed, ["three", "two"], "{page}");
        assert_eq!(page["sessions"][1]["message_count"], 4);
        assert_eq!(page["sessions"][1]["preview"], "two 0");
        assert_eq!(get("/api/sessions?limit=100").await["total"], 4);
        assert_eq!(get("/api/sessions?min_messages=3").await["total"], 1);
        let sidebar = get("/api/profiles/sessions/sidebar?recents_limit=1").await;
        assert_eq!(sidebar["recents"]["sessions"].as_array().unwrap().len(), 1, "{sidebar}");
        assert_eq!(sidebar["messaging"]["total"], 3, "{sidebar}");
        assert_eq!(sidebar["recents"]["sessions"][0], sidebar["messaging"]["sessions"][0]);
        gateway.shutdown().await.unwrap();
    }
}
