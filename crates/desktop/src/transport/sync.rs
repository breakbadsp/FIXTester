use fix_codec::{Message, tag};

use crate::store::SEQ_MAX;

/// FIX 4.4 `NextExpectedMsgSeqNum` tag.
pub const TAG_NEXT_EXPECTED_MSG_SEQ_NUM: u32 = 789;

/// Extracts the outbound sequence number the peer says it is expecting from a
/// Logon or Logout message (checking tag 789 first, then tag 58 Text).
pub fn parse_expected_seq(message: &Message<'_>) -> Option<u64> {
    let fields = message.fields();
    if let Some(seq) = fields
        .get_u64(TAG_NEXT_EXPECTED_MSG_SEQ_NUM)
        .filter(|&seq| (1..=SEQ_MAX).contains(&seq))
    {
        return Some(seq);
    }
    let text = fields
        .get(tag::TEXT)
        .and_then(|raw| std::str::from_utf8(raw).ok())?;
    parse_expected_seq_text(text)
}

/// Parses an expected sequence number from a peer Logout/Reject Text (58).
pub fn parse_expected_seq_text(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    for anchor in [
        "nextexpectedmsgseqnum",
        "expecting",
        "expected",
        "expect",
        "should be",
        "must be",
        "at least",
    ] {
        let mut search = lower.as_str();
        while let Some(pos) = search.find(anchor) {
            let after = &search[pos + anchor.len()..];
            if let Some(seq) = scan_number_after_anchor(after) {
                return Some(seq);
            }
            search = after;
        }
    }
    if (lower.contains("seq") || lower.contains("too low") || lower.contains("too high"))
        && let Some(pos) = lower.find('<')
    {
        return scan_leading_number(&lower[pos + 1..]);
    }
    None
}

fn scan_number_after_anchor(after: &str) -> Option<u64> {
    let mut words_seen = 0;
    let mut rest = after;
    while !rest.is_empty() && words_seen < 5 {
        rest = rest.trim_start_matches(|c: char| {
            c.is_ascii_whitespace() || matches!(c, ':' | '=' | '>' | '(' | '[' | '\'' | '"')
        });
        if rest.is_empty() {
            return None;
        }
        if rest.as_bytes()[0].is_ascii_digit() {
            return parse_prefix_seq(rest);
        }
        let end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        let word = &rest[..end];
        if matches!(
            word,
            "received" | "got" | "actual" | "but" | "instead" | "found"
        ) {
            return None;
        }
        words_seen += 1;
        rest = &rest[end..];
    }
    None
}

fn scan_leading_number(after: &str) -> Option<u64> {
    let rest = after.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '=');
    parse_prefix_seq(rest)
}

fn parse_prefix_seq(text: &str) -> Option<u64> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let value = text[..end].parse::<u64>().ok()?;
    (1..=SEQ_MAX).contains(&value).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_fix_engine_logout_texts() {
        let cases = [
            ("MsgSeqNum too low, expecting 45 but received 1", Some(45)),
            ("MsgSeqNum too low, expected 12, received 3", Some(12)),
            ("Expected MsgSeqNum: 99, actual 1", Some(99)),
            ("Expected seq num = 7 (got 2)", Some(7)),
            ("NextExpectedMsgSeqNum=108", Some(108)),
            ("MsgSeqNum too low (1 < 45)", Some(45)),
            ("MsgSeqNum 1 is less than expected 22", Some(22)),
            ("SeqNum should be 14", Some(14)),
            ("MsgSeqNum must be >= 33", Some(33)),
            ("MsgSeqNum must be at least 5", Some(5)),
            ("MsgSeqNum too high, expecting 1 but received 50", Some(1)),
            ("Invalid credentials", None),
            ("Logout by user", None),
            ("MsgSeqNum too low", None),
            ("MsgSeqNum too low, expecting 0", None),
            ("Expected something but received 9", None),
        ];
        for (text, expected) in cases {
            assert_eq!(parse_expected_seq_text(text), expected, "text: {text}");
        }
    }
}
