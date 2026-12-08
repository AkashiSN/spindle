//! begin の判定: マニフェストの検証と再送の状態機械（計画 5 Task 2。設計 §5）。どちらも純粋関数

use spindle_cd::encode::track_file_names;
use spindle_cd::sendproto::{content_sha256, is_rip_id, BeginRequest, RipManifest};
use spindle_cd::toc::Toc;

use super::receipt::{MacRipError, Receipt};
use crate::config::UploadConfig;

/// CD-DA の 1 セクタのサンプル数（44.1 kHz / 2352 バイト）
const SECTOR_SAMPLES: u64 = 588;

/// 最新の公開済みの世代の今の状態（Task 5 の `published_state` が作る）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Inbox で承認待ち
    Pending,
    /// 承認済み（配置のジョブ待ち・配置中）
    Approved,
    /// Library に配置済み
    Placed,
    /// 却下・破棄（破棄待ちの猶予中を含む）
    Discarded,
    /// Inbox から消え、Library でも確かめられない（DB の作り直し前など）。破棄とはみなさない
    Unconfirmed,
}

/// begin で何をするか
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginDecision {
    /// 受信記録を作り、世代 1 を始める
    Create,
    /// 受信中の世代の続き
    Resume { generation: u32 },
    /// 公開済みの件をそのまま返す（何も作らない）
    Existing,
    /// 次の世代を作る（前の世代は破棄済み・破棄扱い）
    NewGeneration { generation: u32 },
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn bad(msg: impl Into<String>) -> MacRipError {
    MacRipError::BadRequest(msg.into())
}

/// 送信のマニフェストを確かめ、TOC を返す: rip_id の形、TOC が読める、ファイル数 = 音声トラック数、
/// 名前 = [`track_file_names`]、`samples[i]` = TOC のトラック長、`content_sha256` が計算し直した値と一致、
/// 1 ファイル ≤ `max_file_bytes`、合計 ≤ `max_upload_bytes`、sha256 / pcm_md5 が小文字の 16 進
pub fn validate_manifest(m: &RipManifest, cfg: &UploadConfig) -> Result<Toc, MacRipError> {
    if !is_rip_id(&m.rip_id) {
        return Err(bad(format!("取り込みの ID が不正: {:?}", m.rip_id)));
    }
    let toc = Toc::parse(&m.toc).map_err(|e| bad(format!("TOC を読めない: {e}")))?;
    let names = track_file_names(&toc);
    if m.files.len() != names.len() {
        return Err(bad(format!(
            "ファイル数 {} が音声トラック数 {} と合わない",
            m.files.len(),
            names.len()
        )));
    }
    let sectors = toc.audio_track_sectors();
    let mut total: u64 = 0;
    for ((f, name), (number, len)) in m.files.iter().zip(&names).zip(&sectors) {
        if &f.name != name {
            return Err(bad(format!(
                "ファイル名 {:?} がトラックの名前 {name:?} と合わない",
                f.name
            )));
        }
        let expected = u64::from(*len) * SECTOR_SAMPLES;
        if f.samples != expected {
            return Err(bad(format!(
                "トラック {number} のサンプル数 {} が TOC の長さ {expected} と合わない",
                f.samples
            )));
        }
        if !is_lower_hex(&f.sha256, 64) {
            return Err(bad(format!("{} の sha256 が不正", f.name)));
        }
        if !is_lower_hex(&f.pcm_md5, 32) {
            return Err(bad(format!("{} の pcm_md5 が不正", f.name)));
        }
        if f.size > cfg.max_file_bytes {
            return Err(MacRipError::TooLarge(format!(
                "{} が 1 ファイルの上限 {} バイトを超える",
                f.name, cfg.max_file_bytes
            )));
        }
        total = total.saturating_add(f.size);
    }
    if total > cfg.max_upload_bytes {
        return Err(MacRipError::TooLarge(format!(
            "合計 {total} バイトが上限 {} バイトを超える",
            cfg.max_upload_bytes
        )));
    }
    if content_sha256(&m.toc, &m.files) != m.content_sha256 {
        return Err(bad("content_sha256 がマニフェストの中身と合わない"));
    }
    Ok(toc)
}

/// 再送の状態機械（設計 §5）。`existing` は今の受信記録、`device_uuid` は要求したトークンの端末。
///
/// `placement` は呼び出し側が**受信記録の鍵の中で**、最新の世代が公開済みのときだけ算出して渡す
/// （鍵の外で算出すると、算出と鍵の間に再開が入ったとき古い `Discarded` で新しい世代を作りうる）。
/// 公開済みなのに `None` なら、確かめられないものとして `Unconfirmed` と同じに扱う（新しい世代を作らない）
pub fn decide_begin(
    existing: Option<&Receipt>,
    req: &BeginRequest,
    device_uuid: &str,
    placement: Option<Placement>,
) -> Result<BeginDecision, MacRipError> {
    let Some(r) = existing else {
        return Ok(BeginDecision::Create);
    };
    if r.device_uuid != device_uuid {
        return Err(MacRipError::Owner);
    }
    if r.rip_id != req.manifest.rip_id {
        return Err(bad("要求の rip_id が受信記録と合わない"));
    }
    if r.content_sha256 != req.manifest.content_sha256 {
        return Err(MacRipError::ContentMismatch);
    }
    let Some(latest) = r.latest() else {
        // 世代の無い受信記録（作りかけ）は世代 1 から
        return Ok(BeginDecision::NewGeneration { generation: 1 });
    };
    let next = || {
        latest
            .generation
            .checked_add(1)
            .map(|generation| BeginDecision::NewGeneration { generation })
            .ok_or_else(|| bad("世代の番号が上限に達した"))
    };
    if latest.published.is_none() {
        return if latest.abandoned_at.is_some() {
            next()
        } else {
            Ok(BeginDecision::Resume {
                generation: latest.generation,
            })
        };
    }
    match (placement.unwrap_or(Placement::Unconfirmed), req.resend) {
        (_, false) => Ok(BeginDecision::Existing),
        (Placement::Pending | Placement::Approved, true) => Err(MacRipError::StillInInbox),
        (Placement::Placed, true) => Err(MacRipError::AlreadyPlaced),
        (Placement::Discarded, true) => next(),
        (Placement::Unconfirmed, true) => Err(MacRipError::Uncertain),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::macrip::receipt::{Generation, Published, RECEIPT_VERSION};
    use spindle_cd::sendproto::ManifestFile;

    const RIP: &str = "0123456789abcdef0123456789abcdef";
    const DEV: &str = "device-a";
    /// CTDB 形式: トラック 1 = [0, 20000)、トラック 2 = [20000, 45000)
    const TOC: &str = "0:20000:45000";

    fn manifest() -> RipManifest {
        let files = vec![
            ManifestFile {
                name: "01.flac".into(),
                size: 100,
                sha256: "a".repeat(64),
                pcm_md5: "b".repeat(32),
                samples: 20_000 * 588,
            },
            ManifestFile {
                name: "02.flac".into(),
                size: 200,
                sha256: "c".repeat(64),
                pcm_md5: "d".repeat(32),
                samples: 25_000 * 588,
            },
        ];
        RipManifest {
            rip_id: RIP.into(),
            toc: TOC.into(),
            content_sha256: content_sha256(TOC, &files),
            files,
        }
    }

    fn req(resend: bool) -> BeginRequest {
        BeginRequest {
            manifest: manifest(),
            resend,
        }
    }

    fn generation(n: u32) -> Generation {
        Generation {
            generation: n,
            created_at: 10,
            updated_at: 10,
            manifest: manifest(),
            files: Vec::new(),
            publishing_to: None,
            published: None,
            rejected_at: None,
            abandoned_at: None,
        }
    }

    fn receipt(gens: Vec<Generation>) -> Receipt {
        Receipt {
            version: RECEIPT_VERSION,
            rip_id: RIP.into(),
            device_uuid: DEV.into(),
            content_sha256: manifest().content_sha256,
            created_at: 10,
            updated_at: 10,
            generations: gens,
            gone_at: None,
            seq: 1,
        }
    }

    fn published(n: u32) -> Generation {
        Generation {
            published: Some(Published {
                rel_dir: "CD/Artist/Album".into(),
                published_at: 20,
                target_confirmed: true,
            }),
            ..generation(n)
        }
    }

    #[test]
    fn begin_without_receipt_creates_generation_1() {
        for resend in [false, true] {
            assert_eq!(
                decide_begin(None, &req(resend), DEV, None).unwrap(),
                BeginDecision::Create
            );
        }
    }

    #[test]
    fn begin_from_other_device_is_owner_error() {
        let r = receipt(vec![generation(1)]);
        for resend in [false, true] {
            assert!(matches!(
                decide_begin(Some(&r), &req(resend), "device-b", None),
                Err(MacRipError::Owner)
            ));
        }
        // 公開済みでも同じ（中身が違っても先に Owner）
        let r = receipt(vec![published(1)]);
        let mut other = req(true);
        other.manifest.content_sha256 = "e".repeat(64);
        assert!(matches!(
            decide_begin(Some(&r), &other, "device-b", Some(Placement::Discarded)),
            Err(MacRipError::Owner)
        ));
    }

    #[test]
    fn begin_with_different_content_is_rejected() {
        let mut r = receipt(vec![generation(1)]);
        r.content_sha256 = "f".repeat(64);
        for resend in [false, true] {
            assert!(matches!(
                decide_begin(Some(&r), &req(resend), DEV, None),
                Err(MacRipError::ContentMismatch)
            ));
        }
    }

    #[test]
    fn begin_while_receiving_resumes() {
        let r = receipt(vec![published(1), generation(2)]);
        for resend in [false, true] {
            assert_eq!(
                decide_begin(Some(&r), &req(resend), DEV, None).unwrap(),
                BeginDecision::Resume { generation: 2 }
            );
        }
        // 公開の途中（publishing_to だけある）も受信中として続ける
        let mut g = generation(1);
        g.publishing_to = Some("CD/Artist/Album".into());
        let r = receipt(vec![g]);
        assert_eq!(
            decide_begin(Some(&r), &req(false), DEV, None).unwrap(),
            BeginDecision::Resume { generation: 1 }
        );
    }

    #[test]
    fn begin_after_abandoned_receiving_starts_new_generation() {
        let mut g = generation(1);
        g.abandoned_at = Some(30);
        let r = receipt(vec![g]);
        for resend in [false, true] {
            assert_eq!(
                decide_begin(Some(&r), &req(resend), DEV, None).unwrap(),
                BeginDecision::NewGeneration { generation: 2 }
            );
        }
    }

    #[test]
    fn begin_with_receipt_without_generations_starts_generation_1() {
        let r = receipt(Vec::new());
        for resend in [false, true] {
            assert_eq!(
                decide_begin(Some(&r), &req(resend), DEV, None).unwrap(),
                BeginDecision::NewGeneration { generation: 1 }
            );
        }
    }

    #[test]
    fn begin_same_content_after_publish_returns_existing() {
        let r = receipt(vec![published(1)]);
        for p in [
            Placement::Pending,
            Placement::Approved,
            Placement::Placed,
            Placement::Discarded,
            Placement::Unconfirmed,
        ] {
            assert_eq!(
                decide_begin(Some(&r), &req(false), DEV, Some(p)).unwrap(),
                BeginDecision::Existing,
                "{p:?}"
            );
        }
    }

    #[test]
    fn resend_while_pending_is_still_in_inbox() {
        let r = receipt(vec![published(1)]);
        for p in [Placement::Pending, Placement::Approved] {
            assert!(matches!(
                decide_begin(Some(&r), &req(true), DEV, Some(p)),
                Err(MacRipError::StillInInbox)
            ));
        }
    }

    #[test]
    fn resend_after_placed_is_rejected() {
        let r = receipt(vec![published(1)]);
        assert!(matches!(
            decide_begin(Some(&r), &req(true), DEV, Some(Placement::Placed)),
            Err(MacRipError::AlreadyPlaced)
        ));
    }

    #[test]
    fn resend_after_discard_starts_new_generation() {
        let r = receipt(vec![published(1), published(2)]);
        assert_eq!(
            decide_begin(Some(&r), &req(true), DEV, Some(Placement::Discarded)).unwrap(),
            BeginDecision::NewGeneration { generation: 3 }
        );
    }

    #[test]
    fn resend_when_unconfirmed_is_uncertain() {
        let r = receipt(vec![published(1)]);
        assert!(matches!(
            decide_begin(Some(&r), &req(true), DEV, Some(Placement::Unconfirmed)),
            Err(MacRipError::Uncertain)
        ));
        // 呼び出し側が placement を渡し忘れても新しい世代は作らない
        assert!(matches!(
            decide_begin(Some(&r), &req(true), DEV, None),
            Err(MacRipError::Uncertain)
        ));
    }

    fn cfg() -> UploadConfig {
        UploadConfig::default()
    }

    #[test]
    fn validate_manifest_accepts_consistent_manifest() {
        let toc = validate_manifest(&manifest(), &cfg()).unwrap();
        assert_eq!(toc.audio_tracks().count(), 2);
    }

    #[test]
    fn validate_manifest_rejects_samples_not_matching_toc() {
        let mut m = manifest();
        m.files[1].samples += 588;
        m.content_sha256 = content_sha256(&m.toc, &m.files);
        assert!(matches!(
            validate_manifest(&m, &cfg()),
            Err(MacRipError::BadRequest(_))
        ));
    }

    #[test]
    fn validate_manifest_rejects_wrong_content_hash() {
        let mut m = manifest();
        m.content_sha256 = "0".repeat(64);
        assert!(matches!(
            validate_manifest(&m, &cfg()),
            Err(MacRipError::BadRequest(_))
        ));
        // 音声の中身（pcm_md5）を変えて content_sha256 を据え置いたものも通さない
        let mut m = manifest();
        m.files[0].pcm_md5 = "e".repeat(32);
        assert!(validate_manifest(&m, &cfg()).is_err());
    }

    #[test]
    fn validate_manifest_rejects_names_not_track_file_names() {
        let mut m = manifest();
        m.files[0].name = "01 Title.flac".into();
        m.content_sha256 = content_sha256(&m.toc, &m.files);
        assert!(matches!(
            validate_manifest(&m, &cfg()),
            Err(MacRipError::BadRequest(_))
        ));
        // ファイル数がトラック数と合わない
        let mut m = manifest();
        m.files.pop();
        m.content_sha256 = content_sha256(&m.toc, &m.files);
        assert!(matches!(
            validate_manifest(&m, &cfg()),
            Err(MacRipError::BadRequest(_))
        ));
    }

    #[test]
    fn validate_manifest_rejects_bad_hex_and_limits() {
        let mut m = manifest();
        m.files[0].sha256 = "A".repeat(64);
        m.content_sha256 = content_sha256(&m.toc, &m.files);
        assert!(matches!(
            validate_manifest(&m, &cfg()),
            Err(MacRipError::BadRequest(_))
        ));

        let mut small = cfg();
        small.max_file_bytes = 150;
        assert!(matches!(
            validate_manifest(&manifest(), &small),
            Err(MacRipError::TooLarge(_))
        ));
        let mut small = cfg();
        small.max_upload_bytes = 250;
        assert!(matches!(
            validate_manifest(&manifest(), &small),
            Err(MacRipError::TooLarge(_))
        ));

        let mut m = manifest();
        m.rip_id = "../etc".into();
        assert!(matches!(
            validate_manifest(&m, &cfg()),
            Err(MacRipError::BadRequest(_))
        ));
    }
}
