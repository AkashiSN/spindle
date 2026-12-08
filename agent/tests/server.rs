#![cfg(feature = "fake")]
mod support;

use spindle_agent::server::{
    check_content_range, check_resume_range, Confirmed, Fetch, HttpServer, Reported, Server,
};
use spindle_agent::Error;
use support::Env;

#[test]
fn content_range_must_start_at_offset() {
    assert_eq!(check_content_range("bytes 5-9/10", 5), Some(10));
    assert_eq!(check_content_range("bytes 0-9/10", 5), None);
    assert_eq!(check_content_range("bytes 5-10/10", 5), None);
    assert_eq!(check_content_range("bytes */10", 5), None);
    assert_eq!(check_content_range("garbage", 0), None);
}

#[test]
fn resume_range_must_match_offset_and_expected_size() {
    assert!(check_resume_range("bytes 5-9/10", 5, 10));
    // 総サイズが手元の期待と違えば拒否する
    assert!(!check_resume_range("bytes 5-11/12", 5, 10));
    assert!(!check_resume_range("bytes 5-8/9", 5, 10));
    // 開始位置が違うものも拒否する
    assert!(!check_resume_range("bytes 4-9/10", 5, 10));
    assert!(!check_resume_range("garbage", 5, 10));
}

#[test]
fn http_server_refuses_plain_http_without_flag() {
    assert!(matches!(
        HttpServer::new("http://nas:8080", false, None),
        Err(Error::Stop(_))
    ));
    assert!(HttpServer::new("http://nas:8080", true, None).is_ok());
    assert!(HttpServer::new("https://music.example", false, None).is_ok());
    assert!(matches!(
        HttpServer::new("ftp://x", true, None),
        Err(Error::Stop(_))
    ));
}

#[test]
fn fake_server_diff_confirm_report_cycle() {
    let env = Env::new();
    let s = &env.server;
    s.put_track(1, "A/a.m4a", b"aaa");
    let m = s.manifest().unwrap();
    assert_eq!(m.diff.items.len(), 1);
    // 古い plan_token は Changed
    assert!(matches!(s.confirm("x").unwrap(), Confirmed::Changed { .. }));
    let Confirmed::Plan(p) = s.confirm(&m.plan_token).unwrap() else {
        panic!()
    };
    assert_eq!(p.items.len(), 1);
    // 同じトークンの確定は同じ計画（冪等）、違えば OpenPlanExists
    assert_eq!(
        s.confirm(&m.plan_token).unwrap(),
        Confirmed::Plan(p.clone())
    );
    assert_eq!(s.confirm("y").unwrap(), Confirmed::OpenPlanExists);
    let mut out = Vec::new();
    assert_eq!(
        s.fetch(1, &m.items[0].token, 3, 0, &mut out).unwrap(),
        Fetch::Complete
    );
    assert_eq!(out, b"aaa");
    let r = agent_proto::ReportRequest {
        generation: m.generation,
        plan_id: p.plan_id,
        state: agent_proto::ReportState {
            tracks: vec![agent_proto::ReportTrack {
                track_id: 1,
                dest_path: "A/a.m4a".into(),
                token: m.items[0].token.clone(),
                size: 3,
                sha256: m.items[0].sha256.clone(),
            }],
            playlists: vec![],
        },
        errors: vec![],
    };
    assert_eq!(s.report(&r).unwrap(), Reported::Ok);
    assert!(s.manifest().unwrap().diff.items.is_empty());
    assert_eq!(s.report(&r).unwrap(), Reported::Closed);
}

#[test]
fn fake_server_fetch_cut_and_changed() {
    let env = Env::new();
    let s = &env.server;
    let it = s.put_track(1, "a.m4a", b"0123456789");
    s.cut_fetch(1, 1);
    let mut out = Vec::new();
    assert!(s.fetch(1, &it.token, 10, 0, &mut out).is_err());
    assert_eq!(out, b"01234");
    assert_eq!(
        s.fetch(1, &it.token, 10, 5, &mut out).unwrap(),
        Fetch::Complete
    );
    assert_eq!(out, b"0123456789");
    s.fail_fetch_changed(1, 1);
    assert_eq!(
        s.fetch(1, &it.token, 10, 0, &mut Vec::new()).unwrap(),
        Fetch::Changed
    );
    assert_eq!(
        s.fetch(1, "other", 10, 0, &mut Vec::new()).unwrap(),
        Fetch::Changed
    );
    s.remove_track(1);
    assert_eq!(
        s.fetch(1, &it.token, 10, 0, &mut Vec::new()).unwrap(),
        Fetch::Gone
    );
}

#[test]
fn base_url_keeps_sub_path() {
    use spindle_agent::server::normalize_base;
    let u = |s: &str| normalize_base(reqwest::Url::parse(s).unwrap()).to_string();
    assert_eq!(
        u("https://nas.example/spindle"),
        "https://nas.example/spindle/"
    );
    assert_eq!(
        u("https://nas.example/spindle/"),
        "https://nas.example/spindle/"
    );
    assert_eq!(u("https://nas.example"), "https://nas.example/");
    let base = normalize_base(reqwest::Url::parse("https://nas.example/spindle").unwrap());
    assert_eq!(
        base.join("api/agent/manifest").unwrap().as_str(),
        "https://nas.example/spindle/api/agent/manifest"
    );
}

/// 1 接続だけ受けて、要求（先頭行 + 本文）を返す使い捨ての HTTP サーバ
fn mock_once(status: &str, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let status = status.to_owned();
    let h = std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = c.read(&mut tmp).unwrap();
            buf.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&buf).into_owned();
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if rest.len() >= len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        let resp = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        c.write_all(resp.as_bytes()).unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    });
    (url, h)
}

fn adopt_req() -> agent_proto::AdoptRequest {
    agent_proto::AdoptRequest {
        tracks: vec![agent_proto::AdoptTrack {
            track_id: 7,
            path: "A/a.m4a".into(),
            rel_path: "Artist/a.flac".into(),
            source: "master".into(),
            size: 3,
            sha256: "ab".into(),
            stale: false,
        }],
        playlists: vec![agent_proto::AdoptPlaylist {
            playlist_id: 2,
            name: "P".into(),
        }],
    }
}

#[test]
fn http_adopt_posts_the_body_and_reads_the_map() {
    let (url, h) = mock_once(
        "200 OK",
        r#"{"tracks":[{"from":7,"to":70},{"from":8,"to":null}],"playlists":[{"from":2,"to":20}]}"#,
    );
    let s = HttpServer::new(&url, true, Some("tok".into())).unwrap();
    let r = s.adopt(&adopt_req()).unwrap();
    assert_eq!(r.tracks[0].to, Some(70));
    assert_eq!(r.tracks[1].to, None);
    assert_eq!(r.playlists[0].to, Some(20));
    let req = h.join().unwrap();
    assert!(req.starts_with("POST /api/agent/adopt "), "{req}");
    assert!(req.contains("\"rel_path\":\"Artist/a.flac\""), "{req}");
    assert!(req
        .to_ascii_lowercase()
        .contains("authorization: bearer tok"));
}

#[test]
fn http_adopt_409_codes_are_japanese_stops() {
    for (code, want) in [
        (
            "library_busy",
            "サーバのライブラリのスキャン中。終わってから sync し直してください",
        ),
        ("open_plan", "途中の計画"),
        (
            "not_adoptable",
            "端末タブでこの端末を削除し、新しい iPhone 端末を作ってから spindle-agent pair --adopt",
        ),
    ] {
        let body: &'static str = Box::leak(format!(r#"{{"error":"{code}"}}"#).into_boxed_str());
        let (url, h) = mock_once("409 Conflict", body);
        let s = HttpServer::new(&url, true, Some("tok".into())).unwrap();
        match s.adopt(&adopt_req()) {
            Err(Error::Stop(m)) => assert!(m.contains(want), "{code}: {m}"),
            other => panic!("{code}: {other:?}"),
        }
        h.join().unwrap();
    }
}

#[test]
fn http_pair_sends_adopt_uuid_and_maps_not_adoptable() {
    let (url, h) = mock_once(
        "200 OK",
        r#"{"device_uuid":"u","device_name":"n","token":"t"}"#,
    );
    let s = HttpServer::new(&url, true, None).unwrap();
    s.pair("123456", Some("0123456789abcdef0123456789abcdef"))
        .unwrap();
    let req = h.join().unwrap();
    assert!(
        req.contains("\"adopt_uuid\":\"0123456789abcdef0123456789abcdef\""),
        "{req}"
    );

    let (url, h) = mock_once("409 Conflict", r#"{"error":"not_adoptable"}"#);
    let s = HttpServer::new(&url, true, None).unwrap();
    match s.pair("123456", Some("0123456789abcdef0123456789abcdef")) {
        Err(Error::Stop(m)) => {
            assert!(m.contains("--adopt を付けずに spindle-agent pair"), "{m}");
            assert!(m.contains("新しい iPhone 端末を作り"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    h.join().unwrap();
}

#[test]
fn fake_server_adopt_maps_by_rel_path_and_name() {
    let env = Env::new();
    let s = &env.server;
    s.put_track(70, "X/a.m4a", b"a");
    s.set_origin(70, "Artist/a.flac", "master");
    s.put_playlist(20, "P", &[70]);
    let r = s.adopt(&adopt_req()).unwrap();
    assert_eq!(r.tracks[0].to, Some(70));
    assert_eq!(r.playlists[0].to, Some(20));
    s.fail_adopt(1);
    assert!(s.adopt(&adopt_req()).is_err());
    assert_eq!(s.adopt_calls().len(), 2);
    // pair は adopt_uuid を記録し、その uuid を返す。断られれば Stop
    let u = "0123456789abcdef0123456789abcdef";
    assert_eq!(s.pair("1", Some(u)).unwrap().device_uuid, u);
    assert_eq!(s.last_pair_adopt_uuid().as_deref(), Some(u));
    s.set_adopt_refused(true);
    assert!(matches!(s.pair("1", Some(u)), Err(Error::Stop(_))));
    assert!(s.pair("1", None).is_ok());
    assert_eq!(s.last_pair_adopt_uuid(), None);
}

// ---- Cloudflare Access ----

use spindle_agent::access::AccessTokens;
use std::sync::{Arc, Mutex};

type Resp = (&'static str, Vec<(&'static str, String)>, &'static str);

/// 応答の数だけ順に accept し、受けた要求（生の文字列）を返す
fn mock_seq(responses: Vec<Resp>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        let mut reqs = Vec::new();
        for (status, headers, body) in responses {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = c.read(&mut tmp).unwrap();
                buf.extend_from_slice(&tmp[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if rest.len() >= len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let mut resp = format!("HTTP/1.1 {status}\r\n");
            for (k, v) in headers {
                resp.push_str(&format!("{k}: {v}\r\n"));
            }
            resp.push_str(&format!(
                "content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            ));
            c.write_all(resp.as_bytes()).unwrap();
            reqs.push(String::from_utf8_lossy(&buf).into_owned());
        }
        reqs
    });
    (url, h)
}

fn access_302() -> Resp {
    (
        "302 Found",
        vec![
            (
                "location",
                "https://sylc.cloudflareaccess.com/cdn-cgi/access/login/x".to_owned(),
            ),
            (
                "www-authenticate",
                "Cloudflare-Access resource_metadata=\"x\"".to_owned(),
            ),
        ],
        "",
    )
}

const MANIFEST: &str = r#"{"device_uuid":"u","device_name":"n","generation":1,"plan_token":"p","pending_reevaluation":false,"items":[],"playlists":[],"diff":{"items":[],"held":[],"playlists":[],"playlist_errors":[]}}"#;

#[derive(Clone)]
struct FakeTokens {
    value: Option<String>,
    seq: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeTokens {
    fn new(value: Option<&str>) -> (Self, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                value: value.map(str::to_owned),
                seq: Arc::new(Mutex::new(Vec::new())),
                calls: calls.clone(),
            },
            calls,
        )
    }
}

impl AccessTokens for FakeTokens {
    fn token(&self, app: &str) -> spindle_agent::Result<Option<String>> {
        self.calls.lock().unwrap().push(app.to_owned());
        let mut q = self.seq.lock().unwrap();
        if !q.is_empty() {
            return Ok(Some(q.remove(0)));
        }
        Ok(self.value.clone())
    }
}

fn with_fake(
    url: &str,
    token: Option<&str>,
    value: Option<&str>,
) -> (HttpServer, Arc<Mutex<Vec<String>>>) {
    let (f, calls) = FakeTokens::new(value);
    let s = HttpServer::new(url, true, token.map(str::to_owned))
        .unwrap()
        .with_access(Box::new(f))
        .allow_access_over_http_for_tests();
    (s, calls)
}

fn has(req: &str, line: &str) -> bool {
    req.to_ascii_lowercase()
        .contains(&line.to_ascii_lowercase())
}

#[test]
fn manifest_retries_once_with_access_token_after_challenge() {
    let (url, h) = mock_seq(vec![access_302(), ("200 OK", vec![], MANIFEST)]);
    let (s, calls) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    s.manifest().unwrap();
    let reqs = h.join().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(!has(&reqs[0], "cf-access-token"), "{}", reqs[0]);
    assert!(has(&reqs[1], "cf-access-token: jwt-secret"), "{}", reqs[1]);
    assert!(has(&reqs[1], "authorization: bearer tok"), "{}", reqs[1]);
    assert_eq!(*calls.lock().unwrap(), vec![url]);
}

#[test]
fn challenge_without_token_stops_with_login_hint() {
    let (url, h) = mock_seq(vec![access_302()]);
    let (s, _) = with_fake(&url, Some("tok"), None);
    match s.manifest() {
        Err(Error::AccessLogin { app }) => assert_eq!(app, url),
        other => panic!("{other:?}"),
    }
    assert_eq!(h.join().unwrap().len(), 1);
}

#[test]
fn challenge_after_token_stops() {
    let (url, h) = mock_seq(vec![access_302(), access_302()]);
    let (s, _) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    match s.manifest() {
        Err(e @ Error::AccessLogin { .. }) => assert!(!e.to_string().contains("jwt-secret")),
        other => panic!("{other:?}"),
    }
    assert_eq!(h.join().unwrap().len(), 2);
}

#[test]
fn access_token_is_reused_for_later_requests() {
    let (url, h) = mock_seq(vec![
        access_302(),
        ("200 OK", vec![], MANIFEST),
        ("200 OK", vec![], MANIFEST),
    ]);
    let (s, calls) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    s.manifest().unwrap();
    s.manifest().unwrap();
    let reqs = h.join().unwrap();
    assert!(has(&reqs[2], "cf-access-token: jwt-secret"), "{}", reqs[2]);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn no_challenge_never_asks_cloudflared() {
    let (url, h) = mock_seq(vec![("200 OK", vec![], MANIFEST)]);
    let (s, calls) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    s.manifest().unwrap();
    let reqs = h.join().unwrap();
    assert!(!has(&reqs[0], "cf-access-token"));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn non_access_redirect_is_not_retried() {
    let (url, h) = mock_seq(vec![(
        "302 Found",
        vec![("location", "https://musics.akashisn.info/".to_owned())],
        "",
    )]);
    let (s, calls) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    assert!(matches!(s.manifest(), Err(Error::Server(_))));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(h.join().unwrap().len(), 1);
}

#[test]
fn plain_401_still_asks_to_pair_again() {
    let (url, h) = mock_seq(vec![("401 Unauthorized", vec![], "")]);
    let (s, calls) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    match s.manifest() {
        Err(Error::Stop(m)) => assert!(m.contains("pair し直して"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(calls.lock().unwrap().is_empty());
    h.join().unwrap();
}

#[test]
fn pair_goes_through_access_without_bearer() {
    let (url, h) = mock_seq(vec![
        access_302(),
        (
            "200 OK",
            vec![("content-type", "application/json".to_owned())],
            r#"{"device_uuid":"u","device_name":"n","token":"t"}"#,
        ),
    ]);
    let (s, _) = with_fake(&url, None, Some("jwt-secret"));
    s.pair("123456", None).unwrap();
    let reqs = h.join().unwrap();
    assert!(reqs[1].contains("\"code\":\"123456\""), "{}", reqs[1]);
    assert!(has(&reqs[1], "cf-access-token: jwt-secret"), "{}", reqs[1]);
    assert!(!has(&reqs[1], "authorization:"), "{}", reqs[1]);
}

#[test]
fn fetch_retries_through_access() {
    let (url, h) = mock_seq(vec![access_302(), ("200 OK", vec![], "aaa")]);
    let (s, _) = with_fake(&url, Some("tok"), Some("jwt-secret"));
    let mut out = Vec::new();
    assert_eq!(s.fetch(1, "t", 3, 0, &mut out).unwrap(), Fetch::Complete);
    assert_eq!(out, b"aaa");
    h.join().unwrap();
}

#[test]
fn access_token_is_not_sent_over_http_by_default() {
    let (url, h) = mock_seq(vec![access_302()]);
    let (f, calls) = FakeTokens::new(Some("jwt-secret"));
    let s = HttpServer::new(&url, true, Some("tok".into()))
        .unwrap()
        .with_access(Box::new(f));
    assert!(matches!(s.manifest(), Err(Error::AccessLogin { .. })));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(h.join().unwrap().len(), 1);
}

fn with_seq(url: &str, seq: &[&str]) -> (HttpServer, Arc<Mutex<Vec<String>>>) {
    let (mut f, calls) = FakeTokens::new(None);
    f.seq = Arc::new(Mutex::new(seq.iter().map(|s| (*s).to_owned()).collect()));
    let s = HttpServer::new(url, true, Some("tok".into()))
        .unwrap()
        .with_access(Box::new(f))
        .allow_access_over_http_for_tests();
    (s, calls)
}

#[test]
fn expired_cached_token_is_refetched_once() {
    let (url, h) = mock_seq(vec![
        access_302(),
        ("200 OK", vec![], MANIFEST),
        access_302(),
        ("200 OK", vec![], MANIFEST),
    ]);
    let (s, calls) = with_seq(&url, &["jwt-old", "jwt-new"]);
    s.manifest().unwrap();
    s.manifest().unwrap();
    let reqs = h.join().unwrap();
    assert!(has(&reqs[2], "cf-access-token: jwt-old"), "{}", reqs[2]);
    assert!(has(&reqs[3], "cf-access-token: jwt-new"), "{}", reqs[3]);
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn same_token_after_rejection_stops() {
    let (url, h) = mock_seq(vec![
        access_302(),
        ("200 OK", vec![], MANIFEST),
        access_302(),
    ]);
    let (s, calls) = with_seq(&url, &["jwt-old", "jwt-old"]);
    s.manifest().unwrap();
    assert!(matches!(s.manifest(), Err(Error::AccessLogin { .. })));
    assert_eq!(h.join().unwrap().len(), 3);
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn access_401_is_not_repair() {
    let (url, h) = mock_seq(vec![(
        "401 Unauthorized",
        vec![(
            "www-authenticate",
            "Cloudflare-Access resource_metadata=\"x\"".to_owned(),
        )],
        "",
    )]);
    let (s, _) = with_fake(&url, Some("tok"), None);
    assert!(matches!(s.manifest(), Err(Error::AccessLogin { .. })));
    h.join().unwrap();
}

const CATALOG_JSON: &str = r#"{"generated_at":5,"albums":[]}"#;

#[test]
fn catalog_sends_if_none_match_and_maps_304() {
    use spindle_agent::server::CatalogFetch;
    let (url, h) = mock_seq(vec![("304 Not Modified", vec![], "")]);
    let (s, _) = with_fake(&url, Some("tok"), None);
    assert_eq!(s.catalog(Some("abc")).unwrap(), CatalogFetch::NotModified);
    let reqs = h.join().unwrap();
    assert!(has(&reqs[0], "if-none-match: \"abc\""), "{}", reqs[0]);
    assert!(has(&reqs[0], "authorization: bearer tok"), "{}", reqs[0]);
}

#[test]
fn catalog_200_parses_body_and_etag_variants() {
    use spindle_agent::server::CatalogFetch;
    for hv in ["\"abc\"", "W/\"abc\""] {
        let (url, h) = mock_seq(vec![(
            "200 OK",
            vec![("etag", hv.to_owned())],
            CATALOG_JSON,
        )]);
        let (s, _) = with_fake(&url, Some("tok"), None);
        match s.catalog(None).unwrap() {
            CatalogFetch::Fresh { etag, body } => {
                assert_eq!(etag.as_deref(), Some("abc"));
                assert_eq!(body.generated_at, 5);
            }
            other => panic!("{other:?}"),
        }
        let reqs = h.join().unwrap();
        assert!(!has(&reqs[0], "if-none-match"), "{}", reqs[0]);
    }
}

#[test]
fn catalog_200_without_etag_is_no_etag() {
    use spindle_agent::server::CatalogFetch;
    let (url, h) = mock_seq(vec![("200 OK", vec![], CATALOG_JSON)]);
    let (s, _) = with_fake(&url, Some("tok"), None);
    match s.catalog(None).unwrap() {
        CatalogFetch::Fresh { etag, .. } => assert_eq!(etag, None),
        other => panic!("{other:?}"),
    }
    h.join().unwrap();
}

#[test]
fn catalog_500_is_error() {
    let (url, h) = mock_seq(vec![("500 Internal Server Error", vec![], "")]);
    let (s, _) = with_fake(&url, Some("tok"), None);
    assert!(s.catalog(None).is_err());
    h.join().unwrap();
}

#[test]
fn artwork_streams_body_and_maps_404() {
    let hash = "a".repeat(64);
    let (url, h) = mock_seq(vec![
        (
            "200 OK",
            vec![("content-type", "image/webp".to_owned())],
            "WEBPDATA",
        ),
        ("404 Not Found", vec![], ""),
    ]);
    let (s, _) = with_fake(&url, Some("tok"), None);
    let mut out = Vec::new();
    assert!(s.artwork(&hash, &mut out).unwrap());
    assert_eq!(out, b"WEBPDATA");
    let mut out2 = Vec::new();
    assert!(!s.artwork(&hash, &mut out2).unwrap());
    let reqs = h.join().unwrap();
    assert!(
        reqs[0].starts_with(&format!("GET /api/agent/artwork/{hash} ")),
        "{}",
        reqs[0]
    );
}
