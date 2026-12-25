# aur-operator

A self-hosted Arch Linux repository of the AUR packages your machines use.
It builds them ahead of time, so `pacman -Syu` installs them like any repo
package and doesn't wait on a local compile.

A pacman hook on each machine reports the AUR packages it has installed, and a
Kubernetes controller builds them in pods and keeps them up to date. The
publisher signs the built packages and serves them as a pacman repository.

- Each build profile (target and compiler flags) gets its own repo.
- Only the publisher holds the signing key. It signs the packages a build
  uploads, so a malicious PKGBUILD never sees the key.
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

## Install

Install the Helm chart:

```sh
helm install aur-operator oci://ghcr.io/bo0tzz/charts/aur-operator \
  --namespace aur-operator --create-namespace --values values.yaml
```

In `values.yaml`, set at least the route to your Gateway. The chart's
[values.yaml](charts/aur-operator/values.yaml) has the other settings.

```yaml
route:
  enabled: true
  hostname: aur.example.com
  parentRefs:
    - name: gateway
      sectionName: https # the HTTPS listener
```

Package builds run untrusted code from the AUR. We recommend that you restrict
the `aur-operator` namespace with network policies.

### Upgrade

`helm upgrade` does not update CRDs. Apply the CRDs of the version you upgrade to
first, then upgrade the chart. `--force-conflicts` is needed because Helm owns
the fields that change:

```sh
helm show crds oci://ghcr.io/bo0tzz/charts/aur-operator --version "$VERSION" \
  | kubectl apply --server-side --force-conflicts -f -
```

Flux does this for you if the HelmRelease sets `upgrade.crds: CreateReplace`.

### Build profiles

The chart creates one profile, `x86-64`, with Arch's default flags. Add more
under `buildProfiles`, for example one tuned for a specific CPU. The Arch wiki
on [building optimized binaries](https://wiki.archlinux.org/title/Makepkg#Building_optimized_binaries)
and GCC's [x86 options](https://gcc.gnu.org/onlinedocs/gcc/x86-Options.html)
explain the flags.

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

A PackageSource is a git repo of PKGBUILDs in the layout of paru's
[PKGBUILD repositories](https://github.com/Morganamilo/paru/blob/master/man/paru.conf.5).
Each package directory needs a committed
[`.SRCINFO`](https://wiki.archlinux.org/title/.SRCINFO). A package found there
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

Open `https://aur.example.com/pacman/setup?profile=x86-64`, with the profile
the machine should use, and follow it. In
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
