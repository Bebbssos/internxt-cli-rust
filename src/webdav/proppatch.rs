//! PROPPATCH support. There is no custom property store behind the Drive, so
//! every requested change is refused, but per RFC 4918 §9.2 that refusal is a
//! 207 Multi-Status listing each property with `403 Forbidden`, not a flat
//! error (upstream `PROPPATCH.handler.ts`, cli 1.6.9). Clients such as Windows
//! Explorer and WinSCP send PROPPATCH right after a PUT to set timestamps; a
//! 501 made some of them report the whole upload as failed.
//!
//! The body is parsed with a small namespace-aware tokenizer rather than a full
//! XML parser: it only needs the names of the elements directly inside
//! `DAV:set/DAV:prop` and `DAV:remove/DAV:prop`.

use std::collections::{HashMap, HashSet};

use super::xml;

const DAV: &str = "DAV:";

/// Deepest element nesting followed; anything deeper is ignored. A real
/// propertyupdate is 4 levels deep plus the property values.
const MAX_DEPTH: usize = 64;

/// Most properties echoed back. Real clients send a handful.
const MAX_PROPS: usize = 1000;

/// A property named in a PROPPATCH body: its namespace URI and local name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropName {
    pub ns: String,
    pub local: String,
}

/// Every property a PROPPATCH body asks to set or remove, in document order,
/// without duplicates. A body that isn't usable XML yields no properties
/// (upstream logs and answers with an empty propstat).
pub fn requested_properties(body: &str) -> Vec<PropName> {
    let mut out: Vec<PropName> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    // One frame per open element: its resolved (ns, local) and the namespace
    // bindings it declared (prefix -> uri; "" = default namespace).
    let mut stack: Vec<(PropName, HashMap<String, String>)> = Vec::new();
    let mut rest = body;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt..];
        // Markup that is not an element tag: skip it whole.
        let skip_end = if rest.starts_with("<!--") {
            Some("-->")
        } else if rest.starts_with("<![CDATA[") {
            Some("]]>")
        } else if rest.starts_with("<?") {
            Some("?>")
        } else if rest.starts_with("<!") {
            Some(">")
        } else {
            None
        };
        if let Some(end) = skip_end {
            match rest.find(end) {
                Some(i) => {
                    rest = &rest[i + end.len()..];
                    continue;
                }
                None => break,
            }
        }
        let Some(gt) = tag_end(rest) else { break };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];

        if tag.starts_with('/') {
            // End tag: closes the innermost open element.
            stack.pop();
            continue;
        }
        if stack.len() >= MAX_DEPTH || out.len() >= MAX_PROPS {
            break;
        }

        let self_closing = tag.trim_end().ends_with('/');
        let tag = tag.trim_end().trim_end_matches('/');
        let (qname, attrs) = split_tag(tag);
        let mut bindings = HashMap::new();
        for (k, v) in &attrs {
            if k == "xmlns" {
                bindings.insert(String::new(), v.clone());
            } else if let Some(prefix) = k.strip_prefix("xmlns:") {
                bindings.insert(prefix.to_string(), v.clone());
            }
        }
        let (prefix, local) = match qname.split_once(':') {
            Some((p, l)) => (p, l),
            None => ("", qname),
        };
        let ns = bindings
            .get(prefix)
            .cloned()
            .or_else(|| stack.iter().rev().find_map(|(_, b)| b.get(prefix).cloned()))
            .unwrap_or_default();
        let name = PropName { ns, local: local.to_string() };

        // A property is an element whose parent is DAV:prop inside DAV:set/remove.
        let n = stack.len();
        if n >= 2 {
            let parent = &stack[n - 1].0;
            let grand = &stack[n - 2].0;
            if parent.ns == DAV
                && parent.local == "prop"
                && grand.ns == DAV
                && (grand.local == "set" || grand.local == "remove")
                && is_ncname(&name.local)
                && seen.insert((name.ns.clone(), name.local.clone()))
            {
                out.push(name.clone());
            }
        }
        if !self_closing {
            stack.push((name, bindings));
        }
    }
    out
}

/// Whether `s` can be echoed back as an element's local name (an XML NCName,
/// loosely: no markup characters, no colon, not starting with a digit or
/// punctuation). Anything else is skipped rather than written into the
/// response unescaped.
fn is_ncname(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Index of the `>` closing the tag that starts `s` (at `<`), skipping `>`
/// inside quoted attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"') | (None, '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// Split a start tag's inner text into its qualified name and attributes.
fn split_tag(tag: &str) -> (&str, Vec<(String, String)>) {
    let tag = tag.trim();
    let name_end = tag.find(|c: char| c.is_whitespace()).unwrap_or(tag.len());
    let (name, mut rest) = tag.split_at(name_end);
    let mut attrs = Vec::new();
    loop {
        rest = rest.trim_start();
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_string();
        let after = rest[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
        let Some(close) = after[1..].find(q) else { break };
        attrs.push((key, unescape(&after[1..1 + close])));
        rest = &after[close + 2..];
    }
    (name, attrs)
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The 207 body refusing every property in `props` for the resource at `href`.
pub fn forbidden_multistatus(href: &str, props: &[PropName]) -> String {
    let mut prop_xml = String::new();
    for p in props {
        if p.ns == DAV {
            prop_xml.push_str(&format!("<D:{}/>", p.local));
        } else {
            prop_xml.push_str(&format!("<{} xmlns=\"{}\"/>", p.local, xml::escape(&p.ns)));
        }
    }
    xml::multistatus(&format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop>{prop_xml}</D:prop>\
<D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat></D:response>",
        xml::encode_href(href)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[PropName]) -> Vec<(&str, &str)> {
        v.iter().map(|p| (p.ns.as_str(), p.local.as_str())).collect()
    }

    #[test]
    fn windows_explorer_timestamps() {
        let body = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">
  <D:set><D:prop>
    <Z:Win32CreationTime>Tue, 15 Dec 2026 20:00:00 GMT</Z:Win32CreationTime>
    <Z:Win32LastModifiedTime>Tue, 15 Dec 2026 20:00:00 GMT</Z:Win32LastModifiedTime>
    <Z:Win32FileAttributes>00000020</Z:Win32FileAttributes>
  </D:prop></D:set>
</D:propertyupdate>"#;
        assert_eq!(
            names(&requested_properties(body)),
            vec![
                ("urn:schemas-microsoft-com:", "Win32CreationTime"),
                ("urn:schemas-microsoft-com:", "Win32LastModifiedTime"),
                ("urn:schemas-microsoft-com:", "Win32FileAttributes"),
            ]
        );
    }

    #[test]
    fn set_and_remove_default_namespaces_and_self_closing() {
        let body = r#"<propertyupdate xmlns="DAV:"><set><prop><getlastmodified>x</getlastmodified>
<a:color xmlns:a="http://ex.com/" /></prop></set><remove><prop><displayname/><!-- c --><x xmlns="urn:x"><nested/></x></prop></remove></propertyupdate>"#;
        assert_eq!(
            names(&requested_properties(body)),
            vec![
                ("DAV:", "getlastmodified"),
                ("http://ex.com/", "color"),
                ("DAV:", "displayname"),
                ("urn:x", "x"),
            ]
        );
    }

    #[test]
    fn invalid_names_are_skipped_not_echoed() {
        let body = r#"<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><a<b/><q&r/><x:y:z xmlns:x="u"/><ok/></D:prop></D:set></D:propertyupdate>"#;
        assert_eq!(names(&requested_properties(body)), vec![("", "ok")]);
    }

    #[test]
    fn large_bodies_stay_linear_and_capped() {
        let mut body = String::from(r#"<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop>"#);
        for i in 0..50_000 {
            body.push_str(&format!("<p{i}/>"));
        }
        body.push_str("</D:prop></D:set></D:propertyupdate>");
        let start = std::time::Instant::now();
        assert_eq!(requested_properties(&body).len(), MAX_PROPS);
        let deep = format!("{}{}", "<a>".repeat(100_000), "</a>".repeat(100_000));
        assert!(requested_properties(&deep).is_empty());
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn garbage_yields_nothing() {
        assert!(requested_properties("").is_empty());
        assert!(requested_properties("not xml <<<").is_empty());
        assert!(requested_properties("<D:prop xmlns:D=\"DAV:\"><D:a/></D:prop>").is_empty());
    }

    #[test]
    fn multistatus_lists_each_property_forbidden() {
        let xml = forbidden_multistatus(
            "/dir/a b.txt",
            &[
                PropName { ns: "DAV:".into(), local: "displayname".into() },
                PropName { ns: "urn:schemas-microsoft-com:".into(), local: "Win32FileAttributes".into() },
            ],
        );
        assert!(xml.contains("<D:href>/dir/a%20b.txt</D:href>"), "{xml}");
        assert!(xml.contains("<D:displayname/>"));
        assert!(xml.contains(r#"<Win32FileAttributes xmlns="urn:schemas-microsoft-com:"/>"#));
        assert!(xml.contains("HTTP/1.1 403 Forbidden"));
    }
}
