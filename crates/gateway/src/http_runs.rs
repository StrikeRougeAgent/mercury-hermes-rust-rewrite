//! Full-profile HTTP access to the owner's run authority.
use super::*;
use axum::extract::{
    DefaultBodyLimit, FromRequestParts, Path,
    rejection::{JsonRejection, PathRejection, QueryRejection},
};
use axum::http::request::Parts;

const MAX_BODY: usize = 1024 * 1024;

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions/{session_id}/runs", post(submit))
        .route(
            "/api/sessions/{session_id}/runs/{admission_id}",
            get(snapshot),
        )
        .route(
            "/api/sessions/{session_id}/runs/{admission_id}/approvals/{prompt_id}",
            post(approval),
        )
        .route(
            "/api/sessions/{session_id}/runs/{admission_id}/clarifications/{prompt_id}",
            post(clarification),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileQuery {
    profile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotQuery {
    profile: Option<String>,
    last_sequence: Option<u64>,
    replay_epoch: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    text: String,
    submission_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachments: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_route_generation: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    choice: String,
    execution_generation: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clarification {
    answer: String,
    execution_generation: u64,
}

fn reply(status: StatusCode, value: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}
fn failure(status: StatusCode, code: i64, reason: &str, message: &str) -> Response {
    reply(
        status,
        json!({"error":{"code":code,"message":message,"data":{"reason":reason}}}),
    )
}
fn invalid(message: &str) -> Response {
    failure(StatusCode::BAD_REQUEST, -32602, "invalid_params", message)
}
struct RunAccess(auth::Access);

impl FromRequestParts<Arc<Shared>> for RunAccess {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, shared: &Arc<Shared>) -> Result<Self, Response> {
        let access = auth::Access::from_request_parts(parts, shared)
            .await
            .map_err(|response| {
                let status = response.status();
                let reason = if status == StatusCode::UNAUTHORIZED {
                    "unauthenticated"
                } else {
                    "permission_denied"
                };
                failure(status, 4403, reason, "Access denied")
            })?;
        if access.member().is_some() {
            return Err(failure(
                StatusCode::FORBIDDEN,
                4403,
                "permission_denied",
                "HTTP run access requires a full-profile credential",
            ));
        }
        if revoked(&access) {
            return Err(failure(
                StatusCode::UNAUTHORIZED,
                4403,
                "unauthenticated",
                "Access revoked",
            ));
        }
        Ok(Self(access))
    }
}

fn check_profile(shared: &Shared, profile: Option<&str>) -> Result<(), Response> {
    if !rest::profile_matches(shared, profile, false) {
        return Err(failure(
            StatusCode::FORBIDDEN,
            4403,
            "unsupported_profile",
            "This gateway serves a different profile",
        ));
    }
    Ok(())
}
fn revoked(access: &auth::Access) -> bool {
    access
        .revoked
        .as_ref()
        .is_some_and(|token| token.is_cancelled())
}
fn result(result: RpcResult, success: StatusCode, access: &auth::Access) -> Response {
    if revoked(access) {
        return failure(
            StatusCode::UNAUTHORIZED,
            4403,
            "unauthenticated",
            "Access revoked",
        );
    }
    match result {
        Ok(value) => reply(success, value),
        Err(error) => {
            let reason = error.data["reason"].as_str().unwrap_or("");
            let status = match reason {
                "owner_draining" | "shutdown" => StatusCode::SERVICE_UNAVAILABLE,
                "permission_denied" | "unsupported_profile" | "forbidden" => StatusCode::FORBIDDEN,
                "not_found" => StatusCode::NOT_FOUND,
                "invalid_params" | "unsupported_control" => StatusCode::BAD_REQUEST,
                _ if error.code == 4004 || error.code == 4044 => StatusCode::NOT_FOUND,
                _ if error.code == 4403 => StatusCode::FORBIDDEN,
                _ if error.code == -32602 => StatusCode::BAD_REQUEST,
                _ if error.code == -32603 => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::CONFLICT,
            };
            reply(status, json!({"error":error.value()}))
        }
    }
}
fn query<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, Response> {
    query
        .map(|Query(value)| value)
        .map_err(|_| invalid("Invalid query parameters"))
}
fn route_path<T>(path: Result<Path<T>, PathRejection>) -> Result<T, Response> {
    path.map(|Path(value)| value)
        .map_err(|_| invalid("Invalid run path"))
}
fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    body.map(|Json(value)| value)
        .map_err(|error| match error.status() {
            StatusCode::PAYLOAD_TOO_LARGE => failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                -32602,
                "body_too_large",
                "Request body exceeds the run input limit",
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => failure(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                -32602,
                "unsupported_media_type",
                "Send a JSON request body",
            ),
            _ => invalid("Invalid JSON body"),
        })
}

async fn submit(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Submit>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let session_id = route_path(path)?;
    let input = body(input)?;
    if input.submission_id.is_empty() || input.submission_id.len() > 256 {
        return Err(invalid("submission_id must contain 1-256 bytes"));
    }
    let fenced = input.expected_instance_id.is_some();
    if fenced != input.expected_revision.is_some() || fenced != input.expected_generation.is_some()
    {
        return Err(invalid(
            "Supply expected_instance_id, expected_revision, and expected_generation together",
        ));
    }
    let mut params = serde_json::to_value(input).map_err(|_| invalid("Invalid JSON body"))?;
    params["session_id"] = json!(session_id);
    let response = shared.submit_http(&params, access.verified_identity().cloned()).await;
    let status = match &response {
        Ok(receipt)
            if matches!(
                receipt["status"].as_str(),
                Some("terminal" | "unknown" | "parked")
            ) =>
        {
            StatusCode::OK
        }
        _ => StatusCode::ACCEPTED,
    };
    Ok(result(response, status, &access))
}

async fn snapshot(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<(String, String)>, PathRejection>,
    q: Result<Query<SnapshotQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let q = query(q)?;
    check_profile(&shared, q.profile.as_deref())?;
    let (session_id, admission_id) = route_path(path)?;
    let response = shared
        .http_run_snapshot(
            &session_id,
            &admission_id,
            q.last_sequence.unwrap_or(0),
            q.replay_epoch.as_deref(),
        )
        .await;
    Ok(result(response, StatusCode::OK, &access))
}

async fn approval(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<(String, String, String)>, PathRejection>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Approval>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let (session_id, admission_id, prompt_id) = route_path(path)?;
    let input = body(input)?;
    let response = match input.choice.as_str() {
        "once" => messaging::Response::Approve,
        "deny" => messaging::Response::Deny,
        _ => return Err(invalid("choice must be once or deny")),
    };
    let response = shared
        .control_http_run(
            &session_id,
            &admission_id,
            &prompt_id,
            input.execution_generation,
            &response,
            &access.effect_actor(),
        )
        .await;
    Ok(result(response, StatusCode::OK, &access))
}

async fn clarification(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<(String, String, String)>, PathRejection>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Clarification>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let (session_id, admission_id, prompt_id) = route_path(path)?;
    let input = body(input)?;
    let response = messaging::Response::Clarify(input.answer);
    let response = shared
        .control_http_run(
            &session_id,
            &admission_id,
            &prompt_id,
            input.execution_generation,
            &response,
            &access.effect_actor(),
        )
        .await;
    Ok(result(response, StatusCode::OK, &access))
}
