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

/// Сторож классов: кладём собранную cdylib (laminara-guard) в OUT_DIR,
/// откуда её вшивает launch/guard.rs (include_bytes по GUARD_DLL).
/// Порядок гарантирован зависимостью core -> laminara-guard: cdylib
/// собирается до компиляции ядра.
fn deploy_guard() {
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".into());
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
            manifest.ancestors().nth(1).expect("client dir").to_path_buf()
        })
        .join(&profile);

    let dll_name = if cfg!(windows) {
        "laminara_guard.dll"
    } else if cfg!(target_os = "macos") {
        "liblaminara_guard.dylib"
    } else {
        "liblaminara_guard.so"
    };
    let built = target_dir.join(dll_name);

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let dest = out.join("guard.bin");
    // cargo check не линкует cdylib — бинаря может не быть: кладём заглушку,
    // чтобы проверка типов проходила; в release-сборке бинарь настоящий.
    let data = std::fs::read(&built)
        .unwrap_or_else(|_| b"laminara-guard-stub (cargo check build)".to_vec());
    std::fs::write(&dest, &data).expect("write guard.bin");

    println!("cargo:rustc-env=GUARD_DLL={}", dest.display());
    println!("cargo:rustc-env=GUARD_DLL_NAME={dll_name}");
    println!("cargo:rerun-if-changed=../guard-agent/laminara_guard.c");
}
