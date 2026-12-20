use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));

    emit_webui_embedded(&out_dir, &manifest_dir);
    emit_builtin_assets(&out_dir, &manifest_dir);
    emit_runtime_bundle(&out_dir);
}

fn emit_webui_embedded(out_dir: &Path, manifest_dir: &Path) {
    println!("cargo:rerun-if-env-changed=ANYMACFS_WEB_DIST");

    let dist_dir = env::var("ANYMACFS_WEB_DIST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("../../ui/dist-web"));

    let out_path = out_dir.join("webui_embedded.rs");
    let mut out = File::create(&out_path).expect("create webui_embedded.rs");

    if dist_dir.is_dir() && dist_dir.join("index.html").is_file() {
        let canon_root = fs::canonicalize(&dist_dir).unwrap_or(dist_dir);
        println!("cargo:rerun-if-changed={}", canon_root.display());

        let mut files = Vec::new();
        collect_files_recursive(&canon_root, &canon_root, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));

        writeln!(out, "pub static WEBUI_FILES: &[(&str, &[u8])] = &[").unwrap();
        for (rel, abs_path) in files {
            println!("cargo:rerun-if-changed={}", abs_path.display());
            let abs_str = abs_path.to_string_lossy();
            writeln!(out, "    ({rel:?}, include_bytes!({abs_str:?})),").unwrap();
        }
        writeln!(out, "];").unwrap();
    } else {
        writeln!(out, "pub static WEBUI_FILES: &[(&str, &[u8])] = &[];").unwrap();
    }
}

fn collect_files_recursive(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            println!("cargo:rerun-if-changed={}", path.display());
            collect_files_recursive(root, &path, files);
        } else if path.is_file() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("br") || ext.eq_ignore_ascii_case("gz"))
            {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                let norm = rel
                    .iter()
                    .map(|c| c.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                if !norm.is_empty() {
                    files.push((norm, path));
                }
            }
        }
    }
}

fn emit_builtin_assets(out_dir: &Path, manifest_dir: &Path) {
    let out_path = out_dir.join("builtin_assets.rs");
    let mut out = File::create(&out_path).expect("create builtin_assets.rs");

    let launch_sh = manifest_dir.join("../../assets/guest/launch.sh");
    write_optional_asset(&mut out, "LAUNCH_SH", &launch_sh);

    let config_tmpl = manifest_dir.join("../../assets/opencore/config.plist.tmpl");
    write_optional_asset(&mut out, "CONFIG_PLIST_TMPL", &config_tmpl);
}

fn write_optional_asset(out: &mut File, const_name: &str, path: &Path) {
    if path.is_file() {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        println!("cargo:rerun-if-changed={}", canon.display());
        let path_str = canon.to_string_lossy();
        writeln!(
            out,
            "pub const {const_name}: Option<&[u8]> = Some(include_bytes!({path_str:?}));"
        )
        .unwrap();
    } else {
        writeln!(out, "pub const {const_name}: Option<&[u8]> = None;").unwrap();
    }
}

fn emit_runtime_bundle(out_dir: &Path) {
    println!("cargo:rerun-if-env-changed=ANYMACFS_RUNTIME_BUNDLE");
    println!("cargo:rerun-if-env-changed=AMFS_BUNDLE_ID");

    if env::var_os("CARGO_FEATURE_EMBEDDED_RUNTIME").is_none() {
        return;
    }

    let bundle_raw = env::var("ANYMACFS_RUNTIME_BUNDLE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .expect(
            "feature `embedded-runtime` requires ANYMACFS_RUNTIME_BUNDLE to point to an AMFSBNDL .zst file",
        );

    let bundle_path = PathBuf::from(&bundle_raw);
    if !bundle_path.is_file() {
        panic!(
            "ANYMACFS_RUNTIME_BUNDLE does not exist or is not a regular file: {}",
            bundle_path.display()
        );
    }

    let canon = fs::canonicalize(&bundle_path).unwrap_or(bundle_path);
    println!("cargo:rerun-if-changed={}", canon.display());

    let mut file = File::open(&canon).expect("open ANYMACFS_RUNTIME_BUNDLE");
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).expect("hash ANYMACFS_RUNTIME_BUNDLE");
    let digest = hex::encode(hasher.finalize());

    let bundle_id = env::var("AMFS_BUNDLE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| digest[..16].to_string());

    let out_path = out_dir.join("runtime_bundle_meta.rs");
    let mut out = File::create(&out_path).expect("create runtime_bundle_meta.rs");
    let canon_str = canon.to_string_lossy();
    writeln!(
        out,
        "pub const RUNTIME_BUNDLE: &[u8] = include_bytes!({canon_str:?});"
    )
    .unwrap();
    writeln!(
        out,
        "pub const RUNTIME_BUNDLE_ID: &str = {bundle_id:?};"
    )
    .unwrap();
}
