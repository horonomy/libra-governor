//! Minimal query-string and path-segment decoding for the fixed API surface.

/// Percent-decode `s`. A literal `+` stays `+` (RFC 3339 offsets must not turn
/// into spaces). `None` for a malformed escape or non-UTF-8 result.
pub(crate) fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_val(*bytes.get(i + 1)?)?;
            let lo = hex_val(*bytes.get(i + 2)?)?;
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode `a=b&c=d`. `None` on a malformed escape or a repeated key.
pub(crate) fn parse(query: Option<&str>) -> Option<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let (k, v) = (percent_decode(k)?, percent_decode(v)?);
        if out.iter().any(|(ek, _)| *ek == k) {
            return None;
        }
        out.push((k, v));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_escapes_and_keeps_plus() {
        assert_eq!(percent_decode("a%20b+c").as_deref(), Some("a b+c"));
        assert_eq!(percent_decode("%2B01%3A00").as_deref(), Some("+01:00"));
    }

    #[test]
    fn rejects_malformed_escapes_and_invalid_utf8() {
        assert!(percent_decode("%").is_none());
        assert!(percent_decode("%4").is_none());
        assert!(percent_decode("%zz").is_none());
        assert!(percent_decode("%ff").is_none());
    }

    #[test]
    fn parses_pairs_and_rejects_duplicates() {
        let q = parse(Some("limit=5&cursor=a%2Fb")).expect("ok");
        assert_eq!(q[0], ("limit".into(), "5".into()));
        assert_eq!(q[1], ("cursor".into(), "a/b".into()));
        assert!(parse(Some("limit=1&limit=2")).is_none());
        assert_eq!(parse(None).expect("ok").len(), 0);
    }
}
