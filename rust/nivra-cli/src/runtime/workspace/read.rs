//! `workspace_read`: one UTF-8 file from the workspace or the agent's
//! shipped skills, and a map of what is readable when the path misses.
use super::*;

/// How many entries a miss lists from the nearest directory.
const NEAREST_ENTRIES: usize = 64;

/// Where a requested path landed.
enum Located {
    /// A workspace file, by its workspace-relative path.
    Workspace(PathBuf),
    /// A shipped skill file, by its canonical absolute path.
    Skill(PathBuf),
}

pub(super) fn read_file(
    root: &Path,
    skills: Option<&Path>,
    settings: &WorkspaceSettings,
    path: &str,
) -> Result<Value> {
    let (file, display) = match locate(root, skills, path)?.ok_or("workspace_missing")? {
        Located::Workspace(rel) => (resolve(root, &rel, true)?, rel_display(&rel)),
        Located::Skill(file) => {
            let display = file.to_string_lossy().into_owned();
            (file, display)
        }
    };
    let meta = fs::symlink_metadata(&file).map_err(|_| "workspace_missing")?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("workspace_not_file".into());
    }
    if meta.len() > settings.max_file_bytes {
        return Err("workspace_file_too_large".into());
    }
    let bytes = fs::read(&file).map_err(|_| "workspace_read_failed")?;
    let text = String::from_utf8(bytes).map_err(|_| "workspace_not_text")?;
    Ok(json!({
        "path": display,
        "bytes": text.len(),
        "text": text,
        "sha256": digest(text.as_bytes()),
        "execution_authorized": false,
        "evidence_only": true
    }))
}

/// Resolve a request to one readable file, or `None` when nothing is there.
/// An absolute path must canonicalize strictly inside the workspace or the
/// shipped skills root; a relative one is workspace-relative.
fn locate(root: &Path, skills: Option<&Path>, path: &str) -> Result<Option<Located>> {
    if !Path::new(path).is_absolute() {
        return Ok(Some(Located::Workspace(normalize_rel(path)?)));
    }
    if path.len() > 1024 || path.chars().any(|ch| ch.is_control()) {
        return Err("workspace_path_invalid".into());
    }
    let Ok(target) = fs::canonicalize(path) else {
        return Ok(None);
    };
    if let Some(rel) = inside(root, &target) {
        let rel = normalize_rel(&rel.to_string_lossy())?;
        return Ok(Some(Located::Workspace(rel)));
    }
    if let Some(skills) = skills
        && inside(skills, &target).is_some()
    {
        return Ok(Some(Located::Skill(target)));
    }
    Ok(None)
}

/// `target` relative to the canonical `root`, when strictly inside it.
fn inside(root: &Path, target: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(root).ok()?;
    let rel = target.strip_prefix(&root).ok()?;
    (!rel.as_os_str().is_empty()).then(|| rel.to_path_buf())
}

/// What a model's read that missed gets back: the readable roots and the
/// nearest existing directory's entries, so the next read can pick a real
/// path instead of guessing again.
pub(crate) fn miss(root: &WorkspaceRoot, path: &str) -> Value {
    let skills = root.skills.as_deref();
    let root = root.path();
    let mut readable = vec![json!({"root":"workspace","path":".","relative":true})];
    if let Some(skills) = skills.filter(|skills| skills.is_dir()) {
        readable.push(json!({"root":"skills","path":skills.to_string_lossy(),"relative":false}));
    }
    json!({
        "error": "workspace_missing",
        "path": path,
        "readable_roots": readable,
        "nearest": nearest(root, skills, path),
        "execution_authorized": false,
        "evidence_only": true
    })
}

/// The deepest existing directory on the way to `path` inside a readable
/// root, with its entries.
fn nearest(root: &Path, skills: Option<&Path>, path: &str) -> Value {
    let requested = Path::new(path);
    let (base, rel, absolute) = if requested.is_absolute() {
        let base = [Some(root), skills]
            .into_iter()
            .flatten()
            .find(|base| requested.starts_with(base));
        match base {
            Some(base) => (
                base,
                requested
                    .strip_prefix(base)
                    .unwrap_or(requested)
                    .to_path_buf(),
                true,
            ),
            None => (root, PathBuf::new(), false),
        }
    } else {
        (root, requested.to_path_buf(), false)
    };
    let mut dir = PathBuf::new();
    for component in rel.components() {
        let Component::Normal(part) = component else {
            break;
        };
        let next = dir.join(part);
        if !base.join(&next).is_dir() || refuse_symlink(&base.join(&next)).is_err() {
            break;
        }
        dir = next;
    }
    let mut entries: Vec<String> = fs::read_dir(base.join(&dir))
        .map(|read| {
            read.filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name().into_string().ok()?;
                if name.starts_with('.') {
                    return None;
                }
                let dir = entry.file_type().ok()?.is_dir();
                Some(if dir { format!("{name}/") } else { name })
            })
            .collect()
        })
        .unwrap_or_default();
    entries.sort();
    entries.truncate(NEAREST_ENTRIES);
    let display = if absolute {
        base.join(&dir).to_string_lossy().into_owned()
    } else {
        rel_display(&dir)
    };
    json!({"path": display, "entries": entries})
}
