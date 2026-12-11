//! Snapshotting installed skill files and provenance for skill drift (docs/adr/0017).

use std::fs;
use std::path::Path;

use caliper_core::{FileSnapshot, SkillRef, SkillSnapshot};
use indexmap::IndexMap;
use sha2::{Digest, Sha256};

use crate::fs_util::{expand_tilde, resolve_path, to_posix};
use crate::skillfetch::SkillFetcher;
use crate::skills::installed_files;

/// Capture the provenance and exact bytes/SHA-256 hashes of every installable file in `skill_ref`.
pub fn snapshot_skill(skill_ref: &SkillRef, forbidden_files: &[String]) -> SkillSnapshot {
    let path = resolve_path(&expand_tilde(&skill_ref.path));
    let mut files: IndexMap<String, FileSnapshot> = IndexMap::new();
    let mut git_repo = skill_ref.git_repo.clone();
    let mut git_sha = skill_ref.git_sha.clone();

    if path.exists() {
        let directory = skill_ref.directory();
        for rel in installed_files(directory, forbidden_files) {
            if let Ok(data) = fs::read(directory.join(&rel)) {
                let digest = format!("sha256:{}", hex::encode(Sha256::digest(&data)));
                let content = String::from_utf8(data).ok();
                files.insert(
                    to_posix(&rel),
                    FileSnapshot {
                        content,
                        hash: digest,
                    },
                );
            }
        }
        if skill_ref.source_kind != "git" {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            if let Ok(out) = SkillFetcher::run_git(
                &["rev-parse", "--show-toplevel", "HEAD"],
                Some(parent),
                None,
            ) {
                let lines: Vec<&str> = out.trim().lines().collect();
                if lines.len() == 2 {
                    git_repo = Some(lines[0].to_string());
                    git_sha = Some(lines[1].to_string());
                }
            }
        }
    }

    SkillSnapshot {
        name: skill_ref.name.clone(),
        path: path.to_string_lossy().into_owned(),
        source_kind: skill_ref.source_kind.clone(),
        git_repo,
        git_sha,
        files,
    }
}
