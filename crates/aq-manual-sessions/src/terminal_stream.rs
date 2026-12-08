//! Live terminal stream protocol version 1, shared by the server relay and the
//! producers in this repository. The canonical contract is
//! `protocol/terminal-stream/v1/README.md`.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

/// The stream protocol version the server speaks and announces on `attach`.
pub const VERSION: u64 = 1;
/// Largest decoded `snapshot` content, in bytes.
pub const SNAPSHOT_MAX_BYTES: usize = 65536;

/// Whether a pane geometry is within the stream's bounds.
pub fn dimensions(columns: u16, rows: u16) -> bool {
    (2..=500).contains(&columns) && (1..=300).contains(&rows)
}

/// Pane state a producer reports at watch start.
pub struct PaneState {
    pub columns: u16,
    pub rows: u16,
    pub cursor_column: u16,
    pub cursor_row: u16,
    pub alternate_screen: bool,
}

/// The producer's `snapshot` frame for `capture` (`tmux capture-pane -p -e`).
/// A capture over the cap loses whole leading lines and is marked truncated.
pub fn snapshot_frame(connection: Uuid, pane: &PaneState, capture: &[u8]) -> Value {
    let mut content = capture;
    while content.len() > SNAPSHOT_MAX_BYTES {
        content = match content.iter().position(|&b| b == b'\n') {
            Some(end) => &content[end + 1..],
            None => &content[content.len() - SNAPSHOT_MAX_BYTES..],
        };
    }
    json!({"kind":"snapshot","version":VERSION,"connection_id":connection,
        "columns":pane.columns,"rows":pane.rows,
        "cursor":{"column":pane.cursor_column,"row":pane.cursor_row},
        "alternate_screen":pane.alternate_screen,
        "truncated":content.len() != capture.len(),
        "content":STANDARD.encode(content)})
}

/// The viewer form of a producer `snapshot`, or `None` when it is invalid for
/// a viewer last told `geometry`. The connection id is never relayed.
pub(crate) fn relayed_snapshot(value: &Value, geometry: (u16, u16)) -> Option<Value> {
    let (columns, rows) = geometry;
    let column = value["cursor"]["column"].as_u64()?;
    let row = value["cursor"]["row"].as_u64()?;
    let content = value["content"].as_str()?;
    let valid = value["version"] == VERSION
        && value["columns"] == columns
        && value["rows"] == rows
        && column < u64::from(columns)
        && row < u64::from(rows)
        && content.len() <= SNAPSHOT_MAX_BYTES.div_ceil(3) * 4
        && STANDARD
            .decode(content)
            .is_ok_and(|bytes| bytes.len() <= SNAPSHOT_MAX_BYTES);
    let alternate = value["alternate_screen"].as_bool()?;
    let truncated = match value.get("truncated") {
        None => false,
        Some(flag) => flag.as_bool()?,
    };
    valid.then(|| {
        json!({"kind":"snapshot","version":VERSION,"columns":columns,"rows":rows,
            "cursor":{"column":column,"row":row},"alternate_screen":alternate,
            "truncated":truncated,"content":content})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane() -> PaneState {
        PaneState {
            columns: 80,
            rows: 24,
            cursor_column: 3,
            cursor_row: 1,
            alternate_screen: true,
        }
    }

    #[test]
    fn snapshot_round_trips_through_the_relay_without_its_connection() {
        let capture = b"\x1b[31mred\x1b[0m\nline two\n";
        let frame = snapshot_frame(Uuid::from_u128(7), &pane(), capture);
        let relayed = relayed_snapshot(&frame, (80, 24)).expect("valid snapshot");
        assert!(relayed.get("connection_id").is_none());
        assert_eq!(relayed["version"], 1);
        assert_eq!(relayed["cursor"], json!({"column":3,"row":1}));
        assert_eq!(relayed["alternate_screen"], true);
        assert_eq!(relayed["truncated"], false);
        let content = STANDARD
            .decode(relayed["content"].as_str().unwrap())
            .unwrap();
        assert_eq!(content, capture);
    }

    #[test]
    fn snapshot_over_the_cap_keeps_whole_trailing_lines() {
        let line = [b'x'; 1023];
        let capture: Vec<u8> = (0..100).flat_map(|_| [&line[..], b"\n"].concat()).collect();
        let frame = snapshot_frame(Uuid::nil(), &pane(), &capture);
        let content = STANDARD.decode(frame["content"].as_str().unwrap()).unwrap();
        assert_eq!(frame["truncated"], true);
        assert_eq!(content.len(), SNAPSHOT_MAX_BYTES);
        assert!(capture.ends_with(&content) && content[0] == b'x');
        assert!(relayed_snapshot(&frame, (80, 24)).is_some());
    }

    #[test]
    fn invalid_snapshots_are_not_relayed() {
        let frame = snapshot_frame(Uuid::nil(), &pane(), b"ok\n");
        let mut cases = Vec::new();
        for (path, value) in [
            ("version", json!(2)),
            ("columns", json!(81)),
            ("alternate_screen", json!("yes")),
            ("truncated", json!(1)),
            ("content", json!("not base64!")),
            ("cursor", json!({"column":80,"row":0})),
            ("cursor", json!({"column":0,"row":24})),
        ] {
            let mut bad = frame.clone();
            bad[path] = value;
            cases.push(bad);
        }
        let mut oversized = frame.clone();
        oversized["content"] = json!(STANDARD.encode(vec![0; SNAPSHOT_MAX_BYTES + 1]));
        cases.push(oversized);
        for bad in cases {
            assert!(relayed_snapshot(&bad, (80, 24)).is_none(), "{bad}");
        }
        // Geometry must equal the ready the viewer was last sent.
        assert!(relayed_snapshot(&frame, (100, 24)).is_none());
    }
}
