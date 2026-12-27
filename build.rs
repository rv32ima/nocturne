//! Build script locating the built Preact/Vite UI bundle for `include_str!`.
//! SPDX-License-Identifier: GPL-3.0-only

use std::env;
use std::path::PathBuf;

const REQUIRED_ASSETS: [&str; 5] = [
    "index.html",
    "styles.css",
    "app.js",
    "manifest.json",
    "icon.png",
];

fn main() {
    println!("cargo:rerun-if-env-changed=NOCTURNE_UI_DIR");

    let explicit = env::var_os("NOCTURNE_UI_DIR").map(PathBuf::from);
    let ui_dir = explicit.clone().unwrap_or_else(|| {
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"))
            .join("ui")
            .join("dist")
    });

    if explicit.is_some() {
        for asset in REQUIRED_ASSETS {
            let p = ui_dir.join(asset);
            assert!(
                p.is_file(),
                "NOCTURNE_UI_DIR is missing required asset `{}` (expected at {})",
                asset,
                p.display()
            );
            println!("cargo:rerun-if-changed={}", p.display());
        }
    } else if ui_dir.is_dir() {
        for asset in REQUIRED_ASSETS {
            let p = ui_dir.join(asset);
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }

    println!("cargo:rustc-env=NOCTURNE_UI_DIR={}", ui_dir.display());
}
