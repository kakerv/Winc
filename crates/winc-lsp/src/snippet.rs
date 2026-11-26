//! 代码片段（Snippet）占位符的剥离。
//!
//! 服务器返回 `insertTextFormat: 2` 的补全项时，文字中带有 `$1`、`${1:参数}`、`$0` 这类
//! 占位符。不完整的片段支持会很别扭，但把占位符原样写进用户代码更糟：这里把占位符剥掉，
//! `${1:默认值}` 保留默认值，其余替换为空。

/// 剥掉 `text` 中的代码片段占位符，返回可以直接插入的纯文本。
///
/// 支持的写法：`$1`、`${1}`、`${1:默认值}`、`${1|甲,乙|}`（取第一项）、`$0`、`$变量名`、
/// `${变量名:默认值}`；反斜杠转义（`\$`、`\}`、`\\`）按字面保留转义后的字符。
/// 无法理解的 `$` 按字面保留。
pub fn strip(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() && matches!(chars[i + 1], '$' | '}' | '\\') => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '$' => match placeholder(&chars, i) {
                Some((value, next)) => {
                    out.push_str(&value);
                    i = next;
                }
                None => {
                    out.push('$');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// 尝试解析 `chars[i]`（一个 `$`）开始的占位符，返回（替换成的文字，占位符之后的位置）。
fn placeholder(chars: &[char], i: usize) -> Option<(String, usize)> {
    debug_assert_eq!(chars[i], '$');
    match chars.get(i + 1)? {
        // `$1`、`$0`
        '0'..='9' => {
            let mut j = i + 1;
            while chars.get(j).is_some_and(char::is_ascii_digit) {
                j += 1;
            }
            Some((String::new(), j))
        }
        // 变量名（`$TM_FILENAME`、`$name`）
        c if c.is_alphanumeric() || *c == '_' => {
            let mut j = i + 1;
            while chars
                .get(j)
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
            {
                j += 1;
            }
            Some((String::new(), j))
        }
        '{' => braced(chars, i),
        _ => None,
    }
}

/// 解析 `${…}` 形式的占位符。
fn braced(chars: &[char], i: usize) -> Option<(String, usize)> {
    // 跳过 `${`。
    let mut j = i + 2;
    // 编号或变量名。
    let start = j;
    while chars
        .get(j)
        .is_some_and(|c| c.is_alphanumeric() || *c == '_')
    {
        j += 1;
    }
    match chars.get(j)? {
        // `${}`、`${|甲,乙|}`：没有编号。
        '}' if j == start => Some((String::new(), j + 1)),
        '|' => choices(chars, j),
        _ if j == start => None,
        // `${1}`、`${变量名}`
        '}' => Some((String::new(), j + 1)),
        // `${1:默认值}`：默认值中可以再有占位符，递归剥离。
        ':' => {
            let inner_start = j + 1;
            let inner_end = matching_brace(chars, inner_start)?;
            let inner: String = chars[inner_start..inner_end].iter().collect();
            Some((strip(&inner), inner_end + 1))
        }
        _ => None,
    }
}

/// 解析 `${1|甲,乙|}` 的选项部分，`pipe` 是第一个 `|` 的下标；取第一项。
fn choices(chars: &[char], pipe: usize) -> Option<(String, usize)> {
    let inner_start = pipe + 1;
    let mut k = inner_start;
    let mut escaped = false;
    while k < chars.len() {
        match chars[k] {
            '\\' if !escaped => escaped = true,
            ',' | '|' if !escaped => {
                let choice: String = chars[inner_start..k].iter().collect();
                let end = after_choices(chars, k)?;
                return Some((strip(&choice), end));
            }
            // `${1|}`：没有选项，按空处理。
            '}' if !escaped => return Some((String::new(), k + 1)),
            _ => escaped = false,
        }
        k += 1;
    }
    None
}

/// 从 `k`（`,` 或 `|`）找到 `${…|…|}` 结尾的 `|}`，返回 `}` 之后的位置。
fn after_choices(chars: &[char], k: usize) -> Option<usize> {
    let mut l = k;
    let mut escaped = false;
    while l < chars.len() {
        match chars[l] {
            '\\' if !escaped => {
                escaped = true;
                l += 1;
            }
            '|' if !escaped => {
                return (chars.get(l + 1) == Some(&'}')).then_some(l + 2);
            }
            _ => {
                escaped = false;
                l += 1;
            }
        }
    }
    None
}

/// 从 `from` 起找 `}`（跳过反斜杠转义的），返回它的下标。
///
/// `${…}` 可以嵌套（`${1:默认${2:值}}`），按花括号配对计数。
fn matching_brace(chars: &[char], from: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut k = from;
    let mut escaped = false;
    while k < chars.len() {
        match chars[k] {
            '\\' if !escaped => escaped = true,
            '{' if !escaped => depth += 1,
            '}' if !escaped => {
                if depth == 0 {
                    return Some(k);
                }
                depth -= 1;
            }
            _ => escaped = false,
        }
        k += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::strip;

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(strip("println!"), "println!");
        assert_eq!(strip("a $ b"), "a $ b");
        assert_eq!(strip("$ "), "$ ");
    }

    #[test]
    fn strips_numbered_placeholders() {
        assert_eq!(strip("foo($1, $2)$0"), "foo(, )");
        assert_eq!(strip("${1}"), "");
    }

    #[test]
    fn keeps_default_values() {
        assert_eq!(strip("println!(${1:format})"), "println!(format)");
        assert_eq!(strip("fn(${1:x}, ${2:y})"), "fn(x, y)");
        // 嵌套。
        assert_eq!(strip("a${1:b${2:c}}"), "abc");
    }

    #[test]
    fn choices_take_the_first_option() {
        assert_eq!(strip("${1|foo,bar|}"), "foo");
        assert_eq!(strip("${1|}"), "");
    }

    #[test]
    fn escapes_are_literal() {
        assert_eq!(strip(r"\$1"), "$1");
        assert_eq!(strip(r"a\\b"), r"a\b");
    }

    #[test]
    fn malformed_placeholders_are_kept() {
        // 没有编号的 `${}` 按空处理；其余无法理解的按字面保留。
        assert_eq!(strip("${}"), "");
        assert_eq!(strip("${1:"), "${1:");
        assert_eq!(strip("$"), "$");
    }
}
