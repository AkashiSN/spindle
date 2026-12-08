//! 照会先の既定値と UA。サーバの設定（`[accuraterip]` / `[musicbrainz]`）と Mac の agent が同じ値を使う。

pub const DEFAULT_MUSICBRAINZ_URL: &str = "https://musicbrainz.org/ws/2/";
pub const DEFAULT_ACCURATERIP_URL: &str = "http://www.accuraterip.com/accuraterip/";
pub const DEFAULT_CTDB_URL: &str = "http://db.cuetools.net/lookup2.php";
pub const DEFAULT_COVER_ART_URL: &str = "https://coverartarchive.org/";

/// agent が照会に付ける UA（`spindle-agent/<版> ( https://github.com/AkashiSN/spindle )`）
pub fn agent_user_agent(version: &str) -> String {
    format!("spindle-agent/{version} ( https://github.com/AkashiSN/spindle )")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_user_agent_has_version_and_contact() {
        assert_eq!(
            agent_user_agent("0.7.0"),
            "spindle-agent/0.7.0 ( https://github.com/AkashiSN/spindle )"
        );
    }
}
