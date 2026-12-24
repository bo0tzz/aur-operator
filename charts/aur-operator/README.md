# aur-operator Helm chart

Installs everything aur-operator needs: the CRDs, the controller (with
intake), the publisher, and the default `x86-64` BuildProfile.

```sh
helm install aur-operator charts/aur-operator \
  --namespace aur-operator --create-namespace \
  --values my-values.yaml
```

The images default to the chart's appVersion. Until that version is
released, install the `latest` images instead:

```sh
  --set image.tag=latest --set image.pullPolicy=Always --set builderImage.tag=latest
```

Install one release per cluster. The resource names are fixed, because the
binaries look them up by name.

## Requirements

- Kubernetes 1.33 or later. Build pods use `hostUsers: false`.
- For the public route: the Gateway API CRDs and a Gateway with an HTTPS
  listener for the repo's hostname.
- A StorageClass for the publisher's volume. With more than one publisher
  replica (the default is 2), it must support `ReadWriteMany`.

## Values

| Value | Default | Meaning |
|---|---|---|
| `image.repository`, `image.tag` | `ghcr.io/bo0tzz/aur-operator`, appVersion | Controller and publisher image |
| `builderImage.repository`, `builderImage.tag` | `ghcr.io/bo0tzz/aur-operator-builder`, appVersion | The image build Jobs run |
| `controller.replicas` | `2` | One replica holds the Lease and runs builds; all of them serve intake |
| `controller.maxConcurrentBuilds` | `2` | At most this many builds run at once |
| `controller.env` | `[]` | More settings, as `CONTROLLER_*` variables (`aur-operator controller --help`) |
| `buildCache.enabled` | `false` | Create the `ReadWriteMany` PVC `aur-operator-cache` for source and ccache caches |
| `buildCache.size`, `buildCache.storageClassName` | `50Gi`, unset | |
| `publisher.replicas` | `2` | More than one needs `ReadWriteMany` |
| `publisher.baseUrl` | `https://<route.hostname>` | The public URL shown in `/pacman/setup` |
| `publisher.persistence.size` | `100Gi` | See [Storage](#storage) |
| `publisher.persistence.storageClassName` | unset | Unset uses the default StorageClass |
| `publisher.persistence.accessModes` | `[ReadWriteMany]` | With one replica, `[ReadWriteOnce]` also works |
| `publisher.env` | `[]` | More settings, as `PUBLISHER_*` variables (`aur-operator publisher --help`) |
| `route.enabled` | `false` | Create the HTTPRoute |
| `route.hostname` | | The repo's public hostname |
| `route.parentRefs` | `[]` | The Gateway's HTTPS listener: `name`, `sectionName` and, if needed, `namespace` |
| `defaultProfile.enabled` | `true` | Create the `x86-64` BuildProfile |

Both Deployments also take `resources`, `nodeSelector`, `tolerations`,
`affinity` and `podAnnotations`.

## Route

The HTTPRoute sends `/pacman/reports` to intake and the rest of `/pacman` to
the publisher. Hosts send their report token on every request, so attach the
route to an HTTPS listener only: each parentRef must name it with
`sectionName`. If the Gateway is in another
namespace, its listener's `allowedRoutes.namespaces` must admit the release
namespace.

Builders reach the publisher through its Service, so the upload API is not
routed.

## Storage

The publisher's volume holds:

- two versions of every package;
- the uploads of all running builds (`controller.maxConcurrentBuilds`),
  until they are published. Some AUR packages are tens of GB;
- the last 10 build logs of each package;
- uploads of failed builds, until the hourly cleanup removes them.

`helm uninstall` keeps the PVC `aur-operator-publisher` and the BuildProfile.
Delete them by hand if you want them gone.

## Signing key

The publisher generates its signing key on first start and stores it in the
Secret `aur-operator-signing-key`. That Secret is the only copy of the key:
include it in your cluster backups. To use a key of your own, create the
Secret before the first install, with one armored secret key without a
passphrase under `signing-key.asc`.

## Upgrades

Helm installs the CRDs from `crds/` on the first install, but never updates
them. Before `helm upgrade`, apply the new chart's CRDs:

```sh
kubectl apply --server-side -f charts/aur-operator/crds/
```
