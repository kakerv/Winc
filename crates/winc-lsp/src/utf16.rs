//! 编辑器的 `char` 偏移与 LSP 的 UTF-16 行列之间的转换。
//!
//! LSP 的 `Position { line, character }` 中 `character` 是从行首起的 **UTF-16 码元**偏移，
//! 不是字节偏移，也不是 Unicode 标量值个数。含中文、Emoji 的行上三者各不相同：`😀` 是 1 个
//! 字符、4 个字节、2 个 UTF-16 码元。一律经 `ropey` 的 UTF-16 索引换算，不做手写的位运算。

use ropey::Rope;

/// 把 `char` 偏移（从 0 起）转换为 LSP 的（行，UTF-16 列），都从 0 起。
///
/// 偏移超出文档时夹取到文档末尾。
pub fn offset_to_position(rope: &Rope, offset: usize) -> (usize, usize) {
    let offset = offset.min(rope.len_chars());
    let line = rope.char_to_line(offset);
    let line_start = rope.char_to_utf16_cu(rope.line_to_char(line));
    (line, rope.char_to_utf16_cu(offset) - line_start)
}

/// 把 LSP 的（行，UTF-16 列）转换为 `char` 偏移。
///
/// 行、列超出文档或落在字符中间时夹取到最近的有效位置（行末或文档末尾）：
/// 服务器的位置偶尔越界，不能因此 panic。
pub fn position_to_offset(rope: &Rope, line: usize, character: usize) -> usize {
    if line >= rope.len_lines() {
        return rope.len_chars();
    }
    let line_start = rope.char_to_utf16_cu(rope.line_to_char(line));
    // 列夹取到行的内容末尾（不含换行符）：越界的位置指向行末。
    let line_end = rope.char_to_utf16_cu(line_content_end(rope, line));
    let utf16 = (line_start + character).min(line_end);
    let char = rope.utf16_cu_to_char(utf16);
    // 列落在某个字符（代理对）的中间时 `utf16_cu_to_char` 会进位到下一个字符；夹取到行末即可。
    char.min(rope.len_chars())
}

/// 返回第 `line` 行内容的末尾（`char` 偏移，不含换行符）。
fn line_content_end(rope: &Rope, line: usize) -> usize {
    let start = rope.line_to_char(line);
    let mut end = if line + 1 < rope.len_lines() {
        rope.line_to_char(line + 1)
    } else {
        rope.len_chars()
    };
    while end > start && matches!(rope.char(end - 1), '\n' | '\r') {
        end -= 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_positions() {
        let rope = Rope::from_str("abc\ndefg\n");
        assert_eq!(offset_to_position(&rope, 0), (0, 0));
        assert_eq!(offset_to_position(&rope, 2), (0, 2));
        assert_eq!(offset_to_position(&rope, 4), (1, 0));
        assert_eq!(offset_to_position(&rope, 7), (1, 3));
        assert_eq!(position_to_offset(&rope, 1, 2), 6);
    }

    #[test]
    fn chinese_characters_are_one_utf16_unit() {
        // 「中文」各占 1 个 UTF-16 码元，但都是 3 字节。
        let rope = Rope::from_str("中文x\n短\n");
        assert_eq!(offset_to_position(&rope, 1), (0, 1));
        assert_eq!(offset_to_position(&rope, 2), (0, 2));
        assert_eq!(position_to_offset(&rope, 0, 2), 2);
        // 第二行「短」之后。
        assert_eq!(offset_to_position(&rope, 5), (1, 1));
    }

    #[test]
    fn emoji_is_one_char_but_two_utf16_units() {
        // 😀 占 1 个字符、2 个 UTF-16 码元。
        let rope = Rope::from_str("a😀b\n");
        assert_eq!(offset_to_position(&rope, 0), (0, 0));
        assert_eq!(offset_to_position(&rope, 1), (0, 1));
        assert_eq!(offset_to_position(&rope, 2), (0, 3));
        assert_eq!(offset_to_position(&rope, 3), (0, 4));
        assert_eq!(position_to_offset(&rope, 0, 3), 2);
        // 落在代理对中间时夹取。
        assert_eq!(position_to_offset(&rope, 0, 2), 1);
    }

    #[test]
    fn positions_past_the_end_are_clamped() {
        let rope = Rope::from_str("ab\ncd");
        assert_eq!(offset_to_position(&rope, 999), (1, 2));
        assert_eq!(position_to_offset(&rope, 99, 0), 5);
        assert_eq!(position_to_offset(&rope, 0, 99), 2);
        assert_eq!(position_to_offset(&rope, 1, 99), 5);
    }

    #[test]
    fn crlf_lines_do_not_drift() {
        // 行尾的 `\r\n` 各占 1 个字符、1 个 UTF-16 码元；第二行的列从 \n 之后算起。
        let rope = Rope::from_str("ab\r\ncd\r\n");
        assert_eq!(offset_to_position(&rope, 3), (0, 3));
        assert_eq!(offset_to_position(&rope, 4), (1, 0));
        assert_eq!(position_to_offset(&rope, 1, 2), 6);
    }
}
