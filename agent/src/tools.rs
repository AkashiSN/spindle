//! 外部コマンド（cd-paranoia / flac / cloudflared）の検出と入れ方の案内（SPEC §7.11）。
//! 環境変数があればそのファイル、無ければ PATH から探す

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    CdParanoia,
    Flac,
    Cloudflared,
}

impl Tool {
    pub fn program(self) -> &'static str {
        match self {
            Tool::CdParanoia => "cd-paranoia",
            Tool::Flac => "flac",
            Tool::Cloudflared => "cloudflared",
        }
    }

    pub fn env_var(self) -> &'static str {
        match self {
            Tool::CdParanoia => "SPINDLE_AGENT_CD_PARANOIA",
            Tool::Flac => "SPINDLE_AGENT_FLAC",
            Tool::Cloudflared => "SPINDLE_AGENT_CLOUDFLARED",
        }
    }

    pub fn install_hint(self) -> &'static str {
        match self {
            Tool::CdParanoia => "brew install libcdio-paranoia",
            Tool::Flac => "brew install flac",
            Tool::Cloudflared => "brew install cloudflared",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolInfo {
    pub tool: Tool,
    pub path: Option<PathBuf>,
    /// 環境変数のファイルを実行できないときの説明
    pub problem: Option<String>,
}

impl ToolInfo {
    pub fn available(&self) -> bool {
        self.path.is_some()
    }
}

pub fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// 環境変数の上書き（空は無いものとする）→ PATH の順で探す
pub fn locate_with(
    tool: Tool,
    env: &dyn Fn(&str) -> Option<OsString>,
    path_var: Option<OsString>,
) -> ToolInfo {
    if let Some(p) = env(tool.env_var()).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(&p);
        if is_executable(&path) {
            return ToolInfo {
                tool,
                path: Some(path),
                problem: None,
            };
        }
        return ToolInfo {
            tool,
            path: None,
            problem: Some(format!(
                "{} のファイルを実行できません（{}）",
                tool.env_var(),
                path.display()
            )),
        };
    }
    let found = path_var.and_then(|v| {
        std::env::split_paths(&v)
            .map(|d| d.join(tool.program()))
            .find(|c| is_executable(c))
    });
    ToolInfo {
        tool,
        path: found,
        problem: None,
    }
}

pub fn locate(tool: Tool) -> ToolInfo {
    locate_with(tool, &|k| std::env::var_os(k), std::env::var_os("PATH"))
}

#[derive(Debug, Clone)]
pub struct ToolReport {
    pub cd_paranoia: ToolInfo,
    pub flac: ToolInfo,
    pub cloudflared: ToolInfo,
}

pub fn detect() -> ToolReport {
    ToolReport {
        cd_paranoia: locate(Tool::CdParanoia),
        flac: locate(Tool::Flac),
        cloudflared: locate(Tool::Cloudflared),
    }
}

impl ToolReport {
    pub fn can_rip(&self) -> bool {
        self.cd_paranoia.available() && self.flac.available()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make(dir: &Path, name: &str, mode: u32) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn locate_prefers_env_override() {
        let d = tempfile::tempdir().unwrap();
        let over = make(d.path(), "myflac", 0o755);
        make(d.path(), "flac", 0o755);
        let o = over.clone();
        let info = locate_with(
            Tool::Flac,
            &move |k| (k == "SPINDLE_AGENT_FLAC").then(|| o.clone().into_os_string()),
            Some(d.path().as_os_str().to_owned()),
        );
        assert_eq!(info.path, Some(over));
        assert!(info.problem.is_none());
    }

    #[test]
    fn locate_finds_on_path() {
        let d = tempfile::tempdir().unwrap();
        let f = make(d.path(), "cd-paranoia", 0o755);
        let info = locate_with(
            Tool::CdParanoia,
            &|_| None,
            Some(d.path().as_os_str().to_owned()),
        );
        assert_eq!(info.path, Some(f));
        let none = locate_with(Tool::Flac, &|_| None, Some(d.path().as_os_str().to_owned()));
        assert!(none.path.is_none() && none.problem.is_none());
    }

    #[test]
    fn locate_reports_non_executable_override() {
        let d = tempfile::tempdir().unwrap();
        let bad = make(d.path(), "flac-bad", 0o644);
        make(d.path(), "flac", 0o755);
        let b = bad.clone();
        let info = locate_with(
            Tool::Flac,
            &move |k| (k == "SPINDLE_AGENT_FLAC").then(|| b.clone().into_os_string()),
            Some(d.path().as_os_str().to_owned()),
        );
        assert!(info.path.is_none());
        assert_eq!(
            info.problem.unwrap(),
            format!(
                "SPINDLE_AGENT_FLAC のファイルを実行できません（{}）",
                bad.display()
            )
        );
    }

    fn info(tool: Tool, ok: bool) -> ToolInfo {
        ToolInfo {
            tool,
            path: ok.then(|| PathBuf::from("/x")),
            problem: None,
        }
    }

    #[test]
    fn can_rip_needs_both_paranoia_and_flac() {
        let r = |p, f| ToolReport {
            cd_paranoia: info(Tool::CdParanoia, p),
            flac: info(Tool::Flac, f),
            cloudflared: info(Tool::Cloudflared, false),
        };
        assert!(r(true, true).can_rip());
        assert!(!r(true, false).can_rip());
        assert!(!r(false, true).can_rip());
    }

    #[test]
    fn install_hints_are_brew_commands() {
        assert_eq!(
            Tool::CdParanoia.install_hint(),
            "brew install libcdio-paranoia"
        );
        assert_eq!(Tool::Flac.install_hint(), "brew install flac");
        assert_eq!(Tool::Cloudflared.install_hint(), "brew install cloudflared");
    }
}
