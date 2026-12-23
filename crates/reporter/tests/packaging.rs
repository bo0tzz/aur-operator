const SRCINFO: &str = include_str!("../../../packaging/reporter/.SRCINFO");

#[test]
fn package_version_matches_the_crate() {
    let pkgver = SRCINFO
        .lines()
        .find_map(|l| l.trim().strip_prefix("pkgver = "))
        .expect("pkgver in .SRCINFO");
    assert_eq!(
        pkgver,
        env!("CARGO_PKG_VERSION"),
        "bump pkgver in packaging/reporter/PKGBUILD and .SRCINFO with the workspace version"
    );
}
