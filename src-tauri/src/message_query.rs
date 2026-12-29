//! Shared read-only group message query protocol and pure helpers.
//!
//! Both the desktop host (local `codex_messages` queries and the `query_messages`
//! dynamic tool) and the standalone Relay server (`relay_events` queries) depend on
//! this module, so it must stay free of desktop-only dependencies.

use serde::{Deserialize, Serialize};

/// Maximum number of message ids accepted by one `get` query.
pub const MAX_GET_IDS: usize = 5;
/// Default page size for `list` and `search`.
pub const DEFAULT_LIST_LIMIT: usize = 10;
/// Hard upper bound for one page, even when the caller asks for more.
pub const MAX_LIST_LIMIT: usize = 30;
/// Maximum total body bytes (sum of returned item texts) for one query.
pub const MAX_BODY_BYTES: usize = 8 * 1024;
/// Maximum length of a `search` keyword in Unicode characters.
pub const MAX_SEARCH_QUERY_CHARS: usize = 100;
/// Maximum rows scanned by one bounded `list`/`search` call before returning a cursor.
pub const MAX_SCAN_ROWS: usize = 400;
/// Per-item text budget for `list` pages so one long message cannot fill the page.
pub const LIST_ITEM_MAX_BYTES: usize = 1500;
/// Per-item snippet budget for `search` hits.
pub const SEARCH_SNIPPET_MAX_BYTES: usize = 1000;
/// Placeholder written where a historical control block was removed.
pub const OMITTED_CONTROL_BLOCK: &str = "[历史结构化控制块已省略]";
/// Cursor prefix for locally sequenced messages.
pub const LOCAL_CURSOR_PREFIX: &str = "local:";
/// Cursor prefix for Relay-sequenced messages.
pub const RELAY_CURSOR_PREFIX: &str = "relay:";
/// Stable id prefix for Relay-originated messages (mirrors in local cache keep it).
pub const REMOTE_ID_PREFIX: &str = "remote:";

/// Validated user-facing query request produced by the `query_messages` tool.
/// Unknown fields are rejected so the model cannot smuggle identity, address or
/// credential parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum MessageQueryRequest {
    Get {
        ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset_chars: Option<usize>,
    },
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<String>,
    },
    Search {
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<String>,
    },
}

impl MessageQueryRequest {
    pub fn action(&self) -> &'static str {
        match self {
            Self::Get { .. } => "get",
            Self::List { .. } => "list",
            Self::Search { .. } => "search",
        }
    }

    pub fn after(&self) -> Option<&str> {
        match self {
            Self::List { after, .. } | Self::Search { after, .. } => after.as_deref(),
            Self::Get { .. } => None,
        }
    }

    pub fn limit(&self) -> Option<usize> {
        match self {
            Self::List { limit, .. } | Self::Search { limit, .. } => *limit,
            Self::Get { .. } => None,
        }
    }
}

/// Wrapper used only on the host-to-Relay wire so the host can attach the turn
/// cutoff without exposing it to the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RelayMessageQueryRequest {
    pub query: MessageQueryRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<i64>,
}

/// One message entry in a query result. `local_seq` is only ever set for local
/// rows and `relay_seq` only for Relay events; the two sequence spaces are never
/// interchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageQueryItem {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_seq: Option<i64>,
    /// Relay publish receipt id (`client_event_id`); for own published messages
    /// this equals the local item id, which lets the host correlate without
    /// mixing sequence spaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_event_id: Option<String>,
    pub sender: String,
    pub created_at: String,
    pub text: String,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset_chars: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageQueryResult {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    pub complete: bool,
    pub truncated: bool,
    pub items: Vec<MessageQueryItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_ids: Vec<String>,
}

/// Shared body budget across one query execution.
#[derive(Debug, Clone)]
pub struct BodyBudget {
    remaining: usize,
    truncated: bool,
}

impl BodyBudget {
    pub fn new() -> Self {
        Self {
            remaining: MAX_BODY_BYTES,
            truncated: false,
        }
    }

    pub fn remaining(&self) -> usize {
        self.remaining
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    /// Reservers up to `wanted` bytes from the remaining budget.
    pub fn take(&mut self, wanted: usize) -> usize {
        let granted = wanted.min(self.remaining);
        self.remaining -= granted;
        granted
    }
}

impl Default for BodyBudget {
    fn default() -> Self {
        Self::new()
    }
}

/// Strips closed or unclosed `agentcrew-*` fenced control blocks (such as
/// `agentcrew-dispatch`, `agentcrew-contract`, `agentcrew-coder-result`,
/// `agentcrew-review-result`) from historical message text so models do not
/// mistake past dispatch payloads for active instructions (ADR 0011 section 3).
pub fn sanitize_history_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut active_fence: Option<(u8, usize)> = None;
    let mut first_line = true;

    for raw in text.lines() {
        let trimmed = raw.trim_start();
        match active_fence {
            None => {
                if let Some(marker @ (b'`' | b'~')) = trimmed.as_bytes().first().copied() {
                    let width = trimmed.bytes().take_while(|&b| b == marker).count();
                    if width >= 3 {
                        let info = trimmed[width..].trim();
                        if !(marker == b'`' && info.contains('`'))
                            && info.to_ascii_lowercase().starts_with("agentcrew-")
                        {
                            active_fence = Some((marker, width));
                            if !first_line {
                                output.push('\n');
                            }
                            first_line = false;
                            output.push_str(OMITTED_CONTROL_BLOCK);
                            continue;
                        }
                    }
                }
                if !first_line {
                    output.push('\n');
                }
                first_line = false;
                output.push_str(raw);
            }
            Some((open_marker, open_width)) => {
                let is_closing = trimmed.as_bytes().first().copied() == Some(open_marker) && {
                    let width = trimmed.bytes().take_while(|&b| b == open_marker).count();
                    width >= open_width && trimmed[width..].trim().is_empty()
                };
                if is_closing {
                    active_fence = None;
                }
            }
        }
    }
    output
}

/// Sanitizes a public message for query results; returns `None` when nothing
/// remains after removing historical control blocks.
pub fn sanitize_public_message(text: &str) -> Option<String> {
    let cleaned = sanitize_history_text(text);
    let residual = cleaned.replace(OMITTED_CONTROL_BLOCK, "");
    if residual.trim().is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Returns the longest char-boundary prefix of `text` within `max_bytes`.
pub fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Clips `text` to at most `max_bytes` at a UTF-8 char boundary.
pub fn clip_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let end = floor_char_boundary(text, max_bytes);
    (text[..end].to_owned(), true)
}

/// Slices `text` starting at `offset_chars` Unicode characters and taking at
/// most `max_bytes` UTF-8 bytes. Returns `(slice, next_offset_chars)` where the
/// next offset is present only when more characters remain after the slice.
/// Minimum budget needed to clip at least one character of `text`.
pub fn min_text_bytes(text: &str) -> usize {
    text.chars().next().map_or(0, char::len_utf8)
}

/// Minimum budget needed for `search_snippet(text, query_lower, context_chars, ..)`
/// to return a snippet containing the complete match: the matched text plus a
/// leading ellipsis when the match does not start at the beginning of `text`.
/// Returns 0 when the keyword does not occur in `text`.
pub fn min_snippet_bytes(text: &str, query_lower: &str, _context_chars: usize) -> usize {
    let Some((match_start, match_end)) = find_match_span_ignore_case(text, query_lower) else {
        return 0;
    };
    let prefix = if match_start > 0 { "…".len() } else { 0 };
    prefix + (match_end - match_start)
}

pub fn slice_by_chars(text: &str, offset_chars: usize, max_bytes: usize) -> (String, Option<usize>) {
    let mut iter = text.char_indices().skip(offset_chars);
    let Some((start, _)) = iter.next() else {
        return (String::new(), None);
    };
    let mut end = start;
    let mut taken_chars = 0usize;
    let mut exhausted = true;
    for (idx, ch) in text[start..].char_indices() {
        let next = start + idx + ch.len_utf8();
        if next - start > max_bytes {
            exhausted = false;
            break;
        }
        end = next;
        taken_chars += 1;
    }
    if end == start && !text[start..].is_empty() {
        // Not enough budget for even one character.
        return (String::new(), Some(offset_chars));
    }
    let _ = taken_chars;
    let remaining = text[end..].is_empty();
    let slice = text[start..end].to_owned();
    if exhausted && remaining {
        (slice, None)
    } else {
        (slice, Some(offset_chars + text[start..end].chars().count()))
    }
}

/// Case-insensitive literal substring search; returns the byte index in `haystack`.
pub fn find_ignore_case(haystack: &str, needle_lower: &str) -> Option<usize> {
    find_match_span_ignore_case(haystack, needle_lower).map(|(start, _)| start)
}

/// Returns the `(start, end)` byte range in `haystack` of the first
/// case-insensitive occurrence of `needle_lower`. Lowercasing can change byte
/// lengths (for example `İ` becomes `i` plus a combining dot), so every
/// lowercased byte is mapped back to the original character that produced it
/// instead of reusing the lowercased byte offset in `haystack`.
pub fn find_match_span_ignore_case(haystack: &str, needle_lower: &str) -> Option<(usize, usize)> {
    if needle_lower.is_empty() {
        return None;
    }
    let mut lower = String::with_capacity(haystack.len());
    // One `(original_start, original_end)` pair per lowercased byte.
    let mut origin: Vec<(usize, usize)> = Vec::with_capacity(haystack.len());
    for (idx, ch) in haystack.char_indices() {
        let start = lower.len();
        lower.extend(ch.to_lowercase());
        let end = lower.len();
        origin.extend(std::iter::repeat((idx, idx + ch.len_utf8())).take(end - start));
    }
    let found = lower.find(needle_lower)?;
    let last = found + needle_lower.len() - 1;
    Some((origin[found].0, origin[last].1))
}

/// Builds a search snippet around the first case-insensitive match, always
/// keeping the complete matched text visible. Leading context is shortened
/// when the budget cannot fit the full context, and trailing context takes
/// whatever bytes remain. Returns `None` when the keyword does not occur in
/// `text`, or when `max_bytes` cannot hold the complete match (plus a leading
/// ellipsis); callers leave such rows for the next page with a fresh budget.
pub fn search_snippet(
    text: &str,
    query_lower: &str,
    context_chars: usize,
    max_bytes: usize,
) -> Option<(String, bool)> {
    let (match_start, match_end) = find_match_span_ignore_case(text, query_lower)?;
    let ellipsis = "…";
    // Reserve bytes for the leading ellipsis so the returned snippet never
    // exceeds `max_bytes` (including the ellipsis).
    let prefix_reserve = if match_start > 0 { ellipsis.len() } else { 0 };
    let match_len = match_end - match_start;
    if max_bytes < prefix_reserve + match_len {
        return None;
    }
    let desired_start = if context_chars == 0 {
        match_start
    } else {
        text[..match_start]
            .char_indices()
            .rev()
            .nth(context_chars - 1)
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    };
    let pre_budget = max_bytes - prefix_reserve - match_len;
    let mut start = desired_start;
    if match_start - start > pre_budget {
        // Drop leading context so the complete match stays inside the budget.
        start = match_start;
        let mut taken = 0usize;
        for (idx, ch) in text[..match_start]
            .char_indices()
            .rev()
            .take(context_chars)
        {
            if taken + ch.len_utf8() > pre_budget {
                break;
            }
            taken += ch.len_utf8();
            start = idx;
        }
    }
    let prefix = if start > 0 { ellipsis } else { "" };
    let mut out = String::with_capacity(max_bytes.min(text.len() + prefix.len()));
    out.push_str(prefix);
    out.push_str(&text[start..match_end]);
    let after_budget = max_bytes - out.len();
    let after = &text[match_end..];
    let (after_clipped, _) = clip_utf8(after, after_budget);
    out.push_str(&after_clipped);
    let truncated = start > 0 || after_clipped.len() < after.len();
    Some((out, truncated))
}

/// Validates and normalizes a request before any storage access.
pub fn validate_request(request: &MessageQueryRequest) -> Result<(), String> {
    match request {
        MessageQueryRequest::Get { ids, .. } => {
            if ids.is_empty() {
                return Err("get 至少需要提供一个消息 ID。".into());
            }
            if ids.len() > MAX_GET_IDS {
                return Err(format!("get 最多读取 {MAX_GET_IDS} 条消息。"));
            }
            for id in ids {
                let trimmed = id.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 200 {
                    return Err("消息 ID 无效。".into());
                }
            }
            Ok(())
        }
        MessageQueryRequest::List {
            after,
            limit,
            member,
            since,
            until,
        } => validate_paging(after.as_deref(), *limit, member.as_deref(), since.as_deref(), until.as_deref()),
        MessageQueryRequest::Search {
            query,
            after,
            limit,
            member,
            since,
            until,
        } => {
            let trimmed = query.trim();
            if trimmed.is_empty() {
                return Err("search 需要提供非空关键词。".into());
            }
            if trimmed.chars().count() > MAX_SEARCH_QUERY_CHARS {
                return Err(format!(
                    "搜索关键词不能超过 {MAX_SEARCH_QUERY_CHARS} 个字符。"
                ));
            }
            validate_paging(after.as_deref(), *limit, member.as_deref(), since.as_deref(), until.as_deref())
        }
    }
}

fn validate_paging(
    after: Option<&str>,
    limit: Option<usize>,
    member: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(), String> {
    if let Some(cursor) = after {
        parse_prefixed_cursor(cursor)?;
    }
    if limit == Some(0) {
        return Err("limit 必须为正整数。".into());
    }
    if let Some(member) = member {
        let trimmed = member.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 64 {
            return Err("member 筛选无效。".into());
        }
    }
    for bound in [since, until].into_iter().flatten() {
        let trimmed = bound.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 40 {
            return Err("时间筛选无效。".into());
        }
    }
    if let (Some(since), Some(until)) = (since, until) {
        if since.trim() > until.trim() {
            return Err("since 不能晚于 until。".into());
        }
    }
    Ok(())
}

/// Parses `local:<seq>` / `relay:<seq>` cursors into `(prefix, seq)`.
pub fn parse_prefixed_cursor(raw: &str) -> Result<(&'static str, i64), String> {
    let trimmed = raw.trim();
    let (prefix, number) = trimmed
        .strip_prefix(LOCAL_CURSOR_PREFIX)
        .map(|rest| (LOCAL_CURSOR_PREFIX, rest))
        .or_else(|| {
            trimmed
                .strip_prefix(RELAY_CURSOR_PREFIX)
                .map(|rest| (RELAY_CURSOR_PREFIX, rest))
        })
        .ok_or_else(|| "游标格式无效，请使用查询结果返回的 next_cursor。".to_owned())?;
    let seq = number
        .parse::<i64>()
        .ok()
        .filter(|v| *v >= 0)
        .ok_or_else(|| "游标序号无效。".to_owned())?;
    Ok((prefix, seq))
}

pub fn format_cursor(prefix: &str, seq: i64) -> String {
    format!("{prefix}{seq}")
}

/// Normalizes a page size: default 10, positive, clamped to 30.
pub fn normalize_limit(limit: Option<usize>, fallback: usize) -> Result<usize, String> {
    match limit {
        None => Ok(fallback.min(MAX_LIST_LIMIT)),
        Some(0) => Err("limit 必须为正整数。".into()),
        Some(value) => Ok(value.min(MAX_LIST_LIMIT)),
    }
}

/// Parses a Relay message id (`remote:<room>:<seq>`) or a bare Relay sequence.
pub fn parse_relay_message_ref(raw: &str, room_id: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix(REMOTE_ID_PREFIX) {
        let (id_room, seq) = rest
            .rsplit_once(':')
            .ok_or_else(|| "消息 ID 无效。".to_owned())?;
        if id_room != room_id {
            return Err("消息不属于当前房间。".into());
        }
        return seq
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| "消息序号无效。".to_owned());
    }
    trimmed
        .parse::<i64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| "消息 ID 无效。".to_owned())
}

/// Relay server cursor parsing: accepts `relay:<seq>` or a bare non-negative seq.
pub fn parse_relay_cursor(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    let number = trimmed
        .strip_prefix(RELAY_CURSOR_PREFIX)
        .unwrap_or(trimmed);
    number
        .parse::<i64>()
        .ok()
        .filter(|v| *v >= 0)
        .ok_or_else(|| "游标序号无效。".to_owned())
}

pub fn relay_message_id(room_id: &str, seq: i64) -> String {
    format!("{REMOTE_ID_PREFIX}{room_id}:{seq}")
}

/// Returns whether a message's author matches a member filter.
/// `handle_agent` is the stored agent column (local) or synthesized address (Relay).
pub fn member_matches(
    role: &str,
    agent: &str,
    remote_user: Option<&str>,
    member: &str,
) -> bool {
    let wanted = member.trim().trim_start_matches('@');
    if wanted.is_empty() {
        return true;
    }
    match role {
        "assistant" => {
            let agent = agent.trim();
            if agent == wanted || agent == format!("@{wanted}") {
                return true;
            }
            if let Some(rest) = agent.strip_prefix('@') {
                if let Some((handle, agent_id)) = rest.split_once('/') {
                    if handle == wanted || agent_id == wanted {
                        return true;
                    }
                }
            }
            agent.ends_with(&format!("/{wanted}"))
        }
        "user" => {
            if let Some(actor) = remote_user {
                actor.trim().trim_start_matches('@') == wanted
            } else {
                wanted.eq_ignore_ascii_case("user")
                    || wanted.eq_ignore_ascii_case("human")
                    || wanted == "用户"
            }
        }
        _ => false,
    }
}

/// Sender label for a local row.
pub fn local_sender(role: &str, agent: &str, item_id: &str) -> String {
    let agent = agent.trim();
    if item_id.starts_with(REMOTE_ID_PREFIX) {
        if role == "assistant" {
            return if agent.starts_with('@') {
                agent.to_owned()
            } else {
                format!("@{agent}")
            };
        }
        return if agent.starts_with('@') {
            agent.to_owned()
        } else {
            format!("@{agent}")
        };
    }
    if role == "assistant" {
        if agent.is_empty() {
            "@assistant".to_owned()
        } else {
            format!("@{agent}")
        }
    } else {
        "[用户]".to_owned()
    }
}

/// Applies the shared body budget to a pre-built page: trims each item text to
/// remaining budget, computes `next_offset_chars` for trimmed items and returns
/// how many items were kept along with whether any item was dropped.
pub fn apply_budget_to_items(items: &mut Vec<MessageQueryItem>, budget: &mut BodyBudget) -> bool {
    let mut kept = 0usize;
    for item in items.iter_mut() {
        let wanted = item.text.len();
        let granted = budget.take(wanted);
        if granted < wanted {
            let (clipped, more) = clip_utf8(&item.text, granted);
            item.text = clipped;
            if more {
                item.truncated = true;
                budget.mark_truncated();
            }
        }
        kept += 1;
        if budget.remaining() == 0 {
            break;
        }
    }
    let dropped = kept < items.len();
    items.truncate(kept);
    dropped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_long_multibyte_text_by_char_offset_without_splitting_utf8() {
        let text = "中文消息内容测试".repeat(40);
        let (first, next) = slice_by_chars(&text, 0, 100);
        assert!(first.len() <= 100);
        assert!(first.is_char_boundary(first.len()));
        let next = next.expect("more text remains");
        assert!(next > 0);
        let (second, _) = slice_by_chars(&text, next, 100);
        assert!(second.len() <= 100);
        assert_eq!(first.chars().count() + second.chars().count(), first.chars().count() + second.chars().count());
    }

    #[test]
    fn search_snippet_reserves_ellipsis_within_max_bytes() {
        let text = format!("{}定价{}", "前".repeat(80), "后".repeat(100));
        let minimum = "…".len() + "定价".len();
        for max in [0usize, 1, 2, 3, 4, 5, 10, 64, 1000] {
            if max < minimum {
                assert!(
                    search_snippet(&text, "定价", 10, max).is_none(),
                    "budget {max} cannot hold the complete match"
                );
                continue;
            }
            let (snippet, _) = search_snippet(&text, "定价", 10, max).unwrap();
            assert!(
                snippet.len() <= max,
                "snippet {} bytes exceeds budget {max}",
                snippet.len()
            );
            assert!(snippet.is_char_boundary(snippet.len()));
            assert!(snippet.contains("定价"), "{snippet}");
        }
        let (snippet, truncated) = search_snippet(&text, "定价", 10, 64).unwrap();
        assert!(snippet.starts_with('…'));
        assert!(snippet.contains("定价"));
        assert!(truncated);
        assert!(snippet.len() <= 64);
    }

    #[test]
    fn search_snippet_keeps_complete_match_visible_when_leading_emoji_exceed_budget() {
        // 60 four-byte emoji (240 bytes) precede the keyword; a 192-byte budget
        // previously clipped inside the emoji run and dropped the keyword while
        // the cursor had already advanced past the hit.
        let text = format!("{}定价", "😀".repeat(60));
        let (snippet, truncated) = search_snippet(&text, "定价", 60, 192).expect("keyword fits");
        assert!(snippet.starts_with('…'));
        assert!(snippet.contains("定价"), "{snippet}");
        assert!(snippet.len() <= 192);
        assert!(truncated);
        assert_eq!(min_snippet_bytes(&text, "定价", 60), "…".len() + "定价".len());
        // Below the full-match threshold no partial snippet is produced.
        assert!(search_snippet(&text, "定价", 60, 8).is_none());
        assert_eq!(search_snippet(&text, "定价", 60, 9).unwrap().0, "…定价");
        // Leading context is shortened only as far as needed.
        let (short, _) = search_snippet(&text, "定价", 60, 15).unwrap();
        assert!(short.starts_with('…'));
        assert!(short.ends_with("定价"));
        assert!(short.len() <= 15);

        // A keyword at the very start needs no ellipsis.
        let at_start = format!("定价{}", "😀".repeat(60));
        assert_eq!(search_snippet(&at_start, "定价", 60, 6).unwrap().0, "定价");
        assert!(search_snippet(&at_start, "定价", 60, 5).is_none());
    }

    #[test]
    fn find_match_span_maps_case_folding_length_changes_back_to_original_text() {
        // 'İ' (2 bytes) lowercases to "i" + combining dot (3 bytes), so byte
        // offsets taken from the lowercased text drift from the original.
        let text = format!("{}定价{}", "İ".repeat(50), "尾".repeat(5));
        let (start, end) = find_match_span_ignore_case(&text, "定价").unwrap();
        assert_eq!(&text[start..end], "定价");
        assert_eq!(start, 100);
        assert_eq!(find_ignore_case(&text, "定价"), Some(100));
        let (snippet, _) = search_snippet(&text, "定价", 60, 64).expect("match fits");
        assert!(snippet.contains("定价"), "{snippet}");
        assert!(snippet.len() <= 64);

        // ASCII case folding keeps the original uppercase bytes in the span.
        let mixed = format!("{}PRICING{}", "İ".repeat(3), "x".repeat(10));
        let (start, end) = find_match_span_ignore_case(&mixed, "pricing").unwrap();
        assert_eq!(&mixed[start..end], "PRICING");
        assert_eq!((start, end), (6, 13));

        // A keyword that spans the expansion still resolves to source chars.
        let dotted = "İstanbul";
        let expanded = format!("i\u{307}stanbul");
        assert_eq!(
            find_match_span_ignore_case(dotted, &expanded),
            Some((0, dotted.len()))
        );
        assert!(find_match_span_ignore_case("没有命中", "定价").is_none());
        assert!(find_match_span_ignore_case("abc", "").is_none());
    }

    #[test]
    fn short_chinese_keyword_is_found_and_snippet_stays_within_bytes() {
        let text = format!("前面的内容，{}后面的内容", "定价口径".repeat(20));
        let (snippet, truncated) = search_snippet(&text, "定价", 10, 64).unwrap();
        assert!(snippet.contains("定价"));
        assert!(snippet.len() <= 64 + "…".len());
        assert!(truncated);
        assert!(find_ignore_case("Hello WORLD", "world").is_some());
        assert!(search_snippet("没有命中", "定价", 10, 64).is_none());
    }

    #[test]
    fn request_rejects_unknown_fields_and_out_of_range_limits() {
        let value = serde_json::json!({"action":"list","room_id":"other"});
        assert!(serde_json::from_value::<MessageQueryRequest>(value).is_err());
        let too_many: Vec<String> = (0..6).map(|i| format!("id-{i}")).collect();
        assert!(validate_request(&MessageQueryRequest::Get { ids: too_many, offset_chars: None }).is_err());
        assert_eq!(normalize_limit(Some(31), DEFAULT_LIST_LIMIT).unwrap(), MAX_LIST_LIMIT);
        assert_eq!(normalize_limit(None, DEFAULT_LIST_LIMIT).unwrap(), DEFAULT_LIST_LIMIT);
        assert!(normalize_limit(Some(0), DEFAULT_LIST_LIMIT).is_err());
    }

    #[test]
    fn cursor_parsing_keeps_local_and_relay_sequence_spaces_distinct() {
        assert_eq!(parse_prefixed_cursor("local:12").unwrap(), (LOCAL_CURSOR_PREFIX, 12));
        assert_eq!(parse_prefixed_cursor("relay:7").unwrap(), (RELAY_CURSOR_PREFIX, 7));
        assert!(parse_prefixed_cursor("12").is_err());
        assert!(parse_prefixed_cursor("local:-1").is_err());
        assert_eq!(parse_relay_message_ref("remote:room-1:42", "room-1").unwrap(), 42);
        assert!(parse_relay_message_ref("remote:room-2:42", "room-1").is_err());
        assert_eq!(parse_relay_cursor("relay:9").unwrap(), 9);
        assert_eq!(parse_relay_cursor("9").unwrap(), 9);
    }

    #[test]
    fn sanitize_history_text_strips_control_blocks_before_slicing() {
        let raw = "正文\n```agentcrew-dispatch\n{\"to\":\"codex\"}\n```\n结尾";
        let cleaned = sanitize_history_text(raw);
        assert!(cleaned.contains("正文"));
        assert!(cleaned.contains(OMITTED_CONTROL_BLOCK));
        assert!(!cleaned.contains("agentcrew-dispatch"));
        assert!(cleaned.contains("结尾"));
    }

    #[test]
    fn member_filter_matches_local_and_remote_senders() {
        assert!(member_matches("assistant", "codex", None, "codex"));
        assert!(member_matches("assistant", "@bob/codex", None, "codex"));
        assert!(member_matches("assistant", "@bob/codex", None, "bob"));
        assert!(!member_matches("assistant", "codex", None, "claude"));
        assert!(member_matches("user", "codex", None, "user"));
        assert!(member_matches("user", "@bob", Some("bob"), "bob"));
        assert!(!member_matches("user", "codex", None, "codex"));
    }

    #[test]
    fn body_budget_truncates_utf8_safely_and_reports_truncation() {
        let mut budget = BodyBudget::new();
        let long = "长".repeat(4000); // 12000 bytes
        let mut items = vec![MessageQueryItem {
            source: "local".into(),
            id: "m1".into(),
            local_seq: Some(1),
            room_id: None,
            relay_seq: None,
            client_event_id: None,
            sender: "@codex".into(),
            created_at: String::new(),
            text: long,
            truncated: false,
            next_offset_chars: Some(0),
        }];
        let dropped = apply_budget_to_items(&mut items, &mut budget);
        assert!(!dropped);
        assert!(items[0].truncated);
        assert!(items[0].text.len() <= MAX_BODY_BYTES);
        assert!(items[0].text.is_char_boundary(items[0].text.len()));
        assert!(items[0].text.len() <= MAX_BODY_BYTES);
        assert!(items[0].text.len() > MAX_BODY_BYTES - 4);
        assert_eq!(budget.remaining(), 0);
        assert!(budget.truncated());
    }

    #[test]
    fn min_budget_helpers_match_utf8_boundaries_for_long_multibyte_text() {
        assert_eq!(min_text_bytes("中"), 3);
        assert_eq!(min_text_bytes("a"), 1);
        assert_eq!(min_text_bytes("😀"), 4);
        assert_eq!(min_text_bytes(""), 0);

        // Match preceded by enough context that the snippet needs a leading
        // ellipsis; the threshold covers the ellipsis plus the complete keyword.
        let text = format!("{}定价{}", "前".repeat(80), "后".repeat(400));
        let needed = min_snippet_bytes(&text, "定价", 60);
        assert_eq!(needed, "…".len() + "定价".len());
        for budget in needed..needed + 8 {
            let (snippet, _) = search_snippet(&text, "定价", 60, budget).unwrap();
            assert!(snippet.starts_with('…'));
            assert!(snippet.contains("定价"));
            assert!(snippet.len() > "…".len());
            assert!(snippet.len() <= budget);
        }
        // Below the threshold the complete match cannot fit: no snippet.
        assert!(search_snippet(&text, "定价", 60, needed - 1).is_none());

        // Match at the very start needs no ellipsis.
        let at_start = format!("定价{}", "后面".repeat(100));
        assert_eq!(min_snippet_bytes(&at_start, "定价", 60), "定价".len());
        assert_eq!(min_snippet_bytes(&at_start, "不存在", 60), 0);
    }
}
