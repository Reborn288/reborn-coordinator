//! How a file's technical sheet (`catalog_files.media_info_json`) is stored.
//!
//! It is written without empty values (`""`, `false`, `null`, `[]`, `{}`):
//! most files have no HDR, no container title and no forced subtitles, and
//! spelling those out took about a quarter of the column. It is read
//! leniently, so a missing field is its default, and older rows written in
//! full read the same.

use reborn_protocol::{AudioStreamInfo, FileMediaInfo, SubtitleStreamInfo};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize, Default)]
#[serde(default)]
struct Sheet {
    width: i64,
    height: i64,
    video_codec: String,
    hdr_format: String,
    audio: Vec<Audio>,
    subtitles: Vec<Subtitle>,
    duration_secs: Option<u64>,
    container_title: String,
    container_ext: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Audio {
    codec: String,
    channels: i64,
    language: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Subtitle {
    language: String,
    forced: bool,
}

/// A stored technical sheet, compact or written in full.
pub fn parse(json: &str) -> Option<FileMediaInfo> {
    let s: Sheet = serde_json::from_str(json).ok()?;
    Some(FileMediaInfo {
        width: s.width,
        height: s.height,
        video_codec: s.video_codec,
        hdr_format: s.hdr_format,
        audio: s
            .audio
            .into_iter()
            .map(|a| AudioStreamInfo {
                codec: a.codec,
                channels: a.channels,
                language: a.language,
            })
            .collect(),
        subtitles: s
            .subtitles
            .into_iter()
            .map(|t| SubtitleStreamInfo {
                language: t.language,
                forced: t.forced,
            })
            .collect(),
        duration_secs: s.duration_secs,
        container_title: s.container_title,
        container_ext: s.container_ext,
    })
}

/// The compact form of a technical sheet, as it is stored.
pub fn to_json(m: &FileMediaInfo) -> Option<String> {
    let v = serde_json::to_value(m).ok()?;
    Some(prune(v).to_string())
}

/// A stored sheet rewritten in compact form, or `None` when it already is
/// (or cannot be read, and is then left as it is).
pub fn compacted(json: &str) -> Option<String> {
    let out = to_json(&parse(json)?)?;
    (out != json).then_some(out)
}

/// Drops the empty values of every object. Array elements are kept (an
/// audio track whose fields are all empty is still a track).
fn prune(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, prune(v)))
                .filter(|(_, v)| !is_empty(v))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(prune).collect()),
        other => other,
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet() -> FileMediaInfo {
        FileMediaInfo {
            width: 1920,
            height: 1080,
            video_codec: "h264".into(),
            hdr_format: String::new(),
            audio: vec![
                AudioStreamInfo {
                    codec: "EAC3".into(),
                    channels: 6,
                    language: "spa".into(),
                },
                AudioStreamInfo {
                    codec: String::new(),
                    channels: 0,
                    language: String::new(),
                },
            ],
            subtitles: vec![
                SubtitleStreamInfo {
                    language: "spa".into(),
                    forced: false,
                },
                SubtitleStreamInfo {
                    language: "eng".into(),
                    forced: true,
                },
            ],
            duration_secs: Some(0),
            container_title: String::new(),
            container_ext: "mkv".into(),
        }
    }

    #[test]
    fn compact_sheets_read_back_the_same() {
        let m = sheet();
        let json = to_json(&m).unwrap();
        assert_eq!(parse(&json).unwrap(), m);
        assert!(!json.contains("hdr_format"));
        assert!(!json.contains("container_title"));
        assert!(!json.contains("false"));
        // A track with every field empty is kept, so the count stays right.
        assert!(json.contains(r#""channels":0"#));
        // A known zero duration is not confused with an unknown one.
        assert!(json.contains(r#""duration_secs":0"#));

        let bare = FileMediaInfo::default();
        assert_eq!(parse(&to_json(&bare).unwrap()).unwrap(), bare);
    }

    #[test]
    fn sheets_written_in_full_still_read_and_compact() {
        let m = sheet();
        let full = serde_json::to_string(&m).unwrap();
        assert_eq!(parse(&full).unwrap(), m);
        let small = compacted(&full).unwrap();
        assert!(small.len() < full.len());
        assert_eq!(parse(&small).unwrap(), m);
        assert_eq!(compacted(&small), None);
        assert_eq!(compacted("not json"), None);
    }
}
