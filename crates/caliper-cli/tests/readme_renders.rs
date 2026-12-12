//! README SVG sample fixtures and committed SVG renders stay in sync.
//!
//! Ports `tests/test_readme_renders.py`: verifies comparison fixture math,
//! Rust sample SVGs, and hero SVGs rendered by `docs/render_readme_hero.py`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use caliper_cli::svg::{ablation_example, compare_example, render_readme_samples};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root must exist")
}

fn python_bin() -> &'static str {
    if cfg!(windows) {
        "python"
    } else {
        "python3"
    }
}

#[test]
fn sample_examples_derive_expected_comparison_metrics() {
    let ablation = ablation_example();
    assert!((ablation.a_matched_avg() - 0.8).abs() < 1e-9);
    assert!((ablation.b_matched_avg() - 1.0).abs() < 1e-9);
    assert!((ablation.aggregate_delta() - 0.2).abs() < 1e-9);
    assert!(!ablation.has_regression());

    let comparison = compare_example();
    assert!((comparison.a_matched_avg() - 1.0).abs() < 1e-9);
    assert!((comparison.b_matched_avg() - 0.6).abs() < 1e-9);
    assert!((comparison.aggregate_delta() + 0.4).abs() < 1e-9);
    assert!(comparison.has_regression());
}

#[test]
fn committed_sample_svgs_match_real_rust_reporter() {
    let assets = repo_root().join("docs/assets");
    for (name, expected) in render_readme_samples() {
        let path = assets.join(name);
        let committed = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing committed SVG {}: {e}", path.display()))
            .replace("\r\n", "\n");
        assert_eq!(
            committed, expected,
            "docs/assets/{name} is out of date; regenerate with `cargo run --quiet --example render_readme_samples`"
        );
    }
}

#[test]
fn committed_hero_svgs_match_render_readme_hero() {
    let root = repo_root();
    let script = root.join("docs/render_readme_hero.py");
    let code = format!(
        "import importlib.util, json; \
         spec = importlib.util.spec_from_file_location('hero', {script:?}); \
         m = importlib.util.module_from_spec(spec); \
         spec.loader.exec_module(m); \
         print(json.dumps(m.render_all()))",
        script = script.to_string_lossy(),
    );
    let out = Command::new(python_bin())
        .args(["-c", &code])
        .output()
        .expect("run render_readme_hero.py");
    assert!(
        out.status.success(),
        "render_readme_hero.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rendered: Value = serde_json::from_slice(&out.stdout).unwrap();
    let assets = root.join("docs/assets");
    for (name, val) in rendered.as_object().unwrap() {
        let expected = val.as_str().unwrap();
        let committed = fs::read_to_string(assets.join(name))
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(
            committed, expected,
            "docs/assets/{name} is out of date; regenerate with `python3 docs/render_readme_hero.py`"
        );
    }
}

#[test]
fn committed_social_preview_is_valid_1280x640_png() {
    let path = repo_root().join("docs/assets/social-preview.png");
    let bytes =
        fs::read(&path).unwrap_or_else(|e| panic!("missing committed {}: {e}", path.display()));
    assert!(
        bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR",
        "docs/assets/social-preview.png is not a valid PNG"
    );
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert_eq!(
        (width, height),
        (1280, 640),
        "social-preview.png must be 1280x640"
    );
}
