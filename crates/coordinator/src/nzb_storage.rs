//! Compact storage of the NZBs kept in the coordinator's `nzb/` directory
//! (zstd, level 3).
//!
//! The coordinator keeps one NZB per published file, for a long time and in
//! large numbers, so their size on disk matters. Only this local copy is
//! compressed: downloads, the Telegram backup and workers still see plain
//! XML. Measured on a 6 287-segment NZB (4.5 GB published, 571 441 bytes of
//! XML), see `docs/nzb-compression.md`:
//!
//! | codec      | size    | ratio | compress | decompress |
//! |------------|---------|-------|----------|------------|
//! | gzip -6    | 159 KB  | 3.6x  | 34 ms    | 13 ms      |
//! | zstd -3    | 137 KB  | 4.2x  | 23 ms    | 12 ms      |
//! | xz -6      | 127 KB  | 4.5x  | 763 ms   | 43 ms      |
//! | zstd -19   | 119 KB  | 4.8x  | 1.2 s    | 14 ms      |
//! | brotli -11 | 115 KB  | 5.0x  | 2.5 s    | 14 ms      |
//!
//! The hard floor is ~101 KB: every segment carries 128 random bits in its
//! Message-ID, which no codec can shrink. Higher levels only get ~13 % closer
//! to it, while their CPU time grows with the NZB: for a 215 GB upload
//! (27.8 MB of XML) level 19 took 79 s and level 3 took 0.6 s, on a
//! coordinator that may have a single vCPU.
//!
//! A 10 GB film's NZB (1.27 MB) is stored in 305 KB: 0.05 s and 6 MB of RAM
//! to compress, 10 ms to read back.
//!
//! Readers accept both formats, so NZBs stored by older versions (plain
//! `{id}.nzb`) keep working without any migration.

use std::io;

/// zstd level used for stored NZBs. See the module documentation.
pub const LEVEL: i32 = 3;
/// File extension of a stored (compressed) NZB, without the leading dot.
pub const EXTENSION: &str = "nzb.zst";

/// zstd frame magic number (RFC 8878 §3.1.1).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Compresses NZB XML for storage.
pub fn compress(xml: &[u8]) -> io::Result<Vec<u8>> {
    zstd::bulk::compress(xml, LEVEL)
}

/// Whether `bytes` (as read from disk) are a compressed NZB.
pub fn is_compressed(bytes: &[u8]) -> bool {
    bytes.starts_with(&ZSTD_MAGIC)
}

/// NZBs stored by older versions are plain XML files.
pub fn stored_path(dir: &std::path::Path, id: &str) -> std::path::PathBuf {
    let stored = dir.join(file_name(id));
    let legacy = dir.join(format!("{id}.nzb"));
    if !stored.exists() && legacy.exists() {
        legacy
    } else {
        stored
    }
}

/// Returns the NZB XML from bytes read from disk, compressed or plain.
///
/// Decompression never produces more than `max_xml_bytes` (a small file
/// cannot expand into gigabytes); larger content is an error.
pub fn decode(bytes: &[u8], max_xml_bytes: usize) -> io::Result<Vec<u8>> {
    if !is_compressed(bytes) {
        if bytes.len() > max_xml_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "NZB too large"));
        }
        return Ok(bytes.to_vec());
    }
    zstd::bulk::decompress(bytes, max_xml_bytes)
}

/// File name for a stored NZB called `base`: `"{base}.nzb.zst"`.
pub fn file_name(base: &str) -> String {
    format!("{base}.{EXTENSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_xml() -> Vec<u8> {
        let mut x = String::from("<nzb>\n");
        for i in 1..=500 {
            x.push_str(&format!(
                "   <segment bytes=\"739{i:03}\" number=\"{i}\">id{i}x7k2@example.net</segment>\n"
            ));
        }
        x.push_str("</nzb>\n");
        x.into_bytes()
    }

    #[test]
    fn round_trip_and_smaller() {
        let xml = sample_xml();
        let z = compress(&xml).unwrap();
        assert!(is_compressed(&z));
        assert!(z.len() * 4 < xml.len(), "{} vs {}", z.len(), xml.len());
        assert_eq!(decode(&z, xml.len()).unwrap(), xml);
    }

    #[test]
    fn plain_xml_passes_through() {
        let xml = sample_xml();
        assert!(!is_compressed(&xml));
        assert_eq!(decode(&xml, xml.len()).unwrap(), xml);
        assert!(decode(&xml, xml.len() - 1).is_err());
    }

    #[test]
    fn decompression_is_bounded() {
        let big = vec![b'a'; 10 * 1024 * 1024];
        let z = compress(&big).unwrap();
        assert!(z.len() < 4096);
        assert!(decode(&z, 1024 * 1024).is_err());
    }

    #[test]
    fn names() {
        assert_eq!(file_name("abc"), "abc.nzb.zst");
    }
}
