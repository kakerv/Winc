//! 本地路径与 `file://` URI 的互转。
//!
//! LSP 的消息里用 URI 指代文档。Windows 盘符写成 `file:///C:/…`；路径中的空格、中文等
//! 按百分号编码。WSL、远端主机上的虚拟路径没有对应的本地文件，调用方据此跳过语言服务器。

use std::path::{Path, PathBuf};

/// 把本地路径转为 `file://` URI；不是本地绝对路径时返回 `None`。
pub fn path_to_uri(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    // Windows 的盘符路径（`C:\src\a.rs`）按 `/C:/src/a.rs` 编码。
    let (prefix, rest) = match path.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => {
            let rest = path[2..].replace('\\', "/");
            (
                format!("/{}:", char::from(*drive).to_ascii_uppercase()),
                rest,
            )
        }
        _ if path.starts_with('/') => (String::new(), path.to_owned()),
        _ => return None,
    };
    let mut uri = String::from("file://");
    uri.push_str(&encode(&prefix));
    uri.push_str(&encode(&rest));
    Some(uri)
}

/// 把 `file://` URI 转回本地路径；不是本机的 `file` URI 时返回 `None`。
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = decode(rest);
    // Windows：`/C:/src` → `C:/src`。
    let bytes = decoded.as_bytes();
    if let [b'/', drive, b':', ..] = bytes
        && drive.is_ascii_alphabetic()
    {
        return Some(PathBuf::from(decoded[1..].replace('/', "\\")));
    }
    Some(PathBuf::from(decoded))
}

/// 百分号编码：保留 URL 路径中无需转义的字符，其余（含非 ASCII 的各个 UTF-8 字节）按
/// `%XX` 编码。
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 百分号解码；无法理解的 `%` 按字面保留。
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 一位十六进制数字的值。
fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_spaces_and_non_ascii() {
        #[cfg(unix)]
        {
            let uri = path_to_uri(Path::new("/home/用户/my code/a.rs")).unwrap();
            assert_eq!(uri, "file:///home/%E7%94%A8%E6%88%B7/my%20code/a.rs");
            assert_eq!(
                uri_to_path(&uri).unwrap(),
                PathBuf::from("/home/用户/my code/a.rs")
            );
        }
    }

    #[test]
    fn windows_drive_paths() {
        let uri = path_to_uri(Path::new(r"C:\src\a b.rs")).unwrap();
        assert_eq!(uri, "file:///C:/src/a%20b.rs");
        // 在 Unix 上不还原反斜杠，仅验证不 panic、路径形状正确。
        let path = uri_to_path(&uri).unwrap();
        assert!(path.to_string_lossy().contains("C:"));
    }

    #[test]
    fn rejects_relative_and_foreign_uris() {
        assert!(path_to_uri(Path::new("a.rs")).is_none());
        assert!(uri_to_path("untitled:Untitled-1").is_none());
        assert!(uri_to_path("vscode-remote://ssh/a.rs").is_none());
    }
}
