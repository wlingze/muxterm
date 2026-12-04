//! 平台 → 发布资产 key、文件名与安装形态的映射。
//!
//! 清单里的 key 由发布流程写死（见 `.github/workflows/release.yml`），
//! 这里只做「当前运行平台应该拿哪一个」的纯函数映射，便于单元测试。
//!
//! 资产命名有两代：
//! - 2.x 起：`muxterm-<platform>-<arch>[-<version>].<ext>`
//! - 1.x Linux：`muxterm-gtk-linux-x86_64[...]`（历史包，仍可安装）
//!
//! 选择顺序固定为「带版本号的正式名 → 稳定名 → 历史名」，避免同一发布里
//! 同时存在多个文件时装错架构或装到别的平台。

/// 已知的发布资产 key。
pub const MACOS_ARM64: &str = "macos-arm64";
pub const MACOS_X86_64: &str = "macos-x86_64";
pub const LINUX_GUI_X86_64: &str = "linux-gui-x86_64";
pub const WINDOWS_X86_64: &str = "windows-x86_64";

/// 一个平台的资产命名与安装形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetSpec {
    /// 与 `latest.json` / GitHub API 共用的 key。
    pub key: &'static str,
    /// 给用户看的平台名，用于错误文案。
    pub label: &'static str,
    /// 资产文件名前缀（不含版本号和后缀）。
    pub prefix: &'static str,
    /// 归档后缀，例如 `tar.gz`、`dmg`、`zip`。
    pub extension: &'static str,
    /// 历史发布用过的前缀；为空表示没有历史命名。
    pub legacy_prefixes: &'static [&'static str],
}

pub const MACOS_ARM64_SPEC: AssetSpec = AssetSpec {
    key: MACOS_ARM64,
    label: "macOS arm64",
    prefix: "muxterm-macos-arm64",
    extension: "dmg",
    legacy_prefixes: &[],
};

pub const MACOS_X86_64_SPEC: AssetSpec = AssetSpec {
    key: MACOS_X86_64,
    label: "macOS x86_64",
    prefix: "muxterm-macos-x86_64",
    extension: "dmg",
    legacy_prefixes: &[],
};

pub const LINUX_GUI_X86_64_SPEC: AssetSpec = AssetSpec {
    key: LINUX_GUI_X86_64,
    label: "Linux x86_64",
    prefix: "muxterm-linux-x86_64",
    extension: "tar.gz",
    legacy_prefixes: &["muxterm-gtk-linux-x86_64"],
};

pub const WINDOWS_X86_64_SPEC: AssetSpec = AssetSpec {
    key: WINDOWS_X86_64,
    label: "Windows x86_64",
    prefix: "muxterm-windows-x86_64",
    extension: "zip",
    legacy_prefixes: &[],
};

/// 所有正式支持的桌面平台。
pub const ALL: &[AssetSpec] = &[
    MACOS_ARM64_SPEC,
    MACOS_X86_64_SPEC,
    LINUX_GUI_X86_64_SPEC,
    WINDOWS_X86_64_SPEC,
];

/// 把 (os, arch) 映射为资产 key；无法映射时返回 `None`。
///
/// 只映射确实有发布产物的组合。Linux ARM、Windows ARM 等当前没有产物，
/// 返回 `None` 让 UI 显示「当前平台暂无更新包」，而不是下载错包。
pub fn asset_key(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some(MACOS_ARM64),
        ("macos", "x86_64") => Some(MACOS_X86_64),
        ("linux", "x86_64") => Some(LINUX_GUI_X86_64),
        ("windows", "x86_64") => Some(WINDOWS_X86_64),
        _ => None,
    }
}

/// 当前编译目标的资产 key。
pub fn current_asset_key() -> Option<&'static str> {
    asset_key(std::env::consts::OS, std::env::consts::ARCH)
}

/// 按 key 找平台描述。
pub fn spec_for_key(key: &str) -> Option<&'static AssetSpec> {
    ALL.iter().find(|spec| spec.key == key)
}

/// 当前平台的资产描述。
pub fn current_spec() -> Option<&'static AssetSpec> {
    spec_for_key(current_asset_key()?)
}

/// 安装目录里的可执行文件名。
///
/// Linux/macOS 是 `muxterm`；Windows 必须带 `.exe`，否则替换后无法启动。
pub fn executable_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "muxterm.exe"
    } else {
        "muxterm"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_assets_map_to_their_platforms() {
        assert_eq!(asset_key("macos", "aarch64"), Some(MACOS_ARM64));
        assert_eq!(asset_key("macos", "x86_64"), Some(MACOS_X86_64));
        assert_eq!(asset_key("linux", "x86_64"), Some(LINUX_GUI_X86_64));
        assert_eq!(asset_key("windows", "x86_64"), Some(WINDOWS_X86_64));
    }

    #[test]
    fn every_supported_platform_has_a_spec() {
        for key in [MACOS_ARM64, MACOS_X86_64, LINUX_GUI_X86_64, WINDOWS_X86_64] {
            let spec = spec_for_key(key).expect("正式平台必须有描述");
            assert_eq!(spec.key, key);
            assert!(!spec.label.is_empty());
            assert!(!spec.prefix.is_empty());
            assert!(!spec.extension.is_empty());
        }
    }

    #[test]
    fn unsupported_platforms_have_no_asset() {
        assert_eq!(asset_key("linux", "aarch64"), None);
        assert_eq!(asset_key("windows", "aarch64"), None);
        assert_eq!(asset_key("freebsd", "x86_64"), None);
    }

    #[test]
    fn asset_specs_match_the_release_workflow() {
        assert_eq!(MACOS_ARM64_SPEC.prefix, "muxterm-macos-arm64");
        assert_eq!(MACOS_X86_64_SPEC.prefix, "muxterm-macos-x86_64");
        assert_eq!(LINUX_GUI_X86_64_SPEC.prefix, "muxterm-linux-x86_64");
        assert_eq!(WINDOWS_X86_64_SPEC.prefix, "muxterm-windows-x86_64");
    }
}
