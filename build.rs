use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 递归收集 web/dist 下的静态文件，返回（URL 相对路径, 磁盘绝对路径）。
fn collect_web_files(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("无法读取前端目录 {}：{e}", dir.display()))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("无法读取前端目录项 {}：{e}", dir.display()))
                .path()
        })
        .collect();
    entries.sort();
    for path in entries {
        let meta = fs::metadata(&path)
            .unwrap_or_else(|e| panic!("无法读取前端资源 {}：{e}", path.display()));
        if meta.is_dir() {
            collect_web_files(root, &path, files);
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .expect("web/dist 子路径应位于根目录下")
                .components()
                .map(|part| {
                    part.as_os_str()
                        .to_str()
                        .unwrap_or_else(|| panic!("前端资源路径不是有效 UTF-8：{}", path.display()))
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("/");
            files.push((rel, path));
        }
    }
}

/// 在编译期扫描 web/dist，生成包含所有静态资源的 Rust 表。
/// 生成的 include_bytes! 会让资源字节成为可执行文件的一部分。
fn generate_embedded_web(manifest: &Path) {
    let dist = manifest.join("web").join("dist");
    println!("cargo:rerun-if-changed={}", dist.display());
    if !dist.join("index.html").is_file() {
        panic!(
            "未找到 web/dist/index.html，无法内嵌前端资源；请先在 web/ 目录执行 `npm run build`，再构建 dsh-web-launcher"
        );
    }

    let mut files = Vec::new();
    collect_web_files(&dist, &dist, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, path) in &files {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    let mut generated = String::from(
        "// 由 build.rs 从 web/dist 生成；请勿手工编辑。\n\n/// 编译期内嵌的前端静态资源（URL 相对路径，原始字节）。\npub static EMBEDDED_WEB: &[(&str, &[u8])] = &[\n",
    );
    for (rel, path) in &files {
        let absolute = path
            .to_str()
            .unwrap_or_else(|| panic!("前端资源路径不是有效 UTF-8：{}", path.display()));
        generated.push_str(&format!(
            "    ({:?}, include_bytes!({:?})),\n",
            rel, absolute
        ));
    }
    generated.push_str("];\n");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("embedded_web.rs");
    fs::write(&out, generated)
        .unwrap_or_else(|e| panic!("写入内嵌前端资源表 {} 失败：{e}", out.display()));
}

/// 查找 Windows SDK 的 rc.exe（可用 RC_EXE 覆盖）。
fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = env::var("RC_EXE") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("x64").join("rc.exe").is_file())
        .collect();
    versions.sort();
    versions.pop().map(|v| v.join("x64").join("rc.exe"))
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    generate_embedded_web(&manifest);

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    let assets = manifest.join("assets");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let res = out.join("app-icon.res");

    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe not found; skipping Windows icon resource");
        return;
    };

    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg(assets.join("app.rc"))
        .current_dir(&assets)
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        Ok(s) => panic!("rc.exe failed with status {s}"),
        Err(e) => panic!("failed to run rc.exe: {e}"),
    }
}
