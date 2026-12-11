//! Regenerate the README's sample terminal SVGs from the real Rust reporter.
//!
//! Run `cargo run --quiet --example render_readme_samples` to update
//! `docs/assets/{compare-ablation,compare-runs,run-output}.svg`, or pass
//! `--list` to print the JSON array of rendered filenames (used by
//! `scripts/view_summary.py`).

use std::env;
use std::fs;
use std::path::Path;

use caliper_cli::svg::render_readme_samples;

fn main() {
    let rendered = render_readme_samples();
    if env::args().any(|a| a == "--list") {
        let names: Vec<&str> = rendered.keys().copied().collect();
        println!("{}", serde_json::to_string(&names).unwrap());
        return;
    }

    let assets = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/assets")
        .canonicalize()
        .expect("docs/assets must exist");
    for (name, svg) in rendered {
        let path = assets.join(name);
        fs::write(&path, svg).unwrap_or_else(|e| panic!("failed writing {}: {e}", path.display()));
        println!("wrote {}", path.display());
    }
}
