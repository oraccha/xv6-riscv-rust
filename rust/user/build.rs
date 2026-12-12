// Link every program with user/user.ld, like the C programs.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let ld = format!("{dir}/../../user/user.ld");
    println!("cargo:rerun-if-changed={ld}");
    println!("cargo:rustc-link-arg-bins=-T{ld}");
    println!("cargo:rustc-link-arg-bins=-zmax-page-size=4096");
    // one segment for text and rodata, as GNU ld makes for the C
    // programs: exec() needs every segment to start on a page.
    println!("cargo:rustc-link-arg-bins=--no-rosegment");
}
