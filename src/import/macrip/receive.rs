//! begin・チャンクの受け取り・ファイルの状態の復旧（計画 5 Task 3。設計 §5）。
//!
//! ファイルの状態（`Generation.files` に永続化する）:
//!
//! ```text
//! Receiving  NN.flac.part がある（大きさは .part が正）
//! Complete   NN.flac に rename 済みで、照合はまだ（照合係に積む）
//! Verifying  照合係が処理中（受信記録に書いてから始める）
//! Verified   照合が通った（公開の条件）
//! Resetting  照合が通らず、ファイルを戻している途中（reason を持つ）
//! Failed     照合が通らなかった（reason を持つ）。.part は長さ 0 → Mac は 0 から送り直す
//! 遷移: Receiving →(最後の追記)→ Complete →(照合係)→ Verifying → Verified | Resetting → Failed
//!       →(offset 0 の PUT)→ Receiving
//! ```
//!
//! 触れたとき（チャンク・状態の問い合わせ・公開の検査）と起動時の一巡で、必ず先に [`repair_files`] を通す。
//! 照合そのものは要求の外（[`super::MacRipVerifier`]）で行い、最後のチャンクは「受け取った・照合を待つ」と
//! すぐ返す。このモジュールのコードはファイルを unlink しない（`offset = 0` と戻しは同じ `.part` の切り詰め）

use std::io::Write;

use spindle_cd::sendproto::{
    BeginRequest, ChunkResponse, FileProgress, FileVerify, ManifestFile, RipManifest,
    SERVER_CHUNK_MAX,
};

use super::begin::{decide_begin, validate_manifest, BeginDecision, Placement};
use super::receipt::{
    generation_dir, with_receipt, FileRecord, FileState, Generation, MacRipError, MacRipLocks,
    Receipt, RECEIPT_VERSION,
};
use super::verifier::VerifyTicket;
use crate::config::UploadConfig;
use crate::domain::relpath::RelPath;
use crate::fsroot::{FileKind, FsError, RootDir};

/// begin で空き容量に足す余裕（「残りのバイト数 + 256 MiB」未満なら [`MacRipError::NoSpace`]）
pub const SPACE_MARGIN: u64 = 256 << 20;

/// begin の結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginOutcome {
    /// この世代へチャンクを送る（作った・続き・次の世代）
    Receiving { generation: u32 },
    /// 公開済みの件をそのまま返す（何も作らない）
    Existing,
}

/// [`receive_chunk`] の障害注入の位置（テスト用。本番は `&|_| false`）。注入した所で受信記録を書かずに
/// Err を返す（その時点で落ちたのと同じ）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkStep {
    /// 追記と fsync の後、rename の前
    AfterAppend,
    /// `NN.flac` への rename の後、状態を書く前
    AfterRename,
}

fn fault_error() -> MacRipError {
    MacRipError::Io(std::io::Error::other("fault"))
}

/// 世代 `generation` の `name` を受け取り中の `.part`（`g<N>/NN.flac.part`）
pub(crate) fn part_path(rip_id: &str, generation: u32, name: &str) -> Result<RelPath, MacRipError> {
    Ok(generation_dir(rip_id, generation)?.join(&format!("{name}.part"))?)
}

/// 世代 `generation` の揃った `name`（`g<N>/NN.flac`）
pub(crate) fn final_path(
    rip_id: &str,
    generation: u32,
    name: &str,
) -> Result<RelPath, MacRipError> {
    Ok(generation_dir(rip_id, generation)?.join(name)?)
}

/// 通常のファイルの大きさ。無ければ `None`（世代のディレクトリが無いときも）
fn file_size(inbox: &RootDir, rel: &RelPath) -> Result<Option<u64>, MacRipError> {
    match inbox.stat(rel) {
        Ok(st) if st.kind == FileKind::File => Ok(Some(st.size)),
        Ok(_) => Err(MacRipError::BadRequest(format!(
            "{} が通常のファイルでない",
            rel.as_str()
        ))),
        Err(FsError::NotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// 追記の失敗を応答へ: 空き容量・クォータの不足は [`MacRipError::NoSpace`]
fn write_error(e: std::io::Error) -> MacRipError {
    match e.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => MacRipError::NoSpace,
        _ => MacRipError::Io(e),
    }
}

/// 照合の状態の表示
pub(crate) fn verify_of(state: &FileState) -> FileVerify {
    match state {
        FileState::Receiving | FileState::Complete => FileVerify::Pending,
        FileState::Verifying => FileVerify::Verifying,
        FileState::Verified => FileVerify::Verified,
        FileState::Resetting { reason } | FileState::Failed { reason } => FileVerify::Failed {
            reason: reason.clone(),
        },
    }
}

/// `g.files` に `name` の行が無ければ Receiving で足し、その位置を返す
fn record_index(g: &mut Generation, name: &str) -> usize {
    if let Some(i) = g.files.iter().position(|f| f.name == name) {
        return i;
    }
    g.files.push(FileRecord {
        name: name.to_string(),
        state: FileState::Receiving,
    });
    g.files.len() - 1
}

/// 受け取り中（公開・公開の途中・破棄扱いでない）か
pub(crate) fn is_open(g: &Generation) -> bool {
    g.published.is_none() && g.publishing_to.is_none() && g.abandoned_at.is_none()
}

/// 揃った `.part` を `NN.flac` へ `RENAME_NOREPLACE` し、世代のディレクトリを fsync する
fn complete_part(
    inbox: &RootDir,
    rip_id: &str,
    generation: u32,
    name: &str,
) -> Result<(), MacRipError> {
    let part = part_path(rip_id, generation, name)?;
    let fin = final_path(rip_id, generation, name)?;
    inbox.open_file(&part)?.sync_all()?;
    inbox.rename_noreplace(&part, &fin)?;
    inbox.fsync_dir(Some(&generation_dir(rip_id, generation)?))?;
    Ok(())
}

/// 戻しの 1 段目: `NN.flac` があれば `NN.flac.part` へ rename する（無ければ何もしない）。
/// 残っていた `.part` は置き換える（受信記録のディレクトリの中の自分のファイル）
pub(crate) fn rename_final_back(
    inbox: &RootDir,
    rip_id: &str,
    generation: u32,
    name: &str,
) -> Result<(), MacRipError> {
    let fin = final_path(rip_id, generation, name)?;
    let part = part_path(rip_id, generation, name)?;
    match inbox.rename_replace(&fin, &part) {
        Ok(()) => {
            inbox.fsync_dir(Some(&generation_dir(rip_id, generation)?))?;
            Ok(())
        }
        Err(FsError::NotFound) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// 戻しの 2 段目: `.part` を長さ 0 にして sync する（無ければ空で作る）
pub(crate) fn truncate_part(
    inbox: &RootDir,
    rip_id: &str,
    generation: u32,
    name: &str,
) -> Result<(), MacRipError> {
    let dir = generation_dir(rip_id, generation)?;
    inbox.create_dir_all(&dir)?;
    let file = inbox.create_truncate(&part_path(rip_id, generation, name)?)?;
    file.sync_all()?;
    drop(file);
    inbox.fsync_dir(Some(&dir))?;
    Ok(())
}

/// ファイルを空の `.part` へ戻す（`NN.flac` があれば `.part` へ rename → 長さ 0 に切り詰めて sync）。
/// 何度やっても同じ結果
pub(crate) fn reset_to_empty_part(
    inbox: &RootDir,
    rip_id: &str,
    generation: u32,
    name: &str,
) -> Result<(), MacRipError> {
    rename_final_back(inbox, rip_id, generation, name)?;
    truncate_part(inbox, rip_id, generation, name)
}

/// 1 ファイルの復旧の規則。新しい状態を返す（ファイルの操作はここで済ませる）
pub(crate) fn repair_one(
    inbox: &RootDir,
    rip_id: &str,
    generation: u32,
    mf: &ManifestFile,
    state: &FileState,
) -> Result<FileState, MacRipError> {
    let fin = final_path(rip_id, generation, &mf.name)?;
    let part = part_path(rip_id, generation, &mf.name)?;
    match state {
        // ②〜④の途中で止まった: NN.flac があれば .part へ、.part を長さ 0 に、Failed
        FileState::Resetting { reason } => {
            reset_to_empty_part(inbox, rip_id, generation, &mf.name)?;
            Ok(FileState::Failed {
                reason: reason.clone(),
            })
        }
        // rename の後・状態を書く前に止まった → Complete。追記の後・rename の前に止まった → rename して Complete。
        // Failed は戻しが Resetting を先に書くので、NN.flac や大きさの揃った .part があるのは
        // 送り直し（offset 0 の PUT）の途中で止まったとき
        FileState::Receiving | FileState::Failed { .. } => {
            if file_size(inbox, &fin)?.is_some() {
                Ok(FileState::Complete)
            } else if file_size(inbox, &part)? == Some(mf.size) {
                complete_part(inbox, rip_id, generation, &mf.name)?;
                Ok(FileState::Complete)
            } else {
                Ok(state.clone())
            }
        }
        // NN.flac が無い（想定外の配置）→ .part が揃っていれば rename して Complete、それ以外は Receiving。
        // Verified も同じ（公開前に NN.flac が消えたら照合し直す）
        FileState::Complete | FileState::Verifying | FileState::Verified => {
            if file_size(inbox, &fin)?.is_some() {
                Ok(state.clone())
            } else if file_size(inbox, &part)? == Some(mf.size) {
                complete_part(inbox, rip_id, generation, &mf.name)?;
                Ok(FileState::Complete)
            } else {
                Ok(FileState::Receiving)
            }
        }
    }
}

/// 世代 `g` の各ファイルに復旧の規則を当てる（鍵の中で呼ぶ）。照合係に積むべきもの（Complete と
/// Verifying）の札を返す。呼び出し側が [`super::MacRipVerifier::submit`] に渡す（同じ札はまとめられ、
/// 処理し終えたものは状態を見て捨てられるので、全部渡してよい）。
/// 受け取り中でない世代（公開済み・公開の途中・破棄扱い）には触れない
pub fn repair_files(inbox: &RootDir, g: &mut Generation) -> Result<Vec<VerifyTicket>, MacRipError> {
    if !is_open(g) {
        return Ok(Vec::new());
    }
    let rip_id = g.manifest.rip_id.clone();
    let generation = g.generation;
    let files = g.manifest.files.clone();
    let mut tickets = Vec::new();
    for mf in &files {
        let i = record_index(g, &mf.name);
        let state = repair_one(inbox, &rip_id, generation, mf, &g.files[i].state)?;
        if matches!(state, FileState::Complete | FileState::Verifying) {
            tickets.push(VerifyTicket {
                rip_id: rip_id.clone(),
                generation,
                name: mf.name.clone(),
            });
        }
        g.files[i].state = state;
    }
    Ok(tickets)
}

/// ファイルごとの進み具合。Receiving と Failed は `.part` の実際の大きさ（無ければ 0）。
/// Complete / Verifying / Verified は `received = size`（公開でタグを書くと大きさが変わるので見ない）。
/// [`repair_files`] の後に呼ぶ（Resetting は出ないはずだが、出たら 0・照合の失敗として答える）
pub fn file_progress(inbox: &RootDir, g: &Generation) -> Result<Vec<FileProgress>, MacRipError> {
    let rip_id = g.manifest.rip_id.as_str();
    g.manifest
        .files
        .iter()
        .map(|mf| {
            let state = g
                .files
                .iter()
                .find(|f| f.name == mf.name)
                .map_or(FileState::Receiving, |f| f.state.clone());
            let received = match &state {
                FileState::Receiving | FileState::Failed { .. } if is_open(g) => {
                    file_size(inbox, &part_path(rip_id, g.generation, &mf.name)?)?.unwrap_or(0)
                }
                FileState::Receiving | FileState::Failed { .. } | FileState::Resetting { .. } => 0,
                FileState::Complete | FileState::Verifying | FileState::Verified => mf.size,
            };
            Ok(FileProgress {
                name: mf.name.clone(),
                total: mf.size,
                received,
                verify: verify_of(&state),
            })
        })
        .collect()
}

/// 公開の条件: マニフェストの全部のファイルが Verified。違えば [`MacRipError::NotComplete`]
/// （[`repair_files`] の後に呼ぶ）
pub fn check_verified(g: &Generation) -> Result<(), MacRipError> {
    let all = g.manifest.files.iter().all(|mf| {
        g.files
            .iter()
            .any(|f| f.name == mf.name && f.state == FileState::Verified)
    });
    if all {
        Ok(())
    } else {
        Err(MacRipError::NotComplete)
    }
}

fn check_space(
    free_bytes: &dyn Fn() -> Result<u64, FsError>,
    remaining: u64,
) -> Result<(), MacRipError> {
    if free_bytes()? < remaining.saturating_add(SPACE_MARGIN) {
        return Err(MacRipError::NoSpace);
    }
    Ok(())
}

fn total_size(m: &RipManifest) -> u64 {
    m.files.iter().fold(0u64, |a, f| a.saturating_add(f.size))
}

fn new_generation(generation: u32, manifest: &RipManifest, now: i64) -> Generation {
    Generation {
        generation,
        created_at: now,
        updated_at: now,
        manifest: manifest.clone(),
        files: manifest
            .files
            .iter()
            .map(|f| FileRecord {
                name: f.name.clone(),
                state: FileState::Receiving,
            })
            .collect(),
        publishing_to: None,
        published: None,
        rejected_at: None,
        abandoned_at: None,
    }
}

/// begin: マニフェストを確かめ、rip_id の鍵の中で再送の状態機械（[`decide_begin`]）に従って世代を作る・続ける。
///
/// - 最新の世代が公開済みのときだけ、鍵の中で `placement` を呼ぶ（API 層は `db.read` を待つ閉包を渡す。
///   鍵 → DB の順序）。別の端末の受信記録なら `placement` を呼ばずに [`MacRipError::Owner`]
/// - 受信記録が無い・世代が無い（世代 1 を作る）とき、`library` がマニフェストの PCM の MD5 が全部 Library に
///   あると答えたら [`MacRipError::LibraryHasAudio`]（応答の code は `already_placed`。何も作らない。受信記録の GC の後・SMB でのリネームの後の
///   二重の送信を断る。`resend` に関わらない。D-124）。API 層は鍵の中で DB を引く閉包を渡す
/// - `Create` / `Resume` / `NewGeneration` のときは空き容量を見る（「残りのバイト数 + [`SPACE_MARGIN`]」未満なら
///   [`MacRipError::NoSpace`]。何も作らない）
/// - `Resume` で、要求のマニフェストのファイルの `sha256` / `size` が受信記録のものと違えば（`content_sha256` は
///   それらを含まないので同じ件と判定される。Mac がエンコードし直したなど）、そのファイルのマニフェストを
///   要求のものに置き換え、受け取り済みのものは空の `.part` へ戻して Receiving にする（古い `.part` に
///   新しいバイト列を継ぎ足さない。照合中の結果は状態が Verifying でなくなるので捨てられる）
#[allow(clippy::too_many_arguments)]
pub fn begin(
    inbox: &RootDir,
    locks: &MacRipLocks,
    cfg: &UploadConfig,
    device_uuid: &str,
    req: &BeginRequest,
    placement: &dyn Fn(&Generation) -> Result<Placement, MacRipError>,
    library: &dyn Fn(&RipManifest) -> Result<bool, MacRipError>,
    now: i64,
) -> Result<BeginOutcome, MacRipError> {
    begin_with(
        inbox,
        locks,
        cfg,
        device_uuid,
        req,
        placement,
        library,
        now,
        &|| inbox.free_bytes(),
    )
}

/// [`begin`] の、空き容量の取り方を差し替えられる版（試験用）
#[allow(clippy::too_many_arguments)]
pub fn begin_with(
    inbox: &RootDir,
    locks: &MacRipLocks,
    cfg: &UploadConfig,
    device_uuid: &str,
    req: &BeginRequest,
    placement: &dyn Fn(&Generation) -> Result<Placement, MacRipError>,
    library: &dyn Fn(&RipManifest) -> Result<bool, MacRipError>,
    now: i64,
    free_bytes: &dyn Fn() -> Result<u64, FsError>,
) -> Result<BeginOutcome, MacRipError> {
    validate_manifest(&req.manifest, cfg)?;
    let rip_id = req.manifest.rip_id.as_str();
    with_receipt(inbox, locks, rip_id, |cur| {
        if let Some(r) = cur.as_ref() {
            if r.device_uuid != device_uuid {
                return Err(MacRipError::Owner);
            }
        }
        let p = match cur.as_ref().and_then(Receipt::latest) {
            Some(g) if g.published.is_some() => Some(placement(g)?),
            _ => None,
        };
        let decision = decide_begin(cur.as_ref(), req, device_uuid, p)?;
        // 世代 1 を作る（受信記録が無い・作りかけ）ときだけ Library を見る。前の世代がある件は再送の状態機械が決める
        let first = match decision {
            BeginDecision::Create => true,
            BeginDecision::NewGeneration { .. } => {
                cur.as_ref().is_some_and(|r| r.latest().is_none())
            }
            _ => false,
        };
        if first && library(&req.manifest)? {
            return Err(MacRipError::LibraryHasAudio);
        }
        match decision {
            BeginDecision::Existing => Ok(BeginOutcome::Existing),
            BeginDecision::Create => {
                check_space(free_bytes, total_size(&req.manifest))?;
                inbox.create_dir_all(&generation_dir(rip_id, 1)?)?;
                *cur = Some(Receipt {
                    version: RECEIPT_VERSION,
                    rip_id: rip_id.to_string(),
                    device_uuid: device_uuid.to_string(),
                    content_sha256: req.manifest.content_sha256.clone(),
                    created_at: now,
                    updated_at: now,
                    generations: vec![new_generation(1, &req.manifest, now)],
                    gone_at: None,
                    seq: 0,
                });
                Ok(BeginOutcome::Receiving { generation: 1 })
            }
            BeginDecision::NewGeneration { generation } => {
                let r = cur
                    .as_mut()
                    .ok_or_else(|| MacRipError::BadRequest("受信記録が無い".into()))?;
                check_space(free_bytes, total_size(&req.manifest))?;
                inbox.create_dir_all(&generation_dir(rip_id, generation)?)?;
                r.generations
                    .push(new_generation(generation, &req.manifest, now));
                r.updated_at = now;
                Ok(BeginOutcome::Receiving { generation })
            }
            BeginDecision::Resume { generation } => {
                let r = cur
                    .as_mut()
                    .ok_or_else(|| MacRipError::BadRequest("受信記録が無い".into()))?;
                resume(inbox, r, generation, &req.manifest, now, free_bytes)
            }
        }
    })
}

fn resume(
    inbox: &RootDir,
    r: &mut Receipt,
    generation: u32,
    manifest: &RipManifest,
    now: i64,
    free_bytes: &dyn Fn() -> Result<u64, FsError>,
) -> Result<BeginOutcome, MacRipError> {
    let rip_id = r.rip_id.clone();
    let g = r
        .generations
        .iter_mut()
        .find(|g| g.generation == generation)
        .ok_or(MacRipError::Generation)?;
    if !is_open(g) {
        // 公開の途中（publishing_to）。ファイルは揃って照合済みで、続きは公開の要求が進める。
        // ここではファイルにもマニフェストにも触れない（世代のディレクトリは移動済みかもしれない）
        return Ok(BeginOutcome::Receiving { generation });
    }
    // sha256 / size が変わったファイル（content_sha256 は同じ = 名前・PCM の MD5・サンプル数は同じ）
    let changed: Vec<&ManifestFile> = manifest
        .files
        .iter()
        .filter(|f| {
            g.manifest
                .files
                .iter()
                .find(|o| o.name == f.name)
                .is_none_or(|o| o.sha256 != f.sha256 || o.size != f.size)
        })
        .collect();
    let mut remaining: u64 = 0;
    for f in &manifest.files {
        let left = if changed.iter().any(|c| c.name == f.name) {
            f.size
        } else {
            match g.files.iter().find(|x| x.name == f.name).map(|x| &x.state) {
                Some(FileState::Complete | FileState::Verifying | FileState::Verified) => 0,
                _ => {
                    let got = file_size(inbox, &part_path(&rip_id, generation, &f.name)?)?;
                    f.size.saturating_sub(got.unwrap_or(0))
                }
            }
        };
        remaining = remaining.saturating_add(left);
    }
    check_space(free_bytes, remaining)?;
    if !changed.is_empty() {
        for f in &changed {
            tracing::info!(
                "Mac の取り込み {rip_id} 世代 {generation} の {} の sha256・大きさが変わったので空から受け取り直す",
                f.name
            );
            reset_to_empty_part(inbox, &rip_id, generation, &f.name)?;
            let i = record_index(g, &f.name);
            g.files[i].state = FileState::Receiving;
        }
        g.manifest = manifest.clone();
    }
    g.updated_at = now;
    r.updated_at = now;
    Ok(BeginOutcome::Receiving { generation })
}

/// 1 チャンクを受け取る（rip_id の鍵の中）。
///
/// - 最初に受信記録の `device_uuid` を確かめ、違えば何も書かずに [`MacRipError::Owner`]
/// - 世代が最新でない・受け取り中でない（公開済み・公開の途中・破棄扱い）・受信記録が無い →
///   [`MacRipError::Generation`]。名前がマニフェストに無い → BadRequest。
///   `bytes.len() > SERVER_CHUNK_MAX` → TooLarge。`offset + len > size` → BadRequest
/// - 次に [`repair_files`] を通し、`.part` の実際の大きさを正として追記する。ずれていれば
///   [`MacRipError::Offset`]（復旧の結果は書く）
/// - 揃ったら `NN.flac` へ rename して Complete を書き、[`VerifyTicket`] を返す（API 層が照合係に渡す）。
///   Complete / Verifying のファイルへの空の確かめ（`offset == size`）も札を返す（照合が失われていても積み直る）
/// - **`offset == 0` の要求は、受け取り中・照合の失敗のファイルの `.part` を長さ 0 に切り詰めてから書く**
///   （中身が空でも切り詰める。送り直しの始まりの意味）。受け取り済みの位置を知りたいクライアントは状態の
///   問い合わせを使い、空の offset 0 の PUT で探ってはならない（それまでに受け取った分が消える）
#[allow(clippy::too_many_arguments)]
pub fn receive_chunk(
    inbox: &RootDir,
    locks: &MacRipLocks,
    device_uuid: &str,
    rip_id: &str,
    generation: u32,
    name: &str,
    offset: u64,
    bytes: &[u8],
    now: i64,
    fault: &dyn Fn(ChunkStep) -> bool,
) -> Result<(ChunkResponse, Option<VerifyTicket>), MacRipError> {
    let inner = with_receipt(inbox, locks, rip_id, |cur| {
        let r = cur.as_mut().ok_or(MacRipError::Generation)?;
        if r.device_uuid != device_uuid {
            return Err(MacRipError::Owner);
        }
        let gi = r
            .generations
            .iter()
            .enumerate()
            .max_by_key(|(_, g)| g.generation)
            .map(|(i, _)| i)
            .ok_or(MacRipError::Generation)?;
        let g = &mut r.generations[gi];
        if g.generation != generation || !is_open(g) {
            return Err(MacRipError::Generation);
        }
        let mf = g
            .manifest
            .files
            .iter()
            .find(|f| f.name == name)
            .cloned()
            .ok_or_else(|| MacRipError::BadRequest(format!("{name:?} はマニフェストに無い")))?;
        if bytes.len() > SERVER_CHUNK_MAX {
            return Err(MacRipError::TooLarge(format!(
                "1 チャンクの上限 {SERVER_CHUNK_MAX} バイトを超える"
            )));
        }
        let len = bytes.len() as u64;
        if offset.checked_add(len).is_none_or(|end| end > mf.size) {
            return Err(MacRipError::BadRequest(format!(
                "{name} の大きさ {} バイトを超える",
                mf.size
            )));
        }
        repair_files(inbox, g)?;
        match chunk_into(inbox, g, &mf, offset, bytes, fault) {
            Ok(out) => {
                g.updated_at = now;
                r.updated_at = now;
                Ok(Ok(out))
            }
            // 位置のずれは、それまでの復旧を書いてから答える
            Err(e @ MacRipError::Offset { .. }) => Ok(Err(e)),
            Err(e) => Err(e),
        }
    })?;
    let (resp, verify) = inner?;
    let ticket = verify.then(|| VerifyTicket {
        rip_id: rip_id.to_string(),
        generation,
        name: name.to_string(),
    });
    Ok((resp, ticket))
}

/// [`receive_chunk`] の本体（復旧の後）。照合係に積むべきなら `true` を添える
fn chunk_into(
    inbox: &RootDir,
    g: &mut Generation,
    mf: &ManifestFile,
    offset: u64,
    bytes: &[u8],
    fault: &dyn Fn(ChunkStep) -> bool,
) -> Result<(ChunkResponse, bool), MacRipError> {
    let rip_id = g.manifest.rip_id.clone();
    let generation = g.generation;
    let i = record_index(g, &mf.name);
    match &g.files[i].state {
        FileState::Complete | FileState::Verifying | FileState::Verified => {
            let state = &g.files[i].state;
            if bytes.is_empty() && offset == mf.size {
                return Ok((
                    ChunkResponse {
                        received: mf.size,
                        complete: true,
                        verify: verify_of(state),
                    },
                    matches!(state, FileState::Complete | FileState::Verifying),
                ));
            }
            return Err(MacRipError::Offset { received: mf.size });
        }
        FileState::Resetting { .. } => {
            // repair_files の後には残らない
            return Err(MacRipError::BadRequest("照合の失敗を戻している途中".into()));
        }
        FileState::Receiving | FileState::Failed { .. } => {}
    }

    // .part の実際の大きさが正
    let part = part_path(&rip_id, generation, &mf.name)?;
    let mut file = if offset == 0 {
        inbox.create_dir_all(&generation_dir(&rip_id, generation)?)?;
        inbox.create_truncate(&part)?
    } else {
        let file = match inbox.open_append(&part) {
            Ok(f) => f,
            Err(FsError::NotFound) => return Err(MacRipError::Offset { received: 0 }),
            Err(e) => return Err(e.into()),
        };
        let size = file.metadata()?.len();
        if size != offset {
            return Err(MacRipError::Offset { received: size });
        }
        file
    };
    g.files[i].state = FileState::Receiving;
    file.write_all(bytes).map_err(write_error)?;
    file.sync_all().map_err(write_error)?;
    if fault(ChunkStep::AfterAppend) {
        return Err(fault_error());
    }
    let size = file.metadata()?.len();
    drop(file);

    if size == mf.size {
        complete_part(inbox, &rip_id, generation, &mf.name)?;
        if fault(ChunkStep::AfterRename) {
            return Err(fault_error());
        }
        g.files[i].state = FileState::Complete;
        return Ok((
            ChunkResponse {
                received: size,
                complete: true,
                verify: FileVerify::Pending,
            },
            true,
        ));
    }
    Ok((
        ChunkResponse {
            received: size,
            complete: false,
            verify: FileVerify::Pending,
        },
        false,
    ))
}
