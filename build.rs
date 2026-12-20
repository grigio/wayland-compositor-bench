fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("freebsd") {
        // libdrm is installed under /usr/local on FreeBSD, alongside GTK.
        println!("cargo:rustc-link-search=native=/usr/local/lib");
        println!("cargo:rustc-link-lib=dylib=procstat");
        println!("cargo:rustc-link-lib=dylib=drm");
    }
}
