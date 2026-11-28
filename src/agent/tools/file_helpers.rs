pub(crate) const MAX_RESULT_CHARS: usize = 100_000;
const SKILL_MIRROR_ROOT: &str = ".milo/skills";

const BINARY_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".webp", ".ico", ".zip", ".tar", ".gz", ".tgz",
    ".bz2", ".xz", ".7z", ".exe", ".dll", ".so", ".bin", ".woff", ".woff2", ".ttf",
];

pub(crate) fn validate_path(tool: &str, path: &str) -> Result<String, String> {
    let path = path.trim();
    if path.is_empty() || path == "." {
        return Err(format!("{tool}: 'path' must name a file"));
    }
    if path.starts_with('/') {
        return Err(format!("{tool}: path must be relative to the workspace"));
    }
    if path.split('/').any(|component| component == "..") {
        return Err(format!(
            "{tool}: path must not traverse outside the workspace"
        ));
    }
    let skill_path = path.trim_start_matches("./");
    if skill_path == SKILL_MIRROR_ROOT || skill_path.starts_with(&format!("{SKILL_MIRROR_ROOT}/")) {
        return Err(format!(
            "{tool}: {path:?} is managed by skill_view and skill_manage"
        ));
    }
    if BINARY_EXTENSIONS
        .iter()
        .any(|extension| path.to_ascii_lowercase().ends_with(extension))
    {
        return Err(format!("{tool}: refusing to read binary file {path:?}"));
    }
    Ok(path.into())
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub(crate) fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_quotes_safe_relative_paths() {
        assert_eq!(
            validate_path("read_file", "src/a file.rs").unwrap(),
            "src/a file.rs"
        );
        assert!(validate_path("read_file", "../secret").is_err());
        assert!(validate_path("read_file", "image.PNG").is_err());
        assert!(validate_path("read_file", ".milo/skills/example/SKILL.md").is_err());
        assert!(validate_path("read_file", "./.milo/skills/example/SKILL.md").is_err());
        assert_eq!(shell_quote("it's.rs"), "'it'\"'\"'s.rs'");
    }
}
