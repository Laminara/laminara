use std::collections::HashMap;
use std::{env, fs, path::PathBuf};

fn main() {
    stamp_version();
    deploy_guard();
    embed_client_config();
    windows_resources();

    let proto_root = PathBuf::from("../../proto");
    let files = [
        "laminara/core/v1/platform.proto",
        "laminara/core/v1/core.proto",
        "laminara/api/v1/machine.proto",
        "laminara/api/v1/api.proto",
    ];
    let descriptors = protox::compile(files, [&proto_root]).expect("compile protobuf definitions");
    prost_build::Config::new()
        .compile_fds(descriptors)
        .expect("generate prost types");
    println!("cargo:rerun-if-changed=../../proto");
}

fn stamp_version() {
    let file = PathBuf::from("../../VERSION");
    let version = std::fs::read_to_string(&file)
        .map(|text| text.trim().to_string())
        .unwrap_or_else(|_| std::env::var("CARGO_PKG_VERSION").unwrap());
    println!("cargo:rustc-env=LAMINARA_VERSION={version}");
    println!("cargo:rerun-if-changed=../../VERSION");
}

fn embed_client_config() {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("embedded_client_config.json");
    let contents = match env::var("LAMINARA_CLIENT_CONFIG") {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("LAMINARA_CLIENT_CONFIG {path}: {e}"))
        }
        Err(_) => fs::read_to_string("../launcher/laminara.client.default.json")
            .expect("bundled default client config"),
    };
    fs::write(&out, contents).expect("write embedded client config");
    println!("cargo:rerun-if-env-changed=LAMINARA_CLIENT_CONFIG");
    println!("cargo:rerun-if-changed=laminara.client.default.json");
}

fn windows_resources() {
    println!("cargo:rerun-if-env-changed=LAMINARA_PRODUCT_NAME");
    println!("cargo:rerun-if-env-changed=LAMINARA_PUBLISHER");
    println!("cargo:rerun-if-changed=../launcher/icons/icon.ico");
    println!("cargo:rerun-if-changed=../launcher/windows.manifest");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let product = env::var("LAMINARA_PRODUCT_NAME").unwrap_or_else(|_| "Laminara".into());
    let publisher = env::var("LAMINARA_PUBLISHER").unwrap_or_else(|_| product.clone());
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../launcher/icons/icon.ico");
    res.set("FileDescription", &product);
    res.set("ProductName", &product);
    res.set("LegalCopyright", &publisher);
    res.compile().expect("windows resources");
}

/// Сторож классов: компилируем C-агент в статическую библиотеку (cc находит
/// компилятор платформы: MSVC/gcc/clang — они и так нужны для Rust-сборки),
/// затем rustc линкует cdylib, экспортирующую Agent_OnLoad/Agent_OnUnload.
/// Готовый бинарь кладём в OUT_DIR, откуда его вшивает launch/guard.rs.
fn deploy_guard() {
    use std::process::Command;

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let src_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../guard-agent");

    let mut build = cc::Build::new();
    build
        .file(src_dir.join("laminara_guard.c"))
        .include(src_dir.join("include"))
        .warnings(false)
        .opt_level(2);
    build.compile("laminara_guard");
    let staticlib = out.join(if target_env == "msvc" {
        "laminara_guard.lib"
    } else {
        "liblaminara_guard.a"
    });

    let dll = match target_os.as_str() {
        "windows" => out.join("laminara-guard.dll"),
        "macos" => out.join("liblaminara-guard.dylib"),
        _ => out.join("laminara-guard.so"),
    };
    let shim = out.join("guard_shim.rs");
    std::fs::write(
        &shim,
        "// Автогенерация: экспорт точек входа сторожа\npub fn __keep() {}\n",
    )
    .expect("write guard shim");

    let mut rustc_args: Vec<String> = vec![
        "--crate-type=cdylib".into(),
        "--crate-name=laminara_guard_dll".into(),
        "--edition=2021".into(),
        shim.display().to_string(),
        format!("-Clink-arg={}", staticlib.display()),
        "-o".into(),
        dll.display().to_string(),
    ];
    if target_os == "windows" {
        if target_env == "msvc" {
            rustc_args.push("-Clink-arg=ws2_32.lib".into());
        } else {
            rustc_args.push("-Clink-arg=-lws2_32".into());
        }
    }
    let output = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
        .args(&rustc_args)
        .output()
        .expect("rustc для сторожа");
    if !output.status.success() {
        panic!(
            "сторож: линковка cdylib не удалась: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // 3. копия dll в OUT_DIR/guard.bin: её вшивает launch/guard.rs
    let data = std::fs::read(&dll).expect("read guard dll");
    std::fs::write(out.join("guard.bin"), &data).expect("write guard.bin");
    println!("cargo:rerun-if-changed=../guard-agent/laminara_guard.c");
}
