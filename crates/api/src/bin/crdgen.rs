//! Writes the CRD YAML into `charts/aur-operator/crds/`, or to stdout with `-`.

use std::path::PathBuf;

use aur_operator_api::crd::{crd_yaml, crds};

fn main() -> std::io::Result<()> {
    let to_stdout = std::env::args().nth(1).as_deref() == Some("-");
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../charts/aur-operator/crds");
    if !to_stdout {
        std::fs::create_dir_all(&dir)?;
    }
    for crd in crds() {
        let yaml = crd_yaml(&crd);
        if to_stdout {
            print!("---\n{yaml}");
        } else {
            let name = crd.metadata.name.as_deref().expect("CRDs have names");
            std::fs::write(dir.join(format!("{name}.yaml")), yaml)?;
        }
    }
    Ok(())
}
