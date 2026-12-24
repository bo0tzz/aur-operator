# aur-operator

A self-hosted Arch Linux repository of the AUR packages your machines use.
It builds them ahead of time, so `pacman -Syu` installs them like any repo
package and never waits on a local compile.

There is no `add` command. A pacman hook on each machine reports the AUR
packages it has installed, and a Kubernetes controller builds them in pods and
keeps them up to date. The publisher signs the built packages and serves them
as a pacman repository.

- Each build profile (target and compiler flags) gets its own repo.
- Only the publisher holds the signing key. Builds are unsigned, so a malicious
  PKGBUILD never sees it.
- Your own or patched PKGBUILDs can come from a git repo and take priority over
  the AUR.

[docs/design.md](docs/design.md) has the details.

## Requirements

- Kubernetes 1.33 or newer, with a container runtime that supports user
  namespaces in pods. Build pods run with `hostUsers: false`.
- The Gateway API, and a Gateway with an HTTPS listener. Hosts send their token
  to it, so it must have TLS.
- A StorageClass for the publisher's volume. The chart asks for
  `ReadWriteMany` and runs 2 publisher replicas. With `ReadWriteOnce`, set
  `publisher.replicas: 1` and `publisher.persistence.accessModes: [ReadWriteOnce]`.
  `publisher.persistence.storageClassName` picks a class other than the default.
- x86_64 nodes for the builds.

## Install

Write a `values.yaml` with the route to your Gateway:

```yaml
route:
  enabled: true
  hostname: aur.example.com
  parentRefs:
    - name: gateway
      namespace: gateway-system
      sectionName: https # the HTTPS listener
```

If the Gateway is in another namespace, its listener must allow routes from
`aur-operator`. Then install the chart:

```sh
helm install aur-operator oci://ghcr.io/bo0tzz/charts/aur-operator \
  --namespace aur-operator --create-namespace --values values.yaml
```

Install it only once per cluster, since the resource names are fixed. See
[values.yaml](charts/aur-operator/values.yaml) for everything else you can
set. Some values to check:

- `publisher.persistence.size` (default 100Gi). The volume holds the current
  and previous file of every package, plus the uploads of running builds. Some
  AUR packages are tens of GB.
- `controller.maxConcurrentBuilds` (default 2).
- `buildCache` keeps sources and ccache between builds. It needs a
  `ReadWriteMany` storage class that supports idmapped mounts, which NFS
  doesn't.

### Build profiles

The chart creates one profile, `x86-64`, with Arch's default flags. Add more
under `buildProfiles`:

```yaml
buildProfiles:
  znver4:
    arch: x86_64
    # Appended to the builder's makepkg.conf.
    makepkgConf: |
      CFLAGS="-march=znver4 -O2 -pipe -fno-plt -fexceptions"
      CXXFLAGS="$CFLAGS"
      RUSTFLAGS="-C target-cpu=znver4"
    # A package's check() runs the build, so build only on nodes with a Zen 4 or
    # newer CPU. Use a label of your own for them.
    nodeSelector:
      example.com/cpu: znver4
```

Set `buildProfiles.x86-64.enabled: false` to turn off the default. If you
remove a profile, the controller deletes its packages after 14 days.

### Your own PKGBUILDs

A PackageSource is a git repo of PKGBUILDs in paru's `[pkgbuilds]` layout.
Each package directory needs a committed `.SRCINFO`. A package found there
replaces the AUR package of the same name.

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: PackageSource
metadata:
  name: my-pkgbuilds
  namespace: aur-operator
spec:
  url: https://github.com/example/pkgbuilds.git
  ref: main
```

## Adding a machine

Open `https://aur.example.com/pacman/setup?profile=x86-64` and follow it. In
short:

1. Add the `[aur-operator]` section it shows to `/etc/pacman.conf`, and import
   and locally sign the repo key.
2. Install the reporter from the new repo: `sudo pacman -Syu aur-operator-reporter`.
   On a new install, wait until `kubectl -n aur-operator get packages` shows
   `aur-operator-reporter` published.
3. Create a Host named after the machine, and read its token. The controller
   writes the token's Secret a few seconds after the Host appears.

   ```sh
   kubectl -n aur-operator apply -f - <<EOF
   apiVersion: aur-operator.bo0tzz.me/v1alpha1
   kind: Host
   metadata:
     name: shiva
   spec: {}
   EOF
   kubectl -n aur-operator get secret aur-operator-host-shiva -o jsonpath='{.data.token}' | base64 -d
   ```

4. Run `sudo aur-operator-report setup`, and give it the Host's name and the
   token. It sends the first report. After that, pacman sends a report after every transaction.

The first builds take a while. `kubectl -n aur-operator get packages` shows
how far they are. To revoke a machine, delete its Host.

## Back up the signing key

The publisher generates its signing key on first start and keeps it in the
Secret `aur-operator-signing-key`. That Secret is the only copy, so include it
in your backups. Without a backup, every package must be rebuilt with a new
key, and every machine must import that key again. The publisher section of
[docs/design.md](docs/design.md) says how.

## Development

A Rust workspace:

- `crates/api`: the custom resource types and the report format.
- `crates/operator`: the `aur-operator` binary: intake, controller and
  publisher.
- `crates/builder`: the builder image's entrypoint.
- `crates/reporter`: `aur-operator-report` and its pacman hook.

The Helm chart is in `charts/aur-operator`, and the images are in `images/`.
`cargo test` runs the tests.

## License

[AGPL-3.0](LICENSE)
