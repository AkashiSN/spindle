/// 同梱カバー画像として認識する基本名（優先順）
pub const COVER_NAMES: [&str; 3] = ["cover", "folder", "front"];
/// 同梱カバー画像として認識する拡張子（優先順）
pub const COVER_EXTS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];

/// ファイル名が同梱カバー画像なら優先順位（小さいほど優先）。大文字小文字は区別しない
/// （ZFS insensitive と同じ）。名前の優先が拡張子の優先より強い
pub fn cover_rank(name: &str) -> Option<u8> {
    let (stem, ext) = name.rsplit_once('.')?;
    let stem = stem.to_ascii_lowercase();
    let ext = ext.to_ascii_lowercase();
    let n = COVER_NAMES.iter().position(|c| *c == stem)?;
    let e = COVER_EXTS.iter().position(|c| *c == ext)?;
    Some((n * COVER_EXTS.len() + e) as u8)
}
