use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

const ENTRY_FILE: &str = "SKILL.md";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub struct SkillFiles {
    pub name: String,
    pub files: HashMap<PathBuf, SkillFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillFile {
    pub content: Vec<u8>,
    pub executable: bool,
}

pub trait SkillStore: Send + Sync {
    fn list(&self, profile_id: &str) -> Result<Vec<SkillSummary>>;
    fn read(&self, profile_id: &str, name: &str) -> Result<Option<SkillFiles>>;
    fn create(&self, profile_id: &str, name: &str, content: &str) -> Result<()>;
    fn update(
        &self,
        profile_id: &str,
        name: &str,
        content: Option<&str>,
        description: Option<&str>,
    ) -> Result<()>;
    fn delete(&self, profile_id: &str, name: &str) -> Result<()>;
}

#[derive(Clone)]
pub struct FileSkillStore {
    shared_root: PathBuf,
    profiles_root: PathBuf,
}

impl FileSkillStore {
    pub fn new(shared_root: PathBuf, profiles_root: PathBuf) -> Self {
        Self {
            shared_root,
            profiles_root,
        }
    }

    fn private_root(&self, profile_id: &str) -> PathBuf {
        self.profiles_root.join(profile_directory(profile_id))
    }

    fn skill_directory(root: &Path, name: &str) -> PathBuf {
        root.join(name)
    }

    fn private_skill_directory(&self, profile_id: &str, name: &str) -> PathBuf {
        Self::skill_directory(&self.private_root(profile_id), name)
    }

    fn read_directory(&self, directory: &Path, name: &str) -> Result<Option<SkillFiles>> {
        let entry = directory.join(ENTRY_FILE);
        let content = match fs::read_to_string(&entry) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("read {}", entry.display())),
        };
        validate_skill_markdown(name, &content)?;
        let mut files = HashMap::new();
        collect_files(directory, Path::new(""), &mut files)?;
        Ok(Some(SkillFiles {
            name: name.to_owned(),
            files,
        }))
    }

    fn existing_private(&self, profile_id: &str, name: &str) -> Result<Option<SkillFiles>> {
        self.read_directory(&self.private_skill_directory(profile_id, name), name)
    }

    fn existing_shared(&self, name: &str) -> Result<Option<SkillFiles>> {
        self.read_directory(&Self::skill_directory(&self.shared_root, name), name)
    }
}

/// Replace the local shared-skill mirror with the configured source tree.
///
/// The source is trusted operator configuration. Symlinks are intentionally
/// skipped so a source tree cannot cause Milo to copy files outside its root.
pub fn sync_shared_skills(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_dir() {
        bail!(
            "shared skills directory is not a directory: {}",
            source.display()
        );
    }
    if destination.exists() {
        fs::remove_dir_all(destination)
            .with_context(|| format!("clear shared skill mirror {}", destination.display()))?;
    }
    copy_directory(source, destination)
}

impl SkillStore for FileSkillStore {
    fn list(&self, profile_id: &str) -> Result<Vec<SkillSummary>> {
        let mut skills = summaries_in(&self.shared_root)?;
        skills.extend(summaries_in(&self.private_root(profile_id))?);
        let mut merged = HashMap::new();
        for skill in skills {
            merged.insert(skill.name.clone(), skill);
        }
        let mut skills: Vec<_> = merged.into_values().collect();
        skills.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(skills)
    }

    fn read(&self, profile_id: &str, name: &str) -> Result<Option<SkillFiles>> {
        validate_skill_name(name)?;
        Ok(self
            .existing_private(profile_id, name)?
            .or(self.existing_shared(name)?))
    }

    fn create(&self, profile_id: &str, name: &str, content: &str) -> Result<()> {
        validate_skill_name(name)?;
        validate_skill_markdown(name, content)?;
        if self.existing_private(profile_id, name)?.is_some() {
            bail!("skill {name:?} already exists; use action=update");
        }
        write_entry(&self.private_skill_directory(profile_id, name), content)
    }

    fn update(
        &self,
        profile_id: &str,
        name: &str,
        content: Option<&str>,
        description: Option<&str>,
    ) -> Result<()> {
        validate_skill_name(name)?;
        let existing = self
            .existing_private(profile_id, name)?
            .or(self.existing_shared(name)?)
            .ok_or_else(|| anyhow::anyhow!("skill {name:?} was not found; use action=create"))?;
        let entry = existing
            .files
            .get(Path::new(ENTRY_FILE))
            .context("skill is missing SKILL.md")?;
        let existing =
            std::str::from_utf8(&entry.content).context("SKILL.md is not valid UTF-8")?;
        let updated = match (content, description) {
            (Some(content), _) if !content.trim().is_empty() => {
                validate_skill_markdown(name, content)?;
                content.to_owned()
            }
            (_, Some(description)) if !description.trim().is_empty() => {
                replace_description(existing, description.trim())?
            }
            _ => bail!("update requires non-empty content or description"),
        };
        write_entry(&self.private_skill_directory(profile_id, name), &updated)
    }

    fn delete(&self, profile_id: &str, name: &str) -> Result<()> {
        validate_skill_name(name)?;
        let directory = self.private_skill_directory(profile_id, name);
        if self.existing_private(profile_id, name)?.is_none() {
            bail!("personal skill {name:?} was not found");
        }
        fs::remove_dir_all(&directory)
            .with_context(|| format!("delete personal skill {}", directory.display()))
    }
}

pub fn validate_skill_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name.bytes().enumerate().all(|(index, byte)| match byte {
            b'a'..=b'z' | b'0'..=b'9' => true,
            b'_' | b'-' => index > 0,
            _ => false,
        });
    if !valid {
        bail!(
            "skill name must use lowercase letters, digits, '-' or '_', be at most 64 characters, and not start with '-' or '_'"
        );
    }
    Ok(())
}

pub fn validate_skill_markdown(name: &str, content: &str) -> Result<SkillSummary> {
    let metadata =
        frontmatter(content).context("SKILL.md must start with a closed YAML frontmatter block")?;
    let _display_name = metadata
        .get("name")
        .filter(|value| !value.trim().is_empty())
        .context("SKILL.md frontmatter must contain a non-empty name")?;
    let description = metadata
        .get("description")
        .filter(|value| !value.trim().is_empty())
        .context("SKILL.md frontmatter must contain a non-empty description")?;
    let end = frontmatter_end(content).expect("frontmatter was parsed");
    if !content
        .lines()
        .skip(end + 1)
        .any(|line| !line.trim().is_empty())
    {
        bail!("SKILL.md must contain a non-empty body after frontmatter");
    }
    Ok(SkillSummary {
        name: name.to_owned(),
        description: description.to_owned(),
    })
}

pub fn replace_description(content: &str, description: &str) -> Result<String> {
    let end = frontmatter_end(content).context("SKILL.md has no closed YAML frontmatter block")?;
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    let mut replaced = false;
    for line in &mut lines[1..end] {
        if line
            .split_once(':')
            .is_some_and(|(key, _)| key.trim() == "description")
        {
            *line = format!("description: {description}");
            replaced = true;
        }
    }
    if !replaced {
        lines.insert(end, format!("description: {description}"));
    }
    let mut result = lines.join("\n");
    if content.ends_with('\n') {
        result.push('\n');
    }
    Ok(result)
}

fn frontmatter(content: &str) -> Option<HashMap<String, String>> {
    let end = frontmatter_end(content)?;
    let mut metadata = HashMap::new();
    for line in content.lines().skip(1).take(end - 1) {
        if let Some((key, value)) = line.split_once(':')
            && !key.starts_with([' ', '\t'])
            && !key.trim().is_empty()
        {
            metadata.insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    Some(metadata)
}

fn frontmatter_end(content: &str) -> Option<usize> {
    let mut lines = content.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    lines
        .position(|line| line.trim() == "---")
        .map(|index| index + 1)
}

fn summaries_in(root: &Path) -> Result<Vec<SkillSummary>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => {
            return Err(error).with_context(|| format!("list skills in {}", root.display()));
        }
    };
    let mut skills = vec![];
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if validate_skill_name(&name).is_err() {
            continue;
        }
        let entry_file = entry.path().join(ENTRY_FILE);
        let Ok(content) = fs::read_to_string(entry_file) else {
            continue;
        };
        if let Ok(summary) = validate_skill_markdown(&name, &content) {
            skills.push(summary);
        }
    }
    Ok(skills)
}

fn collect_files(
    directory: &Path,
    relative: &Path,
    files: &mut HashMap<PathBuf, SkillFile>,
) -> Result<()> {
    for entry in fs::read_dir(directory).with_context(|| format!("list {}", directory.display()))? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        let child_relative = relative.join(&name);
        if file_type.is_dir() {
            collect_files(&entry.path(), &child_relative, files)?;
        } else if file_type.is_file() {
            files.insert(
                child_relative,
                SkillFile {
                    content: fs::read(entry.path())
                        .with_context(|| format!("read {}", entry.path().display()))?,
                    executable: entry.metadata()?.permissions().mode() & 0o111 != 0,
                },
            );
        }
    }
    Ok(())
}

fn copy_directory(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)
        .with_context(|| format!("create shared skill mirror {}", destination.display()))?;
    for entry in fs::read_dir(source).with_context(|| format!("list {}", source.display()))? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_directory(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("copy shared skill file {}", entry.path().display()))?;
            fs::set_permissions(&target, entry.metadata()?.permissions())
                .with_context(|| format!("set permissions on {}", target.display()))?;
        }
    }
    Ok(())
}

fn write_entry(directory: &Path, content: &str) -> Result<()> {
    fs::create_dir_all(directory).with_context(|| format!("create {}", directory.display()))?;
    let target = directory.join(ENTRY_FILE);
    let temporary = directory.join(format!(".{ENTRY_FILE}.tmp"));
    fs::write(&temporary, content).with_context(|| format!("write {}", temporary.display()))?;
    fs::rename(&temporary, &target).with_context(|| format!("replace {}", target.display()))
}

fn profile_directory(profile_id: &str) -> String {
    Sha256::digest(profile_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn skill(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n")
    }

    #[test]
    fn profile_skill_overrides_and_then_falls_back_to_shared_skill() {
        let root = std::env::temp_dir().join(format!("milo-skill-test-{}", Uuid::new_v4()));
        let shared = root.join("shared");
        let private = root.join("profiles");
        fs::create_dir_all(shared.join("review")).unwrap();
        fs::write(
            shared.join("review/SKILL.md"),
            skill("Review", "shared", "shared body"),
        )
        .unwrap();
        let store = FileSkillStore::new(shared, private);

        store
            .create(
                "http:alice",
                "review",
                &skill("Review", "personal", "personal body"),
            )
            .unwrap();
        assert_eq!(
            store.read("http:alice", "review").unwrap().unwrap().files[Path::new("SKILL.md")],
            SkillFile {
                content: b"---\nname: Review\ndescription: personal\n---\npersonal body\n".to_vec(),
                executable: false,
            }
        );
        assert_eq!(store.list("http:alice").unwrap()[0].description, "personal");

        store.delete("http:alice", "review").unwrap();
        assert_eq!(store.list("http:alice").unwrap()[0].description, "shared");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn updating_a_shared_skill_creates_a_personal_override() {
        let root = std::env::temp_dir().join(format!("milo-skill-test-{}", Uuid::new_v4()));
        let shared = root.join("shared");
        fs::create_dir_all(shared.join("review")).unwrap();
        fs::write(
            shared.join("review/SKILL.md"),
            skill("Review", "shared", "shared body"),
        )
        .unwrap();
        let store = FileSkillStore::new(shared, root.join("profiles"));

        store
            .update("http:alice", "review", None, Some("personal description"))
            .unwrap();

        assert_eq!(
            store.list("http:alice").unwrap()[0].description,
            "personal description"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sync_replaces_the_local_shared_skill_mirror() {
        let root = std::env::temp_dir().join(format!("milo-skill-test-{}", Uuid::new_v4()));
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir_all(source.join("review")).unwrap();
        fs::write(
            source.join("review/SKILL.md"),
            skill("Review", "source", "source body"),
        )
        .unwrap();
        fs::create_dir_all(destination.join("stale")).unwrap();
        fs::write(destination.join("stale/SKILL.md"), "stale").unwrap();

        sync_shared_skills(&source, &destination).unwrap();

        assert!(destination.join("review/SKILL.md").is_file());
        assert!(!destination.join("stale").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
