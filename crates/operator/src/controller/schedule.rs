//! When a Package needs a build, without I/O (`docs/design.md` § Package,
//! "Rules for the controller"), and the conditions that show why.

use std::time::Duration;

use std::cmp::Ordering;

use aur_operator_api::crd::{
    BuildProfile, BuildReason, BuildSource, Condition, Package, PackageBuild, PackageBuildSpec, Phase, Published,
    REBUILD_ANNOTATION, Time, UpstreamState, condition,
};
use k8s_openapi::api::core::v1::ResourceRequirements;
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::ResourceExt;
use kube::api::ObjectMeta;

use super::deps::satisfied_by;
use crate::names::{build_name, build_number};
use crate::publisher::is_vcs;
use crate::publisher::vercmp::{next_pkgrel, pkgrel, vercmp, with_pkgrel};

/// The annotation on a PackageBuild that counts the tries for its upstream state.
pub const ATTEMPT_ANNOTATION: &str = "aur-operator.bo0tzz.me/attempt";
/// The label on a PackageBuild naming its Package.
pub const PACKAGE_LABEL: &str = "aur-operator.bo0tzz.me/package";

/// Retry settings.
#[derive(Clone, Copy, Debug)]
pub struct Retries {
    /// Tries per upstream state.
    pub max_attempts: u32,
    /// The wait after the first failure; each later one waits 4 times longer.
    pub backoff: Duration,
}

impl Default for Retries {
    fn default() -> Self {
        Retries {
            max_attempts: 3,
            backoff: Duration::from_secs(5 * 60),
        }
    }
}

/// What a Package needs now.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Nobody wants it; it isn't rebuilt.
    Unwanted,
    /// The planner hasn't seen its source yet.
    NoUpstream,
    /// Its profile is missing.
    NoProfile,
    /// A build for it is pending or running.
    Building { build: String },
    /// The repo serves the upstream state.
    UpToDate,
    /// Waiting on the review gate or on dependencies.
    Blocked { reason: &'static str, message: String },
    /// The last try failed; the next one may start at `at`.
    Backoff { build: String, attempt: u32, at: Timestamp },
    /// Every try for this upstream state failed.
    GaveUp { build: String, attempts: u32 },
    /// A build should start.
    Due { reason: BuildReason, attempt: u32 },
}

/// The attempt count recorded on a build (1 when missing).
pub fn attempt(build: &PackageBuild) -> u32 {
    build
        .annotations()
        .get(ATTEMPT_ANNOTATION)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1)
}

fn profile_resources(profile: &BuildProfile) -> ResourceRequirements {
    profile.spec.resources.clone().unwrap_or_default()
}

pub fn phase(build: &PackageBuild) -> Phase {
    build.status.as_ref().map(|s| s.phase).unwrap_or_default()
}

pub fn is_terminal(phase: Phase) -> bool {
    matches!(phase, Phase::Succeeded | Phase::Failed)
}

/// Is this build for this upstream state?
pub fn builds_state(build: &PackageBuild, state: &UpstreamState) -> bool {
    build.spec.source.commit == state.commit
        && build.spec.version == state.version
        && build.spec.vcs_ref == state.vcs_ref
}

/// The newest of a Package's builds, by build number.
pub fn newest<'a>(package: &str, builds: &[&'a PackageBuild]) -> Option<&'a PackageBuild> {
    builds
        .iter()
        .filter_map(|b| Some((build_number(package, &b.name_any())?, *b)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, b)| b)
}

/// Why the upstream state needs a build, or None when the repo serves it.
///
/// A new version is an update. A new commit with the same version is not
/// (the way pacman and paru see it), unless that version isn't published.
/// VCS packages set their version at build time, so the publisher records
/// the built one and they go by `vcsRef`, or by commit when no git source
/// is watched. A published version is built again when one of its needs went
/// stale that no build has tried yet, or when the rebuild annotation has a
/// value no build has seen.
pub fn due_reason(package: &Package) -> Option<BuildReason> {
    let status = package.status.as_ref()?;
    let up = status.upstream.as_ref()?;
    let Some(published) = &status.published else {
        return Some(BuildReason::New);
    };
    if is_vcs(&package.spec.pkgbase) {
        if !serves_vcs_state(published, up) {
            return Some(BuildReason::Vcs);
        }
    } else if published.state.version != up.version {
        return Some(BuildReason::Update);
    }
    let new_stale = status.stale_needs.iter().any(|n| !published.stale_needs.contains(n));
    let request = rebuild_request(package);
    let requested = !request.is_empty() && request != published.rebuild_request;
    (new_stale || requested).then_some(BuildReason::Rebuild)
}

fn serves_vcs_state(published: &Published, up: &UpstreamState) -> bool {
    if up.vcs_ref.is_empty() {
        published.state.commit == up.commit
    } else {
        published.state.vcs_ref == up.vcs_ref
    }
}

fn rebuild_request(package: &Package) -> &str {
    package.annotations().get(REBUILD_ANNOTATION).map_or("", |v| v.trim())
}

/// The version of the published files: `state.version` with the build's pkgrel.
fn served_version(published: &Published) -> String {
    match &published.pkgrel {
        Some(rel) if !published.state.version.is_empty() => with_pkgrel(&published.state.version, rel),
        _ => published.state.version.clone(),
    }
}

/// The pkgrel a build of the upstream state needs so that pacman sees it as
/// newer than what the repo serves, or None when the PKGBUILD's will do.
fn build_pkgrel(pkgbase: &str, up: &UpstreamState, published: Option<&Published>) -> Option<String> {
    let published = published?;
    if is_vcs(pkgbase) {
        // pkgver() will most likely give the published version again.
        return serves_vcs_state(published, up).then(|| next_pkgrel(pkgrel(&published.state.version)));
    }
    let served = served_version(published);
    if vercmp(&up.version, &served) == Ordering::Greater {
        return None;
    }
    let same_pkgver = vercmp(&with_pkgrel(&up.version, "0"), &with_pkgrel(&served, "0")) == Ordering::Equal;
    same_pkgver.then(|| next_pkgrel(pkgrel(&served)))
}

/// Is a dependency's requirement met by what the repo publishes now?
///
/// A requirement on one of the dependency's pkgnames is checked against the
/// published version. One met through `provides` only needs the dependency
/// to be published, since the published provides aren't recorded.
fn requirement_met(requirement: &str, dep: &Package) -> bool {
    let Some(status) = &dep.status else { return false };
    let Some(published) = &status.published else {
        return false;
    };
    let name = super::deps::Dep::parse(requirement).name;
    if status.pkgnames.iter().any(|p| p == name) {
        let none: &[&str] = &[];
        satisfied_by(requirement, name, &served_version(published), none)
    } else {
        true
    }
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

/// Decides what a Package needs. `builds` are its PackageBuilds, `dep` looks
/// up another Package by name, and `profile` is its BuildProfile, if that exists.
///
/// A failed build holds the Package back only while the profile still has the
/// resources the build ran with: with other resources the outcome may differ,
/// so the tries start over.
pub fn decide<'a>(
    package: &Package,
    builds: &[&PackageBuild],
    dep: impl Fn(&str) -> Option<&'a Package>,
    profile: Option<&BuildProfile>,
    retries: Retries,
    now: Timestamp,
) -> Decision {
    let name = package.name_any();
    let Some(status) = &package.status else {
        return Decision::NoUpstream;
    };
    if status.wanted_by.is_empty() || package.metadata.deletion_timestamp.is_some() {
        return Decision::Unwanted;
    }
    let Some(profile) = profile else {
        return Decision::NoProfile;
    };
    let Some(up) = &status.upstream else {
        return Decision::NoUpstream;
    };
    if let Some(running) = builds.iter().find(|b| !is_terminal(phase(b))) {
        return Decision::Building {
            build: running.name_any(),
        };
    }
    if status.observed_generation != package.metadata.generation {
        return Decision::Blocked {
            reason: "SourceChanged",
            message: "waiting for the planner to read the new spec.source".into(),
        };
    }
    let Some(reason) = due_reason(package) else {
        return Decision::UpToDate;
    };
    if !status.unresolved_depends.is_empty() {
        return Decision::Blocked {
            reason: "UnresolvedDependencies",
            message: format!("nothing provides {}", status.unresolved_depends.join(", ")),
        };
    }
    if let Some(review) = &package.spec.review
        && review.required
        && review.approved_commit != up.commit
    {
        return Decision::Blocked {
            reason: "ReviewRequired",
            message: format!("commit {} waits for review", short(&up.commit)),
        };
    }

    let mut attempt_no = 1;
    let mut retry = false;
    if let Some(last) = newest(&name, builds)
        && builds_state(last, up)
        && phase(last) == Phase::Failed
        && last.spec.resources.as_ref() == Some(&profile_resources(profile))
        && last.spec.stale_needs == status.stale_needs
        && last.spec.rebuild_request == rebuild_request(package)
    {
        let tries = attempt(last);
        if tries >= retries.max_attempts {
            return Decision::GaveUp {
                build: last.name_any(),
                attempts: tries,
            };
        }
        let finished = last
            .status
            .as_ref()
            .and_then(|s| s.finished_at.clone())
            .or(last.metadata.creation_timestamp.clone())
            .map(|t| t.0)
            .unwrap_or(now);
        let wait = retries.backoff.saturating_mul(4u32.saturating_pow(tries - 1));
        let at = finished
            .checked_add(SignedDuration::try_from(wait).unwrap_or(SignedDuration::MAX))
            .unwrap_or(Timestamp::MAX);
        if at > now {
            return Decision::Backoff {
                build: last.name_any(),
                attempt: tries,
                at,
            };
        }
        attempt_no = tries + 1;
        retry = true;
    }

    let waiting: Vec<String> = status
        .depends_on
        .iter()
        .filter(|d| !dep(&d.package).is_some_and(|p| requirement_met(&d.requirement, p)))
        .map(|d| format!("{} ({})", d.package, d.requirement))
        .collect();
    if !waiting.is_empty() {
        return Decision::Blocked {
            reason: "WaitingForDependencies",
            message: format!("waiting for {} to be published", waiting.join(", ")),
        };
    }

    Decision::Due {
        reason: if retry { BuildReason::Retry } else { reason },
        attempt: attempt_no,
    }
}

/// The next build number: one past the highest one seen.
pub fn next_build_number(package: &Package, builds: &[&PackageBuild]) -> u64 {
    let name = package.name_any();
    let from_builds = builds.iter().filter_map(|b| build_number(&name, &b.name_any()));
    let from_status = package
        .status
        .as_ref()
        .and_then(|s| s.last_build.as_ref())
        .and_then(|l| build_number(&name, &l.name));
    from_builds.chain(from_status).max().map_or(1, |n| n + 1)
}

/// A new PackageBuild for the Package's upstream state.
pub fn new_build(
    package: &Package,
    n: u64,
    profile: &BuildProfile,
    reason: BuildReason,
    attempt: u32,
) -> Option<PackageBuild> {
    let status = package.status.as_ref()?;
    let up = status.upstream.as_ref()?;
    let name = package.name_any();
    let mut build = PackageBuild::new(
        &build_name(&name, n),
        PackageBuildSpec {
            package: name.clone(),
            pkgbase: package.spec.pkgbase.clone(),
            profile: package.spec.profile.clone(),
            arch: profile.spec.arch,
            source: BuildSource {
                url: package.spec.source.url.clone(),
                commit: up.commit.clone(),
                path: package.spec.source.path.clone(),
            },
            version: up.version.clone(),
            vcs_ref: up.vcs_ref.clone(),
            pkgnames: status.pkgnames.clone(),
            reason,
            pkgrel: build_pkgrel(&package.spec.pkgbase, up, status.published.as_ref()),
            stale_needs: status.stale_needs.clone(),
            rebuild_request: rebuild_request(package).to_owned(),
            resources: Some(profile_resources(profile)),
        },
    );
    build.metadata = ObjectMeta {
        name: build.metadata.name.take(),
        namespace: package.namespace(),
        labels: Some([(PACKAGE_LABEL.to_owned(), label_value(&name))].into()),
        annotations: Some([(ATTEMPT_ANNOTATION.to_owned(), attempt.to_string())].into()),
        owner_references: Some(vec![kube::Resource::controller_owner_ref(package, &())?]),
        ..Default::default()
    };
    Some(build)
}

/// The parent and the link of a new build's trace, from the Package's and
/// the previous build's `traceparent`. A retry continues the try before it,
/// so it stays in whichever trace that one was in; a rebuild is its own.
pub fn trace_origin<'a>(
    reason: BuildReason,
    package: Option<&'a str>,
    previous: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    match reason {
        BuildReason::Retry => (previous.or(package), None),
        BuildReason::New | BuildReason::Update | BuildReason::Vcs => (package, None),
        BuildReason::Rebuild | BuildReason::Manual => (None, package),
    }
}

/// A label value for a name, which may be longer than a label allows.
pub fn label_value(name: &str) -> String {
    if name.len() <= 63 {
        name.to_owned()
    } else {
        crate::names::job_name(name)
    }
}

/// Why a build whose Job doesn't exist yet no longer matches its Package: a
/// different source or upstream state, or a commit the review gate no longer
/// allows. None when it may still start.
pub fn superseded(build: &PackageBuild, package: &Package) -> Option<String> {
    let src = &build.spec.source;
    if src.url != package.spec.source.url || src.path != package.spec.source.path {
        return Some("the Package's source changed".into());
    }
    let up = package.status.as_ref().and_then(|s| s.upstream.as_ref());
    if up.is_none_or(|up| up.commit != src.commit || up.vcs_ref != build.spec.vcs_ref) {
        return Some("the Package's upstream state changed".into());
    }
    if let Some(review) = &package.spec.review
        && review.required
        && review.approved_commit != src.commit
    {
        return Some(format!("commit {} is no longer approved", short(&src.commit)));
    }
    None
}

/// The builds to delete: all but the newest and, if older, the newest failed one.
pub fn prune(package: &str, builds: &[&PackageBuild]) -> Vec<String> {
    let Some(newest) = newest(package, builds) else {
        return Vec::new();
    };
    let failed: Vec<&PackageBuild> = builds.iter().copied().filter(|b| phase(b) == Phase::Failed).collect();
    let newest_failed = self::newest(package, &failed);
    let keep = |b: &PackageBuild| {
        b.name_any() == newest.name_any() || newest_failed.is_some_and(|f| f.name_any() == b.name_any())
    };
    builds
        .iter()
        .filter(|b| !keep(b) && is_terminal(phase(b)))
        .map(|b| b.name_any())
        .collect()
}

/// A condition with `lastTransitionTime` kept from `old` when the status didn't change.
fn condition_at(old: &[Condition], type_: &str, status: bool, reason: &str, message: String, now: &Time) -> Condition {
    let status = if status { "True" } else { "False" }.to_owned();
    let last_transition_time = old
        .iter()
        .find(|c| c.type_ == type_ && c.status == status)
        .map(|c| c.last_transition_time.clone())
        .unwrap_or_else(|| now.clone());
    Condition {
        type_: type_.to_owned(),
        status,
        reason: reason.to_owned(),
        message,
        last_transition_time,
        observed_generation: None,
    }
}

/// The controller's conditions for a decision: `Ready`, `Building`,
/// `BuildFailed` and `Blocked`. Other conditions in `old` (the publisher's
/// `ArtifactMissing`) are kept as they are.
pub fn conditions(
    old: &[Condition],
    decision: &Decision,
    package: &Package,
    builds: &[&PackageBuild],
    retries: Retries,
    now: &Time,
) -> Vec<Condition> {
    let status = package.status.as_ref();
    let up = status.and_then(|s| s.upstream.as_ref());
    let state = |b: &PackageBuild| {
        format!(
            "{} (commit {}{})",
            b.spec.version,
            short(&b.spec.source.commit),
            if b.spec.vcs_ref.is_empty() {
                String::new()
            } else {
                format!(", upstream {}", short(&b.spec.vcs_ref))
            }
        )
    };
    let failed_detail = |build: &str| {
        let b = builds.iter().find(|b| b.name_any() == build);
        let message = b
            .and_then(|b| b.status.as_ref())
            .map(|s| s.message.trim().trim_end_matches('.'))
            .filter(|m| !m.is_empty())
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        let log = b
            .and_then(|b| b.status.as_ref())
            .and_then(|s| s.log_url.clone())
            .map(|l| format!(" Log: {l}"))
            .unwrap_or_default();
        let st = b.map(|b| state(b)).unwrap_or_default();
        (st, message, log)
    };

    let (ready, ready_reason, ready_msg) = match decision {
        Decision::UpToDate => (true, "Published", String::new()),
        Decision::Unwanted => (
            false,
            "Unwanted",
            "no host reports it and no package depends on it".into(),
        ),
        Decision::NoUpstream => (false, "NoUpstream", "its source hasn't been read yet".into()),
        Decision::NoProfile => (
            false,
            "NoProfile",
            format!("BuildProfile {} doesn't exist", package.spec.profile),
        ),
        Decision::Building { build } => (false, "Building", format!("{build} is building")),
        Decision::Blocked { reason, message } => (false, *reason, message.clone()),
        Decision::Backoff { .. } | Decision::GaveUp { .. } => (false, "BuildFailed", String::new()),
        Decision::Due { .. } => (false, "BuildDue", "a build is queued".into()),
    };
    let ready_msg = match (ready, up) {
        (true, Some(up)) => format!("{} is published", up.version),
        _ => ready_msg,
    };

    let (failed, failed_reason, failed_msg) = match decision {
        Decision::GaveUp { build, attempts } => {
            let (st, message, log) = failed_detail(build);
            (
                true,
                "RetriesExhausted",
                format!("build {build} failed {attempts} times for {st}, waiting for a new commit{message}.{log}"),
            )
        }
        Decision::Backoff { build, attempt, at } => {
            let (st, message, log) = failed_detail(build);
            (
                true,
                "Retrying",
                format!(
                    "build {build} failed ({attempt}/{}) for {st}, retrying at {at}{message}.{log}",
                    retries.max_attempts
                ),
            )
        }
        _ => (false, "NotFailing", String::new()),
    };

    let (blocked, blocked_reason, blocked_msg) = match decision {
        Decision::Blocked { reason, message } => (true, *reason, message.clone()),
        _ => (false, "NotBlocked", String::new()),
    };
    let (building, building_reason, building_msg) = match decision {
        Decision::Building { build } => (true, "Building", format!("{build} is building")),
        _ => (false, "Idle", String::new()),
    };

    let ours = [
        condition::READY,
        condition::BUILDING,
        condition::BUILD_FAILED,
        condition::BLOCKED,
    ];
    let mut out: Vec<Condition> = old
        .iter()
        .filter(|c| !ours.contains(&c.type_.as_str()))
        .cloned()
        .collect();
    out.push(condition_at(old, condition::READY, ready, ready_reason, ready_msg, now));
    out.push(condition_at(
        old,
        condition::BUILDING,
        building,
        building_reason,
        building_msg,
        now,
    ));
    out.push(condition_at(
        old,
        condition::BUILD_FAILED,
        failed,
        failed_reason,
        failed_msg,
        now,
    ));
    out.push(condition_at(
        old,
        condition::BLOCKED,
        blocked,
        blocked_reason,
        blocked_msg,
        now,
    ));
    out
}

/// Is the condition of this type `True`?
pub fn condition_true(conditions: &[Condition], type_: &str) -> bool {
    conditions.iter().any(|c| c.type_ == type_ && c.status == "True")
}

#[cfg(test)]
pub(crate) mod tests {
    use aur_operator_api::crd::{
        Dependency, PackageBuildStatus, PackageSourceKind, PackageSourceRef, PackageSpec, PackageStatus, Published,
        Review, WantedBy, WantedByKind,
    };

    use super::*;

    pub fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    pub fn state(commit: &str, version: &str) -> UpstreamState {
        UpstreamState {
            commit: commit.repeat(40 / commit.len().max(1)),
            version: version.into(),
            vcs_ref: String::new(),
        }
    }

    pub fn package(pkgbase: &str, up: Option<UpstreamState>, published: Option<UpstreamState>) -> Package {
        let mut p = Package::new(
            &format!("p.{pkgbase}"),
            PackageSpec {
                pkgbase: pkgbase.into(),
                profile: "p".into(),
                source: PackageSourceRef {
                    kind: PackageSourceKind::Aur,
                    package_source: None,
                    url: format!("https://aur.archlinux.org/{pkgbase}.git"),
                    path: String::new(),
                },
                review: None,
            },
        );
        p.metadata.namespace = Some("ns".into());
        p.metadata.uid = Some("uid".into());
        p.status = Some(PackageStatus {
            wanted_by: vec![WantedBy {
                kind: WantedByKind::PackageSet,
                name: "shiva".into(),
            }],
            pkgnames: vec![pkgbase.into()],
            upstream: up,
            published: published.map(|state| Published {
                state,
                build: format!("p.{pkgbase}.1"),
                at: Time(ts("2026-12-23T00:00:00Z")),
                artifacts: vec![],
                previous_files: None,
                pkgrel: None,
                needs: vec![],
                provides: vec![],
                stale_needs: vec![],
                rebuild_request: String::new(),
            }),
            ..Default::default()
        });
        p
    }

    pub fn profile(resources: Option<serde_json::Value>) -> BuildProfile {
        let spec = serde_json::json!({"arch": "x86_64", "resources": resources});
        BuildProfile::new("p", serde_json::from_value(spec).unwrap())
    }

    pub fn build(package: &Package, n: u64, phase: Phase, attempt: u32, finished: Option<&str>) -> PackageBuild {
        let mut b = new_build(package, n, &profile(None), BuildReason::New, attempt).unwrap();
        b.status = Some(PackageBuildStatus {
            phase,
            finished_at: finished.map(|f| Time(ts(f))),
            message: "makepkg failed".into(),
            log_url: Some(format!("/api/v1/builds/{}/log", b.name_any())),
            ..Default::default()
        });
        b
    }

    const NOW: &str = "2026-12-23T12:00:00Z";

    fn decide_simple(p: &Package, builds: &[&PackageBuild]) -> Decision {
        decide(p, builds, |_| None, Some(&profile(None)), Retries::default(), ts(NOW))
    }

    #[test]
    fn a_queued_build_is_superseded_by_changes_to_its_package() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let b = build(&p, 1, Phase::Pending, 1, None);
        assert_eq!(superseded(&b, &p), None);
        let mut moved = p.clone();
        moved.status.as_mut().unwrap().upstream = Some(state("b", "1-2"));
        assert!(superseded(&b, &moved).is_some());
        let mut resourced = p.clone();
        resourced.spec.source.url = "https://example.com/foo.git".into();
        assert!(superseded(&b, &resourced).is_some());
        let mut gated = p.clone();
        gated.spec.review = Some(Review {
            required: true,
            approved_commit: "b".repeat(40),
        });
        assert!(superseded(&b, &gated).unwrap().contains("no longer approved"));
    }

    #[test]
    fn new_and_updated_versions_are_due() {
        let p = package("foo", Some(state("a", "1-1")), None);
        assert_eq!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::New,
                attempt: 1
            }
        );
        let p = package("foo", Some(state("b", "2-1")), Some(state("a", "1-1")));
        assert_eq!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Update,
                attempt: 1
            }
        );
    }

    #[test]
    fn a_new_commit_with_the_same_version_is_not_an_update() {
        let p = package("foo", Some(state("b", "1-1")), Some(state("a", "1-1")));
        assert_eq!(decide_simple(&p, &[]), Decision::UpToDate);
    }

    #[test]
    fn vcs_packages_go_by_vcs_ref_then_commit() {
        let mut up = state("a", "r1-1");
        up.vcs_ref = "1".repeat(40);
        let mut published = state("a", "r9.gabc-1");
        published.vcs_ref = "1".repeat(40);
        let p = package("foo-git", Some(up.clone()), Some(published.clone()));
        assert_eq!(decide_simple(&p, &[]), Decision::UpToDate);
        let mut newer = up.clone();
        newer.vcs_ref = "2".repeat(40);
        let p = package("foo-git", Some(newer), Some(published.clone()));
        assert_eq!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Vcs,
                attempt: 1
            }
        );
        // No watched git source: a new commit counts.
        let p = package("foo-git", Some(state("b", "r1-1")), Some(state("a", "r9-1")));
        assert!(matches!(decide_simple(&p, &[]), Decision::Due { .. }));
    }

    fn published_mut(p: &mut Package) -> &mut Published {
        p.status.as_mut().unwrap().published.as_mut().unwrap()
    }

    fn rebuild_of(p: &Package) -> PackageBuild {
        new_build(p, 2, &profile(None), BuildReason::Rebuild, 1).unwrap()
    }

    #[test]
    fn a_stale_need_rebuilds_once_with_the_next_pkgrel() {
        let mut p = package("foo", Some(state("a", "1-1")), Some(state("a", "1-1")));
        p.status.as_mut().unwrap().stale_needs = vec!["libboost_filesystem.so=1.86.0-64".into()];
        assert_eq!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Rebuild,
                attempt: 1
            }
        );
        let b = rebuild_of(&p);
        assert_eq!(b.spec.pkgrel.as_deref(), Some("1.1"));
        assert_eq!(b.spec.version, "1-1");
        assert_eq!(b.spec.stale_needs, p.status.as_ref().unwrap().stale_needs);

        // Published by that build: the same stale need isn't rebuilt again.
        let published = published_mut(&mut p);
        published.pkgrel = Some("1.1".into());
        published.stale_needs = b.spec.stale_needs.clone();
        assert_eq!(decide_simple(&p, &[]), Decision::UpToDate);

        // Another one is, one pkgrel further.
        p.status.as_mut().unwrap().stale_needs.push("python=3.13".into());
        assert!(matches!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Rebuild,
                ..
            }
        ));
        assert_eq!(rebuild_of(&p).spec.pkgrel.as_deref(), Some("1.2"));
    }

    #[test]
    fn the_rebuild_annotation_asks_for_one_rebuild_per_value() {
        let mut p = package("foo", Some(state("a", "1-1")), Some(state("a", "1-1")));
        assert_eq!(decide_simple(&p, &[]), Decision::UpToDate);
        p.metadata.annotations = Some([(REBUILD_ANNOTATION.to_owned(), "1".to_owned())].into());
        assert!(matches!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Rebuild,
                ..
            }
        ));
        let b = rebuild_of(&p);
        assert_eq!(b.spec.rebuild_request, "1");
        published_mut(&mut p).rebuild_request = b.spec.rebuild_request;
        assert_eq!(decide_simple(&p, &[]), Decision::UpToDate);
    }

    #[test]
    fn a_dependency_pin_is_checked_against_the_rebuilt_release() {
        let mut dep = package("dep", Some(state("a", "2.0-1")), Some(state("a", "2.0-1")));
        published_mut(&mut dep).pkgrel = Some("1.1".into());
        assert!(requirement_met("dep>=2.0-1.1", &dep));
        assert!(!requirement_met("dep=2.0-1", &dep));
    }

    #[test]
    fn a_new_rebuild_request_gets_its_own_tries() {
        let mut p = package("foo", Some(state("a", "1-1")), Some(state("a", "1-1")));
        p.metadata.annotations = Some([(REBUILD_ANNOTATION.to_owned(), "1".to_owned())].into());
        let mut b = new_build(&p, 2, &profile(None), BuildReason::Rebuild, 3).unwrap();
        b.status = Some(PackageBuildStatus {
            phase: Phase::Failed,
            ..Default::default()
        });
        assert!(matches!(decide_simple(&p, &[&b]), Decision::GaveUp { .. }));
        p.metadata.annotations = Some([(REBUILD_ANNOTATION.to_owned(), "2".to_owned())].into());
        assert_eq!(
            decide_simple(&p, &[&b]),
            Decision::Due {
                reason: BuildReason::Rebuild,
                attempt: 1
            }
        );
    }

    #[test]
    fn an_update_gets_a_pkgrel_only_when_its_version_isnt_newer_than_the_published_file() {
        let mut p = package("foo", Some(state("b", "2-1")), Some(state("a", "1-1")));
        published_mut(&mut p).pkgrel = Some("1.1".into());
        assert_eq!(rebuild_of(&p).spec.pkgrel, None);

        // Upstream bumped to 1-1.1 after our own 1-1.1.
        let mut p = package("foo", Some(state("b", "1-1.1")), Some(state("a", "1-1")));
        published_mut(&mut p).pkgrel = Some("1.1".into());
        assert_eq!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Update,
                attempt: 1
            }
        );
        assert_eq!(rebuild_of(&p).spec.pkgrel.as_deref(), Some("1.2"));
    }

    #[test]
    fn a_vcs_rebuild_bumps_the_built_version() {
        let mut up = state("a", "r1-1");
        up.vcs_ref = "1".repeat(40);
        let mut published = state("a", "r9.gabc-1");
        published.vcs_ref = "1".repeat(40);
        let mut p = package("foo-git", Some(up.clone()), Some(published));
        p.status.as_mut().unwrap().stale_needs = vec!["libfoo.so=1-64".into()];
        assert!(matches!(
            decide_simple(&p, &[]),
            Decision::Due {
                reason: BuildReason::Rebuild,
                ..
            }
        ));
        assert_eq!(rebuild_of(&p).spec.pkgrel.as_deref(), Some("1.1"));

        // A new upstream ref builds a new version without one.
        p.status.as_mut().unwrap().upstream.as_mut().unwrap().vcs_ref = "2".repeat(40);
        assert_eq!(rebuild_of(&p).spec.pkgrel, None);
    }

    #[test]
    fn running_builds_block_new_ones() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let b = build(&p, 1, Phase::Running, 1, None);
        assert_eq!(
            decide_simple(&p, &[&b]),
            Decision::Building {
                build: "p.foo.1".into()
            }
        );
    }

    #[test]
    fn failures_retry_with_backoff_then_give_up() {
        let p = package("foo", Some(state("a", "1-1")), None);
        // 5 minutes after the first failure.
        let b1 = build(&p, 1, Phase::Failed, 1, Some("2026-12-23T11:58:00Z"));
        assert!(matches!(
            decide_simple(&p, &[&b1]),
            Decision::Backoff { attempt: 1, .. }
        ));
        let b1 = build(&p, 1, Phase::Failed, 1, Some("2026-12-23T11:50:00Z"));
        assert_eq!(
            decide_simple(&p, &[&b1]),
            Decision::Due {
                reason: BuildReason::Retry,
                attempt: 2
            }
        );
        // The second failure waits 20 minutes.
        let b2 = build(&p, 2, Phase::Failed, 2, Some("2026-12-23T11:50:00Z"));
        assert!(matches!(
            decide_simple(&p, &[&b1, &b2]),
            Decision::Backoff { attempt: 2, .. }
        ));
        let b3 = build(&p, 3, Phase::Failed, 3, Some("2026-12-23T01:00:00Z"));
        assert_eq!(
            decide_simple(&p, &[&b2, &b3]),
            Decision::GaveUp {
                build: "p.foo.3".into(),
                attempts: 3
            }
        );
        // A new upstream state starts over.
        let p2 = package("foo", Some(state("b", "1-2")), None);
        assert_eq!(
            decide_simple(&p2, &[&b2, &b3]),
            Decision::Due {
                reason: BuildReason::New,
                attempt: 1
            }
        );
    }

    #[test]
    fn new_profile_resources_start_the_tries_over() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let limit = |memory: &str| profile(Some(serde_json::json!({"limits": {"cpu": "4", "memory": memory}})));
        let decide_with = |b: &PackageBuild, profile: &BuildProfile| {
            decide(&p, &[b], |_| None, Some(profile), Retries::default(), ts(NOW))
        };
        let fresh = Decision::Due {
            reason: BuildReason::New,
            attempt: 1,
        };
        let failed = |profile: &BuildProfile| {
            let mut b = new_build(&p, 3, profile, BuildReason::Retry, 3).unwrap();
            b.status = Some(PackageBuildStatus {
                phase: Phase::Failed,
                finished_at: Some(Time(ts("2026-12-23T11:59:00Z"))),
                ..Default::default()
            });
            b
        };

        let gave_up = failed(&limit("8Gi"));
        assert!(matches!(
            decide_with(&gave_up, &limit("8Gi")),
            Decision::GaveUp { attempts: 3, .. }
        ));
        assert_eq!(decide_with(&gave_up, &limit("16Gi")), fresh);
        assert_eq!(decide_with(&gave_up, &profile(None)), fresh);

        let unlimited = failed(&profile(None));
        assert!(matches!(
            decide_with(&unlimited, &profile(None)),
            Decision::GaveUp { .. }
        ));
        assert!(matches!(
            decide_with(&unlimited, &profile(Some(serde_json::json!({})))),
            Decision::GaveUp { .. }
        ));
    }

    #[test]
    fn a_profile_without_resources_is_still_recorded() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let b = new_build(&p, 1, &profile(None), BuildReason::New, 1).unwrap();
        let spec = serde_json::to_value(&b.spec).unwrap();
        assert_eq!(spec["resources"], serde_json::json!({}));
        let read: PackageBuildSpec = serde_json::from_value(spec).unwrap();
        assert_eq!(read.resources, Some(ResourceRequirements::default()));
    }

    #[test]
    fn a_failed_build_with_no_recorded_resources_starts_the_tries_over() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let mut b = build(&p, 3, Phase::Failed, 3, Some("2026-12-23T11:59:00Z"));
        assert!(matches!(decide_simple(&p, &[&b]), Decision::GaveUp { .. }));
        b.spec.resources = None;
        assert_eq!(
            decide_simple(&p, &[&b]),
            Decision::Due {
                reason: BuildReason::New,
                attempt: 1
            }
        );
    }

    #[test]
    fn waits_for_dependencies_to_be_published() {
        let mut p = package("bar", Some(state("a", "1-1")), None);
        p.status.as_mut().unwrap().depends_on = vec![Dependency {
            package: "p.foo".into(),
            requirement: "foo>=2".into(),
        }];
        let old_foo = package("foo", Some(state("a", "2-1")), Some(state("a", "1-1")));
        let new_foo = package("foo", Some(state("a", "2-1")), Some(state("a", "2-1")));
        let d = decide(
            &p,
            &[],
            |_| Some(&old_foo),
            Some(&profile(None)),
            Retries::default(),
            ts(NOW),
        );
        assert!(
            matches!(&d, Decision::Blocked { reason: "WaitingForDependencies", message } if message.contains("p.foo (foo>=2)")),
            "{d:?}"
        );
        let d = decide(
            &p,
            &[],
            |_| Some(&new_foo),
            Some(&profile(None)),
            Retries::default(),
            ts(NOW),
        );
        assert!(matches!(d, Decision::Due { .. }), "{d:?}");
        let d = decide(&p, &[], |_| None, Some(&profile(None)), Retries::default(), ts(NOW));
        assert!(matches!(d, Decision::Blocked { .. }), "{d:?}");
    }

    #[test]
    fn unresolved_dependencies_block_the_build() {
        let mut p = package("bar", Some(state("a", "1-1")), None);
        p.status.as_mut().unwrap().unresolved_depends = vec!["missing-thing".into()];
        let d = decide_simple(&p, &[]);
        assert!(
            matches!(&d, Decision::Blocked { reason: "UnresolvedDependencies", message } if message.contains("missing-thing")),
            "{d:?}"
        );
    }

    #[test]
    fn a_changed_source_blocks_until_the_planner_reads_it() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        p.metadata.generation = Some(2);
        p.status.as_mut().unwrap().observed_generation = Some(1);
        let d = decide_simple(&p, &[]);
        assert!(
            matches!(
                d,
                Decision::Blocked {
                    reason: "SourceChanged",
                    ..
                }
            ),
            "{d:?}"
        );
        p.status.as_mut().unwrap().observed_generation = Some(2);
        assert!(matches!(decide_simple(&p, &[]), Decision::Due { .. }));
    }

    #[test]
    fn the_review_gate_blocks_unapproved_commits() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        p.spec.review = Some(Review {
            required: true,
            approved_commit: "b".repeat(40),
        });
        assert!(matches!(
            decide_simple(&p, &[]),
            Decision::Blocked {
                reason: "ReviewRequired",
                ..
            }
        ));
        p.spec.review.as_mut().unwrap().approved_commit = "a".repeat(40);
        assert!(matches!(decide_simple(&p, &[]), Decision::Due { .. }));
    }

    #[test]
    fn unwanted_packages_and_missing_profiles_dont_build() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        assert_eq!(
            decide(&p, &[], |_| None, None, Retries::default(), ts(NOW)),
            Decision::NoProfile
        );
        p.status.as_mut().unwrap().wanted_by.clear();
        assert_eq!(decide_simple(&p, &[]), Decision::Unwanted);
    }

    #[test]
    fn a_package_being_deleted_doesnt_build() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        p.metadata.deletion_timestamp = Some(Time(ts(NOW)));
        assert_eq!(decide_simple(&p, &[]), Decision::Unwanted);
    }

    #[test]
    fn numbers_builds_past_the_highest() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        assert_eq!(next_build_number(&p, &[]), 1);
        let b = build(&p, 4, Phase::Failed, 1, None);
        assert_eq!(next_build_number(&p, &[&b]), 5);
        p.status.as_mut().unwrap().last_build = Some(aur_operator_api::crd::LastBuild {
            name: "p.foo.9".into(),
            phase: Phase::Succeeded,
        });
        assert_eq!(next_build_number(&p, &[&b]), 10);
    }

    #[test]
    fn new_builds_carry_the_upstream_state() {
        let mut up = state("a", "1-1");
        up.vcs_ref = "f".repeat(40);
        let p = package("foo-git", Some(up.clone()), None);
        let b = new_build(&p, 3, &profile(None), BuildReason::Retry, 2).unwrap();
        assert_eq!(b.name_any(), "p.foo-git.3");
        assert_eq!(b.spec.source.commit, up.commit);
        assert_eq!(b.spec.vcs_ref, up.vcs_ref);
        assert_eq!(attempt(&b), 2);
        assert_eq!(b.owner_references()[0].name, "p.foo-git");
        assert_eq!(b.labels()[PACKAGE_LABEL], "p.foo-git");
    }

    #[test]
    fn keeps_the_newest_and_the_newest_failed_build() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let b1 = build(&p, 1, Phase::Succeeded, 1, None);
        let b2 = build(&p, 2, Phase::Failed, 1, None);
        let b3 = build(&p, 3, Phase::Failed, 2, None);
        let b4 = build(&p, 4, Phase::Succeeded, 1, None);
        let b5 = build(&p, 5, Phase::Running, 1, None);
        let mut gone = prune("p.foo", &[&b1, &b2, &b3, &b4, &b5]);
        gone.sort();
        assert_eq!(gone, ["p.foo.1", "p.foo.2", "p.foo.4"]);
        assert!(prune("p.foo", &[&b3]).is_empty());
    }

    #[test]
    fn conditions_explain_failures_and_keep_transition_times() {
        let p = package("foo", Some(state("a", "1-1")), None);
        let b = build(&p, 3, Phase::Failed, 3, Some("2026-12-23T01:00:00Z"));
        let now = Time(ts(NOW));
        let d = decide_simple(&p, &[&b]);
        let missing = Condition {
            type_: condition::ARTIFACT_MISSING.into(),
            status: "True".into(),
            reason: "Missing".into(),
            message: String::new(),
            last_transition_time: Time(ts("2026-12-01T00:00:00Z")),
            observed_generation: None,
        };
        let c = conditions(std::slice::from_ref(&missing), &d, &p, &[&b], Retries::default(), &now);
        assert!(c.contains(&missing));
        let failed = c.iter().find(|c| c.type_ == condition::BUILD_FAILED).unwrap();
        assert_eq!(failed.status, "True");
        assert!(
            failed
                .message
                .starts_with("build p.foo.3 failed 3 times for 1-1 (commit aaaaaaaaaaaa), waiting for a new commit"),
            "{}",
            failed.message
        );
        assert!(
            failed
                .message
                .ends_with("waiting for a new commit: makepkg failed. Log: /api/v1/builds/p.foo.3/log"),
            "{}",
            failed.message
        );
        let later = Time(ts("2026-12-24T00:00:00Z"));
        let c2 = conditions(&c, &d, &p, &[&b], Retries::default(), &later);
        let failed2 = c2.iter().find(|c| c.type_ == condition::BUILD_FAILED).unwrap();
        assert_eq!(failed2.last_transition_time, now);
        assert!(!condition_true(&c2, condition::READY));
    }

    #[test]
    fn a_retry_stays_in_the_trace_of_the_try_before_it() {
        let (update, rebuild) = (Some("update"), Some("rebuild"));
        assert_eq!(trace_origin(BuildReason::Update, update, None), (update, None));
        assert_eq!(trace_origin(BuildReason::Rebuild, update, None), (None, update));
        assert_eq!(trace_origin(BuildReason::Manual, update, None), (None, update));
        assert_eq!(trace_origin(BuildReason::Retry, update, rebuild), (rebuild, None));
        assert_eq!(trace_origin(BuildReason::Retry, update, None), (update, None));
    }
}
