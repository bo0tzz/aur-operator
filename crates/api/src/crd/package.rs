use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Artifact, Condition, Phase, Time};

/// The publisher's finalizer on a Package that may have files in the repo: it
/// drops them from the repo before the Package goes.
pub const PUBLISHER_FINALIZER: &str = "aur-operator.bo0tzz.me/publisher";

/// Setting this annotation on a Package to a new value asks for one rebuild
/// of its published version.
pub const REBUILD_ANNOTATION: &str = "aur-operator.bo0tzz.me/rebuild";

/// One pkgbase built for one profile, derived by the controller. Named
/// `{profile}.{pkgbase}`, sanitized when the pkgbase isn't a valid object name.
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "aur-operator.bo0tzz.me",
    version = "v1alpha1",
    kind = "Package",
    doc = "One pkgbase built for one profile, derived by the controller.",
    namespaced,
    status = "PackageStatus",
    shortname = "pkg",
    category = "aur-operator",
    printcolumn = r#"{"name":"Pkgbase","type":"string","jsonPath":".spec.pkgbase"}"#,
    printcolumn = r#"{"name":"Profile","type":"string","jsonPath":".spec.profile"}"#,
    printcolumn = r#"{"name":"Upstream","type":"string","jsonPath":".status.upstream.version"}"#,
    printcolumn = r#"{"name":"Published","type":"string","jsonPath":".status.published.version"}"#,
    printcolumn = r#"{"name":"Last build","type":"string","jsonPath":".status.lastBuild.phase"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct PackageSpec {
    /// The real pkgbase, even when the object name is sanitized.
    pub pkgbase: String,
    pub profile: String,
    pub source: PackageSourceRef,
    /// The review gate hook; not used in the MVP. The gate writes this with
    /// its own server-side-apply field manager. The controller leaves it
    /// out of its applies, so it never owns these fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<Review>,
}

/// Where the PKGBUILD comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PackageSourceRef {
    pub kind: PackageSourceKind,
    /// The `PackageSource`'s name, when `kind` is `packageSource`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_source: Option<String>,
    /// Git URL: `https://aur.archlinux.org/{pkgbase}.git` for the AUR, the
    /// `PackageSource`'s URL otherwise.
    pub url: String,
    /// Directory of the PKGBUILD in the repo. Empty for the AUR.
    #[serde(default)]
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PackageSourceKind {
    Aur,
    PackageSource,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    /// When true, the controller only builds commits up to `approvedCommit`.
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub approved_commit: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PackageStatus {
    /// Who wants it. Not ownerReferences: removal needs a grace period.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wanted_by: Vec<WantedBy>,
    /// Set when `wantedBy` becomes empty; the Package is deleted after a grace period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unwanted_since: Option<Time>,
    /// From `.SRCINFO` at `upstream.commit`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pkgnames: Vec<String>,
    /// AUR/source dependencies, from `.SRCINFO` at `upstream.commit`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<Dependency>,
    /// Requirements from `.SRCINFO` that no official repo package, Package or
    /// source meets. The Package isn't built while any remain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_depends: Vec<String>,
    /// The `metadata.generation` whose `spec.source` `pkgnames`, `dependsOn`,
    /// `unresolvedDepends` and `upstream` were read from. The Package isn't
    /// built while it lags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// The latest state seen in the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamState>,
    /// For an AUR Package: what the controller last read from the AUR, so it
    /// needn't read it again after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aur: Option<AurRead>,
    /// The entries of `published.needs` that the official repos and this
    /// profile's Packages no longer meet, as of the last planning round.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_needs: Vec<String>,
    /// What the repo serves now. Cleared when its files go missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<Published>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_build: Option<LastBuild>,
    /// `Ready`, `Building`, `BuildFailed`, `Blocked`, `ArtifactMissing`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WantedBy {
    pub kind: WantedByKind,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum WantedByKind {
    /// A host reports one of its pkgnames.
    PackageSet,
    /// Another wanted Package depends on it.
    Package,
    /// The operator itself: built-in packages such as `aur-operator-reporter`,
    /// which every profile's repo always contains.
    Operator,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Dependency {
    /// The `Package` that provides it.
    pub package: String,
    /// As written in `depends`/`makedepends`/`checkdepends`, e.g. `foo>=2`.
    pub requirement: String,
}

/// The upstream state `(commit, version, vcsRef)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamState {
    pub commit: String,
    pub version: String,
    /// For VCS packages: the upstream ref from `git ls-remote`. Empty otherwise.
    #[serde(default)]
    pub vcs_ref: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AurRead {
    /// The pkgbase's `LastModified` in the AUR RPC when `commit` was read.
    pub last_modified: i64,
    /// The repo `commit` was read from.
    pub url: String,
    /// The repo's HEAD.
    pub commit: String,
    pub checked_at: Time,
    /// `.SRCINFO` at `commit`.
    pub srcinfo: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Published {
    #[serde(flatten)]
    pub state: UpstreamState,
    /// The `PackageBuild` that produced it.
    pub build: String,
    pub at: Time,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    /// The files of the publication before, next to the artifacts, which
    /// pruning keeps for hosts whose database still lists them. Unset for a
    /// publication recorded before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_files: Option<Vec<String>>,
    /// The build's `pkgrel` in place of the PKGBUILD's, if it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkgrel: Option<String>,
    /// What the packages were built against and need at run time: sonames as
    /// makepkg writes them (`libfoo.so=1-64`), and language versions from
    /// their install paths (`python=3.13`, `perl=5.40`, `ruby=3.4`, `ghc=9.6.6`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// The sonames of the libraries in `usr/lib` and `usr/lib32`, in the form of `needs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provides: Vec<String>,
    /// The build's `staleNeeds`: a rebuild for these was tried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_needs: Vec<String>,
    /// The build's `rebuildRequest`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rebuild_request: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LastBuild {
    pub name: String,
    pub phase: Phase,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller apply built from the typed spec must not claim the gate's field.
    #[test]
    fn controller_payload_omits_review() {
        let spec = PackageSpec {
            pkgbase: "paru".into(),
            profile: "znver4".into(),
            source: PackageSourceRef {
                kind: PackageSourceKind::Aur,
                package_source: None,
                url: "https://aur.archlinux.org/paru.git".into(),
                path: String::new(),
            },
            review: None,
        };
        let json = serde_json::to_value(Package::new("znver4.paru", spec)).unwrap();
        assert!(json["spec"].get("review").is_none(), "{json}");
    }
}
