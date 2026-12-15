use std::path::Path;

// Cargo 1.100 把构建脚本输出和测试程序放到 build/<包名>/<哈希>/out；不再按固定层数回退。
// shortcut: 默认构建目录与产物目录共用根目录，分开设置 build-dir 时需单独传入产物路径。
pub fn profile(path: &Path) -> &Path {
    path.ancestors()
        .find(|dir| dir.ends_with("build"))
        .and_then(Path::parent)
        .expect("Cargo 在 <profile>/build 下生成中间产物")
}
