use super::*;

/// 追加一个 `Set-Cookie`（`HeaderMap::append`，不是插入）
///
/// 同一个响应要下发两个 Cookie（会话 + CSRF 双提交）时必须走这里：数组/元组形式的
/// `IntoResponse` 在 `HeaderMap` 上是**覆盖**语义，只剩最后一个。
fn append_cookie(headers: &mut axum::http::HeaderMap, cookie: &str) {
    if let Ok(value) = cookie.parse() {
        headers.append(header::SET_COOKIE, value);
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct LoginBody {
    username: String,
    password: String,
}

pub(super) async fn login(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiError> {
    let expected_user = state
        .store
        .setting("admin_username")
        .await?
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| state.admin_user.clone());
    let password_hash = state.store.setting("admin_password_hash").await?;

    match state.auth.login(
        peer.ip(),
        body.username.trim(),
        &body.password,
        &expected_user,
        password_hash.as_deref(),
    ) {
        Ok((session_id, session)) => {
            tracing::info!(user = %session.user, peer = %peer, "管理面登录成功");
            record_audit(
                &state,
                &session.user,
                Some(peer.ip().to_string()),
                "auth.login",
                Some("admin".to_string()),
                Some("登录成功".to_string()),
            )
            .await;
            let cookie = auth::session_cookie(
                &session_id,
                state.auth.ttl_secs(),
                state.secure_cookie,
                &state.cookie_path,
            );
            // 双提交 Cookie：Schema 驱动的管理面由内核发请求，加不了自定义头，
            // 服务端在头缺失时改比对这份同值 Cookie（见 `require_auth`）
            let csrf = auth::csrf_cookie(
                &session.csrf,
                state.auth.ttl_secs(),
                state.secure_cookie,
                &state.cookie_path,
            );
            // 两个 Set-Cookie 必须用 `append`：元组/数组的 IntoResponse 实现只留得住一个
            // （实测第二个会顶掉第一个，表现是「登录成功但会话立刻失效」）
            let mut response =
                Json(json!({ "user": session.user, "csrf": session.csrf })).into_response();
            append_cookie(response.headers_mut(), &cookie);
            append_cookie(response.headers_mut(), &csrf);
            Ok(response)
        }
        Err(LoginError::BadCredentials) => {
            tracing::warn!(peer = %peer, "管理面登录失败：用户名或口令错误");
            record_audit(
                &state,
                "anonymous",
                Some(peer.ip().to_string()),
                "auth.login_failed",
                Some(format!("user:{}", body.username.trim())),
                Some("口令错误".to_string()),
            )
            .await;
            Err(ApiError::Unauthorized("用户名或口令错误".to_string()))
        }
        Err(LoginError::TooManyAttempts { retry_after_secs }) => {
            tracing::warn!(peer = %peer, "管理面登录失败次数过多");
            record_audit(
                &state,
                "anonymous",
                Some(peer.ip().to_string()),
                "auth.login_blocked",
                Some(format!("user:{}", body.username.trim())),
                Some(format!("限流 {retry_after_secs}s")),
            )
            .await;
            Err(ApiError::TooManyAttempts(format!(
                "失败次数过多，请 {retry_after_secs}s 后重试"
            )))
        }
        Err(LoginError::NotConfigured) => Err(ApiError::Forbidden(
            "尚未设置管理员口令：在服务端执行 frl admin set-password".to_string(),
        )),
    }
}

pub(super) async fn logout(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    if let Some(session_id) = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| auth::cookie_value(value, auth::SESSION_COOKIE))
    {
        state.auth.logout(session_id);
    }
    let mut response = Json(json!({ "ok": true })).into_response();
    append_cookie(
        response.headers_mut(),
        &auth::clear_cookie(state.secure_cookie, &state.cookie_path),
    );
    append_cookie(
        response.headers_mut(),
        &auth::clear_csrf_cookie(state.secure_cookie, &state.cookie_path),
    );
    response
}

pub(super) async fn me(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
) -> Json<Value> {
    let must_setup = state
        .store
        .setting("admin_password_hash")
        .await
        .ok()
        .flatten()
        .map(|hash| hash.trim().is_empty())
        .unwrap_or(true);
    Json(json!({
        "user": session.user,
        "csrf": session.csrf,
        "must_setup": must_setup,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct ChangePasswordBody {
    current: String,
    new_password: String,
}

pub(super) async fn change_password(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<ChangePasswordBody>,
) -> Result<Json<Value>, ApiError> {
    let hash = state
        .store
        .setting("admin_password_hash")
        .await?
        .ok_or_else(|| ApiError::Forbidden("尚未设置管理员口令".to_string()))?;
    if !auth::verify_password(&hash, &body.current) {
        return Err(ApiError::Unauthorized("当前口令错误".to_string()));
    }
    let new_hash = auth::hash_password(&body.new_password)
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    state
        .store
        .set_setting("admin_password_hash", &new_hash)
        .await?;
    audit_op(
        &state,
        &session,
        &peer,
        "auth.password_change",
        Some("admin".to_string()),
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true })))
}
