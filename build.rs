use std::env;

fn main() {
    let target = env::var("TARGET").unwrap_or_else(|e| panic!("{}", e));

    if target.contains("darwin") || target.contains("ios") || target.contains("tvos") {
        println!("cargo:rustc-link-lib=framework=MetalKit");
        println!("cargo:rustc-link-lib=framework=Metal");
        println!("cargo:rerun-if-changed=src/native/apple/metal_calls.m");
        cc::Build::new()
            .file("src/native/apple/metal_calls.m")
            .flag("-fno-objc-arc")
            .compile("miniquad_metal_calls");
    }
}
