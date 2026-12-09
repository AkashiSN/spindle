#![cfg(feature = "fake")]
//! 偽の受け手（`FakeServer` の `rip_*`）が本物のサーバ（`src/import/macrip`）と同じ規則で動くこと、
//! 障害注入が効くこと（計画 5 Task 10。送信の待ち行列の試験が土台にする）
mod support;

use spindle_agent::server::fake::FakeServer;
use spindle_agent::server::Server;
use spindle_agent::Error;
use spindle_cd::sendproto::{FileVerify, ServerRipState};
use support::send::{begin, bodies, draft_update, edited, publish_request, RIP};

fn server() -> FakeServer {
    FakeServer::new("u")
}

/// 全ファイルを 1 チャンクずつ送る
fn send_all(s: &FakeServer, generation: u32) {
    for (name, b) in bodies() {
        s.rip_chunk(RIP, generation, &name, 0, &b).unwrap();
    }
}

fn rip_code(e: &Error) -> (u16, &str) {
    match e {
        Error::Rip { status, code, .. } => (*status, code.as_str()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn full_send_publishes_and_remembers_bytes() {
    let s = server();
    let st = s.rip_begin(&begin(&bodies(), false)).unwrap();
    assert_eq!(st.state, ServerRipState::Receiving);
    assert_eq!(st.generation, Some(1));
    send_all(&s, 1);
    assert_eq!(s.rip_received(RIP, "01.flac").unwrap(), bodies()[0].1);
    let st = s.rip_publish(RIP, &publish_request(1)).unwrap();
    assert_eq!(st.state, ServerRipState::PendingApproval);
    assert_eq!(st.draft.as_ref().unwrap().rev, 1);
    assert!(s.rip_published(RIP).is_some());
    // 公開の再送は冪等（もう一度公開されない）
    let again = s.rip_publish(RIP, &publish_request(1)).unwrap();
    assert_eq!(again.state, ServerRipState::PendingApproval);
    assert_eq!(s.rip_publish_count(), 1);
}

#[test]
fn offset_mismatch_reports_received_and_zero_restarts() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    let b = &bodies()[0].1;
    s.rip_chunk(RIP, 1, "01.flac", 0, &b[..40]).unwrap();
    // 位置が先に進みすぎ
    match s.rip_chunk(RIP, 1, "01.flac", 60, &b[60..]).unwrap_err() {
        Error::Rip { code, received, .. } => {
            assert_eq!((code.as_str(), received), ("offset", Some(40)))
        }
        e => panic!("{e:?}"),
    }
    // 0 からの送り直しは .part を作り直す
    assert!(s.rip_chunk(RIP, 1, "01.flac", 0, &b[..40]).is_ok());
    let r = s.rip_chunk(RIP, 1, "01.flac", 40, &b[40..]).unwrap();
    assert!(r.complete);
    assert_eq!(s.rip_received(RIP, "01.flac").unwrap(), *b);
}

#[test]
fn wrong_generation_is_409_generation() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    let e = s.rip_chunk(RIP, 2, "01.flac", 0, b"x").unwrap_err();
    assert_eq!(rip_code(&e), (409, "generation"));
}

#[test]
fn cut_chunk_after_fails_that_call_once_without_receiving() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    let b = &bodies()[0].1;
    s.cut_chunk_after(2);
    s.rip_chunk(RIP, 1, "01.flac", 0, &b[..30]).unwrap();
    assert!(matches!(
        s.rip_chunk(RIP, 1, "01.flac", 30, &b[30..60]),
        Err(Error::Network(_))
    ));
    // 受け取っていない。同じ位置から続けられる（切れは 1 回だけ）
    s.rip_chunk(RIP, 1, "01.flac", 30, &b[30..60]).unwrap();
    assert_eq!(s.rip_chunk_calls(), 3);
}

#[test]
fn expire_access_fails_from_nth_chunk_until_restored() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    let b = &bodies()[0].1;
    s.expire_access_after_chunks(2);
    s.rip_chunk(RIP, 1, "01.flac", 0, &b[..30]).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            s.rip_chunk(RIP, 1, "01.flac", 30, &b[30..60]),
            Err(Error::AccessLogin { .. })
        ));
    }
    s.restore_access();
    s.rip_chunk(RIP, 1, "01.flac", 30, &b[30..60]).unwrap();
}

#[test]
fn verify_fail_once_fails_file_and_resets_received() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    s.verify_fail_once("01.flac");
    send_all(&s, 1);
    let st = s.rip_status(&[RIP.into()]).unwrap().remove(0);
    let f = st.files.iter().find(|f| f.name == "01.flac").unwrap();
    assert!(matches!(f.verify, FileVerify::Failed { .. }), "{f:?}");
    assert_eq!(f.received, 0);
    let g = st.files.iter().find(|f| f.name == "02.flac").unwrap();
    assert_eq!(g.verify, FileVerify::Verified);
    // 公開は通らない
    let e = s.rip_publish(RIP, &publish_request(1)).unwrap_err();
    assert_eq!(rip_code(&e), (409, "not_complete"));
    // そのファイルだけ 0 から送り直せる（1 回だけの失敗）
    let (name, b) = &bodies()[0];
    s.rip_chunk(RIP, 1, name, 0, b).unwrap();
    s.rip_publish(RIP, &publish_request(1)).unwrap();
}

#[test]
fn corrupt_bytes_fail_verification() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    let (name, b) = &bodies()[0];
    let mut bad = b.clone();
    bad[3] ^= 0xff;
    s.rip_chunk(RIP, 1, name, 0, &bad).unwrap();
    let st = s.rip_status(&[RIP.into()]).unwrap().remove(0);
    assert!(matches!(st.files[0].verify, FileVerify::Failed { .. }));
    assert_eq!(st.files[0].received, 0);
}

#[test]
fn verify_delay_keeps_verifying_for_n_polls() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    s.verify_delay("01.flac", 2);
    send_all(&s, 1);
    let poll = |s: &FakeServer| {
        s.rip_status(&[RIP.into()]).unwrap().remove(0).files[0]
            .verify
            .clone()
    };
    assert_eq!(poll(&s), FileVerify::Verifying);
    assert_eq!(poll(&s), FileVerify::Verifying);
    assert_eq!(poll(&s), FileVerify::Verified);
}

#[test]
fn lose_publish_response_publishes_but_errors_once() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    send_all(&s, 1);
    s.lose_publish_response();
    assert!(matches!(
        s.rip_publish(RIP, &publish_request(1)),
        Err(Error::Network(_))
    ));
    assert!(s.rip_published(RIP).is_some());
    let st = s.rip_publish(RIP, &publish_request(1)).unwrap();
    assert_eq!(st.state, ServerRipState::PendingApproval);
    assert_eq!(s.rip_publish_count(), 1);
}

#[test]
fn draft_rules_match_the_real_server() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    // 公開前
    let e = s.rip_draft(RIP, &draft_update(1, edited("A"))).unwrap_err();
    assert_eq!(rip_code(&e), (409, "not_published"));
    send_all(&s, 1);
    s.rip_publish(RIP, &publish_request(1)).unwrap();
    // 正しい基点の版で進む
    let u = draft_update(1, edited("A"));
    assert_eq!(s.rip_draft(RIP, &u).unwrap().rev, 2);
    // 同じハッシュの再送は 200（冪等。版は進まない）
    assert_eq!(s.rip_draft(RIP, &u).unwrap().rev, 2);
    // 古い基点の版は 409 draft_conflict { rev }
    match s.rip_draft(RIP, &draft_update(1, edited("B"))).unwrap_err() {
        Error::Rip {
            status, code, rev, ..
        } => assert_eq!(
            (status, code.as_str(), rev),
            (409, "draft_conflict", Some(2))
        ),
        e => panic!("{e:?}"),
    }
    // サーバで編集済み
    s.set_server_edited(RIP);
    let e = s.rip_draft(RIP, &draft_update(2, edited("C"))).unwrap_err();
    assert_eq!(rip_code(&e), (409, "server_edited"));
}

#[test]
fn set_draft_simulates_a_lost_draft_response() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    send_all(&s, 1);
    s.rip_publish(RIP, &publish_request(1)).unwrap();
    let u = draft_update(1, edited("A"));
    s.set_draft(RIP, 2, &u.draft_sha256);
    assert_eq!(s.rip_draft(RIP, &u).unwrap().rev, 2);
    let st = s.rip_status(&[RIP.into()]).unwrap().remove(0);
    assert_eq!(st.draft.unwrap().sha256, u.draft_sha256);
}

#[test]
fn set_rip_state_and_discarded_resend_makes_new_generation() {
    let s = server();
    // 記録が無ければ Unknown
    assert_eq!(
        s.rip_status(&[RIP.into()]).unwrap()[0].state,
        ServerRipState::Unknown
    );
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    send_all(&s, 1);
    s.rip_publish(RIP, &publish_request(1)).unwrap();
    s.set_rip_state(RIP, ServerRipState::Discarded);
    let st = s.rip_status(&[RIP.into()]).unwrap().remove(0);
    assert_eq!(st.state, ServerRipState::Discarded);
    assert!(st.can_resend);
    // 破棄された件の送り直しは新しい世代（受信のやり直し）
    let st = s.rip_begin(&begin(&bodies(), true)).unwrap();
    assert_eq!(st.generation, Some(2));
    assert_eq!(st.state, ServerRipState::Receiving);
    assert_eq!(st.files[0].received, 0);
}

#[test]
fn begin_resume_with_changed_file_resets_only_that_file() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    let b = bodies();
    s.rip_chunk(RIP, 1, "01.flac", 0, &b[0].1[..50]).unwrap();
    s.rip_chunk(RIP, 1, "02.flac", 0, &b[1].1[..30]).unwrap();
    // 01.flac だけ sha256・大きさが変わって（同じ音声の別のエンコード）再開
    let mut b2 = bodies();
    b2[0].1 = (0..120u8).collect();
    let st = s.rip_begin(&begin(&b2, false)).unwrap();
    assert_eq!(st.generation, Some(1));
    let f = |n: &str| st.files.iter().find(|f| f.name == n).unwrap().clone();
    assert_eq!((f("01.flac").total, f("01.flac").received), (120, 0));
    // 変わっていないファイルは続きから
    assert_eq!(f("02.flac").received, 30);
    // 新しいマニフェストの大きさで受け取れて、照合も通る
    s.rip_chunk(RIP, 1, "01.flac", 0, &b2[0].1).unwrap();
    s.rip_chunk(RIP, 1, "02.flac", 30, &b2[1].1[30..]).unwrap();
    s.rip_publish(RIP, &publish_request(1)).unwrap();
}

#[test]
fn resend_follows_the_real_state_machine() {
    let s = server();
    s.rip_begin(&begin(&bodies(), false)).unwrap();
    send_all(&s, 1);
    s.rip_publish(RIP, &publish_request(1)).unwrap();
    for (state, code) in [
        (ServerRipState::PendingApproval, "still_in_inbox"),
        (ServerRipState::Approved, "still_in_inbox"),
        (ServerRipState::Placed, "already_placed"),
        (ServerRipState::Unconfirmed, "uncertain"),
    ] {
        s.set_rip_state(RIP, state);
        let e = s.rip_begin(&begin(&bodies(), true)).unwrap_err();
        assert_eq!(rip_code(&e), (409, code), "{state:?}");
        // resend でなければ既存の状態を返す
        let st = s.rip_begin(&begin(&bodies(), false)).unwrap();
        assert_eq!((st.state, st.generation), (state, Some(1)));
    }
}
