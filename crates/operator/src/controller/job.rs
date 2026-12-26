//! The Job that runs a PackageBuild (`docs/design.md` § The Job) and the
//! per-profile ConfigMap it reads `/config` from (§ 3, Inputs).

use std::collections::BTreeMap;

use aur_operator_api::arch::KUBERNETES_ARCH_LABEL;
use aur_operator_api::crd::{BuildProfile, PackageBuild};
use aur_operator_api::paths;
use k8s_openapi::api::batch::v1::{
    Job, JobSpec, PodFailurePolicy, PodFailurePolicyOnPodConditionsPattern, PodFailurePolicyRule,
};
use k8s_openapi::api::core::v1::{
    ConfigMap, ConfigMapProjection, Container, EnvVar, EnvVarSource, KeyToPath, PersistentVolumeClaimVolumeSource,
    PodSpec, PodTemplateSpec, ProjectedVolumeSource, ResourceFieldSelector, ServiceAccountTokenProjection, Volume,
    VolumeMount, VolumeProjection,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::ResourceExt;
use kube::api::ObjectMeta;

use super::resolve::official_repos;
use super::schedule::label_value;
use crate::names::{job_name, profile_config_map};
use crate::publisher::auth::BUILDER_SERVICE_ACCOUNT;

/// The audience of the builder's upload token.
pub const PUBLISHER_AUDIENCE: &str = "aur-operator-publisher";
/// The label on Jobs and their pods naming the PackageBuild.
pub const BUILD_LABEL: &str = "aur-operator.bo0tzz.me/build";
/// The ConfigMap the publisher writes the repo's public key to, as `key.asc`.
pub const REPO_KEY_CONFIG_MAP: &str = "aur-operator-repo-key";

const TOKEN_DIR: &str = "/var/run/secrets/aur-operator";

/// Settings shared by every build Job.
#[derive(Clone, Debug)]
pub struct JobConfig {
    pub builder_image: String,
    /// The publisher's in-cluster base URL, for uploads and the repo.
    pub publisher_url: String,
    /// A ReadWriteMany PVC for the source and ccache caches.
    pub cache_claim: Option<String>,
    /// The OTLP exporter settings builds export their spans with.
    pub telemetry_env: Vec<(String, String)>,
}

/// The Job for a build, whose spans go under `traceparent`.
pub fn build_job(
    build: &PackageBuild,
    profile: &BuildProfile,
    config: &JobConfig,
    traceparent: Option<&str>,
) -> anyhow::Result<Job> {
    let name = job_name(&build.name_any());
    let labels: BTreeMap<String, String> = [
        ("app.kubernetes.io/name".to_owned(), "aur-operator-builder".to_owned()),
        ("app.kubernetes.io/managed-by".to_owned(), "aur-operator".to_owned()),
        (BUILD_LABEL.to_owned(), label_value(&build.name_any())),
    ]
    .into();

    let mut node_selector = profile.spec.node_selector.clone();
    node_selector.insert(
        KUBERNETES_ARCH_LABEL.to_owned(),
        build.spec.arch.kubernetes().to_owned(),
    );

    let env = |name: &str, value: &str| EnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        ..Default::default()
    };
    let upload_url = format!(
        "{}/api/v1/builds/{}",
        config.publisher_url.trim_end_matches('/'),
        build.name_any()
    );
    let mut envs = vec![
        env("BUILD_SOURCE_URL", &build.spec.source.url),
        env("BUILD_SOURCE_COMMIT", &build.spec.source.commit),
        env("BUILD_UPLOAD_URL", &upload_url),
        env("BUILD_UPLOAD_TOKEN_FILE", &format!("{TOKEN_DIR}/token")),
    ];
    if !build.spec.source.path.is_empty() {
        envs.push(env("BUILD_SOURCE_PATH", &build.spec.source.path));
    }
    if let Some(pkgrel) = &build.spec.pkgrel {
        envs.push(env("BUILD_PKGREL", pkgrel));
    }
    if let Some(t) = traceparent {
        envs.push(env("TRACEPARENT", t));
    }
    envs.extend(config.telemetry_env.iter().map(|(k, v)| env(k, v)));

    let mount = |name: &str, path: &str, sub: Option<String>, read_only: bool| VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        sub_path: sub,
        read_only: Some(read_only),
        ..Default::default()
    };
    let mut mounts = vec![
        mount("upload-token", TOKEN_DIR, None, true),
        mount("config", "/config", None, true),
    ];
    let mut volumes = vec![
        Volume {
            name: "upload-token".into(),
            projected: Some(ProjectedVolumeSource {
                default_mode: Some(0o400),
                sources: Some(vec![VolumeProjection {
                    service_account_token: Some(ServiceAccountTokenProjection {
                        audience: Some(PUBLISHER_AUDIENCE.into()),
                        expiration_seconds: Some(3600),
                        path: "token".into(),
                    }),
                    ..Default::default()
                }]),
            }),
            ..Default::default()
        },
        Volume {
            name: "config".into(),
            projected: Some(ProjectedVolumeSource {
                sources: Some(vec![
                    VolumeProjection {
                        config_map: Some(ConfigMapProjection {
                            name: profile_config_map(&build.spec.profile),
                            optional: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    VolumeProjection {
                        config_map: Some(ConfigMapProjection {
                            name: REPO_KEY_CONFIG_MAP.into(),
                            items: Some(vec![KeyToPath {
                                key: "key.asc".into(),
                                path: "keys/aur-operator.asc".into(),
                                ..Default::default()
                            }]),
                            optional: Some(true),
                        }),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    if let Some(claim) = &config.cache_claim {
        // One directory per pkgbase, and for ccache per profile too, so a
        // build can only poison its own later builds (§ The shared caches).
        let pkgbase = &build.spec.pkgbase;
        anyhow::ensure!(
            !pkgbase.is_empty() && !pkgbase.starts_with('.') && !pkgbase.contains('/'),
            "pkgbase {pkgbase:?} can't name a cache directory"
        );
        mounts.push(mount(
            "cache",
            "/cache/srcdest",
            Some(format!("srcdest/{pkgbase}")),
            false,
        ));
        mounts.push(mount(
            "cache",
            "/cache/ccache",
            Some(format!("ccache/{}/{pkgbase}", build.spec.profile)),
            false,
        ));
        volumes.push(Volume {
            name: "cache".into(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: claim.clone(),
                read_only: Some(false),
            }),
            ..Default::default()
        });
    }

    // What the build recorded, so a failure is judged against what it ran with.
    let resources = build.spec.resources.clone().or_else(|| profile.spec.resources.clone());
    // Only with a CPU limit: without one the downward API gives the node's CPUs.
    let cpu_limited = resources
        .as_ref()
        .and_then(|r| r.limits.as_ref())
        .is_some_and(|l| l.contains_key("cpu"));
    if cpu_limited {
        envs.push(EnvVar {
            name: "BUILD_JOBS".into(),
            value_from: Some(EnvVarSource {
                resource_field_ref: Some(ResourceFieldSelector {
                    resource: "limits.cpu".into(),
                    divisor: Some(Quantity("1".into())),
                    container_name: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    let owner = kube::Resource::controller_owner_ref(build, &())
        .ok_or_else(|| anyhow::anyhow!("build {} has no uid yet", build.name_any()))?;
    Ok(Job {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: build.namespace(),
            labels: Some(labels.clone()),
            owner_references: Some(vec![owner]),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(0),
            pod_failure_policy: Some(PodFailurePolicy {
                rules: vec![PodFailurePolicyRule {
                    action: "Ignore".into(),
                    on_pod_conditions: Some(vec![PodFailurePolicyOnPodConditionsPattern {
                        type_: "DisruptionTarget".into(),
                        status: "True".into(),
                    }]),
                    on_exit_codes: None,
                }],
            }),
            active_deadline_seconds: Some(profile.spec.active_deadline_seconds()?),
            ttl_seconds_after_finished: Some(3600),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    restart_policy: Some("Never".into()),
                    host_users: Some(false),
                    service_account_name: Some(BUILDER_SERVICE_ACCOUNT.into()),
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    node_selector: Some(node_selector),
                    tolerations: (!profile.spec.tolerations.is_empty()).then(|| profile.spec.tolerations.clone()),
                    priority_class_name: profile.spec.priority_class_name.clone(),
                    containers: vec![Container {
                        name: "build".into(),
                        image: Some(config.builder_image.clone()),
                        env: Some(envs),
                        volume_mounts: Some(mounts),
                        resources,
                        termination_message_policy: Some("FallbackToLogsOnError".into()),
                        ..Default::default()
                    }],
                    volumes: Some(volumes),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        status: None,
    })
}

/// The `/config` files for a profile's builds.
pub fn profile_config(profile: &BuildProfile, namespace: &str, publisher_url: &str) -> ConfigMap {
    let name = profile.name_any();
    let mut pacman = String::from(
        "# Generated by aur-operator for this profile's builds.\n\
         [options]\n\
         Architecture = auto\n\
         CheckSpace\n\
         ParallelDownloads = 5\n\
         DownloadUser = alpm\n\
         SigLevel = Required DatabaseOptional\n\
         LocalFileSigLevel = Optional\n",
    );
    for repo in official_repos(profile.spec.arch) {
        pacman.push_str(&format!("\n[{repo}]\nInclude = /etc/pacman.d/mirrorlist\n"));
    }
    // Last, so the official repos win when both have a package.
    pacman.push_str(&format!(
        "\n[aur-operator]\nSigLevel = Required\nServer = {}{}/{name}/$arch\n",
        publisher_url.trim_end_matches('/'),
        paths::REPO
    ));
    ConfigMap {
        metadata: ObjectMeta {
            name: Some(profile_config_map(&name)),
            namespace: Some(namespace.to_owned()),
            labels: Some([("app.kubernetes.io/managed-by".to_owned(), "aur-operator".to_owned())].into()),
            ..Default::default()
        },
        data: Some(
            [
                ("pacman.conf".to_owned(), pacman),
                ("makepkg.conf".to_owned(), profile.spec.makepkg_conf.clone()),
            ]
            .into(),
        ),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use aur_operator_api::Arch;
    use aur_operator_api::crd::{BuildProfileSpec, BuildReason, Phase};

    use super::*;
    use crate::controller::schedule::new_build;
    use crate::controller::schedule::tests::{build, package, state};

    fn profile() -> BuildProfile {
        let spec: BuildProfileSpec = serde_json::from_value(serde_json::json!({
            "arch": "x86_64",
            "makepkgConf": "CFLAGS=\"-march=znver4\"\n",
            "nodeSelector": {"feature.node.kubernetes.io/cpu-cpuid.AVX512F": "true"},
            "timeout": "90m",
        }))
        .unwrap();
        BuildProfile::new("znver4", spec)
    }

    #[test]
    fn pods_take_the_profiles_priority_class_and_tolerations() {
        let mut p = profile();
        p.spec.priority_class_name = Some("batch-low".into());
        let tolerations = serde_json::json!([
            {"key": "dedicated", "operator": "Equal", "value": "builds", "effect": "NoSchedule"},
        ]);
        p.spec.tolerations = serde_json::from_value(tolerations.clone()).unwrap();
        let j = serde_json::to_value(job_for(&p, false)).unwrap();
        let pod = &j["spec"]["template"]["spec"];
        assert_eq!(pod["priorityClassName"], "batch-low");
        assert_eq!(pod["tolerations"], tolerations);
    }

    fn config(cache: bool) -> JobConfig {
        JobConfig {
            builder_image: "ghcr.io/bo0tzz/aur-operator-builder:latest".into(),
            publisher_url: "http://aur-operator-publisher:8080/".into(),
            cache_claim: cache.then(|| "aur-operator-cache".into()),
            telemetry_env: Vec::new(),
        }
    }

    fn job(cache: bool) -> Job {
        job_for(&profile(), cache)
    }

    fn job_for(profile: &BuildProfile, cache: bool) -> Job {
        let p = package("paru", Some(state("a", "2.0.4-1")), None);
        let mut b = build(&p, 7, Phase::Pending, 1, None);
        b.metadata.uid = Some("build-uid".into());
        build_job(&b, profile, &config(cache), None).unwrap()
    }

    #[test]
    fn job_follows_the_design() {
        let j = serde_json::to_value(job(false)).unwrap();
        let spec = &j["spec"];
        assert_eq!(j["metadata"]["name"], "p.paru.7");
        assert_eq!(j["metadata"]["ownerReferences"][0]["kind"], "PackageBuild");
        assert_eq!(spec["backoffLimit"], 0);
        assert_eq!(spec["podFailurePolicy"]["rules"][0]["action"], "Ignore");
        assert_eq!(
            spec["podFailurePolicy"]["rules"][0]["onPodConditions"][0]["type"],
            "DisruptionTarget"
        );
        assert_eq!(spec["activeDeadlineSeconds"], 5400);
        assert_eq!(spec["ttlSecondsAfterFinished"], 3600);
        let pod = &spec["template"]["spec"];
        assert_eq!(pod["restartPolicy"], "Never");
        assert_eq!(pod["hostUsers"], false);
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["serviceAccountName"], "aur-operator-builder");
        assert_eq!(pod["nodeSelector"]["kubernetes.io/arch"], "amd64");
        assert_eq!(
            pod["nodeSelector"]["feature.node.kubernetes.io/cpu-cpuid.AVX512F"],
            "true"
        );
        let token = &pod["volumes"][0]["projected"]["sources"][0]["serviceAccountToken"];
        assert_eq!(token["audience"], "aur-operator-publisher");
        assert_eq!(token["expirationSeconds"], 3600);
        assert_eq!(pod["volumes"][0]["projected"]["defaultMode"], 0o400);
        assert!(pod["securityContext"]["fsGroup"].is_null());
        let env: BTreeMap<String, String> = pod["containers"][0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| Some((e["name"].as_str().unwrap().into(), e["value"].as_str()?.into())))
            .collect();
        assert_eq!(env["BUILD_SOURCE_URL"], "https://aur.archlinux.org/paru.git");
        assert_eq!(env["BUILD_SOURCE_COMMIT"], "a".repeat(40));
        assert_eq!(
            env["BUILD_UPLOAD_URL"],
            "http://aur-operator-publisher:8080/api/v1/builds/p.paru.7"
        );
        assert_eq!(env["BUILD_UPLOAD_TOKEN_FILE"], "/var/run/secrets/aur-operator/token");
        assert!(!env.contains_key("BUILD_SOURCE_PATH"));
        assert!(!env.contains_key("TRACEPARENT"));
        assert_eq!(pod["volumes"].as_array().unwrap().len(), 2);
        assert!(pod["tolerations"].is_null());
        assert!(pod["priorityClassName"].is_null());
    }

    #[test]
    fn the_build_traces_under_its_traceparent_and_exports_like_the_controller() {
        let p = package("paru", Some(state("a", "2.0.4-1")), None);
        let mut b = build(&p, 7, Phase::Pending, 1, None);
        b.metadata.uid = Some("build-uid".into());
        let mut c = config(false);
        c.telemetry_env = vec![("OTEL_EXPORTER_OTLP_ENDPOINT".into(), "http://otel:4318".into())];
        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let j = build_job(&b, &profile(), &c, Some(traceparent)).unwrap();
        let env: BTreeMap<_, _> = j.spec.unwrap().template.spec.unwrap().containers[0]
            .env
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|e| Some((e.name, e.value?)))
            .collect();
        assert_eq!(env["TRACEPARENT"], traceparent);
        assert_eq!(env["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://otel:4318");
    }

    #[test]
    fn a_cpu_limit_reaches_the_builder_as_its_job_count() {
        let jobs_env = |resources: serde_json::Value| {
            let mut p = profile();
            p.spec.resources = Some(serde_json::from_value(resources).unwrap());
            let package = package("paru", Some(state("a", "2.0.4-1")), None);
            let mut b = new_build(&package, 7, &p, BuildReason::New, 1).unwrap();
            b.metadata.uid = Some("build-uid".into());
            let j = serde_json::to_value(build_job(&b, &p, &config(false), None).unwrap()).unwrap();
            let env = j["spec"]["template"]["spec"]["containers"][0]["env"].clone();
            env.as_array()
                .unwrap()
                .iter()
                .find(|e| e["name"] == "BUILD_JOBS")
                .cloned()
        };
        let jobs = jobs_env(serde_json::json!({"limits": {"cpu": "4", "memory": "8Gi"}})).unwrap();
        assert_eq!(
            jobs["valueFrom"]["resourceFieldRef"],
            serde_json::json!({"resource": "limits.cpu", "divisor": "1"})
        );
        assert_eq!(
            jobs_env(serde_json::json!({"requests": {"cpu": "1"}, "limits": {"memory": "8Gi"}})),
            None
        );
    }

    #[test]
    fn a_build_runs_with_the_resources_it_recorded() {
        let resources = |cpu: &str| serde_json::json!({"limits": {"cpu": cpu, "memory": "8Gi"}});
        let mut old = profile();
        old.spec.resources = Some(serde_json::from_value(resources("4")).unwrap());
        let mut new = old.clone();
        new.spec.resources = Some(serde_json::from_value(resources("8")).unwrap());

        let p = package("paru", Some(state("a", "2.0.4-1")), None);
        let mut b = new_build(&p, 7, &old, BuildReason::New, 1).unwrap();
        b.metadata.uid = Some("build-uid".into());
        let container = |j: Job| serde_json::to_value(j).unwrap()["spec"]["template"]["spec"]["containers"][0].clone();
        let j = container(build_job(&b, &new, &config(false), None).unwrap());
        assert_eq!(j["resources"], resources("4"));

        b.spec.resources = None;
        let j = container(build_job(&b, &new, &config(false), None).unwrap());
        assert_eq!(j["resources"], resources("8"));
    }

    #[test]
    fn caches_mount_per_pkgbase_and_profile() {
        let j = serde_json::to_value(job(true)).unwrap();
        let mounts = &j["spec"]["template"]["spec"]["containers"][0]["volumeMounts"];
        let subs: Vec<(&str, &str)> = mounts
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["name"] == "cache")
            .map(|m| (m["mountPath"].as_str().unwrap(), m["subPath"].as_str().unwrap()))
            .collect();
        assert_eq!(
            subs,
            [("/cache/srcdest", "srcdest/paru"), ("/cache/ccache", "ccache/p/paru")]
        );
    }

    #[test]
    fn profile_config_points_at_the_profiles_repo() {
        let cm = profile_config(&profile(), "aur", "http://publisher:8080");
        let data = cm.data.unwrap();
        let pacman = &data["pacman.conf"];
        assert!(pacman.contains("[core]\nInclude = /etc/pacman.d/mirrorlist"));
        assert!(pacman.ends_with(
            "[aur-operator]\nSigLevel = Required\nServer = http://publisher:8080/pacman/repo/znver4/$arch\n"
        ));
        assert!(pacman.find("[extra]").unwrap() < pacman.find("[aur-operator]").unwrap());
        assert!(pacman.find("[multilib]").unwrap() < pacman.find("[aur-operator]").unwrap());
        assert_eq!(data["makepkg.conf"], "CFLAGS=\"-march=znver4\"\n");
        assert_eq!(cm.metadata.name.unwrap(), "aur-operator-profile-znver4");
    }

    #[test]
    fn aarch64_profiles_have_no_multilib() {
        let mut p = profile();
        p.spec.arch = Arch::Aarch64;
        let pacman = &profile_config(&p, "aur", "http://publisher:8080").data.unwrap()["pacman.conf"];
        assert!(pacman.contains("[extra]"));
        assert!(!pacman.contains("[multilib]"));
    }
}
