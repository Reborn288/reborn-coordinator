//! Debrid adverts reported as finished uploads.
//!
//! When AllDebrid cannot serve a link it may send its own 10-second advert
//! (a 155 153-byte, 640×320 H.264/AAC MP4) followed by zeros up to the
//! announced size. Between 2026-12-06 and 2026-12-16 workers posted 534 of
//! them as films and episodes. Updated workers refuse them before posting;
//! older ones still report them, so the coordinator recognises the
//! advert by the technical details the worker read from the file and treats
//! the result as a hoster link reported down instead of publishing it.

use reborn_protocol::{CompletedFile, FileMediaInfo};

/// Size of the advert itself; the files that carry it are bigger (zeros).
const ADVERT_BYTES: u64 = 155_153;

/// Whether a file of `size` bytes with technical sheet `m` is the advert.
pub fn is_advert(size: u64, m: &FileMediaInfo) -> bool {
    m.width == 640
        && m.height == 320
        && m.duration_secs == Some(10)
        && m.container_ext.eq_ignore_ascii_case("mp4")
        && size > ADVERT_BYTES
}

/// Why `files` are not the content, if one of them is the advert.
pub fn advert_in(files: &[CompletedFile]) -> Option<String> {
    files.iter().find_map(|f| {
        let advert = f.media_info.as_ref().is_some_and(|m| is_advert(f.size, m));
        advert.then(|| {
            format!(
                "ALLDEBRID_AD: «{}» is the debrid 10-second advert padded with zeros, not the file",
                f.original_name
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u64, media: Option<FileMediaInfo>) -> CompletedFile {
        CompletedFile {
            original_name: "Rocky (1976).mkv".into(),
            publish_name: "x.mkv".into(),
            size,
            sha256: "0".repeat(64),
            sample_hash: None,
            original_path: vec![],
            media_info: media,
        }
    }

    fn advert_info() -> FileMediaInfo {
        FileMediaInfo {
            width: 640,
            height: 320,
            video_codec: "h264".into(),
            duration_secs: Some(10),
            container_ext: "mp4".into(),
            ..Default::default()
        }
    }

    #[test]
    fn recognises_the_advert() {
        let why = advert_in(&[file(6_394_281_517, Some(advert_info()))]).unwrap();
        assert!(why.starts_with("ALLDEBRID_AD"), "{why}");
        assert!(advert_in(&[file(20_971_520, Some(advert_info()))]).is_some());
    }

    #[test]
    fn real_files_pass() {
        assert!(advert_in(&[file(6_394_281_517, None)]).is_none());
        let mut film = advert_info();
        film.width = 1920;
        film.height = 1080;
        film.duration_secs = Some(7_140);
        film.container_ext = "mkv".into();
        assert!(advert_in(&[file(6_394_281_517, Some(film))]).is_none());
        // A real short 640×320 clip, or the advert file alone, is not this.
        let mut clip = advert_info();
        clip.duration_secs = Some(95);
        assert!(advert_in(&[file(30_000_000, Some(clip))]).is_none());
        assert!(advert_in(&[file(ADVERT_BYTES, Some(advert_info()))]).is_none());
    }
}
