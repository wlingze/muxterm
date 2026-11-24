//! 设置页下拉选择的状态机（纯数据，不碰 gpui）。
//!
//! 用户报障（截图 2 / 3）：设置里的下拉框以前是「点一下循环到下一个值」，
//! 字体只能手打、主题看不到可选项。现在每个下拉都是一张列表：
//! - 打开时记住触发点（窗口坐标）+ 宽度，渲染层据此弹面板；
//! - 字体列表可搜索、等宽字体排在前面；
//! - 键盘上下移动高亮、回车选中、Esc 关闭；搜索词只在字体面板里生效。
//!
//! 这里只回答「现在该显示哪些项、高亮哪一项、选中哪个值」，真正写草稿
//! 由 `state::settings` 完成。

/// 下拉内容从哪来（决定是否显示搜索框与分组标题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSource {
    /// manifest 的 `options`（主题、标签栏位置、语言、预设…）。
    Enum,
    /// 系统字体家族（等宽优先）。
    Font,
}

/// 一条可选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuOption {
    /// 写回草稿的值。
    pub value: String,
    /// 列表里显示的名字。
    pub label: String,
    /// 右侧补充说明（例如主题的 Light / Dark、字体的 Monospace）。
    pub detail: String,
    /// 字体项：是否等宽（列表按它分组）。
    pub monospace: bool,
    /// 是否已经在用（列表里打勾）。
    pub selected: bool,
}

/// 一张打开着的下拉面板。
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsMenu {
    /// 字段路径（`/theme/name`、`/font/family`…）。
    pub path: String,
    pub source: MenuSource,
    pub options: Vec<MenuOption>,
    /// 字体面板的搜索词；其余面板恒为空。
    pub query: String,
    /// 高亮项在 `options` 里的下标（不是过滤后的下标）。
    pub highlight: usize,
    /// 面板左上角的窗口坐标（触发控件左下角，面板再向下偏移）。
    pub anchor: (f32, f32),
    /// 面板宽度：跟随触发控件，字体面板更宽。
    pub width: f32,
    /// 是否显示搜索框。
    pub searchable: bool,
}

impl SettingsMenu {
    /// manifest 枚举字段：选项文案由 `option_label` 决定。
    pub fn enum_field(
        path: &str,
        options: Vec<(String, String)>,
        current: Option<&str>,
        anchor: (f32, f32),
        width: f32,
    ) -> Self {
        let options: Vec<MenuOption> = options
            .into_iter()
            .map(|(value, label)| MenuOption {
                selected: current == Some(value.as_str()),
                value,
                label,
                detail: String::new(),
                monospace: false,
            })
            .collect();
        let highlight = options
            .iter()
            .position(|option| option.selected)
            .unwrap_or(0);
        Self {
            path: path.to_string(),
            source: MenuSource::Enum,
            options,
            query: String::new(),
            highlight,
            anchor,
            width,
            searchable: false,
        }
    }

    /// 字体字段：`(family, monospace)` 列表，等宽优先 + 字母序。
    pub fn fonts(
        path: &str,
        families: &[(String, bool)],
        current: Option<&str>,
        anchor: (f32, f32),
        width: f32,
    ) -> Self {
        let mut entries: Vec<(String, bool)> = families.to_vec();
        entries.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
        });
        let options: Vec<MenuOption> = entries
            .into_iter()
            .map(|(family, monospace)| MenuOption {
                selected: current == Some(family.as_str()),
                label: family.clone(),
                detail: if monospace {
                    "Monospace".to_string()
                } else {
                    String::new()
                },
                monospace,
                value: family,
            })
            .collect();
        let highlight = options
            .iter()
            .position(|option| option.selected)
            .unwrap_or(0);
        Self {
            path: path.to_string(),
            source: MenuSource::Font,
            options,
            query: String::new(),
            highlight,
            anchor,
            width,
            searchable: true,
        }
    }

    /// 过滤后的选项下标（保持原顺序）。
    pub fn indices(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        self.options
            .iter()
            .enumerate()
            .filter(|(_, option)| {
                query.is_empty()
                    || option.label.to_lowercase().contains(&query)
                    || option.value.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// 高亮项。高亮落在被过滤掉的项上时回退到第一个可见项。
    pub fn highlighted(&self) -> Option<&MenuOption> {
        let indices = self.indices();
        let index = if indices.contains(&self.highlight) {
            self.highlight
        } else {
            *indices.first()?
        };
        self.options.get(index)
    }

    /// 上下移动高亮：在过滤后的列表里走，到头夹住。
    pub fn move_highlight(&mut self, delta: i32) {
        let indices = self.indices();
        if indices.is_empty() {
            return;
        }
        let current = indices
            .iter()
            .position(|index| *index == self.highlight)
            .unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, indices.len() as i32 - 1) as usize;
        self.highlight = indices[next];
    }

    /// 输入搜索词（只对字体面板生效）。
    pub fn type_text(&mut self, text: &str) {
        if !self.searchable {
            return;
        }
        self.query.push_str(text);
        self.highlight = self.indices().first().copied().unwrap_or(0);
    }

    pub fn backspace(&mut self) {
        if !self.searchable {
            return;
        }
        self.query.pop();
        self.highlight = self.indices().first().copied().unwrap_or(0);
    }

    /// 清空搜索词（点击 × 时用）。
    pub fn clear_query(&mut self) {
        self.query.clear();
        self.highlight = self.indices().first().copied().unwrap_or(0);
    }

    /// 当前高亮的值：回车时写回草稿。
    pub fn highlighted_value(&self) -> Option<String> {
        self.highlighted().map(|option| option.value.clone())
    }

    /// 「等宽字体」分组的第一个可见下标，列表渲染用它插分隔标题。
    pub fn first_monospace(&self) -> Option<usize> {
        self.indices().into_iter().find(|index| {
            self.options
                .get(*index)
                .is_some_and(|option| option.monospace)
        })
    }

    /// 「其他字体」分组的第一个可见下标。
    pub fn first_other(&self) -> Option<usize> {
        self.indices().into_iter().find(|index| {
            self.options
                .get(*index)
                .is_some_and(|option| !option.monospace)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fonts() -> Vec<(String, bool)> {
        vec![
            ("Zed Mono".into(), false),
            ("Menlo".into(), true),
            ("SF Pro".into(), false),
            ("JetBrains Mono".into(), true),
        ]
    }

    #[test]
    fn font_list_puts_monospace_first_and_ticks_the_current_value() {
        let menu = SettingsMenu::fonts(
            "/font/family",
            &fonts(),
            Some("SF Pro"),
            (10.0, 20.0),
            280.0,
        );
        let labels: Vec<&str> = menu
            .indices()
            .into_iter()
            .map(|index| menu.options[index].label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec!["JetBrains Mono", "Menlo", "SF Pro", "Zed Mono"]
        );
        assert_eq!(menu.highlighted_value().as_deref(), Some("SF Pro"));
        assert_eq!(menu.width, 280.0);
        assert!(menu.searchable);
    }

    #[test]
    fn typing_filters_and_highlights_the_first_match() {
        let mut menu = SettingsMenu::fonts("/font/family", &fonts(), None, (0.0, 0.0), 260.0);
        menu.type_text("mono");
        let labels: Vec<String> = menu
            .indices()
            .into_iter()
            .map(|index| menu.options[index].label.clone())
            .collect();
        assert_eq!(labels, vec!["JetBrains Mono", "Zed Mono"]);
        assert_eq!(menu.highlighted_value().as_deref(), Some("JetBrains Mono"));
        menu.backspace();
        menu.backspace();
        menu.backspace();
        menu.backspace();
        assert_eq!(menu.query, "");
        assert_eq!(menu.indices().len(), 4);
    }

    #[test]
    fn keyboard_navigation_stops_at_the_ends() {
        let mut menu = SettingsMenu::enum_field(
            "/theme/name",
            vec![
                ("system".into(), "Follow system".into()),
                ("white".into(), "Light".into()),
                ("black".into(), "Dark".into()),
            ],
            Some("system"),
            (0.0, 0.0),
            200.0,
        );
        menu.move_highlight(-1);
        assert_eq!(menu.highlighted_value().as_deref(), Some("system"));
        menu.move_highlight(1);
        assert_eq!(menu.highlighted_value().as_deref(), Some("white"));
        menu.move_highlight(5);
        assert_eq!(menu.highlighted_value().as_deref(), Some("black"));
    }

    #[test]
    fn groups_only_report_indices_that_are_visible() {
        let mut menu = SettingsMenu::fonts("/font/family", &fonts(), None, (0.0, 0.0), 260.0);
        menu.type_text("e");
        let first_mono = menu.first_monospace().unwrap();
        let first_other = menu.first_other().unwrap();
        assert!(menu.options[first_mono].monospace);
        assert!(!menu.options[first_other].monospace);
    }
}
