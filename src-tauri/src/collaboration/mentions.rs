use super::*;

pub(super) fn message_recipients_with(
    store: &Store,
    group: &str,
    text: &str,
    default_target: &str,
) -> Result<Vec<String>, String> {
    let named = named_mentions(store, group, text)?;
    if !named.is_empty() {
        return Ok(named);
    }
    let members = store.group(group)?.members;
    // A reply to a multi-recipient message passes every original recipient, comma separated.
    let defaults: Vec<String> = default_target
        .split(',')
        .filter(|target| members.iter().any(|member| member == target))
        .map(str::to_owned)
        .collect();
    if !defaults.is_empty() {
        return Ok(defaults);
    }
    let connection = store.connect()?;
    if let Some(previous) = last_user_recipients(&connection, group)?
        .into_iter()
        .find(|recipient| members.iter().any(|member| member == recipient))
    {
        return Ok(vec![previous]);
    }
    Ok(members.into_iter().take(1).collect())
}

pub(super) fn last_user_recipients(
    connection: &rusqlite::Connection,
    group: &str,
) -> Result<Vec<String>, String> {
    let previous: Option<(String, String)> = connection
        .query_row(
            "SELECT item_id, COALESCE(agent,'') FROM codex_messages
             WHERE conversation_id=?1 AND role='user'
             ORDER BY sequence DESC LIMIT 1",
            [group],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((item_id, agent)) = previous else {
        return Ok(Vec::new());
    };
    let mut stmt = connection
        .prepare(
            "SELECT DISTINCT target_agent FROM group_task_inputs
             WHERE message_id=?1 AND source_agent='user'
             ORDER BY id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([&item_id], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut targets = rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    if targets.is_empty() && !agent.is_empty() {
        targets.push(agent);
    }
    Ok(targets)
}

// Stored recipients for a user message: the inputs row(s) carry every explicit target.
pub(super) fn stored_message_targets(
    connection: &rusqlite::Connection,
    task: &str,
    message_id: &str,
) -> Result<Vec<String>, String> {
    let mut stmt = connection
        .prepare(
            "SELECT DISTINCT target_agent FROM group_task_inputs
             WHERE task_id=?1 AND message_id=?2 AND source_agent='user'
             ORDER BY id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![task, message_id], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}
#[cfg(test)]
pub(super) fn mentions(text: &str) -> Vec<String> {
    mentions_with(
        text,
        &[
            ("@Codex".into(), "codex".into()),
            ("@DeepSeek".into(), "deepseek".into()),
        ],
    )
}
#[cfg(test)]
// Mentions in ordinary text wake members. Quoted material, code blocks and inline code do not.
pub(super) fn message_recipients(text: &str, members: &[String], default_target: &str) -> Vec<String> {
    let targets: Vec<(String, String)> = [("@Codex", "codex"), ("@DeepSeek", "deepseek")]
        .into_iter()
        .filter(|(_, id)| members.iter().any(|member| member == id))
        .map(|(label, id)| (label.to_owned(), id.to_owned()))
        .collect();
    let named = mentions_with(text, &targets);
    if !named.is_empty() {
        named
    } else if members.iter().any(|member| member == default_target) {
        vec![default_target.to_owned()]
    } else {
        members.iter().take(1).cloned().collect()
    }
}

pub(super) fn mentions_with(text: &str, targets: &[(String, String)]) -> Vec<String> {
    let mut result = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut inline: Option<usize> = None;
    let mut quotes: Vec<char> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_start();
        if let Some(marker @ (b'`' | b'~')) = line.as_bytes().first().copied() {
            let width = line.bytes().take_while(|byte| *byte == marker).count();
            if width >= 3 {
                match fence {
                    Some((open, length))
                        if open == marker && width >= length && line[width..].trim().is_empty() =>
                    {
                        fence = None
                    }
                    None => fence = Some((marker, width)),
                    _ => {}
                }
                continue;
            }
        }
        if fence.is_some()
            || line.starts_with("文本附件：")
            || line.starts_with('>')
            || raw.starts_with("    ")
            || raw.starts_with('\t')
        {
            continue;
        }
        let mut cursor = 0;
        while cursor < line.len() {
            let rest = &line[cursor..];
            let character = rest.chars().next().unwrap();
            if inline.is_none() {
                if quotes.last() == Some(&character) {
                    quotes.pop();
                    cursor += character.len_utf8();
                    continue;
                }
                let closing = match character {
                    '「' => Some('」'),
                    '『' => Some('』'),
                    '“' => Some('”'),
                    '‘' => Some('’'),
                    '"' => Some('"'),
                    '\'' if !line[..cursor]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_ascii_alphanumeric()) =>
                    {
                        Some('\'')
                    }
                    _ => None,
                };
                if let Some(closing) = closing {
                    quotes.push(closing);
                }
                if !quotes.is_empty() {
                    cursor += character.len_utf8();
                    continue;
                }
            }
            if rest.starts_with('`') {
                let width = rest.bytes().take_while(|byte| *byte == b'`').count();
                if inline == Some(width) {
                    inline = None;
                } else if inline.is_none() {
                    inline = Some(width);
                }
                cursor += width;
                continue;
            }
            if inline.is_none() && rest.starts_with('@') {
                let previous = line[..cursor].chars().next_back();
                if !previous
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '@' || c == '\\')
                {
                    for (name, target) in targets {
                        if rest
                            .get(..name.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                            && !rest[name.len()..]
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                            && !result.contains(target)
                        {
                            result.push(target.clone());
                        }
                    }
                }
            }
            cursor += rest.chars().next().map(char::len_utf8).unwrap_or(1);
        }
    }
    result
}
