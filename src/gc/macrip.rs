//! H Mac の取り込みの受信記録（計画 5 Task 8）。`<Inbox>/.spindle-macrip-<rip_id>/` の下を物理削除する
//! のはここだけ。受信記録はサーバ側の転送の一時置き場で Library のデータではないが、保持は
//! `[gc].retention_days` に揃える。
//!
//! ```text
//! MarkStale   最新の世代が受信中で updated_at から [upload].stale_days → abandoned_at を入れるだけ
//!             （publishing_to のある世代は対象外。公開の rename が済んでいるかもしれず、破棄扱いにすると
//!              次の begin が新しい世代を作って二重に公開しうる。続きは公開の要求が進める）
//! Abandoned   abandoned_at から [gc].retention_days → g<N> を消して世代を外す（世代が残らなければ受信記録ごと消す）
//! MarkGone    最新の世代が公開済みで、その rel_dir が Inbox に無い → gone_at を入れるだけ（戻ってきたら gone_at を消す）
//! Gone        gone_at から [gc].retention_days → 受信記録のディレクトリを消す
//! Broken      rip.json が無い・壊れている受信記録で、ディレクトリの mtime から [gc].retention_days → ディレクトリを消す
//! 消すのは .spindle-macrip-<rip_id>/ の下だけ
//! ```
//!
//! - 「Inbox に無い」は状態の問い合わせ（`import::macrip::status`）が公開先を信じる規則に揃える: 公開先が
//!   ディレクトリとして無い、または公開先を自分のものと確かめていない（`target_confirmed == false`）世代で
//!   サイドカーの `mac` が自分の rip_id と世代でない。サイドカーが読めない・stat が失敗したときは決めない
//!   （何もしない）
//! - `gone_at` は、最新の世代の公開より前のもの（消えた印の後に送り直して新しい世代を公開した）なら無効として
//!   今の時刻で付け直す。最新の世代が受信中・公開先が戻ったときは外す（MarkGone の「外す」向き）
//! - 1 回の計画で 1 つの受信記録には 1 件だけ並べる（優先: Gone → Abandoned → MarkGone → MarkStale）。
//!   実行は受信記録の `seq` を根拠に照合するので、同じ回の 2 件目は必ず見送りになるため。残りは次の GC
//! - 計画時の根拠（[`MacRipBasis`]）を持ち、消す直前に rip_id の鍵を取って読み直し、`seq`（壊れたものは
//!   ディレクトリの mtime）が変わっていれば何もしない。begin・チャンク・公開・状態の問い合わせと同じ鍵
//!   （[`with_macrip_lock`] / [`with_receipt_guard`]）で直列化する。鍵は std の Mutex なので
//!   `spawn_blocking` の中で取る
//! - ディレクトリごと消すときは `rip.json` を最後に消す（途中で失敗しても次の GC が同じ理由で続きを消せる）
//! - 世代の無い受信記録（作りかけ。begin は世代と一緒に作るので通常は無い）と、名前が不正な
//!   `.spindle-macrip-*` は規則に無いので触らない（警告だけ）

use std::io::Read;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::upload::{remove_dir_record_last, remove_tree, tree_bytes};
use super::{cancelled, Counts, GcError, GcRoots, Plan};
use crate::config::UploadConfig;
use crate::domain::relpath::RelPath;
use crate::fsroot::{FileKind, FsError, RootDir};
use crate::import::macrip::{
    generation_dir, receipt_dir, with_macrip_lock, with_receipt_guard, Generation, MacRipError,
    MacRipLocks, Receipt, RECEIPT_NAME, RECEIPT_PREFIX, RECEIPT_VERSION,
};
use crate::import::sidecar::Sidecar;

const DAY_SECS: i64 = 86_400;
const NS: i64 = 1_000_000_000;

/// Mac の取り込みの受信記録の GC に要るもの。`locks` は main が作った 1 つの表の clone（別に作ると直列化が
/// 効かない）。`cfg` の `stale_days` を受信途中の放置の判定に使う
#[derive(Debug, Clone)]
pub struct GcMacRips {
    pub locks: MacRipLocks,
    pub cfg: UploadConfig,
}

/// 何をするか
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MacRipGcReason {
    /// 受信途中のまま放置された最新の世代を破棄扱いにする（消さない）
    MarkStale { generation: u32 },
    /// 破棄扱いから期限の来た世代の `g<N>` を消して世代を外す（残らなければ受信記録ごと）
    Abandoned { generation: u32 },
    /// 公開先が Inbox から消えた印 `gone_at` を入れる（戻った・受信中なら外す）。消さない
    MarkGone,
    /// `gone_at` から期限の来た受信記録をディレクトリごと消す
    Gone,
    /// `rip.json` が無い・壊れている受信記録をディレクトリごと消す
    Broken,
}

/// 計画時の根拠。実行時に読み直して一致しなければ何もしない
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MacRipBasis {
    /// 受信記録の `seq`（Broken は None）
    pub seq: Option<u64>,
    /// 受信記録の `gone_at`（MarkGone の向きの表示と照合）
    pub gone_at: Option<i64>,
    /// 受信記録のディレクトリの mtime。Broken だけ照合する
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedMacRip {
    /// Inbox 直下の受信記録の名前（`.spindle-macrip-<rip_id>`）
    pub dir: String,
    pub reason: MacRipGcReason,
    #[serde(skip)]
    pub basis: MacRipBasis,
    /// 消す見込みのバイト数（印だけのものは 0）
    pub bytes: u64,
}

impl PlannedMacRip {
    /// preview の 1 行
    pub fn label(&self) -> String {
        match &self.reason {
            MacRipGcReason::MarkStale { generation } => {
                format!(
                    "{}（世代 {generation} の受信が放置。破棄扱いにする）",
                    self.dir
                )
            }
            MacRipGcReason::Abandoned { generation } => format!("{}/g{generation}", self.dir),
            MacRipGcReason::MarkGone if self.basis.gone_at.is_some() => {
                format!("{}（公開先が Inbox に戻った。消す予定から外す）", self.dir)
            }
            MacRipGcReason::MarkGone => {
                format!(
                    "{}（公開先が Inbox から消えた。消す予定に入れる）",
                    self.dir
                )
            }
            MacRipGcReason::Gone | MacRipGcReason::Broken => self.dir.clone(),
        }
    }
}

/// 1 件の実行の結果（失敗は Err）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacRipOutcome {
    /// 消した（通常ファイルのバイト数）
    Deleted(u64),
    /// 印だけ付けた・外した
    Marked,
    /// 計画の後に状態が変わったので何もしなかった
    Skipped(&'static str),
}

/// 受信記録の読みの結果
enum Loaded {
    Ok(Receipt),
    /// `rip.json` が無い・JSON として壊れている（消してよい壊れ方）
    Broken,
    /// 消してはいけない読めなさ（新しい版・rip_id の食い違い・I/O の失敗）
    Keep(String),
}

/// 版だけを先に読む（`import::macrip::receipt` と同じ判定）
#[derive(Deserialize)]
struct VersionProbe {
    version: Option<u32>,
}

/// 受信記録を読み、消してよい壊れ方かを分ける（鍵の外で使うのは計画だけ）。
/// アップロードの `broken_is_deletable` と同じく、無い・JSON として壊れているものだけを Broken にする
fn read_classified(inbox: &RootDir, rip_id: &str) -> Result<Loaded, MacRipError> {
    let path = receipt_dir(rip_id)?.join(RECEIPT_NAME)?;
    let mut file = match inbox.open_file(&path) {
        Ok(f) => f,
        Err(FsError::NotFound) => return Ok(Loaded::Broken),
        Err(e) => return Ok(Loaded::Keep(format!("rip.json を開けない: {e}"))),
    };
    let mut buf = Vec::new();
    if let Err(e) = file.read_to_end(&mut buf) {
        return Ok(Loaded::Keep(format!("rip.json を読めない: {e}")));
    }
    let Ok(probe) = serde_json::from_slice::<VersionProbe>(&buf) else {
        return Ok(Loaded::Broken);
    };
    if let Some(v) = probe.version.filter(|v| *v != RECEIPT_VERSION) {
        return Ok(Loaded::Keep(format!("対応しない受信記録の版 {v}")));
    }
    let Ok(r) = serde_json::from_slice::<Receipt>(&buf) else {
        return Ok(Loaded::Broken);
    };
    if r.rip_id != rip_id {
        return Ok(Loaded::Keep(format!(
            "受信記録の rip_id {:?} がディレクトリと合わない",
            r.rip_id
        )));
    }
    Ok(Loaded::Ok(r))
}

/// 公開済みの世代の公開先が Inbox から消えたか（状態の問い合わせが公開先を信じる規則と同じ）。
/// 決められないとき（stat・サイドカーの読みの失敗、公開先の名前が不正）は None
fn published_gone(inbox: &RootDir, g: &Generation) -> Option<bool> {
    let p = g.published.as_ref()?;
    let Ok(rel) = RelPath::parse(&p.rel_dir) else {
        tracing::warn!(
            rip_id = g.manifest.rip_id,
            rel_dir = p.rel_dir,
            "公開先の名前が不正なので決めない"
        );
        return None;
    };
    match inbox.stat(&rel) {
        Err(FsError::NotFound) => Some(true),
        Err(e) => {
            tracing::warn!(rel_dir = p.rel_dir, error = %e, "公開先を stat できないので決めない");
            None
        }
        Ok(st) if st.kind != FileKind::Dir => Some(true),
        Ok(_) if p.target_confirmed => Some(false),
        // 公開先を自分のものと確かめていない: サイドカーが自分の公開のときだけ Inbox にあるとみなす
        Ok(_) => match Sidecar::read(inbox, &rel) {
            Ok(s) => Some(
                !s.and_then(|s| s.mac)
                    .is_some_and(|m| m.rip_id == g.manifest.rip_id && m.generation == g.generation),
            ),
            Err(e) => {
                tracing::warn!(rel_dir = p.rel_dir, error = %e, "公開先のサイドカーを読めないので決めない");
                None
            }
        },
    }
}

/// `gone_at` をどうするか
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoneAction {
    /// 今の時刻で入れる（無い・最新の公開より前の無効な印）
    Set,
    /// 外す（公開先が戻った・最新の世代が公開済みでない）
    Clear,
    /// 有効な印のまま（`at` に入れた）
    Keep(i64),
    /// 何もしない（印が無く Inbox にある・決められない）
    Nothing,
}

fn gone_action(inbox: &RootDir, r: &Receipt) -> GoneAction {
    let Some(latest) = r.latest() else {
        return GoneAction::Nothing;
    };
    let Some(p) = latest.published.as_ref() else {
        return if r.gone_at.is_some() {
            GoneAction::Clear
        } else {
            GoneAction::Nothing
        };
    };
    match (published_gone(inbox, latest), r.gone_at) {
        (None, _) => GoneAction::Nothing,
        (Some(true), Some(at)) if at >= p.published_at => GoneAction::Keep(at),
        (Some(true), _) => GoneAction::Set,
        (Some(false), Some(_)) => GoneAction::Clear,
        (Some(false), None) => GoneAction::Nothing,
    }
}

/// 最新の世代が受信中のまま放置されているか（公開の途中・公開済み・破棄扱いは対象外）
fn stale_generation(r: &Receipt, stale_secs: i64, now: i64) -> Option<u32> {
    let g = r.latest()?;
    let receiving = g.published.is_none() && g.publishing_to.is_none() && g.abandoned_at.is_none();
    (receiving && g.updated_at.saturating_add(stale_secs) <= now).then_some(g.generation)
}

/// 破棄扱いから期限の来た世代（番号の小さい順の最初）
fn expired_abandoned(r: &Receipt, cutoff: i64) -> Option<u32> {
    r.generations
        .iter()
        .filter(|g| g.published.is_none() && g.abandoned_at.is_some_and(|at| at <= cutoff))
        .map(|g| g.generation)
        .min()
}

/// 対象を決める（読み取りのみ）。`retention_days` は `[gc].retention_days`
pub fn plan_macrips(
    inbox: &RootDir,
    cfg: &UploadConfig,
    retention_days: u32,
    now: i64,
) -> Result<Vec<PlannedMacRip>, GcError> {
    let cutoff = now.saturating_sub(i64::from(retention_days).saturating_mul(DAY_SECS));
    plan_with_cutoff(inbox, cfg, cutoff, now)
}

/// [`plan_macrips`] の、期限の境界（これ以前が対象）を直接受け取る版（GC の [`super::plan`] が使う）
pub(super) fn plan_with_cutoff(
    inbox: &RootDir,
    cfg: &UploadConfig,
    cutoff: i64,
    now: i64,
) -> Result<Vec<PlannedMacRip>, GcError> {
    let entries = inbox.read_dir(None).map_err(|source| GcError::Fs {
        what: "Inbox".into(),
        source,
    })?;
    let cutoff_ns = cutoff.saturating_mul(NS);
    let stale_secs = i64::from(cfg.stale_days).saturating_mul(DAY_SECS);
    let mut names: Vec<String> = entries
        .into_iter()
        .filter_map(|e| e.name.to_str().map(str::to_owned))
        .filter(|n| n.starts_with(RECEIPT_PREFIX))
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let rip_id = name.strip_prefix(RECEIPT_PREFIX).unwrap_or_default();
        let Ok(dir) = receipt_dir(rip_id) else {
            tracing::warn!(dir = name, "名前が不正な受信記録のディレクトリは触らない");
            continue;
        };
        let st = match inbox.stat(&dir) {
            Ok(st) if st.kind == FileKind::Dir => st,
            Ok(_) => {
                tracing::warn!(
                    dir = name,
                    "受信記録の名前のディレクトリでないものは触らない"
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(dir = name, error = %e, "受信記録を stat できないので飛ばす");
                continue;
            }
        };
        let r = match read_classified(inbox, rip_id) {
            Ok(Loaded::Ok(r)) => r,
            Ok(Loaded::Broken) => {
                if st.mtime_ns <= cutoff_ns {
                    out.push(PlannedMacRip {
                        bytes: tree_bytes(inbox, &dir),
                        dir: name,
                        reason: MacRipGcReason::Broken,
                        basis: MacRipBasis {
                            seq: None,
                            gone_at: None,
                            mtime_ns: st.mtime_ns,
                        },
                    });
                }
                continue;
            }
            Ok(Loaded::Keep(why)) => {
                tracing::warn!(dir = name, why, "読めない受信記録は消さずに残す");
                continue;
            }
            Err(e) => {
                tracing::warn!(dir = name, error = %e, "受信記録を読めないので飛ばす");
                continue;
            }
        };
        if r.generations.is_empty() {
            tracing::warn!(dir = name, "世代の無い受信記録は触らない");
            continue;
        }
        let basis = MacRipBasis {
            seq: Some(r.seq),
            gone_at: r.gone_at,
            mtime_ns: st.mtime_ns,
        };
        let gone = gone_action(inbox, &r);
        let planned = |reason, bytes| PlannedMacRip {
            dir: name.clone(),
            reason,
            basis: basis.clone(),
            bytes,
        };
        let item = if matches!(gone, GoneAction::Keep(at) if at <= cutoff) {
            Some(planned(MacRipGcReason::Gone, tree_bytes(inbox, &dir)))
        } else if let Some(generation) = expired_abandoned(&r, cutoff) {
            let bytes = generation_dir(rip_id, generation)
                .map(|g| tree_bytes(inbox, &g))
                .unwrap_or(0);
            // 最後の世代なら受信記録ごと消す
            let bytes = if r.generations.len() == 1 {
                tree_bytes(inbox, &dir)
            } else {
                bytes
            };
            Some(planned(MacRipGcReason::Abandoned { generation }, bytes))
        } else if matches!(gone, GoneAction::Set | GoneAction::Clear) {
            Some(planned(MacRipGcReason::MarkGone, 0))
        } else {
            stale_generation(&r, stale_secs, now)
                .map(|generation| planned(MacRipGcReason::MarkStale { generation }, 0))
        };
        out.extend(item);
    }
    Ok(out)
}

/// 鍵の中の結果（外側の Err は受信記録の読み書きの失敗、内側の Err は消すときの失敗）
type Locked = Result<Result<MacRipOutcome, GcError>, MacRipError>;

fn flatten(r: Locked) -> Result<MacRipOutcome, GcError> {
    r.map_err(GcError::from)?
}

/// 鍵の中で受信記録を読み、計画時の `seq` と同じなら返す（違えば見送りの理由）
fn read_same(
    inbox: &RootDir,
    rip_id: &str,
    basis: &MacRipBasis,
) -> Result<Result<Receipt, MacRipOutcome>, MacRipError> {
    Ok(match read_classified(inbox, rip_id)? {
        Loaded::Ok(r) if Some(r.seq) == basis.seq => Ok(r),
        Loaded::Ok(_) => Err(MacRipOutcome::Skipped("受信記録が変わった")),
        Loaded::Broken | Loaded::Keep(_) => Err(MacRipOutcome::Skipped("受信記録が読めなくなった")),
    })
}

/// 1 件を実行する（ブロッキング。`spawn_blocking` の中で呼ぶ）。rip_id の鍵を取り、根拠を確かめ直してから
/// 行う。根拠が変わっていれば [`MacRipOutcome::Skipped`]。消す・書くのに失敗したら Err（残りは次の GC）
pub fn apply_macrip(
    inbox: &RootDir,
    locks: &MacRipLocks,
    p: &PlannedMacRip,
    now: i64,
) -> Result<MacRipOutcome, GcError> {
    let Some(rip_id) = p.dir.strip_prefix(RECEIPT_PREFIX) else {
        return Ok(MacRipOutcome::Skipped("受信記録の名前が不正"));
    };
    let Ok(dir) = receipt_dir(rip_id) else {
        return Ok(MacRipOutcome::Skipped("受信記録の名前が不正"));
    };
    let fs_err = |what: &str, source: FsError| GcError::Fs {
        what: format!("{} の{what}", p.dir),
        source,
    };
    // ディレクトリごと消す（rip.json を最後に）
    let remove_whole = || -> Result<MacRipOutcome, GcError> {
        remove_dir_record_last(inbox, &dir, RECEIPT_NAME)
            .map(MacRipOutcome::Deleted)
            .map_err(|e| fs_err("削除", e))
    };
    let result = match &p.reason {
        MacRipGcReason::Broken => flatten(with_macrip_lock(locks, rip_id, || {
            match read_classified(inbox, rip_id)? {
                Loaded::Ok(_) => {
                    return Ok(Ok(MacRipOutcome::Skipped("受信記録が読めるようになった")))
                }
                Loaded::Keep(_) => {
                    return Ok(Ok(MacRipOutcome::Skipped("消してよい壊れ方でなくなった")))
                }
                Loaded::Broken => {}
            }
            match inbox.stat(&dir) {
                Ok(st) if st.kind != FileKind::Dir => {
                    Ok(Ok(MacRipOutcome::Skipped("ディレクトリでない")))
                }
                Ok(st) if st.mtime_ns != p.basis.mtime_ns => Ok(Ok(MacRipOutcome::Skipped(
                    "計画の後に受信記録のディレクトリが変わった",
                ))),
                Ok(_) => Ok(remove_whole()),
                Err(FsError::NotFound) => Ok(Ok(MacRipOutcome::Skipped("既に無い"))),
                Err(e) => Ok(Err(fs_err("stat", e))),
            }
        })),
        MacRipGcReason::Gone => flatten(with_macrip_lock(locks, rip_id, || {
            let r = match read_same(inbox, rip_id, &p.basis)? {
                Ok(r) => r,
                Err(o) => return Ok(Ok(o)),
            };
            if !matches!(gone_action(inbox, &r), GoneAction::Keep(_)) {
                return Ok(Ok(MacRipOutcome::Skipped("公開先の有無が変わった")));
            }
            Ok(remove_whole())
        })),
        MacRipGcReason::Abandoned { generation } => {
            let generation = *generation;
            flatten(with_receipt_guard(locks, rip_id, |guard| {
                let r = match read_same(inbox, rip_id, &p.basis)? {
                    Ok(r) => r,
                    Err(o) => return Ok(Ok(o)),
                };
                let Some(g) = r.generations.iter().find(|g| g.generation == generation) else {
                    return Ok(Ok(MacRipOutcome::Skipped("世代が無い")));
                };
                if g.published.is_some() || g.abandoned_at.is_none() {
                    return Ok(Ok(MacRipOutcome::Skipped("破棄扱いの世代でない")));
                }
                if r.generations.len() == 1 {
                    return Ok(remove_whole());
                }
                // 先に g<N> を消し、それから世代を外す（外す前に止まっても、次の GC が同じ理由で続ける。
                // 破棄扱いの世代のファイルは状態の問い合わせも読まない）
                let gdir = generation_dir(rip_id, generation)?;
                let bytes = match inbox.stat(&gdir) {
                    Ok(_) => match remove_tree(inbox, &gdir) {
                        Ok(b) => b,
                        Err(e) => return Ok(Err(fs_err("世代の削除", e))),
                    },
                    Err(FsError::NotFound) => 0,
                    Err(e) => return Ok(Err(fs_err("世代の stat", e))),
                };
                guard.update(inbox, false, |cur| {
                    if let Some(r) = cur.as_mut() {
                        r.generations.retain(|g| g.generation != generation);
                        r.updated_at = now;
                    }
                    Ok(())
                })?;
                Ok(Ok(MacRipOutcome::Deleted(bytes)))
            }))
        }
        MacRipGcReason::MarkGone => flatten(with_receipt_guard(locks, rip_id, |guard| {
            let r = match read_same(inbox, rip_id, &p.basis)? {
                Ok(r) => r,
                Err(o) => return Ok(Ok(o)),
            };
            let set = match gone_action(inbox, &r) {
                GoneAction::Set => true,
                GoneAction::Clear => false,
                GoneAction::Keep(_) | GoneAction::Nothing => {
                    return Ok(Ok(MacRipOutcome::Skipped("公開先の有無が変わった")))
                }
            };
            guard.update(inbox, false, |cur| {
                if let Some(r) = cur.as_mut() {
                    r.gone_at = set.then_some(now);
                    r.updated_at = now;
                }
                Ok(())
            })?;
            Ok(Ok(MacRipOutcome::Marked))
        })),
        MacRipGcReason::MarkStale { generation } => {
            let generation = *generation;
            flatten(with_receipt_guard(locks, rip_id, |guard| {
                let r = match read_same(inbox, rip_id, &p.basis)? {
                    Ok(r) => r,
                    Err(o) => return Ok(Ok(o)),
                };
                // seq が同じなら中身も同じだが、公開の途中（publishing_to）を破棄扱いにしないことは
                // ここでも確かめる
                match r.latest() {
                    Some(g)
                        if g.generation == generation
                            && g.published.is_none()
                            && g.publishing_to.is_none()
                            && g.abandoned_at.is_none() => {}
                    _ => return Ok(Ok(MacRipOutcome::Skipped("受信中の最新の世代でなくなった"))),
                }
                guard.update(inbox, false, |cur| {
                    if let Some(r) = cur.as_mut() {
                        r.updated_at = now;
                        if let Some(g) = r.latest_mut() {
                            g.abandoned_at = Some(now);
                            g.updated_at = now;
                        }
                    }
                    Ok(())
                })?;
                Ok(Ok(MacRipOutcome::Marked))
            }))
        }
    };
    if matches!(result, Ok(MacRipOutcome::Deleted(_))) {
        if let Err(e) = inbox.fsync_dir(None) {
            tracing::warn!(dir = p.dir, error = %e, "Inbox を fsync できない");
        }
    }
    result
}

/// H: Mac の取り込みの受信記録の区分を実行する。1 件ごとに鍵を取って根拠を確かめ直す。失敗はその件だけ
/// 止めて残りは次の GC に任せる
pub async fn execute_macrips(
    roots: &GcRoots,
    locks: &MacRipLocks,
    plan: &Plan,
    token: &CancellationToken,
) -> Result<Counts, GcError> {
    let mut counts = Counts {
        planned: plan.macrips.len(),
        ..Counts::default()
    };
    let Some(inbox) = roots.inbox.clone() else {
        counts.skipped = counts.planned;
        return Ok(counts);
    };
    for item in &plan.macrips {
        cancelled(token)?;
        let inbox = Arc::clone(&inbox);
        let locks = locks.clone();
        let planned = item.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            apply_macrip(&inbox, &locks, &planned, crate::db::now_epoch())
        })
        .await?;
        let reason = &item.reason;
        match outcome {
            Ok(MacRipOutcome::Deleted(bytes)) => {
                counts.deleted += 1;
                counts.bytes += bytes;
                tracing::info!(
                    dir = item.dir,
                    ?reason,
                    bytes,
                    "Mac の取り込みの受信記録を消した"
                );
            }
            Ok(MacRipOutcome::Marked) => {
                counts.marked += 1;
                tracing::info!(
                    dir = item.dir,
                    ?reason,
                    "Mac の取り込みの受信記録に印を付けた"
                );
            }
            Ok(MacRipOutcome::Skipped(why)) => {
                counts.skipped += 1;
                tracing::info!(
                    dir = item.dir,
                    ?reason,
                    why,
                    "計画の後に状態が変わったので残す"
                );
            }
            Err(GcError::Cancelled) => return Err(GcError::Cancelled),
            Err(e) => {
                counts.failed += 1;
                tracing::warn!(dir = item.dir, ?reason, error = %e, "Mac の取り込みの受信記録を片付けられない");
            }
        }
    }
    Ok(counts)
}
