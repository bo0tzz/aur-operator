# aur-operator

A self-hosted Arch Linux repository that builds the AUR packages your machines
use ahead of time, so `pacman -Syu` doesn't wait on local compiles.

- A pacman hook reports each machine's AUR packages. There is no `add` command.
- A Kubernetes controller builds them in pods and keeps them up to date.
- The built packages are signed and served as a normal pacman repository.

Status: early, `v1alpha1`. See [docs/design.md](docs/design.md) for how it works.

## Install

Each [release](https://github.com/bo0tzz/aur-operator/releases) says how to
install it. In short: install the Helm chart from
`oci://ghcr.io/bo0tzz/charts/aur-operator`, create a `Host` per machine, and
follow `/pacman/setup` on the repo's URL on each machine.

## Releasing

1. Set the version in `Cargo.toml` (`[workspace.package]`), `Cargo.lock`,
   `charts/aur-operator/Chart.yaml` (`version`, and `appVersion` with a `v`)
   and `packaging/reporter/PKGBUILD` (`pkgver`), then regenerate
   `packaging/reporter/.SRCINFO` with `makepkg --printsrcinfo > .SRCINFO`.
2. Write the notes in `docs/releases/vX.Y.Z.md`.
3. Push the tag `vX.Y.Z`. CI checks the versions, pushes both images tagged
   `vX.Y.Z` and the chart as version `X.Y.Z`, and creates the GitHub release
   from the notes. GHCR makes a new package private: the first time, make it
   public in its package settings and re-run the release job.

A release build of the controller defaults to the builder image and the
reporter PKGBUILD of its own tag. A build from `main` uses `latest` and `main`.
