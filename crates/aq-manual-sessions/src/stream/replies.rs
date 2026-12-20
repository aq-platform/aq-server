//! Terminal replies a viewer's emulator sends in answer to queries in the pane
//! output (DA1, DA2, XTVERSION, DECRQM, DECRQSS, OSC 10/11) are not keystrokes
//! and never reach the agent (`protocol/terminal-stream/v1/README.md`). Only
//! complete 7-bit sequences are removed; a bracketed paste is left untouched.

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// `bytes` without the terminal replies they contain.
pub(super) fn strip(bytes: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(PASTE_START) {
            let end = find(&rest[PASTE_START.len()..], PASTE_END)
                .map_or(rest.len(), |at| PASTE_START.len() + at + PASTE_END.len());
            kept.extend_from_slice(&rest[..end]);
            i += end;
        } else if let Some(length) = reply(rest) {
            i += length;
        } else {
            kept.push(bytes[i]);
            i += 1;
        }
    }
    kept
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Length of the terminal reply at the start of `bytes`, if one starts there.
fn reply(bytes: &[u8]) -> Option<usize> {
    match bytes.get(..2)? {
        b"\x1b[" => csi_reply(&bytes[2..]).map(|n| n + 2),
        b"\x1bP" => dcs_reply(&bytes[2..]).map(|n| n + 2),
        b"\x1b]" => osc_reply(&bytes[2..]).map(|n| n + 2),
        _ => None,
    }
}

/// DA1 `?…c`, DA2 `>…c` and DECRPM `[?]Ps;Pm$y`.
fn csi_reply(bytes: &[u8]) -> Option<usize> {
    let prefix = usize::from(matches!(bytes.first(), Some(b'?' | b'>')));
    let params = bytes[prefix..]
        .iter()
        .take_while(|b| b.is_ascii_digit() || **b == b';')
        .count();
    if params == 0 {
        return None;
    }
    let end = prefix + params;
    match (bytes.first(), &bytes[end..]) {
        (Some(b'?' | b'>'), [b'c', ..]) => Some(end + 1),
        (Some(b'>'), _) => None,
        (_, [b'$', b'y', ..]) if bytes[prefix..end].contains(&b';') => Some(end + 2),
        _ => None,
    }
}

/// XTVERSION `>|text ST` and DECRQSS `0$r ST` / `1$r text ST`.
fn dcs_reply(bytes: &[u8]) -> Option<usize> {
    let body = [b">|".as_slice(), b"1$r", b"0$r"]
        .into_iter()
        .find(|head| bytes.starts_with(head))?
        .len();
    string_end(&bytes[body..], false).map(|n| body + n)
}

/// OSC 10 and OSC 11 colour replies, ended by BEL or ST.
fn osc_reply(bytes: &[u8]) -> Option<usize> {
    let body = [b"10;".as_slice(), b"11;"]
        .into_iter()
        .find(|head| bytes.starts_with(head))?
        .len();
    string_end(&bytes[body..], true).map(|n| body + n)
}

/// Length up to and including the string terminator: ST (`ESC \`), or BEL
/// when `bell` allows it. Control bytes other than the terminator end the scan.
fn string_end(bytes: &[u8], bell: bool) -> Option<usize> {
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            0x07 if bell => return Some(i + 1),
            0x1b => return (bytes.get(i + 1) == Some(&b'\\')).then_some(i + 2),
            0x00..=0x1f | 0x7f => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn removed(reply: &[u8]) {
        assert_eq!(strip(reply), b"", "{reply:?} is a reply");
        let mixed = [b"a".as_slice(), reply, b"\r"].concat();
        assert_eq!(strip(&mixed), b"a\r", "{reply:?} between keys");
    }

    #[test]
    fn device_attribute_replies_are_removed() {
        removed(b"\x1b[?1;2c");
        removed(b"\x1b[?62;4;22c");
        removed(b"\x1b[>0;276;0c");
        removed(b"\x1b[>41;380;0c");
    }

    #[test]
    fn xtversion_replies_are_removed() {
        removed(b"\x1bP>|xterm.js(5.5.0)\x1b\\");
        removed(b"\x1bP>|XTerm(380)\x1b\\");
    }

    #[test]
    fn decrqm_replies_are_removed() {
        removed(b"\x1b[?2004;1$y");
        removed(b"\x1b[?1049;2$y");
        removed(b"\x1b[4;2$y");
    }

    #[test]
    fn decrqss_replies_are_removed() {
        removed(b"\x1bP1$r0;1m\x1b\\");
        removed(b"\x1bP1$r2 q\x1b\\");
        removed(b"\x1bP0$r\x1b\\");
    }

    #[test]
    fn osc_colour_replies_are_removed_with_either_terminator() {
        removed(b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\");
        removed(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x07");
    }

    #[test]
    fn several_replies_in_one_frame_are_all_removed() {
        let frame = b"\x1b[?1;2c\x1b]11;rgb:0000/0000/0000\x1b\\\x1bP>|xterm.js(5.5.0)\x1b\\";
        assert_eq!(strip(frame), b"");
    }

    #[test]
    fn keystrokes_pass_unchanged() {
        for keys in [
            b"hello\r".as_slice(),
            b"\x1b",
            b"\x1b[A",
            b"\x1b[1;5C",
            b"\x1bOP",
            b"\x1b[15~",
            b"\x1b[1;2R",         // Shift+F3 has the shape of a cursor report.
            b"\x1b[23$",          // rxvt Shift+F11.
            b"\x1b[<0;10;5M",     // SGR mouse press.
            b"\x1b[I",            // focus in
            b"\x1bP",             // Alt+Shift+P
            b"\x1b]",             // Alt+]
            b"\x1b]10",           // Alt+] then 1 0
            b"\x1b[?c",           // no parameters
            b"\x1b[5$y",          // no mode value
            b"\x1b[>5$y",         // DA2 prefix with a DECRPM final
            b"\x1bP1$rm",         // unterminated
            b"\x1b]11;rgb:0/0/0", // unterminated
            "é→😀".as_bytes(),
        ] {
            assert_eq!(strip(keys), keys, "{keys:?}");
        }
    }

    #[test]
    fn bracketed_paste_contents_are_left_alone() {
        let paste = b"\x1b[200~echo \x1b[?1;2c\x1b[201~\x1b[?1;2c";
        assert_eq!(strip(paste), b"\x1b[200~echo \x1b[?1;2c\x1b[201~");
        let open = b"\x1b[200~\x1b]11;rgb:0/0/0\x07";
        assert_eq!(strip(open), open);
    }
}
