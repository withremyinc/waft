use std::fs;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use rustc_hash::FxHashMap;

#[derive(Debug, Clone)]
pub struct SourceFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub package: String,
    pub is_test: bool,
}

#[derive(Debug, Clone, Default)]
pub struct WalkOptions {
    pub include_tests: bool,
}

pub fn is_supported_extension(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
    )
}

pub fn is_declaration_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts"))
}

pub fn is_test_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.contains("/__test__/")
        || lower.contains("/__tests__/")
        || lower.contains("/__mocks__/")
        || lower.contains("/__fixtures__/")
        || lower.starts_with("__test__/")
        || lower.starts_with("__tests__/")
        || lower.starts_with("test/")
        || lower.starts_with("tests/")
        || lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".test.js")
        || lower.ends_with(".test.jsx")
        || lower.ends_with(".test.mts")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.tsx")
        || lower.ends_with(".spec.js")
        || lower.ends_with(".spec.jsx")
        || lower.ends_with(".test-utils.ts")
        || lower.ends_with(".test-utils.tsx")
        || lower.ends_with(".stories.ts")
        || lower.ends_with(".stories.tsx")
}

pub fn is_generated_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.contains("/__generated__/")
        || lower.starts_with("__generated__/")
        || lower.contains("/generated/")
        || lower.ends_with(".generated.ts")
        || lower.ends_with(".generated.tsx")
        || lower.ends_with(".gen.ts")
        || lower.contains("/dist/")
        || lower.contains("/build/")
        || lower.contains("/.next/")
        || lower.contains("/cdk.out/")
}

pub fn discover_files(repo_root: &Path, opts: &WalkOptions) -> Vec<SourceFile> {
    let mut pkg_cache: FxHashMap<PathBuf, String> = FxHashMap::default();
    let mut files = Vec::new();

    let walker = WalkBuilder::new(repo_root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_str().unwrap_or("");
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !matches!(
                    name,
                    "node_modules" | ".git" | "target" | "dist" | "build" | "cdk.out" | ".turbo" | ".next" | "coverage"
                );
            }
            true
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let abs_path = entry.into_path();
        if !is_supported_extension(&abs_path) || is_declaration_file(&abs_path) {
            continue;
        }
        let rel_path = abs_path
            .strip_prefix(repo_root)
            .unwrap_or(&abs_path)
            .to_string_lossy()
            .replace('\\', "/");

        if is_generated_path(&rel_path) {
            continue;
        }
        let is_test = is_test_path(&rel_path);
        if !opts.include_tests && is_test {
            continue;
        }

        let package = detect_package(repo_root, &abs_path, &mut pkg_cache);
        files.push(SourceFile {
            abs_path,
            rel_path,
            package,
            is_test,
        });
    }

    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    files
}

pub fn detect_package(
    repo_root: &Path,
    abs_path: &Path,
    cache: &mut FxHashMap<PathBuf, String>,
) -> String {
    let mut dir = abs_path.parent().unwrap_or(repo_root).to_path_buf();
    let mut visited = Vec::new();

    loop {
        if let Some(cached) = cache.get(&dir) {
            let res = cached.clone();
            for v in visited {
                cache.insert(v, res.clone());
            }
            return res;
        }

        let pkg_json = dir.join("package.json");
        if pkg_json.is_file() {
            let pkg_label = if dir == repo_root {
                fallback_package_label(repo_root, abs_path)
            } else {
                read_package_name(&pkg_json).unwrap_or_else(|| {
                    dir.strip_prefix(repo_root)
                        .unwrap_or(&dir)
                        .to_string_lossy()
                        .replace('\\', "/")
                })
            };
            cache.insert(dir.clone(), pkg_label.clone());
            for v in visited {
                cache.insert(v, pkg_label.clone());
            }
            return pkg_label;
        }

        visited.push(dir.clone());
        if dir == repo_root {
            let label = fallback_package_label(repo_root, abs_path);
            for v in visited {
                cache.insert(v, label.clone());
            }
            return label;
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => {
                let label = fallback_package_label(repo_root, abs_path);
                for v in visited {
                    cache.insert(v, label.clone());
                }
                return label;
            }
        }
    }
}

fn read_package_name(pkg_json: &Path) -> Option<String> {
    let raw = fs::read_to_string(pkg_json).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("name")?.as_str().map(|s| s.to_string())
}

fn fallback_package_label(repo_root: &Path, abs_path: &Path) -> String {
    let rel = abs_path.strip_prefix(repo_root).unwrap_or(abs_path);
    let mut comps = rel.components().filter_map(|c| c.as_os_str().to_str());
    match (comps.next(), comps.next()) {
        (Some(a), Some(b)) if matches!(a, "apps" | "packages" | "internal" | "tools" | "scripts") => {
            format!("{a}/{b}")
        }
        (Some(a), _) => a.to_string(),
        _ => "root".to_string(),
    }
}
