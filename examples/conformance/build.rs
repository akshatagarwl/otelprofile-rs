fn main() {
    println!("cargo:rerun-if-changed=cpp/engine.cpp");
    cc::Build::new()
        .cpp(true)
        .file("cpp/engine.cpp")
        .opt_level(2)
        .flag_if_supported("-std=c++17")
        .compile("conf_engine");
}
