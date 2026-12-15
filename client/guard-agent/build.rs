//! Сборочная обвязка: компилирует C-агент (laminara_guard.c) в cdylib.
//! Символ Agent_OnLoad экспортируется напрямую из C-кода.
//! Заголовки JNI/JVMTI вендорены в include/ — JDK не нужен.

fn main() {
    let mut build = cc::Build::new();
    build
        .file("laminara_guard.c")
        .include("include")
        .warnings(false)
        .opt_level(2);

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        println!("cargo:rustc-link-lib=dylib=ws2_32");
    }
    build.compile("laminara_guard");
    println!("cargo:rerun-if-changed=laminara_guard.c");
}
