use uuid::Uuid;

/// A validated setting path. Prefix comparisons always end at a segment boundary.
pub struct Key<'a> {
    text: &'a str,
    project: Option<Uuid>,
}

impl<'a> Key<'a> {
    pub fn parse(text: &'a str) -> Option<Self> {
        let mut parts = text.split('.');
        let project = match parts.next()? {
            "global" => None,
            "project" => {
                let id = parts.next()?;
                if id.len() != 36 {
                    return None;
                }
                Some(Uuid::parse_str(id).ok()?)
            }
            _ => return None,
        };
        parts.all(valid_segment).then_some(Self { text, project })
    }

    pub fn as_str(&self) -> &'a str {
        self.text
    }

    pub fn project(&self) -> Option<Uuid> {
        self.project
    }
}

pub fn under(key: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || key == prefix
        || key.strip_prefix(prefix).is_some_and(|s| s.starts_with('.'))
}

fn valid_segment(segment: &str) -> bool {
    decode_segment(segment).is_some()
}

pub fn decode_segment(segment: &str) -> Option<String> {
    let mut decoded = Vec::new();
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                let digit = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
                match (bytes.next().and_then(digit), bytes.next().and_then(digit)) {
                    (Some(high), Some(low)) => decoded.push(high * 16 + low),
                    _ => return None,
                }
            }
            b'a'..=b'z' | b'0'..=b'9' => decoded.push(byte),
            b'-' | b'_' if !decoded.is_empty() => decoded.push(byte),
            _ => return None,
        }
        if decoded.len() > 128 {
            return None;
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    (!decoded.is_empty() && !decoded.chars().any(char::is_control)).then_some(decoded)
}

/// Encode text as one setting key segment (design §5.1).
pub fn encode_segment(segment: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for (index, byte) in segment.bytes().enumerate() {
        if byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || (index != 0 && matches!(byte, b'-' | b'_'))
        {
            encoded.push(char::from(byte));
        } else {
            write!(&mut encoded, "%{byte:02x}").expect("encode setting segment");
        }
    }
    encoded
}

/// `text` as one key segment: bytes outside the segment alphabet, a leading
/// `-` or `_` and the empty text are percent-encoded (design §5.1).
pub fn encode_segment(text: &str) -> String {
    let mut segment = String::with_capacity(text.len());
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' => segment.push(byte as char),
            b'-' | b'_' if index > 0 => segment.push(byte as char),
            _ => segment.push_str(&format!("%{byte:02x}")),
        }
    }
    segment
}

/// The text a key segment stands for; `None` when its encoding is invalid.
pub fn decode_segment(segment: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let digit = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
            let high = bytes.next().and_then(digit)?;
            let low = bytes.next().and_then(digit)?;
            decoded.push(high * 16 + low);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}
