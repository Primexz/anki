use std::{env, fmt::Write, fs, path::PathBuf};

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=../../migrations");
    let dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../migrations");
    let mut migrations = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "sql") {
            continue;
        }
        let (number, name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.split_once('_'))
            .filter(|(number, name)| number.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty())
            .unwrap_or_else(|| panic!("invalid core migration {}", path.display()));
        let version = number
            .parse::<i64>()
            .expect("invalid core migration number");
        migrations.push((version, name.to_owned(), path));
    }
    assert!(!migrations.is_empty(), "expected core migrations");
    migrations.sort_unstable_by_key(|m| m.0);
    let mut registry = String::from("&[\n");
    for (expected, (version, name, path)) in (1..).zip(migrations) {
        assert_eq!(
            version,
            expected,
            "nonconsecutive migration {}",
            path.display()
        );
        writeln!(registry, "({version}, {name:?}, include_str!({path:?})),").unwrap();
    }
    registry.push(']');
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("migrations.rs"), registry)
}
