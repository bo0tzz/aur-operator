use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use pgp::composed::{Deserializable, SignedPublicKey};
use pgp::types::KeyDetails;

/// The primary key fingerprints in an OpenPGP key file, armored or binary.
pub fn fingerprints(path: &Path) -> Result<Vec<String>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let (keys, _) = SignedPublicKey::from_reader_many(file).with_context(|| format!("reading {}", path.display()))?;
    keys.map(|key| Ok(format!("{:X}", key?.fingerprint())))
        .collect::<Result<_>>()
        .with_context(|| format!("parsing {}", path.display()))
}
