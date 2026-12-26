//! 静态审计：挂载实现里不允许出现「把文件内容写本地磁盘」的代码路径
//!
//! 这是零磁盘文件缓存的回归护栏。它不能证明运行时绝对不落盘（操作系统、杀软、
//! 第三方程序的行为不受我们控制），仅用于检测本 crate 源码里已知的写文件、
//! 临时文件、SQLite 内容缓存、.part 等调用模式，不做跨函数数据流分析。
//!
//! 两个适配器也参与审计，只精确识别创建 FUSE 挂载目录与记录 WinFsp 设备目标的现有操作。

use std::path::Path;

/// 被禁止的源码片段：出现即视为「可能在写文件内容」
const FORBIDDEN: &[(&str, &str)] = &[
    ("File::create", "创建/截断本地文件"),
    ("File::options", "创建可配置的本地文件句柄"),
    ("OpenOptions", "打开可写文件句柄"),
    ("std::fs::write", "写文件内容"),
    (
        "std::fs::File",
        "直接操作本地文件（应改用不落盘的内存路径）",
    ),
    ("tempfile", "临时文件缓存"),
    ("NamedTempFile", "临时文件缓存"),
    ("TemporaryDirectory", "临时目录缓存"),
    (".part", "断点续传分片文件"),
    ("rusqlite", "SQLite 内容缓存"),
    ("write_all(", "可能的落盘写入"),
    ("create_dir_all(", "创建缓存目录"),
];

// 每个已审核的操作只允许出现一次。新增文件、不同路径、不同内容或重复调用都要重新审核。
const MOUNT_METADATA: &[(&str, &str)] = &[
    (
        "src/fuse_linux.rs",
        "std::fs::create_dir_all(dir).map_err(|e| {",
    ),
    ("src/win/netuse.rs", "use std::fs::File;"),
    (
        "src/win/netuse.rs",
        "use std::os::windows::fs::OpenOptionsExt;",
    ),
    ("src/win/netuse.rs", "std::fs::create_dir_all(&dir).ok()?;"),
    ("src/win/netuse.rs", "File::options()"),
    (
        "src/win/netuse.rs",
        "file.write_all(target.as_bytes()).ok()?;",
    ),
];

fn sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut remaining = vec![root.join("src")];
    let mut files = Vec::new();
    while let Some(directory) = remaining.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                remaining.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push((name, std::fs::read_to_string(path).unwrap()));
            }
        }
    }
    files
}

#[test]
fn crate_sources_never_write_file_contents_to_disk() {
    let mut hits: Vec<String> = Vec::new();
    let mut metadata = MOUNT_METADATA.to_vec();
    for (name, text) in sources() {
        let code = production_code(&text);
        for line in code.lines().map(str::trim) {
            if let Some(i) = metadata
                .iter()
                .position(|item| *item == (name.as_str(), line))
            {
                metadata.swap_remove(i);
                continue;
            }
            for (needle, why) in FORBIDDEN {
                if line.contains(needle) {
                    hits.push(format!("{name}: 出现 {needle:?}（{why}）"));
                }
            }
        }
    }
    assert!(
        metadata.is_empty(),
        "挂载状态记录实现已变化，请审核 {metadata:?}"
    );
    assert!(
        hits.is_empty(),
        "零磁盘文件缓存的审计失败：\n{}",
        hits.join("\n")
    );
}

/// 去掉注释与测试模块后再审计
///
/// 两个必要动作：
/// * 文档注释里会**描述**被禁止的东西（例如"没有 .part 缓存"），不该算命中；
/// * 测试模块里会往 mock TCP 连接 write_all、读临时目录，那不是产品路径。
///
/// 只跳过本项目约定的顶层测试模块。按 rustfmt 格式，最外层右花括号独占一行
/// 且没有缩进。测试项之后仍可能有生产代码，字符串内的 // 也不能截断整行。
fn production_code(src: &str) -> String {
    let mut code = String::new();
    let mut lines = src.lines().peekable();
    while let Some(line) = lines.next() {
        if line == "#[cfg(test)]" && lines.peek() == Some(&"mod tests {") {
            assert!(
                lines.any(|s| s == "}"),
                "无法识别测试模块的结尾，请检查审计范围"
            );
        } else if !line.trim_start().starts_with("//") {
            code.push_str(line);
            code.push('\n');
        }
    }
    code
}

#[test]
fn audit_resumes_after_test_items_and_keeps_calls_after_urls() {
    let code = production_code(
        r#"
// File::create("documentation")
#[cfg(test)]
use std::io::Write;
fn persist() {
    std::fs::write("data", bytes);
}
#[cfg(test)]
mod tests {
    fn fixture() {
        socket.write_all(bytes);
    }
}
fn save() {
    save_url("https://example.invalid/", File::create("cache"));
}
"#,
    );
    assert!(code.contains("File::create(\"cache\")"));
    assert!(code.contains("std::fs::write("));
    assert!(!code.contains("documentation"));
    assert!(!code.contains("socket.write_all("));
}

#[test]
fn audit_list_is_not_empty() {
    // 护栏自身也要有护栏：如果哪天审计清单被删空，这个测试会失败
    let files = sources();
    assert!(files.len() >= 14, "审计源文件清单过短");
    for name in ["src/reader.rs", "src/win/mod.rs", "src/fuse_linux.rs"] {
        assert!(files.iter().any(|(path, _)| path == name), "漏扫 {name}");
    }
    assert!(!FORBIDDEN.is_empty());
}
