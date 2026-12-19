//! Debrid adverts reported as finished uploads.
//!
//! When AllDebrid cannot serve a link it may send its own 10-second advert
//! (a 155 153-byte, 640×320 H.264/AAC MP4) followed by zeros up to the
//! announced size. Between 2026-12-06 and 2026-12-16 workers posted 534 of
//! them as films and episodes. Updated workers refuse them before posting;
//! older ones still report them, so the coordinator recognises the
//! advert by the technical details the worker read from the file and treats
//! the result as a hoster link reported down instead of publishing it.
//!
//! Since about 2026-12-06 there is a second kind (826 published by
//! 2026-12-19, removed by hand): a Matroska file whose header claims the
//! length of the real film and whose body repeats the advert up to the
//! announced size, with no zeros. Workers from the release after 0.1.44
//! recognise it by its header bytes; for older ones [`is_looped_advert`]
//! uses the technical sheet. Checked on every look-alike in the catalog on
//! 2026-12-19, it matched 821 of the 826 adverts and none of the 3 622 real
//! files that share most of its traits.

#[cfg(test)]
use reborn_protocol::{AudioStreamInfo, SubtitleStreamInfo};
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

/// Whether a file named `name` with technical sheet `m` is the looped
/// Matroska advert: 1280×720 H.264 with one untagged AAC stereo track, no
/// subtitles, no title, and a length in whole tens of seconds, asked for as
/// something other than 720p. Real releases with this sheet are 720p ones
/// (named so) or carry languages, subtitles or a title.
pub fn is_looped_advert(name: &str, m: &FileMediaInfo) -> bool {
    let untagged = |l: &str| l.is_empty() || l.eq_ignore_ascii_case("und");
    let one_stereo_aac = matches!(
        m.audio.as_slice(),
        [a] if a.codec.eq_ignore_ascii_case("AAC") && a.channels == 2 && untagged(&a.language)
    );
    m.container_ext.eq_ignore_ascii_case("mkv")
        && m.width == 1280
        && m.height == 720
        && m.video_codec.eq_ignore_ascii_case("h264")
        && one_stereo_aac
        && m.subtitles.is_empty()
        && m.container_title.trim().is_empty()
        && m.duration_secs.is_some_and(|d| d >= 10 && d % 10 == 0)
        && !name.to_ascii_lowercase().contains("720p")
}

/// Why `files` are not the content, if one of them is an advert.
pub fn advert_in(files: &[CompletedFile]) -> Option<String> {
    files.iter().find_map(|f| {
        let m = f.media_info.as_ref()?;
        if is_advert(f.size, m) {
            Some(format!(
                "ALLDEBRID_AD: «{}» is the debrid 10-second advert padded with zeros, not the file",
                f.original_name
            ))
        } else if is_looped_advert(&f.original_name, m) {
            Some(format!(
                "ALLDEBRID_AD: «{}» looks like the debrid advert looped in a Matroska file, not the file",
                f.original_name
            ))
        } else {
            None
        }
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

    fn named(name: &str, size: u64, media: FileMediaInfo) -> CompletedFile {
        CompletedFile {
            original_name: name.into(),
            ..file(size, Some(media))
        }
    }

    /// Sheet of «En el corazón de la bestia (2026)» as posted on 2026-12-19.
    fn looped_info() -> FileMediaInfo {
        FileMediaInfo {
            width: 1280,
            height: 720,
            video_codec: "h264".into(),
            audio: vec![AudioStreamInfo {
                codec: "AAC".into(),
                channels: 2,
                language: String::new(),
            }],
            duration_secs: Some(6_280),
            container_ext: "mkv".into(),
            ..Default::default()
        }
    }

    const ASKED_1080P: &str = "En el corazón de la bestia (2026) [tmdbid=1263337] 1080p [spa, eng] [EAC3, EAC3] [6ch, 6ch] (h264) (6,42 G).mkv";

    #[test]
    fn recognises_the_looped_advert() {
        let why = advert_in(&[named(ASKED_1080P, 6_896_505_216, looped_info())]).unwrap();
        assert!(why.starts_with("ALLDEBRID_AD"), "{why}");
        let mut und = looped_info();
        und.audio[0].language = "und".into();
        assert!(advert_in(&[named(ASKED_1080P, 6_896_505_216, und)]).is_some());
    }

    #[test]
    fn real_720p_look_alikes_pass() {
        let ok =
            |m: FileMediaInfo, name: &str| advert_in(&[named(name, 2_000_000_000, m)]).is_none();
        // A 720p release with the same sheet.
        assert!(ok(looped_info(), "Serie 01x01 720p [AAC] [2ch] (h264).mkv"));
        // Language, subtitles or a title.
        let mut spa = looped_info();
        spa.audio[0].language = "spa".into();
        assert!(ok(spa, ASKED_1080P));
        let mut subs = looped_info();
        subs.subtitles = vec![SubtitleStreamInfo {
            language: "spa".into(),
            forced: false,
        }];
        assert!(ok(subs, ASKED_1080P));
        let mut title = looped_info();
        title.container_title = "wolfmax4k.com".into();
        assert!(ok(title, ASKED_1080P));
        // A length that is not whole tens of seconds, or unknown.
        let mut odd = looped_info();
        odd.duration_secs = Some(6_283);
        assert!(ok(odd, ASKED_1080P));
        let mut none = looped_info();
        none.duration_secs = None;
        assert!(ok(none, ASKED_1080P));
        // Other codecs or tracks.
        let mut hevc = looped_info();
        hevc.video_codec = "h265".into();
        assert!(ok(hevc, ASKED_1080P));
        let mut two = looped_info();
        two.audio.push(two.audio[0].clone());
        assert!(ok(two, ASKED_1080P));
        let mut mp4 = looped_info();
        mp4.container_ext = "mp4".into();
        assert!(ok(mp4, ASKED_1080P));
    }
}
