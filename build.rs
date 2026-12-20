//! Expose the locked regol version for the generator string and build fingerprint.

fn main() {
    println!("cargo:rerun-if-changed=Cargo.lock");
    let lock = std::fs::read_to_string("Cargo.lock").expect("read Cargo.lock");
    let version = lock
        .split("[[package]]")
        .find(|block| field(block, "name") == Some("regol"))
        .and_then(|block| field(block, "version"))
        .expect("regol version in Cargo.lock");
    println!("cargo:rustc-env=REGOL_VERSION={version}");
}

fn field<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    block.lines().find_map(|line| {
        line.strip_prefix(name)?
            .strip_prefix(" = \"")?
            .strip_suffix('"')
    })
}
