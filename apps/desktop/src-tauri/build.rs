use std::path::PathBuf;

/// `tauri::generate_context!()` 在编译期要求 `frontendDist` 目录存在。
/// 这里仅在缺失时生成占位页，保证未先跑前端构建的 `cargo test` 也能编译；
/// 真正的 `npm run build` 会覆盖为 Vite 产物（dist 整体不入库）。
fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let dist = manifest_dir
        .parent()
        .map(|p| p.join("dist"))
        .unwrap_or_else(|| manifest_dir.join("dist"));
    let index = dist.join("index.html");
    if !index.exists() {
        let _ = std::fs::create_dir_all(&dist);
        let _ = std::fs::write(
            &index,
            "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"UTF-8\"/></head>\
             <body><div id=\"root\"></div></body></html>\n",
        );
    }
    println!("cargo:rerun-if-changed=tauri.conf.json");
    tauri_build::build()
}
