//! script-opts 解析。
//!
//! 配置入口（符合 mpv script-opts 惯例）：
//! 1. `~/.config/mpv/script-opts/launcher_entry.conf`（默认值兜底）
//! 2. mpv 命令行 `--script-opts=launcher_entry-desktop=xxx.desktop`（优先级更高）
//!
//! 可用键：`desktop` —— 上报给 launcher 的 desktop 文件名，默认 `mpv.desktop`。

use std::collections::HashMap;
use std::path::PathBuf;

pub const DEFAULT_DESKTOP: &str = "mpv.desktop";
pub const SCRIPT_NAME: &str = "launcher_entry";
pub const CONF_REL_PATH: &str = "script-opts/launcher_entry.conf";
pub const SCRIPT_OPTS_PREFIX: &str = "launcher_entry-";

#[derive(Debug, Clone, PartialEq)]
pub struct Opts {
    pub desktop: String,
}

/// 解析配置。`config_dir` 来自 mpv 的 config-dir 属性；`script_opts_prop`
/// 来自 mpv 的 `options/script-opts` 属性字符串（形如 "k=v,k2=v2"）。
pub fn load(config_dir: Option<&str>, script_opts_prop: Option<&str>) -> Opts {
    let mut desktop: Option<String> = None;

    // 1) script-opts 目录下的 conf 文件
    let conf_path = match config_dir {
        Some(dir) if !dir.trim().is_empty() => Some(PathBuf::from(dir).join(CONF_REL_PATH)),
        _ => std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".config/mpv").join(CONF_REL_PATH)),
    };
    if let Some(p) = conf_path {
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Some(v) = parse_conf(&text).get("desktop") {
                desktop = Some(v.clone());
            }
        }
    }

    // 2) --script-opts 覆盖（与 mpv 惯例一致：命令行优先）
    if let Some(s) = script_opts_prop {
        let want = format!("{}desktop", SCRIPT_OPTS_PREFIX);
        for pair in s.split(',') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.trim() == want {
                    let v = v.trim();
                    if !v.is_empty() {
                        desktop = Some(v.to_string());
                    }
                }
            }
        }
    }

    Opts {
        desktop: desktop.unwrap_or_else(|| DEFAULT_DESKTOP.to_string()),
    }
}

/// 解析 conf 文件文本：`key=value` 行，`#` 注释，忽略空行。
pub fn parse_conf(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let o = load(None, None);
        assert_eq!(o.desktop, "mpv.desktop");
    }

    #[test]
    fn conf_file_wins_over_default() {
        let dir = std::env::temp_dir().join(format!("le-opt-test-{}", std::process::id()));
        let sub = dir.join("script-opts");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("launcher_entry.conf"), "# comment\nvideo.desktop=ignore\n desktop = my.desktop\n").unwrap();
        let o = load(Some(dir.to_str().unwrap()), None);
        assert_eq!(o.desktop, "my.desktop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_opts_property_wins_over_conf() {
        let dir = std::env::temp_dir().join(format!("le-opt-test2-{}", std::process::id()));
        let sub = dir.join("script-opts");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("launcher_entry.conf"), "desktop=file.desktop\n").unwrap();
        let o = load(Some(dir.to_str().unwrap()), Some("other-key=1, launcher_entry-desktop=cli.desktop"));
        assert_eq!(o.desktop, "cli.desktop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
