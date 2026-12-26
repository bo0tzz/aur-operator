# Changelog

## [0.3.1](https://github.com/bo0tzz/aur-operator/compare/v0.3.0...v0.3.1) (2026-12-26)


### Bug Fixes

* **controller:** names the AUR couldn't be asked about no longer stop planning ([#47](https://github.com/bo0tzz/aur-operator/issues/47)) ([e4bd785](https://github.com/bo0tzz/aur-operator/commit/e4bd7856e3f3bcc47e30d9ee256a4d59844a2117))
* **controller:** of several AUR providers, pick one already wanted, else the most voted ([#50](https://github.com/bo0tzz/aur-operator/issues/50)) ([5a9cdd8](https://github.com/bo0tzz/aur-operator/commit/5a9cdd8b2745963367cd85075297bbd2ed197196))

## [0.3.0](https://github.com/bo0tzz/aur-operator/compare/v0.2.0...v0.3.0) (2026-12-25)


### Features

* **controller:** builds take their job count from the CPU limit, and new profile resources restart the tries ([#46](https://github.com/bo0tzz/aur-operator/issues/46)) ([d8161ce](https://github.com/bo0tzz/aur-operator/commit/d8161ced2b41c0f92a24e3297fb58ea3cfdb2a4a))
* **controller:** resolve from the AUR metadata archive and keep the RPC under its rate limit ([#44](https://github.com/bo0tzz/aur-operator/issues/44)) ([79a04f4](https://github.com/bo0tzz/aur-operator/commit/79a04f4d78e0d924668df862843ce11218b43620))

## [0.2.0](https://github.com/bo0tzz/aur-operator/compare/v0.1.1...v0.2.0) (2026-12-24)


### Features

* **controller:** keep the planner's AUR reads in Package status ([#41](https://github.com/bo0tzz/aur-operator/issues/41)) ([7ab508f](https://github.com/bo0tzz/aur-operator/commit/7ab508f39e0cdc11842eccccb651e62de5c04aad))
* **controller:** priority class and tolerations for build pods ([#38](https://github.com/bo0tzz/aur-operator/issues/38)) ([65a2902](https://github.com/bo0tzz/aur-operator/commit/65a29028234e3c40a322b47dae04a064f8fa78f5))
* **publisher:** drop a deleted Package's files from the repo ([#37](https://github.com/bo0tzz/aur-operator/issues/37)) ([2a2dc14](https://github.com/bo0tzz/aur-operator/commit/2a2dc14658f9544f55fde46681c984ffb5a06bde))
* **publisher:** sweep repo files that no publication lists ([#40](https://github.com/bo0tzz/aur-operator/issues/40)) ([d072b72](https://github.com/bo0tzz/aur-operator/commit/d072b72451047cded8cd89aa6ad2aec5298436e9))


### Bug Fixes

* **controller:** fail the resolution when an AUR search errors ([#34](https://github.com/bo0tzz/aur-operator/issues/34)) ([8c6ddd0](https://github.com/bo0tzz/aur-operator/commit/8c6ddd0dd7519af8939d51ffee8dd30bfad7d2d1))
* **controller:** keep a failed build pod's message to one line ([#39](https://github.com/bo0tzz/aur-operator/issues/39)) ([d8de869](https://github.com/bo0tzz/aur-operator/commit/d8de8697925af1112d5e4d2a298ca5553e8f4afb))
* **controller:** resolve against multilib and ignore status-only planner wakeups ([#28](https://github.com/bo0tzz/aur-operator/issues/28)) ([b7ab3e3](https://github.com/bo0tzz/aur-operator/commit/b7ab3e3ce62e7942e1f9c52bd75a6cdbecb335a7))
* **deps:** update docker.io/archlinux/archlinux:base-devel docker digest to 1df1628 ([#32](https://github.com/bo0tzz/aur-operator/issues/32)) ([8db42a5](https://github.com/bo0tzz/aur-operator/commit/8db42a51d9b5c8bed0833ee07c2f39b853f89bfd))
* **deps:** update rust crate prometheus-client to 0.26 ([#13](https://github.com/bo0tzz/aur-operator/issues/13)) ([c1d9885](https://github.com/bo0tzz/aur-operator/commit/c1d988513fd6ff6cc9bff565488649a5eb616165))
* **deps:** update rust crate toml to v1 ([#21](https://github.com/bo0tzz/aur-operator/issues/21)) ([3e21388](https://github.com/bo0tzz/aur-operator/commit/3e21388ac81189682ff24b21d6529aeb596a3723))
* **reporter:** reset pkgrel to 1 ([#33](https://github.com/bo0tzz/aur-operator/issues/33)) ([cee967e](https://github.com/bo0tzz/aur-operator/commit/cee967ec3cd01a2d82187ea1b06771c7a21cbc2e))

## [0.1.1](https://github.com/bo0tzz/aur-operator/compare/v0.1.0...v0.1.1) (2026-12-24)


### Bug Fixes

* **controller:** go easy on the AUR ([#25](https://github.com/bo0tzz/aur-operator/issues/25)) ([8e7f8f6](https://github.com/bo0tzz/aur-operator/commit/8e7f8f68240d22bc6ad511efeed2a2768321636e))
* **controller:** time out AUR RPC requests ([#27](https://github.com/bo0tzz/aur-operator/issues/27)) ([1bc8404](https://github.com/bo0tzz/aur-operator/commit/1bc840419a80e07aecf2df4c41eb947107d0531a))

## 0.1.0 (2026-12-24)


### Features

* release with release-please ([#22](https://github.com/bo0tzz/aur-operator/issues/22)) ([5d4e31b](https://github.com/bo0tzz/aur-operator/commit/5d4e31b440fbda6e997c443ff0265faa9782f73f))
