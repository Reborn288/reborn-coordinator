//! `reborn-coordinator-release <version> <base-url> <out.json> <target>=<file>...`
//!
//! Writes the update manifest (`latest.json`) that coordinators read from
//! `https://github.com/Reborn288/reborn-coordinator/releases/latest/download/latest.json`.
//! Each `<target>` is an updater target key such as `linux-x86_64-coordinator`
//! and `<file>` the raw binary published as `<base-url>/<file name>`.
//!
//! The signing key (hex PKCS#8 Ed25519, the same key as the Reborn tool's
//! releases) is read only from `REBORN_SIGNING_KEY`. With
//! `REBORN_REQUIRE_SIGNATURE=1` an unsigned manifest is refused.

use reborn_updater::{ReleaseManifest, TargetArtifact, crypto};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

fn sha256_hex(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)))
}

/// Builds the manifest; `signing_key` signs every target when present.
fn manifest(
    version: &str,
    base_url: &str,
    files: &[(String, String)],
    signing_key: Option<&str>,
) -> Result<ReleaseManifest, String> {
    let version = version.trim_start_matches('v');
    if files.is_empty() {
        return Err("no targets".into());
    }
    let mut targets = BTreeMap::new();
    for (target, file) in files {
        let path = Path::new(file);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("{file}: not a file name"))?;
        let sha256 = sha256_hex(path)?;
        let signature = signing_key
            .map(|k| crypto::sign_artifact(k, target, version, &sha256))
            .transpose()?;
        let artifact = TargetArtifact {
            url: format!("{}/{name}", base_url.trim_end_matches('/')),
            sha256,
            signature,
        };
        if targets.insert(target.clone(), artifact).is_some() {
            return Err(format!("duplicate target {target}"));
        }
    }
    Ok(ReleaseManifest {
        version: version.to_string(),
        pub_date: None,
        notes: None,
        release_url: Some(format!(
            "https://github.com/Reborn288/reborn-coordinator/releases/tag/v{version}"
        )),
        targets,
        archives: BTreeMap::new(),
    })
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [version, base_url, out, rest @ ..] = args.as_slice() else {
        return Err(
            "usage: reborn-coordinator-release <version> <base-url> <out.json> <target>=<file>..."
                .into(),
        );
    };
    let files = rest
        .iter()
        .map(|a| {
            a.split_once('=')
                .map(|(t, f)| (t.to_string(), f.to_string()))
                .ok_or_else(|| format!("expected <target>=<file>, got {a}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let key = std::env::var("REBORN_SIGNING_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty());
    let required = matches!(
        std::env::var("REBORN_REQUIRE_SIGNATURE").as_deref(),
        Ok("1" | "true" | "yes")
    );
    if key.is_none() {
        if required {
            return Err("REBORN_SIGNING_KEY is required for a signed manifest".into());
        }
        eprintln!("warning: REBORN_SIGNING_KEY not set; the manifest is unsigned");
    }
    let m = manifest(version, base_url, &files, key.as_deref())?;
    let json = serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?;
    std::fs::write(out, json + "\n").map_err(|e| format!("{out}: {e}"))?;
    println!(
        "{out}: version {} with {} signed={}",
        m.version,
        m.targets.keys().cloned().collect::<Vec<_>>().join(", "),
        key.is_some()
    );
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_targets_verify_with_the_public_key() {
        let kp = crypto::generate_keypair().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("reborn-coordinator-x86_64-linux");
        std::fs::write(&bin, b"binary").unwrap();
        let files = [(
            "linux-x86_64-coordinator".to_string(),
            bin.display().to_string(),
        )];
        let m = manifest(
            "v0.2.0",
            "https://example.test/dl/",
            &files,
            Some(&kp.private_key_pkcs8_hex),
        )
        .unwrap();
        assert_eq!(m.version, "0.2.0");
        let t = &m.targets["linux-x86_64-coordinator"];
        assert_eq!(
            t.url,
            "https://example.test/dl/reborn-coordinator-x86_64-linux"
        );
        assert_eq!(t.sha256, sha256_hex(&bin).unwrap());
        crypto::verify_artifact(
            &kp.public_key_hex,
            "linux-x86_64-coordinator",
            "0.2.0",
            &t.sha256,
            t.signature.as_deref().unwrap(),
        )
        .unwrap();
        assert!(manifest("0.2.0", "u", &[], None).is_err());
    }
}
