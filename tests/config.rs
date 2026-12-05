//! `config.toml` の読み込みと検証。
//! 仕様: SPEC §13。実体は deploy/config.example.toml と一致させる。

use std::net::SocketAddr;

use spindle::config::{AddressFamily, Config, ConfigError, DriveOffset};

const EXAMPLE: &str = include_str!("../deploy/config.example.toml");

/// サンプル設定の `[section]` に `body` のキーを上書き（追加）した TOML を作る
fn with_override(section: &str, body: &str) -> String {
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    let patch: toml::Table = toml::from_str(body).unwrap();
    let target = root
        .entry(section)
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap();
    for (k, v) in patch {
        target.insert(k, v);
    }
    toml::to_string(&root).unwrap()
}

/// サンプル設定の `[section]` を丸ごと `body` で差し替えた TOML を作る
fn replace_section(section: &str, body: &str) -> String {
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    let table: toml::Table = toml::from_str(body).unwrap();
    root.insert(section.to_string(), toml::Value::Table(table));
    toml::to_string(&root).unwrap()
}

#[test]
fn example_config_parses_and_validates() {
    let cfg = Config::parse(EXAMPLE).expect("deploy/config.example.toml は妥当であること");
    assert_eq!(cfg.paths.library.as_os_str(), "/library");
    assert_eq!(cfg.paths.data.as_os_str(), "/data");
    assert!(cfg.encode.derived.opus.enabled);
    assert_eq!(cfg.encode.derived.opus.bitrate, 256, "D-9 追記");
    assert_eq!(cfg.encode.flac_compression, 8);
    assert_eq!(cfg.replaygain.reference_lufs, -18.0);
    assert_eq!(cfg.rip.drive_offset, DriveOffset::Auto);
    assert_eq!(cfg.auth.session_days, 30);
    assert!(cfg.auth.trusted_cidrs.is_empty());
    assert_eq!(cfg.bin.cdparanoia, "cd-paranoia");
    assert_eq!(cfg.inbox.poll_interval_secs, 60);
    assert_eq!(cfg.hires.cutoff_hz, 25_000);
}

#[test]
fn inbox_section_is_optional_and_accepts_zero() {
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    root.remove("inbox");
    let cfg = Config::parse(&toml::to_string(&root).unwrap()).unwrap();
    assert_eq!(cfg.inbox.poll_interval_secs, 60);
    let cfg = Config::parse(&with_override("inbox", "poll_interval_secs = 0")).unwrap();
    assert_eq!(cfg.inbox.poll_interval_secs, 0);
    assert!(Config::parse(&with_override("inbox", "interval = 5")).is_err());
}

#[test]
fn spec_config_block_matches_example() {
    // SPEC §13 の toml ブロックと deploy/config.example.toml は「一致させる」規約。
    // 構造（キー集合と値）が一致することを固定する。コメントと空白は無視。
    let spec = include_str!("../docs/spec/13-config.md");
    let start = spec.find("# 13. 設定").expect("SPEC §13 が存在すること");
    let block = &spec[start..];
    let begin = block.find("```toml").expect("§13 に toml ブロック") + "```toml".len();
    let end = block[begin..].find("```").expect("toml ブロックの終端") + begin;
    let spec_toml = &block[begin..end];

    let spec_value: toml::Value = toml::from_str(spec_toml).expect("SPEC の toml が妥当");
    let example_value: toml::Value = toml::from_str(EXAMPLE).expect("example の toml が妥当");
    assert_eq!(
        spec_value, example_value,
        "SPEC §13 と deploy/config.example.toml が食い違っている"
    );
}

/// サンプル設定から `[section]` を取り除いた TOML を作る
fn without_section(section: &str) -> String {
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    root.remove(section)
        .expect("取り除く対象のセクションが example にあること");
    toml::to_string(&root).unwrap()
}

#[test]
fn server_section_is_optional_and_defaults_to_all_interfaces_8080() {
    let cfg = Config::parse(&without_section("server")).unwrap();
    assert_eq!(
        cfg.server.listen,
        "0.0.0.0:8080".parse::<SocketAddr>().unwrap()
    );
}

#[test]
fn server_listen_can_be_overridden() {
    let cfg = Config::parse(&with_override("server", r#"listen = "127.0.0.1:9000""#)).unwrap();
    assert_eq!(
        cfg.server.listen,
        "127.0.0.1:9000".parse::<SocketAddr>().unwrap()
    );
}

#[test]
fn unknown_key_is_rejected() {
    // typo を黙って無視すると「設定したつもり」になる。未知キーはエラー
    let err = Config::parse(&with_override("scan", "deep_interval_day = 30")).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "{err}");
}

#[test]
fn missing_section_is_rejected() {
    let toml = replace_section("paths", "");
    let err = Config::parse(&toml).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "{err}");
}

#[test]
fn relative_path_is_rejected() {
    let toml = replace_section(
        "paths",
        r#"library = "library"
derived = "/derived"
archive = "/archive"
inbox = "/inbox"
playlists = "/playlists"
data = "/data""#,
    );
    let err = Config::parse(&toml).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("paths.library")),
        "{err}"
    );
}

#[test]
fn duplicate_root_paths_are_rejected() {
    // Library と Derived が同じディレクトリだとスキャナが Derived を原本として拾う
    let toml = replace_section(
        "paths",
        r#"library = "/library"
derived = "/library"
archive = "/archive"
inbox = "/inbox"
playlists = "/playlists"
data = "/data""#,
    );
    let err = Config::parse(&toml).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("derived")),
        "{err}"
    );
}

#[test]
fn nested_root_paths_are_rejected() {
    // Derived が Library の中にあると、スキャナが Derived を原本として拾う
    let toml = replace_section(
        "paths",
        r#"library = "/media"
derived = "/media/Derived"
archive = "/archive"
inbox = "/inbox"
playlists = "/playlists"
data = "/data""#,
    );
    let err = Config::parse(&toml).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("paths.derived") && m.contains("paths.library")),
        "{err}"
    );
}

#[test]
fn drive_offset_accepts_auto_and_integer() {
    let cfg = Config::parse(&with_override("rip", "drive_offset = 667")).unwrap();
    assert_eq!(cfg.rip.drive_offset, DriveOffset::Samples(667));
    let cfg = Config::parse(&with_override("rip", "drive_offset = -12")).unwrap();
    assert_eq!(cfg.rip.drive_offset, DriveOffset::Samples(-12));
    let cfg = Config::parse(&with_override("rip", r#"drive_offset = "auto""#)).unwrap();
    assert_eq!(cfg.rip.drive_offset, DriveOffset::Auto);
}

#[test]
fn drive_offset_rejects_values_outside_the_search_range() {
    // 照合の探索範囲（±2939）の外は当てられない（D-83）
    Config::parse(&with_override("rip", "drive_offset = 2939")).unwrap();
    Config::parse(&with_override("rip", "drive_offset = -2939")).unwrap();
    for bad in ["2940", "-2940", "-2147483648"] {
        let err =
            Config::parse(&with_override("rip", &format!("drive_offset = {bad}"))).unwrap_err();
        assert!(err.to_string().contains("drive_offset"), "{bad}: {err}");
    }
}

#[test]
fn drive_offset_rejects_other_strings() {
    let err = Config::parse(&with_override("rip", r#"drive_offset = "fast""#)).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "{err}");
}

#[test]
fn flac_compression_out_of_range_is_rejected() {
    let err = Config::parse(&with_override("encode", "flac_compression = 9")).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("flac_compression")),
        "{err}"
    );
}

#[test]
fn derived_opus_bitrate_zero_is_rejected() {
    let toml = replace_section(
        "encode",
        "flac_compression = 8\n[derived.opus]\nenabled = true\nbitrate = 0",
    );
    let err = Config::parse(&toml).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("encode.derived.opus.bitrate")),
        "{err}"
    );
}

#[test]
fn derived_aac_defaults_to_disabled_256_lossy_and_ampersand() {
    // [encode.derived.aac] を省略 → 既存 config のまま新版を起動しても aac は始まらない（SPEC §7.6）
    let cfg = Config::parse(&replace_section("encode", "flac_compression = 8")).unwrap();
    let aac = &cfg.encode.derived.aac;
    assert!(!aac.enabled);
    assert_eq!(aac.bitrate, 256);
    assert!(aac.lossy_sources);
    assert_eq!(aac.multi_value_separator, " & ");
    // example は明示的に on
    let cfg = Config::parse(EXAMPLE).unwrap();
    assert!(cfg.encode.derived.aac.enabled);
    assert_eq!(cfg.encode.derived.aac.bitrate, 256);
}

#[test]
fn derived_aac_bitrate_zero_and_empty_separator_are_rejected() {
    let toml = replace_section(
        "encode",
        "flac_compression = 8\n[derived.aac]\nenabled = true\nbitrate = 0",
    );
    let err = Config::parse(&toml).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("encode.derived.aac.bitrate")),
        "{err}"
    );
    let toml = replace_section(
        "encode",
        "flac_compression = 8\n[derived.aac]\nmulti_value_separator = \"\"",
    );
    let err = Config::parse(&toml).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("multi_value_separator")),
        "{err}"
    );
}

#[test]
fn derived_section_defaults_to_opus_enabled_256() {
    // [encode.derived] を省いても opus 系統は on / 256k（SPEC §7.6、D-75）
    let cfg = Config::parse(&replace_section("encode", "flac_compression = 8")).unwrap();
    assert!(cfg.encode.derived.opus.enabled);
    assert_eq!(cfg.encode.derived.opus.bitrate, 256);
    // 旧キー（derived_codec / derived_bitrate）は受け付けない
    let err = Config::parse(&with_override("encode", "derived_bitrate = 128")).unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "{err}");
    // 系統だけ off にできる
    let cfg = Config::parse(&replace_section(
        "encode",
        "flac_compression = 8\n[derived.opus]\nenabled = false\nbitrate = 128",
    ))
    .unwrap();
    assert!(!cfg.encode.derived.opus.enabled);
    assert_eq!(cfg.encode.derived.opus.bitrate, 128);
}

#[test]
fn reference_lufs_must_be_negative_and_finite() {
    for bad in ["0.0", "5.0", "-inf", "nan"] {
        let toml = with_override("replaygain", &format!("reference_lufs = {bad}"));
        let err = Config::parse(&toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Invalid(ref m) if m.contains("reference_lufs")),
            "{bad}: {err}"
        );
    }
}

#[test]
fn flac_recompress_all_true_is_rejected() {
    // 禁止事項: 圧縮レベルを揃えるための一括再エンコード。設定で有効化できてはならない
    let err = Config::parse(&with_override("normalize", "flac_recompress_all = true")).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("flac_recompress_all")),
        "{err}"
    );
}

#[test]
fn gc_retention_days_zero_is_rejected() {
    // 猶予 0 日は missing になった瞬間に物理削除されるのと同じ
    let err = Config::parse(&with_override("gc", "retention_days = 0")).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("retention_days")),
        "{err}"
    );
}

#[test]
fn trusted_cidrs_are_parsed() {
    let cfg = Config::parse(&with_override(
        "auth",
        r#"trusted_cidrs = ["192.168.1.0/24", "fd00::/8"]"#,
    ))
    .unwrap();
    assert_eq!(cfg.auth.trusted_cidrs.len(), 2);
    assert_eq!(cfg.auth.trusted_cidrs[0].to_string(), "192.168.1.0/24");
}

#[test]
fn invalid_cidr_is_rejected() {
    let err = Config::parse(&with_override(
        "auth",
        r#"trusted_cidrs = ["192.168.1.0/33"]"#,
    ))
    .unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)), "{err}");
}

#[test]
fn session_days_zero_is_rejected() {
    let err = Config::parse(&with_override("auth", "session_days = 0")).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("session_days")),
        "{err}"
    );
}

#[test]
fn musicbrainz_rate_limit_must_be_exactly_one() {
    // MusicBrainz の規約は 1req/s（CLAUDE.md）。0 は無意味、2 以上は規約違反
    for bad in ["0", "2"] {
        let toml = with_override("musicbrainz", &format!("rate_limit_per_sec = {bad}"));
        let err = Config::parse(&toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Invalid(ref m) if m.contains("rate_limit_per_sec")),
            "{bad}: {err}"
        );
    }
}

#[test]
fn musicbrainz_address_family_defaults_to_auto_and_rejects_unknown() {
    let c = spindle::config::Config::parse(EXAMPLE).unwrap();
    assert_eq!(c.musicbrainz.address_family, AddressFamily::Auto);
    for (v, want) in [("ipv6", AddressFamily::V6), ("ipv4", AddressFamily::V4)] {
        let toml = with_override("musicbrainz", &format!("address_family = \"{v}\""));
        assert_eq!(
            spindle::config::Config::parse(&toml)
                .unwrap()
                .musicbrainz
                .address_family,
            want
        );
    }
    let err =
        spindle::config::Config::parse(&with_override("musicbrainz", "address_family = \"v6\""))
            .unwrap_err();
    assert!(format!("{err}").contains("address_family"), "{err}");
}

#[test]
fn backup_retention_generations_zero_is_rejected() {
    let err = Config::parse(&with_override("backup", "retention_generations = 0")).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("retention_generations")),
        "{err}"
    );
}

#[test]
fn layout_template_must_be_root_relative() {
    for bad in [
        "/abs/{title}",
        "",
        "{album}//{title}",
        "{album}/../{title}",
        "{album}\\{title}",
    ] {
        let toml = with_override("layout", &format!("single_disc = {bad:?}"));
        let err = Config::parse(&toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Invalid(ref m) if m.contains("single_disc")),
            "{bad:?}: {err}"
        );
    }
    Config::parse(&with_override(
        "layout",
        r#"single_disc = "{album}/{track:02}""#,
    ))
    .unwrap();
}

#[test]
fn layout_template_placeholders_are_validated_at_load() {
    for bad in ["{album}/{genre}", "{album}/{title", "{album}/{track:x}"] {
        let toml = with_override("layout", &format!("multi_disc = {bad:?}"));
        let err = Config::parse(&toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::Invalid(ref m) if m.contains("multi_disc")),
            "{bad:?}: {err}"
        );
    }
}

#[test]
fn empty_bin_path_is_rejected() {
    let err = Config::parse(&with_override("bin", r#"ffmpeg = """#)).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("bin.ffmpeg")),
        "{err}"
    );
}

#[test]
fn load_reads_file_and_checks_roots_exist() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in [
        "library",
        "derived",
        "archive",
        "inbox",
        "playlists",
        "data",
    ] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    let paths = format!(
        r#"library = "{r}/library"
derived = "{r}/derived"
archive = "{r}/archive"
inbox = "{r}/inbox"
playlists = "{r}/playlists"
data = "{r}/data""#,
        r = root.display()
    );
    let toml = replace_section("paths", &paths);
    let cfg_path = root.join("config.toml");
    std::fs::write(&cfg_path, toml).unwrap();

    let cfg = Config::load(&cfg_path).expect("全ルートが存在すれば読める");
    assert_eq!(cfg.paths.library, root.join("library"));

    // Library が無い（マウント忘れ）状態で起動すると全曲 missing になるので fail-fast
    std::fs::remove_dir(root.join("library")).unwrap();
    let err = Config::load(&cfg_path).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("paths.library")),
        "{err}"
    );
}

#[test]
fn load_rejects_roots_that_are_the_same_directory_via_symlink() {
    // 字面が違っても同じ実体（symlink / bind mount）なら (dev, inode) で弾く
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["library", "archive", "inbox", "playlists", "data"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    std::os::unix::fs::symlink(root.join("library"), root.join("derived")).unwrap();
    let paths = format!(
        r#"library = "{r}/library"
derived = "{r}/derived"
archive = "{r}/archive"
inbox = "{r}/inbox"
playlists = "{r}/playlists"
data = "{r}/data""#,
        r = root.display()
    );
    let cfg_path = root.join("config.toml");
    std::fs::write(&cfg_path, replace_section("paths", &paths)).unwrap();

    let err = Config::load(&cfg_path).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("paths.derived") && m.contains("paths.library")),
        "{err}"
    );
}

#[test]
fn load_rejects_roots_nested_via_symlink_alias() {
    // 字面では入れ子に見えないが、symlink を解決すると Derived が Library の下にある
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["library", "archive", "inbox", "playlists", "data"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    std::fs::create_dir(root.join("library/Derived")).unwrap();
    std::os::unix::fs::symlink(root.join("library"), root.join("alias")).unwrap();
    let paths = format!(
        r#"library = "{r}/library"
derived = "{r}/alias/Derived"
archive = "{r}/archive"
inbox = "{r}/inbox"
playlists = "{r}/playlists"
data = "{r}/data""#,
        r = root.display()
    );
    let cfg_path = root.join("config.toml");
    std::fs::write(&cfg_path, replace_section("paths", &paths)).unwrap();

    let err = Config::load(&cfg_path).unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("paths.derived") && m.contains("paths.library")),
        "{err}"
    );
}

#[test]
fn load_reports_missing_file_with_path() {
    let err = Config::load(std::path::Path::new("/nonexistent/spindle/config.toml")).unwrap_err();
    assert!(matches!(err, ConfigError::Read { .. }), "{err}");
    assert!(
        err.to_string().contains("/nonexistent/spindle/config.toml"),
        "{err}"
    );
}

#[test]
fn ytmusic_requires_a_metadata_command_when_enabled() {
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = true\nmetadata_command = [\"/usr/local/bin/plugin\", \"metadata\"]",
    ))
    .unwrap();
    assert_eq!(cfg.ytmusic.metadata_timeout_secs, 30);
    assert_eq!(cfg.ytmusic.metadata_command.len(), 2);
    // ダウンロードの上限は既定 900 秒（D-70）。example と一致する
    assert_eq!(cfg.ytmusic.download_timeout_secs, 900);
    assert_eq!(
        Config::parse(EXAMPLE)
            .unwrap()
            .ytmusic
            .download_timeout_secs,
        900
    );
    // 無効なら無くてよい
    assert!(Config::parse(&replace_section("ytmusic", "enabled = false")).is_ok());
    // 有効なのに空 / 先頭が空 / タイムアウト 0
    for body in [
        "enabled = true",
        "enabled = true\nmetadata_command = [\" \"]",
        "enabled = true\nmetadata_command = [\"p\"]\nmetadata_timeout_secs = 0",
        "enabled = true\nmetadata_command = [\"p\"]\ndownload_timeout_secs = 0",
    ] {
        assert!(
            matches!(
                Config::parse(&replace_section("ytmusic", body)),
                Err(ConfigError::Invalid(_))
            ),
            "{body}"
        );
    }
}

#[test]
fn probe_executables_reports_missing_binaries_and_plugin() {
    // 起動時診断（D-70）: [bin] と [ytmusic].metadata_command[0] の実行可否。無くても起動は通す
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = true\nmetadata_command = [\"/nonexistent/spindle-ytmusic-meta\", \"metadata\"]",
    ))
    .unwrap();
    let missing = cfg.probe_executables();
    assert!(
        missing
            .iter()
            .any(|m| m.contains("ytmusic.metadata_command")
                && m.contains("/nonexistent/spindle-ytmusic-meta")),
        "{missing:?}"
    );
    // PATH に無い名前も報告する
    let text = replace_section(
        "bin",
        "ffmpeg = \"spindle-no-such-binary\"\nflac = \"sh\"\nopusenc = \"sh\"\ncdparanoia = \"sh\"\ncdrdao = \"sh\"\nytdlp = \"sh\"",
    );
    let mut root: toml::Table = toml::from_str(&text).unwrap();
    root.insert(
        "ytmusic".into(),
        toml::Value::Table(toml::from_str("enabled = false").unwrap()),
    );
    let cfg = Config::parse(&toml::to_string(&root).unwrap()).unwrap();
    let missing = cfg.probe_executables();
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert!(missing[0].contains("bin.ffmpeg"), "{missing:?}");
    // 無効なら metadata_command は見ない
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = false\nmetadata_command = [\"/nonexistent/x\"]",
    ))
    .unwrap();
    assert!(cfg
        .probe_executables()
        .iter()
        .all(|m| !m.contains("metadata_command")));
}

#[test]
fn hires_section_is_optional_with_documented_defaults() {
    // SPEC §7.10 / §13、D-71。省略時は既定値、値は上書きできる
    let cfg = Config::parse(&without_section("hires")).unwrap();
    assert!(cfg.hires.check_on_import);
    assert_eq!(cfg.hires.cutoff_hz, 25_000);
    assert_eq!(cfg.hires.cliff_db, 10.0);
    assert_eq!(cfg.hires.hard_cutoff_hz, 22_500);
    let cfg = Config::parse(&with_override(
        "hires",
        "check_on_import = false\ncutoff_hz = 23000\ncliff_db = 40.5\nhard_cutoff_hz = 21000",
    ))
    .unwrap();
    assert!(!cfg.hires.check_on_import);
    assert_eq!(cfg.hires.cutoff_hz, 23_000);
    assert_eq!(cfg.hires.cliff_db, 40.5);
    assert_eq!(cfg.hires.hard_cutoff_hz, 21_000);
    // hard_cutoff_hz は cutoff_hz 以下
    let err = Config::parse(&with_override("hires", "hard_cutoff_hz = 26000")).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)), "{err}");
    // 未知キーと不正値は弾く
    assert!(Config::parse(&with_override("hires", "cutoff = 1")).is_err());
    let err = Config::parse(&with_override("hires", "cutoff_hz = 0")).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)), "{err}");
    let err = Config::parse(&with_override("hires", "cliff_db = -1.0")).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)), "{err}");
}

/// P4-13: yt-dlp に渡す追加引数（ブロック時の `--extractor-args` / `--cookies` の口）。既定は空、
/// 要素の空文字は拒否。`sh -c` は使わないので配列でしか渡せない
#[test]
fn ytmusic_ytdlp_args_default_empty_and_reject_blank_elements() {
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = true\nmetadata_command = [\"p\"]",
    ))
    .unwrap();
    assert!(cfg.ytmusic.ytdlp_args.is_empty());
    // サンプルは日本語のタイトルを取るため言語を指定する（翻訳タイトルが返らないように）
    assert_eq!(
        Config::parse(EXAMPLE).unwrap().ytmusic.ytdlp_args,
        ["--extractor-args", "youtube:lang=ja"]
    );
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = true\nmetadata_command = [\"p\"]\nytdlp_args = [\"--extractor-args\", \"youtube:player_client=web_safari\"]",
    ))
    .unwrap();
    assert_eq!(
        cfg.ytmusic.ytdlp_args,
        ["--extractor-args", "youtube:player_client=web_safari"]
    );
    assert_eq!(
        cfg.ytdlp_command(),
        [
            "yt-dlp",
            "--extractor-args",
            "youtube:player_client=web_safari"
        ]
    );
    for body in [
        "enabled = true\nmetadata_command = [\"p\"]\nytdlp_args = [\"\"]",
        "enabled = true\nmetadata_command = [\"p\"]\nytdlp_args = [\"--cookies\", \" \"]",
    ] {
        assert!(
            matches!(
                Config::parse(&replace_section("ytmusic", body)),
                Err(ConfigError::Invalid(_))
            ),
            "{body}"
        );
    }
}

/// P4-16: 購読の定期同期の間隔（時間）。既定 0 = 手動と承認の後続だけ
#[test]
fn ytmusic_sync_interval_hours_defaults_to_zero() {
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = true\nmetadata_command = [\"p\"]",
    ))
    .unwrap();
    assert_eq!(cfg.ytmusic.sync_interval_hours, 0);
    assert_eq!(
        Config::parse(EXAMPLE).unwrap().ytmusic.sync_interval_hours,
        0
    );
    let cfg = Config::parse(&replace_section(
        "ytmusic",
        "enabled = true\nmetadata_command = [\"p\"]\nsync_interval_hours = 24",
    ))
    .unwrap();
    assert_eq!(cfg.ytmusic.sync_interval_hours, 24);
}

/// `[gc].jobs_done_days` / `jobs_failed_days`（P4-18）は省略可（既定 7 / 30）で、0 は「消さない」
#[test]
fn gc_job_retention_defaults_and_zero() {
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    let gc = root["gc"].as_table_mut().unwrap();
    gc.remove("jobs_done_days");
    gc.remove("jobs_failed_days");
    let c = Config::parse(&toml::to_string(&root).unwrap()).unwrap();
    assert_eq!((c.gc.jobs_done_days, c.gc.jobs_failed_days), (7, 30));
    let c = Config::parse(&with_override(
        "gc",
        "jobs_done_days = 0\njobs_failed_days = 1",
    ))
    .unwrap();
    assert_eq!((c.gc.jobs_done_days, c.gc.jobs_failed_days), (0, 1));
}

/// サンプル設定から不要なセクションを削除した最小設定を作る
fn base_config() -> String {
    // devices と inbox は省略可なので削除、verify と hires も既定値を使うため削除
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    root.remove("devices");
    root.remove("inbox");
    root.remove("verify");
    root.remove("hires");
    toml::to_string(&root).unwrap()
}

/// 最小設定に新しいセクションを追加した TOML を作る
fn add_section(name: &str, body: &str) -> String {
    let cfg = base_config();
    format!("{}\n[{}]\n{}\n", cfg, name, body)
}

#[test]
fn devices_section_is_optional_and_disabled_by_default() {
    let cfg = Config::parse(&base_config()).unwrap();
    assert_eq!(cfg.bin.adb, "adb");
    assert!(!cfg.devices.adb_enabled());
    assert_eq!(cfg.devices.adb_timeout_secs, 60);
    assert_eq!(cfg.devices.adb_transfer_timeout_secs, 3600);
    assert_eq!(cfg.adb_home(), cfg.paths.data.join("adb"));
}

#[test]
fn devices_adb_server_accepts_socket_and_tcp() {
    for v in [
        "localfilesystem:/run/adb/adb.sock",
        "tcp:127.0.0.1:5037",
        "tcp:adb:5037",
    ] {
        let cfg = Config::parse(&add_section("devices", &format!("adb_server = \"{v}\""))).unwrap();
        assert!(cfg.devices.adb_enabled(), "{v}");
    }
}

#[test]
fn devices_rejects_bad_values() {
    for body in [
        "adb_server = \"localfilesystem:run/adb.sock\"", // 相対パス
        "adb_server = \"unix:/run/adb.sock\"",           // adb の書式でない
        "adb_server = \"tcp:\"",
        "adb_timeout_secs = 0",
        "adb_transfer_timeout_secs = 0",
        "adb_server = \" tcp:127.0.0.1:5037\"", // 前の空白
        "adb_server = \"tcp:127.0.0.1:5037 \"", // 後ろの空白
    ] {
        assert!(
            matches!(
                Config::parse(&add_section("devices", body)),
                Err(ConfigError::Invalid(_))
            ),
            "{body}"
        );
    }
    let text = replace_section(
        "bin",
        "ffmpeg = \"ffmpeg\"\nflac = \"flac\"\nopusenc = \"opusenc\"\ncdparanoia = \"cd-paranoia\"\ncdrdao = \"cdrdao\"\nytdlp = \"yt-dlp\"\nadb = \" \"",
    );
    assert!(matches!(Config::parse(&text), Err(ConfigError::Invalid(_))));
}

#[test]
fn bin_adb_defaults_when_omitted() {
    // 既存の設定（[bin].adb が無い）との後方互換性を確認
    let mut root: toml::Table = toml::from_str(&base_config()).unwrap();
    let bin = root["bin"].as_table_mut().unwrap();
    bin.remove("adb");
    let cfg = Config::parse(&toml::to_string(&root).unwrap()).unwrap();
    assert_eq!(cfg.bin.adb, "adb");
}

#[test]
fn upload_config_defaults() {
    // 節が無ければ既定値（8 GiB / 32 GiB / 10000 / 30 日）
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    root.remove("upload");
    let cfg = Config::parse(&toml::to_string(&root).unwrap()).unwrap();
    assert_eq!(cfg.upload.max_file_bytes, 8 << 30);
    assert_eq!(cfg.upload.max_upload_bytes, 32 << 30);
    assert_eq!(cfg.upload.max_zip_entries, 10_000);
    assert_eq!(cfg.upload.stale_days, 30);
    // 例の設定も同じ既定値を書いている
    let cfg = Config::parse(EXAMPLE).unwrap();
    assert_eq!(cfg.upload.max_file_bytes, 8 << 30);
    assert_eq!(cfg.upload.stale_days, 30);
    // 個別のキーだけ上書きでき、知らないキーは拒否
    let cfg = Config::parse(&with_override("upload", "stale_days = 7")).unwrap();
    assert_eq!(cfg.upload.stale_days, 7);
    assert_eq!(cfg.upload.max_zip_entries, 10_000);
    assert!(Config::parse(&with_override("upload", "max_bytes = 5")).is_err());
}

#[test]
fn download_config_defaults() {
    let mut root: toml::Table = toml::from_str(EXAMPLE).unwrap();
    root.remove("download");
    let cfg = Config::parse(&toml::to_string(&root).unwrap()).unwrap();
    assert_eq!(cfg.download.max_tracks, 100);
    assert_eq!(cfg.download.max_bytes, 50 << 30);
    assert_eq!(cfg.download.retention_hours, 24);
    assert_eq!(
        cfg.download.dir,
        std::path::PathBuf::from("/tmp/spindle-downloads")
    );
    let cfg = Config::parse(EXAMPLE).unwrap();
    assert_eq!(cfg.download.max_tracks, 100);
    let cfg = Config::parse(&with_override("download", "max_tracks = 5")).unwrap();
    assert_eq!(cfg.download.max_tracks, 5);
    assert_eq!(cfg.download.retention_hours, 24);
    assert!(Config::parse(&with_override("download", "bogus = 5")).is_err());
}

#[test]
fn download_config_rejects_zero() {
    for body in ["max_tracks = 0", "retention_hours = 0", "max_bytes = 0"] {
        let err = Config::parse(&with_override("download", body)).unwrap_err();
        assert!(
            matches!(err, ConfigError::Invalid(ref m) if m.contains("download")),
            "{body}: {err:?}"
        );
    }
}

#[test]
fn download_dir_must_be_absolute_and_apart_from_roots() {
    // 起動時の掃除と GC が置き場の `*.part` などを物理削除するので、管理下のルートと重なる置き場は
    // 起動前に弾く（`[download].dir` の誤設定でユーザのファイルを消さない）
    for (dir, keys) in [
        ("spindle-downloads", &["download.dir"][..]),
        ("/library", &["download.dir", "paths.library"][..]),
        ("/library/dl", &["download.dir", "paths.library"][..]),
        ("/data/downloads", &["download.dir", "paths.data"][..]),
        ("/", &["download.dir"][..]),
    ] {
        let err = Config::parse(&with_override("download", &format!("dir = {dir:?}"))).unwrap_err();
        assert!(
            matches!(err, ConfigError::Invalid(ref m) if keys.iter().all(|k| m.contains(k))),
            "{dir}: {err}"
        );
    }
    Config::parse(&with_override(
        "download",
        "dir = \"/tmp/spindle-downloads\"",
    ))
    .unwrap();
}

/// `root` の下に 6 ルートを作り、`[download].dir = download_dir` の設定を読む
fn load_with_download_dir(root: &std::path::Path, download_dir: &std::path::Path) -> Config {
    for name in [
        "library",
        "derived",
        "archive",
        "inbox",
        "playlists",
        "data",
    ] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    let paths = format!(
        r#"library = "{r}/library"
derived = "{r}/derived"
archive = "{r}/archive"
inbox = "{r}/inbox"
playlists = "{r}/playlists"
data = "{r}/data""#,
        r = root.display()
    );
    let mut root_table: toml::Table = toml::from_str(&replace_section("paths", &paths)).unwrap();
    let mut dl = toml::Table::new();
    dl.insert(
        "dir".into(),
        toml::Value::String(download_dir.display().to_string()),
    );
    root_table.insert("download".into(), toml::Value::Table(dl));
    let cfg_path = root.join("config.toml");
    std::fs::write(&cfg_path, toml::to_string(&root_table).unwrap()).unwrap();
    Config::load(&cfg_path).unwrap()
}

#[test]
fn download_dir_rejected_when_aliasing_a_root_via_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("library")).unwrap();
    // 字面では離れているが、symlink を解決すると Library の中
    std::os::unix::fs::symlink(root.join("library"), root.join("alias")).unwrap();
    let dl = root.join("alias/dl");
    std::fs::create_dir_all(&dl).unwrap();
    let cfg = load_with_download_dir(root, &dl);
    let err = cfg.validate_download_dir().unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("download.dir") && m.contains("paths.library")),
        "{err}"
    );

    // Library そのものを指す symlink
    let cfg = load_with_download_dir(root, &root.join("alias"));
    let err = cfg.validate_download_dir().unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("paths.library")),
        "{err}"
    );

    // 全ルートを含む親を symlink で指す
    std::os::unix::fs::symlink(root, root.join("up")).unwrap();
    let cfg = load_with_download_dir(root, &root.join("up"));
    let err = cfg.validate_download_dir().unwrap_err();
    assert!(
        matches!(err, ConfigError::Invalid(ref m) if m.contains("download.dir")),
        "{err}"
    );
}

#[test]
fn download_dir_apart_from_roots_passes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("roots");
    let dl = dir.path().join("downloads");
    std::fs::create_dir_all(&dl).unwrap();
    let cfg = load_with_download_dir(&root, &dl);
    cfg.validate_download_dir().unwrap();
}
