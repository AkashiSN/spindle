//! ローカル画面の HTTP の入口の検査（Host の許可リスト・セッション Cookie・CSRF）と、全応答に付けるヘッダ。
//! 待ち受けは 127.0.0.1 だけだが、ブラウザは他のサイトのページからもここへ要求を出せる。
//! DNS rebinding は Host の許可リストで、他サイトからの読み取りはセッション Cookie（SameSite=Strict・HttpOnly）で、
//! 他サイトからの変更の要求は CSRF の検査で止める。CORS のヘッダは出さない

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

use super::UiState;

/// セッション Cookie の名前（ポートごと。Cookie はポートで分かれないため、別の起動の Cookie と混ざらないように）
pub fn cookie_name(port: u16) -> String {
    format!("spindle_agent_{port}")
}

/// 入口で渡す Set-Cookie の値。http の localhost なので `Secure` は付けない。期限なし（ブラウザを閉じれば消える）
pub fn set_cookie_value(port: u16, session: &str) -> String {
    format!(
        "{}={session}; HttpOnly; SameSite=Strict; Path=/",
        cookie_name(port)
    )
}

/// 定数時間の比較（長さが違えば偽。長さは固定の 64 桁なので漏れても困らない）
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// 許可する Host（`127.0.0.1:<port>` / `localhost:<port>`）なら小文字にして返す。Host がちょうど 1 つでなければ None
fn allowed_host(headers: &HeaderMap, port: u16) -> Option<String> {
    let mut all = headers.get_all(header::HOST).iter();
    let (Some(v), None) = (all.next(), all.next()) else {
        return None;
    };
    let host = v.to_str().ok()?.trim().to_ascii_lowercase();
    let ok = host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}");
    ok.then_some(host)
}

/// `Cookie` に正しいセッションがあるか（同じ名前が複数あれば、どれか 1 つが一致すればよい）
fn session_ok(headers: &HeaderMap, port: u16, session: &str) -> bool {
    let name = cookie_name(port);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(n, _)| *n == name)
        .fold(false, |acc, (_, v)| {
            ct_eq(v.trim().as_bytes(), session.as_bytes()) | acc
        })
}

/// サーバの `csrf_ok` と同じ規則。`Origin` があれば自分の origin と完全一致、
/// 無ければ `Sec-Fetch-Site` が `same-origin` / `none`。どちらも無ければ拒否。
/// 自分の origin は許可リストを通った Host から作る（Host そのものを CSRF の代わりにはしない）
fn csrf_ok(headers: &HeaderMap, own_origin: &str) -> bool {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        return origin.trim().to_ascii_lowercase() == own_origin;
    }
    headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| matches!(v.trim(), "same-origin" | "none"))
}

fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// セッションを求める経路。`/api/local/*` に加え、`/api` の下はすべて（経路の有無を漏らさない）
fn needs_session(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

fn reject(status: StatusCode, error: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": error }))).into_response()
}

/// ① Host の許可リスト（静的な入口も含めすべて）→ ② `/api` の下はセッション Cookie → ③ 変更の要求は CSRF
pub async fn guard(State(s): State<Arc<UiState>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let Some(host) = allowed_host(headers, s.port) else {
        return reject(StatusCode::FORBIDDEN, "host");
    };
    if needs_session(req.uri().path()) && !session_ok(headers, s.port, &s.session) {
        return reject(StatusCode::UNAUTHORIZED, "session");
    }
    if is_mutating(req.method()) && !csrf_ok(headers, &format!("http://{host}")) {
        return reject(StatusCode::FORBIDDEN, "csrf");
    }
    next.run(req).await
}

/// 全応答に付けるヘッダ（拒否・404 を含む）。CORS のヘッダは出さない
pub async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // 個別に決めている応答（縮小画像）は上書きしない
    h.entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    // 別のローカルポートのページの iframe に入れない
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // 念のため: どの経路も CORS を許さない
    let cors: Vec<_> = h
        .keys()
        .filter(|k| k.as_str().starts_with("access-control-"))
        .cloned()
        .collect();
    for k in cors {
        h.remove(k);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_compares_bytes() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn host_must_be_loopback_with_own_port() {
        let h = |v: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::HOST, HeaderValue::from_str(v).unwrap());
            m
        };
        assert_eq!(
            allowed_host(&h("LocalHost:80"), 80).as_deref(),
            Some("localhost:80")
        );
        assert!(allowed_host(&h("127.0.0.1:80"), 80).is_some());
        assert!(allowed_host(&h("127.0.0.1:81"), 80).is_none());
        assert!(allowed_host(&h("127.0.0.2:80"), 80).is_none());
        assert!(allowed_host(&HeaderMap::new(), 80).is_none());
        let mut two = h("127.0.0.1:80");
        two.append(header::HOST, HeaderValue::from_static("127.0.0.1:80"));
        assert!(allowed_host(&two, 80).is_none());
    }

    #[test]
    fn api_paths_need_session() {
        assert!(needs_session("/api/local/status"));
        assert!(needs_session("/api"));
        assert!(needs_session("/api/x"));
        assert!(!needs_session("/"));
        assert!(!needs_session("/apix"));
        assert!(!needs_session("/assets/a.js"));
    }
}
