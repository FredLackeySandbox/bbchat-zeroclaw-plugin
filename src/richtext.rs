use serde_json::{json, Value};

/// Convert Markdown / Slack mrkdwn into BotBrain Chat's native RichTextDocument JSON AST.
/// 100% wire-compatible with crates/richtext, bbchat-hermes-plugin, bbchat-openclaw-plugin, and bbchat-mcp.
pub fn markdown_to_richtext(text: &str) -> Value {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks: Vec<Value> = Vec::new();
    let mut i = 0;
    let n = lines.len();

    while i < n {
        let stripped = lines[i].trim();
        if stripped.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block
        if let Some(rest) = stripped.strip_prefix("```") {
            let lang = rest.trim();
            let language = if lang.is_empty() {
                Value::Null
            } else {
                Value::String(lang.to_string())
            };
            let mut code_lines = Vec::new();
            i += 1;
            while i < n && !lines[i].trim().starts_with("```") {
                code_lines.push(lines[i]);
                i += 1;
            }
            if i < n {
                i += 1;
            }
            blocks.push(json!({
                "type": "code_block",
                "language": language,
                "code": code_lines.join("\n"),
            }));
            continue;
        }

        // Blockquote
        if stripped.starts_with('>') {
            let mut inlines = Vec::new();
            let mut first = true;
            while i < n && lines[i].trim().starts_with('>') {
                if !first {
                    inlines.push(json!({ "type": "line_break" }));
                }
                first = false;
                let q = lines[i].trim().strip_prefix('>').unwrap_or("").trim_start();
                inlines.extend(parse_inlines(q));
                i += 1;
            }
            blocks.push(json!({ "type": "quote", "inlines": inlines }));
            continue;
        }

        // Bullet list
        if is_bullet_line(stripped) {
            let mut items = Vec::new();
            while i < n && is_bullet_line(lines[i].trim()) {
                let item_txt = strip_bullet_prefix(lines[i].trim());
                items.push(Value::Array(parse_inlines(item_txt)));
                i += 1;
            }
            blocks.push(json!({ "type": "bullet_list", "items": items }));
            continue;
        }

        // Ordered list
        if let Some((start_num, _)) = parse_ordered_line(stripped) {
            let mut items = Vec::new();
            while i < n {
                if let Some((_, item_txt)) = parse_ordered_line(lines[i].trim()) {
                    items.push(Value::Array(parse_inlines(item_txt)));
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(json!({
                "type": "ordered_list",
                "start": start_num,
                "items": items,
            }));
            continue;
        }

        // Markdown heading -> bold paragraph
        if let Some(heading) = parse_heading_line(stripped) {
            blocks.push(json!({
                "type": "paragraph",
                "inlines": [text_node(heading, true, false, false, false)],
            }));
            i += 1;
            continue;
        }

        // Regular paragraph
        let mut inlines = Vec::new();
        let mut first = true;
        while i < n {
            let cs = lines[i].trim();
            if cs.is_empty()
                || cs.starts_with("```")
                || cs.starts_with('>')
                || is_bullet_line(cs)
                || parse_ordered_line(cs).is_some()
                || parse_heading_line(cs).is_some()
            {
                break;
            }
            if !first {
                inlines.push(json!({ "type": "line_break" }));
            }
            first = false;
            inlines.extend(parse_inlines(lines[i]));
            i += 1;
        }
        blocks.push(json!({ "type": "paragraph", "inlines": inlines }));
    }

    if blocks.is_empty() {
        blocks.push(json!({
            "type": "paragraph",
            "inlines": [text_node("", false, false, false, false)],
        }));
    }

    json!({ "blocks": blocks })
}

fn text_node(text: &str, bold: bool, italic: bool, strike: bool, code: bool) -> Value {
    json!({
        "type": "text",
        "text": text,
        "style": {
            "bold": bold,
            "italic": italic,
            "strike": strike,
            "code": code,
        }
    })
}

fn is_bullet_line(s: &str) -> bool {
    s.starts_with("- ") || s.starts_with("* ") || s.starts_with("• ")
}

fn strip_bullet_prefix(s: &str) -> &str {
    s.strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .or_else(|| s.strip_prefix("• "))
        .unwrap_or(s)
        .trim_start()
}

fn parse_ordered_line(s: &str) -> Option<(u32, &str)> {
    let bytes = s.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        idx += 1;
    }
    if idx == 0 || idx + 1 >= bytes.len() {
        return None;
    }
    if (bytes[idx] == b'.' || bytes[idx] == b')') && bytes[idx + 1] == b' ' {
        let num = s[..idx].parse::<u32>().ok()?;
        return Some((num, s[idx + 2..].trim_start()));
    }
    None
}

fn parse_heading_line(s: &str) -> Option<&str> {
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && s.as_bytes().get(hashes) == Some(&b' ') {
        let rest = s[hashes + 1..].trim();
        if !rest.is_empty() {
            return Some(rest);
        }
    }
    None
}

pub fn parse_inlines(line: &str) -> Vec<Value> {
    let mut nodes = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut i = 0;

    let flush = |buf: &mut String, nodes: &mut Vec<Value>| {
        if !buf.is_empty() {
            nodes.push(text_node(buf, false, false, false, false));
            buf.clear();
        }
    };

    while i < len {
        // Inline code: `...`
        if chars[i] == '`' {
            if let Some(end) = find_char(&chars, '`', i + 1) {
                if end > i + 1 {
                    flush(&mut buf, &mut nodes);
                    let s: String = chars[i + 1..end].iter().collect();
                    nodes.push(text_node(&s, false, false, false, true));
                    i = end + 1;
                    continue;
                }
            }
        }
        // Bold **...**
        if i + 1 < len && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) = find_pair(&chars, '*', '*', i + 2) {
                if end > i + 2 {
                    flush(&mut buf, &mut nodes);
                    let s: String = chars[i + 2..end].iter().collect();
                    nodes.push(text_node(&s, true, false, false, false));
                    i = end + 2;
                    continue;
                }
            }
        }
        // Bold *...*
        if chars[i] == '*' {
            if let Some(end) = find_char(&chars, '*', i + 1) {
                if end > i + 1 {
                    flush(&mut buf, &mut nodes);
                    let s: String = chars[i + 1..end].iter().collect();
                    nodes.push(text_node(&s, true, false, false, false));
                    i = end + 1;
                    continue;
                }
            }
        }
        // Strike ~~...~~
        if i + 1 < len && chars[i] == '~' && chars[i + 1] == '~' {
            if let Some(end) = find_pair(&chars, '~', '~', i + 2) {
                if end > i + 2 {
                    flush(&mut buf, &mut nodes);
                    let s: String = chars[i + 2..end].iter().collect();
                    nodes.push(text_node(&s, false, false, true, false));
                    i = end + 2;
                    continue;
                }
            }
        }
        // Strike ~...~
        if chars[i] == '~' {
            if let Some(end) = find_char(&chars, '~', i + 1) {
                if end > i + 1 {
                    flush(&mut buf, &mut nodes);
                    let s: String = chars[i + 1..end].iter().collect();
                    nodes.push(text_node(&s, false, false, true, false));
                    i = end + 1;
                    continue;
                }
            }
        }
        // Italic _..._ (word-boundary guarded)
        if chars[i] == '_' && (i == 0 || !chars[i - 1].is_alphanumeric()) {
            if let Some(end) = find_char(&chars, '_', i + 1) {
                if end > i + 1 && (end + 1 >= len || !chars[end + 1].is_alphanumeric()) {
                    flush(&mut buf, &mut nodes);
                    let s: String = chars[i + 1..end].iter().collect();
                    nodes.push(text_node(&s, false, true, false, false));
                    i = end + 1;
                    continue;
                }
            }
        }
        // Link [label](https://...)
        if chars[i] == '[' {
            if let Some(close_bracket) = find_char(&chars, ']', i + 1) {
                if close_bracket + 1 < len && chars[close_bracket + 1] == '(' {
                    if let Some(close_paren) = find_char(&chars, ')', close_bracket + 2) {
                        let url_str: String = chars[close_bracket + 2..close_paren].iter().collect();
                        if url_str.starts_with("http://") || url_str.starts_with("https://") {
                            flush(&mut buf, &mut nodes);
                            let label: String = chars[i + 1..close_bracket].iter().collect();
                            nodes.push(json!({
                                "type": "link",
                                "url": url_str,
                                "label": label,
                            }));
                            i = close_paren + 1;
                            continue;
                        }
                    }
                }
            }
        }

        buf.push(chars[i]);
        i += 1;
    }

    flush(&mut buf, &mut nodes);
    if nodes.is_empty() {
        nodes.push(text_node("", false, false, false, false));
    }
    nodes
}

fn find_char(chars: &[char], target: char, start: usize) -> Option<usize> {
    (start..chars.len()).find(|&idx| chars[idx] == target)
}

fn find_pair(chars: &[char], a: char, b: char, start: usize) -> Option<usize> {
    if start + 1 >= chars.len() {
        return None;
    }
    (start..chars.len() - 1).find(|&idx| chars[idx] == a && chars[idx + 1] == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_markdown_blocks_and_inlines() {
        let doc = markdown_to_richtext(
            "*Hello* `world` _soon_\n> quote line\n- bullet 1\n```rust\nfn main() {}\n```",
        );
        let blocks = doc["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0]["type"], "paragraph");
        assert_eq!(blocks[0]["inlines"][0]["style"]["bold"], true);
        assert_eq!(blocks[1]["type"], "quote");
        assert_eq!(blocks[2]["type"], "bullet_list");
        assert_eq!(blocks[3]["type"], "code_block");
        assert_eq!(blocks[3]["language"], "rust");
    }
}
