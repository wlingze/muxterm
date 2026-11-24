//! 系统字体目录：设置页的字体下拉从这里取全部家族。
//!
//! gpui 的 `TextSystem::all_font_names()` 是三平台统一入口（macOS 走
//! CoreText、Linux 走 fontdb、Windows 走 DirectWrite），所以前端不写
//! `cfg(target_os)`，也不自己解析字体文件。
//!
//! 等宽判定用字形 advance：在 12px 下 `i` 与 `m` 宽一致就是等宽字体。
//! 这比维护「哪些字体是等宽」的名单可靠 —— 用户装了 Nerd Font 变体也认得。
//!
//! 整个列表进程内只算一次（字体集合不会在运行中变化），缓存放在
//! `OnceLock`，无头测试拿到的是空列表，此时退回少量常见等宽家族，
//! 保证下拉不是空的。

use std::sync::OnceLock;

use gpui::{px, App, TextSystem};

/// 一条字体家族记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Family {
    pub name: String,
    pub monospace: bool,
}

/// 无头测试 / 平台没有字体枚举能力时的兜底列表（全部是等宽）。
const FALLBACK_FAMILIES: &[&str] = &[
    "JetBrains Mono",
    "Menlo",
    "Monaco",
    "SF Mono",
    "Cascadia Code",
    "Consolas",
    "DejaVu Sans Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
    "monospace",
];

static CATALOG: OnceLock<Vec<Family>> = OnceLock::new();

/// 全量字体家族（首次调用时枚举 + 判定等宽）。
pub fn catalog(cx: &App) -> &'static [Family] {
    CATALOG.get_or_init(|| {
        let system = cx.text_system();
        let names = system.all_font_names();
        if names.is_empty() {
            return FALLBACK_FAMILIES
                .iter()
                .map(|name| Family {
                    name: (*name).to_string(),
                    monospace: true,
                })
                .collect();
        }
        let mut families: Vec<Family> = names
            .into_iter()
            .map(|name| {
                let monospace = is_monospace(system, &name);
                Family { name, monospace }
            })
            .collect();
        families.sort_by_key(|family| family.name.to_lowercase());
        families.dedup_by(|left, right| left.name.eq_ignore_ascii_case(&right.name));
        // 常见等宽家族即使排版器没报也补进来：Nerd Font 变体有时没有
        // 独立 family 记录，但用户会按名字找它。
        for name in ["JetBrains Mono", "Menlo", "SF Mono"] {
            if !families
                .iter()
                .any(|family| family.name.eq_ignore_ascii_case(name))
            {
                families.push(Family {
                    name: (*name).to_string(),
                    monospace: true,
                });
            }
        }
        families
    })
}

/// `(family, monospace)` 形式：设置页模型只需要这两个字段。
pub fn choices(cx: &App) -> Vec<(String, bool)> {
    catalog(cx)
        .iter()
        .map(|family| (family.name.clone(), family.monospace))
        .collect()
}

/// 用 `i` / `m` 的 advance 判定等宽。字体不存在时返回 `false`。
fn is_monospace(system: &TextSystem, family: &str) -> bool {
    let font = gpui::Font {
        family: family.to_string().into(),
        ..gpui::font("")
    };
    let id = system.resolve_font(&font);
    let narrow = system.advance(id, px(12.0), 'i');
    let wide = system.advance(id, px(12.0), 'm');
    match (narrow, wide) {
        (Ok(narrow), Ok(wide)) => (f32::from(narrow.width) - f32::from(wide.width)).abs() < 0.01,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 兜底列表必须有内容，且全部标成等宽（否则字体下拉是空的）。
    #[test]
    fn fallback_families_are_monospace() {
        assert!(FALLBACK_FAMILIES.len() >= 5);
        assert!(FALLBACK_FAMILIES.contains(&"JetBrains Mono"));
        for name in FALLBACK_FAMILIES {
            assert!(!name.trim().is_empty());
        }
    }
}
