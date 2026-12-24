# aur-operator

A self-hosted Arch Linux repository that builds the AUR packages your machines
use ahead of time, so `pacman -Syu` doesn't wait on local compiles.

- A pacman hook reports each machine's AUR packages. There is no `add` command.
- A Kubernetes controller builds them in pods and keeps them up to date.
- The built packages are signed and served as a normal pacman repository.

Status: early, `v1alpha1`. See [docs/design.md](docs/design.md) for how it works.

## Install

1. Install the chart. The publisher needs a ReadWriteMany volume, and the repo must be reachable from your hosts, here through a Gateway API route on the Gateway's HTTPS listener (`sectionName`):

   ```sh
   helm install aur-operator oci://ghcr.io/bo0tzz/charts/aur-operator --version X.Y.Z \
     --namespace aur-operator --create-namespace \
     --set route.enabled=true --set route.hostname=aur.example.com \
     --set 'route.parentRefs[0].name=gateway' --set 'route.parentRefs[0].namespace=gateway-system' \
     --set 'route.parentRefs[0].sectionName=https'
   ```

   The Gateway's listener must allow routes from the `aur-operator` namespace.

   See the chart's `values.yaml` for build profiles, the build cache and the rest.

2. For each host, create a `Host` named after it:

   ```sh
   kubectl -n aur-operator apply -f - <<'YAML'
   apiVersion: aur-operator.bo0tzz.me/v1alpha1
   kind: Host
   metadata:
     name: myhost
   spec: {}
   YAML
   kubectl -n aur-operator wait --for=create secret/aur-operator-host-myhost --timeout=60s
   kubectl -n aur-operator get secret aur-operator-host-myhost -o jsonpath='{.data.token}' | base64 -d
   ```

3. On the host, follow `https://aur.example.com/pacman/setup?profile=x86-64` (with the chart's default profile; use one of your enabled profiles otherwise): add the `[aur-operator]` repo to `pacman.conf`, import and locally sign its key, then `sudo pacman -Syu aur-operator-reporter` and `sudo aur-operator-report setup` with the token from step 2.

The host's AUR packages then build in the cluster, and `pacman -Syu` installs them from the repo.

Each [release](https://github.com/bo0tzz/aur-operator/releases) lists what
changed. The images are `ghcr.io/bo0tzz/aur-operator:vX.Y.Z` and
`ghcr.io/bo0tzz/aur-operator-builder:vX.Y.Z`.

## Releasing

PR titles follow [Conventional Commits](https://www.conventionalcommits.org)
(`feat:`, `fix:`, `feat!:`), and CI checks them. PRs are squash-merged, and the
squash commit on `main` is what release-please reads. GitHub titles it after
the PR, or after the commit for a single-commit PR, so CI checks that commit
too. [release-please](https://github.com/googleapis/release-please)
keeps a release PR open that bumps every version and writes `CHANGELOG.md`.
Merging it tags `vX.Y.Z` and creates a draft GitHub release. The tag pushes
both images and the chart, then CI publishes the release.

The `RELEASE_PLEASE_TOKEN` secret holds a fine-grained PAT for this repository
with read and write access to contents, issues and pull requests. A release PR
opened with the workflow's own token would not run CI.

GHCR makes a new package private: after the first release, make the chart's
package public in its package settings and re-run the `publish` job.

A release build of the controller defaults to the builder image and the
reporter PKGBUILD of its own tag. A build from `main` uses `latest` and `main`.
