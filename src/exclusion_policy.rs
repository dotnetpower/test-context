use std::path::Path;

pub const UNIVERSAL_EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "bower_components",
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    "htmlcov",
    "__pycache__",
    "__pypackages__",
    "venv",
    "env",
    ".venv",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".next",
    ".nuxt",
    ".vite",
    ".turbo",
    ".svelte-kit",
    ".parcel-cache",
    ".astro",
    "storybook-static",
    "playwright-report",
    "test-results",
    ".direnv",
    ".eggs",
    "site-packages",
];

#[inline]
pub fn is_excluded_dir_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if first == b'.' {
        return bytes.len() > 1;
    }
    if bytes.len() < 3 {
        return false;
    }
    if name.ends_with(".egg-info")
        || name.starts_with("bazel-")
        || name.starts_with("cmake-build-")
    {
        return true;
    }
    matches!(
        name,
        "node_modules"
            | "bower_components"
            | "target"
            | "dist"
            | "build"
            | "out"
            | "coverage"
            | "htmlcov"
            | "__pycache__"
            | "__pypackages__"
            | "venv"
            | "env"
            | "storybook-static"
            | "playwright-report"
            | "test-results"
            | "site-packages"
    )
}

pub fn is_excluded_rel_path(rel_path: &Path) -> bool {
    for component in rel_path.components() {
        if let std::path::Component::Normal(os) = component
            && let Some(name) = os.to_str()
            && is_excluded_dir_name(name)
        {
            return true;
        }
    }
    false
}
