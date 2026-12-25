use std::path::Path;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(web_assets)");
    println!("cargo:rerun-if-changed=../../web/dist");
    if Path::new("../../web/dist/index.html").is_file() {
        println!("cargo:rustc-cfg=web_assets");
    }
}
