# aur-operator

A self-hosted Arch Linux repository that builds the AUR packages your machines
use ahead of time, so `pacman -Syu` doesn't wait on local compiles.

- A pacman hook reports each machine's AUR packages. There is no `add` command.
- A Kubernetes controller builds them in pods and keeps them up to date.
- The built packages are signed and served as a normal pacman repository.

Status: early design, nothing usable yet. See [docs/design.md](docs/design.md).
