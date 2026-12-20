//! Conditional-request preconditions for the mutating methods (RFC 9110
//! §13.1–13.2, which RFC 4918 builds on): `If-Match`, `If-None-Match` and
//! `If-Unmodified-Since`. Sync clients send `If-Match: <etag>` on PUT/DELETE
//! for lost-update protection and `If-None-Match: *` for a create-only PUT;
//! when the condition is false the request must fail with 412 and change
//! nothing. Evaluated against the target's current ETag (see `etag`), before
//! any body is read or uploaded.
//!
//! GET/HEAD keep their own handling (`If-Range` for ranges); the WebDAV `If:`
//! header (lock tokens) isn't evaluated — locks aren't enforced here.

use axum::http::HeaderMap;
use chrono::DateTime;

/// The target's validators: its bare (unquoted) ETag and its `updatedAt`.
pub struct Validators {
    pub etag: String,
    pub updated_at: String,
}

/// Whether the request's preconditions hold for a target that is `current`
/// (`None` = the URL maps to nothing yet). `false` means 412.
pub fn passes(headers: &HeaderMap, current: Option<&Validators>) -> bool {
    // §13.2.2 step 1, then step 2 only without If-Match.
    if let Some(list) = header_list(headers, "if-match") {
        let ok = match (current, parse_tags(&list)) {
            (None, _) => false,
            (Some(_), None) => true, // `*`
            // Strong comparison: a weak tag never matches.
            (Some(v), Some(tags)) => tags.iter().any(|(weak, tag)| !weak && *tag == v.etag),
        };
        if !ok {
            return false;
        }
    } else if let (Some(v), Some(date)) = (current, header_list(headers, "if-unmodified-since")) {
        // An unparseable date or an unknown modification time is ignored.
        if let (Ok(since), Ok(modified)) = (
            DateTime::parse_from_rfc2822(date.trim()),
            DateTime::parse_from_rfc3339(&v.updated_at),
        ) && modified.timestamp() > since.timestamp()
        {
            return false;
        }
    }
    // Step 3. For a method other than GET/HEAD a match is a 412.
    if let Some(list) = header_list(headers, "if-none-match") {
        let matched = match (current, parse_tags(&list)) {
            (None, _) => false,
            (Some(_), None) => true, // `*`: the target exists
            // Weak comparison.
            (Some(v), Some(tags)) => tags.iter().any(|(_, tag)| *tag == v.etag),
        };
        if matched {
            return false;
        }
    }
    true
}

/// Every value of a (list-valued) header, joined with `,`.
fn header_list(headers: &HeaderMap, name: &str) -> Option<String> {
    let values: Vec<&str> = headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).collect();
    (!values.is_empty()).then(|| values.join(","))
}

/// Parse an entity-tag list into `(weak, opaque-tag-without-quotes)` pairs, or
/// `None` for `*`. Malformed members are skipped (so they match nothing).
fn parse_tags(list: &str) -> Option<Vec<(bool, String)>> {
    if list.trim() == "*" {
        return None;
    }
    let mut out = Vec::new();
    let mut rest = list;
    loop {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        if rest.is_empty() {
            break;
        }
        let (weak, after) = match rest.strip_prefix("W/") {
            Some(r) => (true, r),
            None => (false, rest),
        };
        if let Some(body) = after.strip_prefix('"')
            && let Some(end) = body.find('"')
        {
            out.push((weak, body[..end].to_string()));
            rest = &body[end + 1..];
        } else {
            // Not a quoted tag: skip to the next member.
            rest = after.find(',').map(|i| &after[i..]).unwrap_or("");
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (n, v) in pairs {
            h.append(*n, v.parse().unwrap());
        }
        h
    }

    fn cur() -> Validators {
        Validators { etag: "abc".into(), updated_at: "2026-01-02T03:04:05.000Z".into() }
    }

    #[test]
    fn no_conditions_always_pass() {
        assert!(passes(&headers(&[]), Some(&cur())));
        assert!(passes(&headers(&[]), None));
    }

    #[test]
    fn if_match() {
        let c = cur();
        assert!(passes(&headers(&[("if-match", "\"abc\"")]), Some(&c)));
        assert!(passes(&headers(&[("if-match", "\"x\", \"abc\"")]), Some(&c)));
        assert!(passes(&headers(&[("if-match", "\"x\""), ("if-match", "\"abc\"")]), Some(&c)));
        assert!(!passes(&headers(&[("if-match", "\"bogus\"")]), Some(&c)));
        // Strong comparison: a weak validator never matches.
        assert!(!passes(&headers(&[("if-match", "W/\"abc\"")]), Some(&c)));
        assert!(!passes(&headers(&[("if-match", "abc")]), Some(&c)));
        assert!(passes(&headers(&[("if-match", "*")]), Some(&c)));
        // Nothing there: neither a tag nor `*` matches.
        assert!(!passes(&headers(&[("if-match", "*")]), None));
        assert!(!passes(&headers(&[("if-match", "\"abc\"")]), None));
    }

    #[test]
    fn if_none_match() {
        let c = cur();
        assert!(!passes(&headers(&[("if-none-match", "*")]), Some(&c)));
        assert!(passes(&headers(&[("if-none-match", "*")]), None));
        // Weak comparison.
        assert!(!passes(&headers(&[("if-none-match", "W/\"abc\"")]), Some(&c)));
        assert!(passes(&headers(&[("if-none-match", "\"other\"")]), Some(&c)));
        // Both: If-Match passes, If-None-Match still applies.
        assert!(!passes(&headers(&[("if-match", "\"abc\""), ("if-none-match", "*")]), Some(&c)));
    }

    #[test]
    fn if_unmodified_since() {
        let c = cur();
        let before = "Fri, 02 Jan 2026 03:04:04 GMT";
        let same = "Fri, 02 Jan 2026 03:04:05 GMT";
        assert!(!passes(&headers(&[("if-unmodified-since", before)]), Some(&c)));
        assert!(passes(&headers(&[("if-unmodified-since", same)]), Some(&c)));
        assert!(passes(&headers(&[("if-unmodified-since", "garbage")]), Some(&c)));
        assert!(passes(&headers(&[("if-unmodified-since", before)]), None));
        // Ignored when If-Match is present.
        assert!(passes(&headers(&[("if-match", "\"abc\""), ("if-unmodified-since", before)]), Some(&c)));
    }
}
