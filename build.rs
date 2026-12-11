//! Expose the locked regol version, including the git revision of a fork pin,
//! as `REGOL_VERSION` for the generator string and the build fingerprint.

fn main() {
    println!("cargo:rerun-if-changed=Cargo.lock");
    let lock = std::fs::read_to_string("Cargo.lock").expect("read Cargo.lock");
    let version = lock
        .split("[[package]]")
        .find(|block| field(block, "name") == Some("regol"))
        .map(|block| {
            let version = field(block, "version").expect("regol version in Cargo.lock");
            match field(block, "source").and_then(|source| source.split_once('#')) {
                Some((_, rev)) => format!("{version}+{}", &rev[..rev.len().min(7)]),
                None => version.to_owned(),
            }
        })
        .expect("regol in Cargo.lock");
    println!("cargo:rustc-env=REGOL_VERSION={version}");
}

fn field<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    block.lines().find_map(|line| {
        line.strip_prefix(name)?
            .strip_prefix(" = \"")?
            .strip_suffix('"')
    })
}
