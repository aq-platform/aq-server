const REDACTED: &str = "[redacted]";

/// `text` without credentials: provider keys, JWTs, bearer tokens,
/// `password=`-style assignments and the userinfo of a URL such as a
/// connection string.
pub fn scrub(text: &str) -> String {
    let text = aq_delivery::github::redact_credentials(text);
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '"' | '\''))
            .unwrap_or(tail.len());
        rest = match tail[..end].rfind('@') {
            Some(user) => {
                out.push_str(REDACTED);
                out.push('@');
                &tail[user + 1..]
            }
            None => tail,
        };
    }
    out.push_str(rest);
    out
}
