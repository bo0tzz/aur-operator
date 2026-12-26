//! What the reconciler reads off the watch caches for the metrics.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use aur_operator_api::crd::{BuildProfile, Host, Package, PackageBuild, Phase, Time};
use kube::ResourceExt;

use super::metrics::{HostState, ProfileState, Snapshot};
use super::schedule::{is_terminal, phase};

fn unix_seconds(t: &Time) -> f64 {
    t.0.as_millisecond() as f64 / 1000.0
}

pub fn snapshot(
    profiles: &[Arc<BuildProfile>],
    packages: &[Arc<Package>],
    builds: &[Arc<PackageBuild>],
    hosts: &[Arc<Host>],
) -> Snapshot {
    let mut s = Snapshot::default();
    for p in profiles {
        s.profiles.insert(p.name_any(), ProfileState::default());
    }
    for b in builds {
        if is_terminal(phase(b))
            && let Some(at) = b.status.as_ref().and_then(|st| st.finished_at.as_ref())
        {
            let at = unix_seconds(at);
            s.last_build_finished = Some(s.last_build_finished.map_or(at, |l: f64| l.max(at)));
        }
        let Some(p) = s.profiles.get_mut(&b.spec.profile) else {
            continue;
        };
        match phase(b) {
            Phase::Pending => p.pending_builds += 1,
            Phase::Running => p.running_builds += 1,
            Phase::Succeeded | Phase::Failed => {}
        }
    }
    for package in packages {
        let Some(p) = s.profiles.get_mut(&package.spec.profile) else {
            continue;
        };
        p.packages += 1;
        if let Some(published) = package.status.as_ref().and_then(|st| st.published.as_ref()) {
            p.published_packages += 1;
            let bytes: u64 = published.artifacts.iter().map(|a| a.size).sum();
            p.published_bytes += i64::try_from(bytes).unwrap_or(i64::MAX);
            s.published_at.push((
                package.name_any(),
                package.spec.profile.clone(),
                unix_seconds(&published.at),
            ));
        }
    }
    for h in hosts {
        let st = h.status.as_ref();
        s.hosts.insert(
            h.name_any(),
            HostState {
                created: h
                    .metadata
                    .creation_timestamp
                    .as_ref()
                    .map(|t| t.0.as_millisecond() as f64 / 1000.0),
                last_report: st.and_then(|st| st.last_report_at.as_ref()).map(unix_seconds),
                packages: st.and_then(|st| st.packages),
            },
        );
    }
    s
}

/// A build that finished since the last pass: its profile, result and how long it ran.
#[derive(Debug, PartialEq)]
pub struct Finished {
    pub profile: String,
    pub result: &'static str,
    pub took: Option<Duration>,
}

/// The builds that finished since the last call. The first call only learns
/// which builds are already finished, so a restart doesn't count them again.
pub fn newly_finished(seen: &mut Option<HashSet<String>>, builds: &[Arc<PackageBuild>]) -> Vec<Finished> {
    let terminal: Vec<&PackageBuild> = builds
        .iter()
        .filter(|b| is_terminal(phase(b)))
        .map(|b| b.as_ref())
        .collect();
    let uids: HashSet<String> = terminal.iter().filter_map(|b| b.metadata.uid.clone()).collect();
    let Some(before) = seen.replace(uids) else {
        return Vec::new();
    };
    terminal
        .into_iter()
        .filter(|b| b.metadata.uid.as_ref().is_some_and(|u| !before.contains(u)))
        .map(|b| {
            let st = b.status.as_ref();
            let took = st
                .and_then(|st| Some((st.started_at.as_ref()?, st.finished_at.as_ref()?)))
                .and_then(|(start, end)| Duration::try_from(end.0.duration_since(start.0)).ok());
            Finished {
                profile: b.spec.profile.clone(),
                result: if phase(b) == Phase::Succeeded {
                    "succeeded"
                } else {
                    "failed"
                },
                took,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use aur_operator_api::Arch;
    use aur_operator_api::crd::{
        Artifact, BuildReason, BuildSource, HostSpec, HostStatus, PackageBuildSpec, PackageBuildStatus, Published,
        UpstreamState,
    };

    use super::*;

    fn time(s: &str) -> Time {
        serde_json::from_value(serde_json::json!(s)).unwrap()
    }

    fn build(name: &str, profile: &str, phase: Phase, times: Option<(&str, &str)>) -> Arc<PackageBuild> {
        let mut b = PackageBuild::new(
            name,
            PackageBuildSpec {
                package: name.rsplit_once('.').unwrap().0.to_owned(),
                pkgbase: "paru".into(),
                profile: profile.into(),
                arch: Arch::X86_64,
                source: BuildSource {
                    url: String::new(),
                    commit: String::new(),
                    path: String::new(),
                },
                version: "1-1".into(),
                vcs_ref: String::new(),
                pkgnames: vec!["paru".into()],
                reason: BuildReason::New,
                resources: None,
                pkgrel: None,
                stale_needs: Vec::new(),
                rebuild_request: String::new(),
            },
        );
        b.metadata.uid = Some(format!("uid-{name}"));
        b.status = Some(PackageBuildStatus {
            phase,
            started_at: times.map(|t| time(t.0)),
            finished_at: times.map(|t| time(t.1)),
            ..Default::default()
        });
        Arc::new(b)
    }

    #[test]
    fn counts_each_finished_build_once_and_none_from_before_the_first_pass() {
        let mut seen = None;
        let old = build("znver4.paru.1", "znver4", Phase::Failed, None);
        assert!(newly_finished(&mut seen, std::slice::from_ref(&old)).is_empty());

        let running = build("znver4.paru.2", "znver4", Phase::Running, None);
        assert!(newly_finished(&mut seen, &[old.clone(), running]).is_empty());

        let done = build(
            "znver4.paru.2",
            "znver4",
            Phase::Succeeded,
            Some(("2026-12-26T10:00:00Z", "2026-12-26T10:05:00Z")),
        );
        assert_eq!(
            newly_finished(&mut seen, &[old.clone(), done.clone()]),
            vec![Finished {
                profile: "znver4".into(),
                result: "succeeded",
                took: Some(Duration::from_secs(300)),
            }]
        );
        assert!(newly_finished(&mut seen, &[old, done]).is_empty());
    }

    #[test]
    fn snapshots_profiles_packages_and_hosts() {
        let profile = Arc::new(BuildProfile::new(
            "znver4",
            serde_json::from_value(serde_json::json!({"arch": "x86_64"})).unwrap(),
        ));
        let mut published: Package = serde_json::from_value(serde_json::json!({
            "apiVersion": "aur-operator.bo0tzz.me/v1alpha1",
            "kind": "Package",
            "metadata": {"name": "znver4.paru"},
            "spec": {"pkgbase": "paru", "profile": "znver4", "source": {"kind": "aur", "url": ""}},
        }))
        .unwrap();
        let mut unpublished = published.clone();
        unpublished.metadata.name = Some("znver4.yay".into());
        published.status = Some(Default::default());
        published.status.as_mut().unwrap().published = Some(Published {
            state: UpstreamState::default(),
            build: "znver4.paru.1".into(),
            at: time("2027-01-15T08:00:00Z"),
            artifacts: vec![Artifact {
                url: String::new(),
                file: "paru-1-1-x86_64.pkg.tar.zst".into(),
                digest: String::new(),
                size: 4096,
            }],
            previous_files: None,
            pkgrel: None,
            needs: Vec::new(),
            provides: Vec::new(),
            stale_needs: Vec::new(),
            rebuild_request: String::new(),
        });
        let mut host = Host::new("shiva", HostSpec {});
        host.status = Some(HostStatus {
            last_report_at: Some(time("2027-01-15T08:00:00Z")),
            packages: Some(3),
            ..Default::default()
        });
        let builds = [
            build("znver4.paru.2", "znver4", Phase::Pending, None),
            build(
                "znver4.paru.1",
                "znver4",
                Phase::Failed,
                Some(("2027-01-15T07:00:00Z", "2027-01-15T08:00:00Z")),
            ),
        ];

        let s = snapshot(
            &[profile],
            &[Arc::new(published), Arc::new(unpublished)],
            &builds,
            &[Arc::new(host)],
        );
        let p = &s.profiles["znver4"];
        assert_eq!(
            (
                p.pending_builds,
                p.running_builds,
                p.packages,
                p.published_packages,
                p.published_bytes
            ),
            (1, 0, 2, 1, 4096)
        );
        assert_eq!(s.last_build_finished, Some(1_800_000_000.0));
        assert_eq!(
            s.published_at,
            vec![("znver4.paru".to_owned(), "znver4".to_owned(), 1_800_000_000.0)]
        );
        assert_eq!(
            s.hosts["shiva"],
            HostState {
                created: None,
                last_report: Some(1_800_000_000.0),
                packages: Some(3),
            }
        );
    }
}
