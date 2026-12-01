use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use walkdir::WalkDir;

use crate::error::Error;
use crate::output::WriterTarget;
use crate::project::{Project, SampleRef};
use crate::project::{loader, parser};

/// Audio extensions considered as prune candidates (case-insensitive).
const AUDIO_EXTENSIONS: &[&str] = &["wav", "aiff", "aif", "flac", "mp3", "ogg", "m4a"];

/// Directory names skipped during the walk. Ableton owns these.
const SKIP_DIRS: &[&str] = &["Backup", "Ableton Project Info"];

#[derive(Debug, Clone)]
pub struct PruneOptions {
    pub project_path: PathBuf,
    pub output: Option<PathBuf>,
    pub delete: bool,
    pub move_to: Option<PathBuf>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PruneCandidate {
    /// Absolute (canonical) path of the unreferenced file on disk.
    pub absolute: PathBuf,
    /// Display path relative to the project directory.
    pub relative: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug)]
struct MoveOperation {
    source: PathBuf,
    destination: PathBuf,
    relative: PathBuf,
    size_bytes: u64,
}

pub fn run(opts: PruneOptions) -> anyhow::Result<()> {
    if opts.delete && opts.move_to.is_some() {
        anyhow::bail!("--delete cannot be used with --move-to");
    }

    if !opts.project_path.exists() {
        return Err(Error::PathNotFound(opts.project_path).into());
    }
    let project_dir = if opts.project_path.is_dir() {
        opts.project_path.clone()
    } else {
        let als_path = loader::resolve_als_path(&opts.project_path)?;
        als_path
            .parent()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "resolved .als has no parent directory: {}",
                    als_path.display()
                )
            })?
            .to_path_buf()
    };

    let project_dir_canonical =
        std::fs::canonicalize(&project_dir).map_err(|source| Error::Io {
            path: project_dir.clone(),
            source,
        })?;

    let als_files = find_project_als_files(&project_dir_canonical)?;
    let mut referenced = HashSet::new();
    for als_path in als_files {
        let xml = loader::read_als_xml(&als_path)?;
        let project = parser::parse(&xml)?;
        referenced.extend(referenced_paths(&project, &project_dir_canonical));
    }
    let mut candidates = find_candidates(&project_dir_canonical, &referenced)?;
    candidates.sort_by(|a, b| a.relative.cmp(&b.relative));

    let formatted = if opts.delete {
        if opts.dry_run {
            format_delete_preview(&candidates)
        } else {
            delete_candidates(&candidates)?;
            format_deleted(&candidates)
        }
    } else if let Some(move_to) = opts.move_to {
        let destination_root = move_destination_root(&project_dir_canonical, &move_to)?;
        let operations = plan_move_operations(&destination_root, &candidates)?;
        validate_move_operations(&operations)?;
        if opts.dry_run {
            format_move_preview(&operations)
        } else {
            execute_move_operations(&operations)?;
            format_moved(&operations)
        }
    } else {
        format_dry_run(&candidates)
    };

    WriterTarget::from_optional_path(opts.output).write(&formatted)?;
    Ok(())
}

fn move_destination_root(project_dir: &Path, move_to: &Path) -> anyhow::Result<PathBuf> {
    let project_name = project_dir.file_name().ok_or_else(|| {
        anyhow::anyhow!("project directory has no name: {}", project_dir.display())
    })?;
    let move_to = normalize_absolute_path(move_to)?;
    if move_to.exists() && !move_to.is_dir() {
        anyhow::bail!("move destination is not a directory: {}", move_to.display());
    }
    let move_to = canonicalize_with_missing_tail(&move_to)?;
    let destination_root = move_to.join(project_name);
    if destination_root.starts_with(project_dir) {
        anyhow::bail!(
            "move destination cannot be inside the project directory: {}",
            destination_root.display()
        );
    }
    Ok(destination_root)
}

fn normalize_absolute_path(path: &Path) -> anyhow::Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn canonicalize_with_missing_tail(path: &Path) -> anyhow::Result<PathBuf> {
    let mut ancestor = path.to_path_buf();
    let mut missing = Vec::<OsString>::new();
    loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(mut canonical) => {
                for component in missing.iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(|| {
                    anyhow::anyhow!("could not resolve move destination: {}", path.display())
                })?;
                missing.push(name.to_os_string());
                if !ancestor.pop() {
                    anyhow::bail!("could not resolve move destination: {}", path.display());
                }
            }
            Err(source) => {
                return Err(Error::Io {
                    path: ancestor,
                    source,
                }
                .into());
            }
        }
    }
}

fn plan_move_operations(
    destination_root: &Path,
    candidates: &[PruneCandidate],
) -> anyhow::Result<Vec<MoveOperation>> {
    let audio_candidates: HashSet<_> = candidates
        .iter()
        .filter(|candidate| is_audio_extension(&candidate.absolute))
        .map(|candidate| candidate.absolute.clone())
        .collect();
    let mut operations = Vec::new();

    for candidate in candidates {
        if audio_path_for_sidecar(&candidate.absolute)
            .is_some_and(|audio_path| audio_candidates.contains(&audio_path))
        {
            continue;
        }
        operations.push(MoveOperation {
            source: candidate.absolute.clone(),
            destination: destination_root.join(&candidate.relative),
            relative: candidate.relative.clone(),
            size_bytes: candidate.size_bytes,
        });

        if is_audio_extension(&candidate.absolute) {
            let sidecar = sidecar_path(&candidate.absolute);
            if let Some(metadata) = metadata_if_exists(&sidecar)? {
                if !metadata.is_file() {
                    anyhow::bail!(
                        "audio analysis sidecar is not a file: {}",
                        sidecar.display()
                    );
                }
                let relative = sidecar_path(&candidate.relative);
                operations.push(MoveOperation {
                    source: sidecar,
                    destination: destination_root.join(&relative),
                    relative,
                    size_bytes: metadata.len(),
                });
            }
        }
    }

    Ok(operations)
}

fn metadata_if_exists(path: &Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            path: path.to_path_buf(),
            source,
        }
        .into()),
    }
}

fn validate_move_operations(operations: &[MoveOperation]) -> anyhow::Result<()> {
    let mut destinations = HashSet::new();
    for operation in operations {
        if !destinations.insert(&operation.destination) {
            anyhow::bail!(
                "multiple files would be moved to {}",
                operation.destination.display()
            );
        }
        match std::fs::symlink_metadata(&operation.destination) {
            Ok(_) => anyhow::bail!(
                "move destination already exists: {}",
                operation.destination.display()
            ),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(Error::Io {
                    path: operation.destination.clone(),
                    source,
                }
                .into());
            }
        }
    }
    Ok(())
}

fn execute_move_operations(operations: &[MoveOperation]) -> anyhow::Result<()> {
    let mut index = 0;
    while index < operations.len() {
        let operation = &operations[index];
        let sidecar = operations.get(index + 1).filter(|next| {
            is_audio_extension(&operation.source) && next.source == sidecar_path(&operation.source)
        });
        if let Some(sidecar) = sidecar {
            execute_move_operation(sidecar)?;
            if let Err(error) = execute_move_operation(operation) {
                if let Err(rollback_error) = move_file(&sidecar.destination, &sidecar.source) {
                    anyhow::bail!(
                        "{error}; failed to restore sidecar {} after the audio move failed: {rollback_error}",
                        sidecar.source.display()
                    );
                }
                return Err(error);
            }
            index += 2;
        } else {
            execute_move_operation(operation)?;
            index += 1;
        }
    }
    Ok(())
}

fn execute_move_operation(operation: &MoveOperation) -> anyhow::Result<()> {
    if let Some(parent) = operation.destination.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    move_file(&operation.source, &operation.destination)
}

fn move_file(source: &Path, destination: &Path) -> anyhow::Result<()> {
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(source_error) if source_error.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_then_remove(source, destination)
        }
        Err(source_error) => Err(Error::Io {
            path: source.to_path_buf(),
            source: source_error,
        }
        .into()),
    }
}

fn copy_then_remove(source: &Path, destination: &Path) -> anyhow::Result<()> {
    let mut source_file = std::fs::File::open(source).map_err(|source_error| Error::Io {
        path: source.to_path_buf(),
        source: source_error,
    })?;
    let metadata = source_file.metadata().map_err(|source_error| Error::Io {
        path: source.to_path_buf(),
        source: source_error,
    })?;
    let mut destination_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source_error| Error::Io {
            path: destination.to_path_buf(),
            source: source_error,
        })?;
    let copy_result = (|| {
        std::io::copy(&mut source_file, &mut destination_file).map_err(|source_error| {
            Error::Io {
                path: destination.to_path_buf(),
                source: source_error,
            }
        })?;
        destination_file
            .set_permissions(metadata.permissions())
            .map_err(|source_error| Error::Io {
                path: destination.to_path_buf(),
                source: source_error,
            })?;
        destination_file
            .sync_all()
            .map_err(|source_error| Error::Io {
                path: destination.to_path_buf(),
                source: source_error,
            })?;
        Ok::<(), Error>(())
    })();
    drop(destination_file);
    if let Err(error) = copy_result {
        return Err(cleanup_partial_copy(destination, error));
    }
    if let Err(source_error) = std::fs::remove_file(source) {
        return Err(cleanup_partial_copy(
            destination,
            Error::Io {
                path: source.to_path_buf(),
                source: source_error,
            },
        ));
    }
    Ok(())
}

fn cleanup_partial_copy(destination: &Path, error: Error) -> anyhow::Error {
    match std::fs::remove_file(destination) {
        Ok(()) => error.into(),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => error.into(),
        Err(cleanup_error) => anyhow::anyhow!(
            "{error}; additionally failed to remove partial destination {}: {cleanup_error}",
            destination.display()
        ),
    }
}

fn find_project_als_files(project_dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let entries = std::fs::read_dir(project_dir).map_err(|source| Error::Io {
        path: project_dir.to_path_buf(),
        source,
    })?;
    let mut als_files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| Error::Io {
            path: project_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("als"))
        {
            als_files.push(path);
        }
    }
    als_files.sort();
    if als_files.is_empty() {
        return Err(Error::NoAlsInFolder(project_dir.to_path_buf()));
    }
    Ok(als_files)
}

/// Build the set of canonical paths that the project references and that
/// live inside `project_dir`. Also includes any sibling `<file>.asd`
/// analysis files Ableton may keep next to each referenced audio file.
pub fn referenced_paths(project: &Project, project_dir: &Path) -> HashSet<PathBuf> {
    let mut out: HashSet<PathBuf> = HashSet::new();
    for sample in &project.all_sample_refs {
        if let Some(p) = resolve_sample_path(sample, project_dir) {
            add_with_asd(&mut out, p);
        }
    }
    out
}

fn resolve_sample_path(sample: &SampleRef, project_dir: &Path) -> Option<PathBuf> {
    if let Some(rel) = sample.relative_path.as_ref() {
        let joined = project_dir.join(rel);
        if let Ok(canon) = std::fs::canonicalize(&joined) {
            if canon.starts_with(project_dir) {
                return Some(canon);
            }
        }
    }
    if let Some(abs) = sample.absolute_path.as_ref() {
        if let Ok(canon) = std::fs::canonicalize(abs) {
            if canon.starts_with(project_dir) {
                return Some(canon);
            }
        }
    }
    None
}

fn add_with_asd(set: &mut HashSet<PathBuf>, path: PathBuf) {
    let mut asd = path.clone().into_os_string();
    asd.push(".asd");
    set.insert(path);
    set.insert(PathBuf::from(asd));
}

/// Walk `project_dir` and return every audio file (or orphan `.asd`) that
/// is not in `referenced`. Skips Ableton-owned subdirectories.
pub fn find_candidates(
    project_dir: &Path,
    referenced: &HashSet<PathBuf>,
) -> anyhow::Result<Vec<PruneCandidate>> {
    let mut out = Vec::new();
    let walker = WalkDir::new(project_dir).into_iter().filter_entry(|e| {
        if !e.file_type().is_dir() {
            return true;
        }
        e.path() == project_dir || !SKIP_DIRS.iter().any(|n| e.file_name().to_str() == Some(*n))
    });

    for entry in walker {
        let entry = entry.map_err(|error| {
            anyhow::anyhow!(
                "failed to scan project directory {}: {error}",
                project_dir.display()
            )
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_prune_eligible_extension(path) {
            continue;
        }
        let canon = std::fs::canonicalize(path)?;
        if referenced.contains(&canon) {
            continue;
        }
        let size_bytes = entry.metadata()?.len();
        let relative = canon
            .strip_prefix(project_dir)
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|_| canon.clone());
        out.push(PruneCandidate {
            absolute: canon,
            relative,
            size_bytes,
        });
    }
    Ok(out)
}

fn is_prune_eligible_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("asd") || is_audio_extension(path)
}

fn is_audio_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    AUDIO_EXTENSIONS
        .iter()
        .any(|audio_ext| ext.eq_ignore_ascii_case(audio_ext))
}

fn sidecar_path(audio_path: &Path) -> PathBuf {
    let mut path = audio_path.as_os_str().to_os_string();
    path.push(".asd");
    PathBuf::from(path)
}

fn audio_path_for_sidecar(sidecar_path: &Path) -> Option<PathBuf> {
    if !sidecar_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("asd"))
    {
        return None;
    }
    let audio_name = sidecar_path.file_stem()?;
    Some(sidecar_path.parent()?.join(audio_name))
}

fn delete_candidates(candidates: &[PruneCandidate]) -> Result<(), Error> {
    let audio_candidates: HashSet<_> = candidates
        .iter()
        .filter(|candidate| is_audio_extension(&candidate.absolute))
        .map(|candidate| candidate.absolute.as_path())
        .collect();

    for c in candidates {
        if audio_path_for_sidecar(&c.absolute)
            .as_ref()
            .is_some_and(|audio_path| audio_candidates.contains(audio_path.as_path()))
        {
            continue;
        }

        std::fs::remove_file(&c.absolute).map_err(|source| Error::Io {
            path: c.absolute.clone(),
            source,
        })?;
        if is_audio_extension(&c.absolute) {
            let sidecar = sidecar_path(&c.absolute);
            match std::fs::remove_file(&sidecar) {
                Ok(()) => {}
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(Error::Io {
                        path: sidecar,
                        source,
                    });
                }
            }
        }
    }
    Ok(())
}

pub fn format_dry_run(candidates: &[PruneCandidate]) -> String {
    if candidates.is_empty() {
        return "No unreferenced audio files found.\n".to_string();
    }
    let mut out = String::from("Unreferenced files:\n");
    let mut total: u64 = 0;
    for c in candidates {
        out.push_str(&format!(
            "  {} ({})\n",
            c.relative.display(),
            human_size(c.size_bytes)
        ));
        total += c.size_bytes;
    }
    out.push('\n');
    out.push_str(&format!(
        "{} file{}, {} total.\n",
        candidates.len(),
        if candidates.len() == 1 { "" } else { "s" },
        human_size(total)
    ));
    out.push_str("Use --delete to remove or --move-to <DIR> to move.\n");
    out
}

fn format_delete_preview(candidates: &[PruneCandidate]) -> String {
    if candidates.is_empty() {
        return "No unreferenced audio files found.\n".to_string();
    }
    let mut out = String::from("Would delete files:\n");
    let mut total: u64 = 0;
    for candidate in candidates {
        out.push_str(&format!(
            "  {} ({})\n",
            candidate.relative.display(),
            human_size(candidate.size_bytes)
        ));
        total += candidate.size_bytes;
    }
    out.push('\n');
    out.push_str(&format!(
        "Would delete {} file{} ({}).\n",
        candidates.len(),
        if candidates.len() == 1 { "" } else { "s" },
        human_size(total)
    ));
    out
}

fn format_move_preview(operations: &[MoveOperation]) -> String {
    format_move_report("Would move", operations)
}

fn format_moved(operations: &[MoveOperation]) -> String {
    format_move_report("Moved", operations)
}

fn format_move_report(title: &str, operations: &[MoveOperation]) -> String {
    if operations.is_empty() {
        return "No unreferenced audio files found.\n".to_string();
    }
    let mut out = format!("{title} files:\n");
    let mut total: u64 = 0;
    for operation in operations {
        out.push_str(&format!(
            "  {} -> {} ({})\n",
            operation.relative.display(),
            operation.destination.display(),
            human_size(operation.size_bytes)
        ));
        total += operation.size_bytes;
    }
    out.push('\n');
    out.push_str(&format!(
        "{title} {} file{} ({}).\n",
        operations.len(),
        if operations.len() == 1 { "" } else { "s" },
        human_size(total)
    ));
    out
}

pub fn format_deleted(candidates: &[PruneCandidate]) -> String {
    if candidates.is_empty() {
        return "No unreferenced audio files found.\n".to_string();
    }
    let mut out = String::from("Deleted files:\n");
    let mut total: u64 = 0;
    for c in candidates {
        out.push_str(&format!(
            "  {} ({})\n",
            c.relative.display(),
            human_size(c.size_bytes)
        ));
        total += c.size_bytes;
    }
    out.push('\n');
    out.push_str(&format!(
        "Deleted {} file{} ({}).\n",
        candidates.len(),
        if candidates.len() == 1 { "" } else { "s" },
        human_size(total)
    ));
    out
}

fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Project, SampleRef};
    use crate::time::Tempo;
    use std::fs;
    use tempfile::TempDir;

    fn write(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn sample_ref(abs: Option<&str>, rel: Option<&str>, name: &str) -> SampleRef {
        SampleRef {
            name: name.to_string(),
            absolute_path: abs.map(PathBuf::from),
            relative_path: rel.map(PathBuf::from),
        }
    }

    #[test]
    fn human_size_thresholds() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2 * 1024), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.00 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.00 GB");
    }

    #[test]
    fn is_prune_eligible_recognizes_audio_and_asd() {
        assert!(is_prune_eligible_extension(Path::new("x.wav")));
        assert!(is_prune_eligible_extension(Path::new("x.WAV")));
        assert!(is_prune_eligible_extension(Path::new("x.aiff")));
        assert!(is_prune_eligible_extension(Path::new("x.aif")));
        assert!(is_prune_eligible_extension(Path::new("x.flac")));
        assert!(is_prune_eligible_extension(Path::new("x.mp3")));
        assert!(is_prune_eligible_extension(Path::new("x.ogg")));
        assert!(is_prune_eligible_extension(Path::new("x.m4a")));
        assert!(is_prune_eligible_extension(Path::new("x.wav.asd")));
        assert!(!is_prune_eligible_extension(Path::new("x.txt")));
        assert!(!is_prune_eligible_extension(Path::new("noext")));
        assert!(!is_prune_eligible_extension(Path::new("x.als")));
    }

    #[test]
    fn referenced_paths_resolves_relative_inside_project() {
        let dir = TempDir::new().unwrap();
        let project_dir = fs::canonicalize(dir.path()).unwrap();
        let kept = project_dir.join("Samples/kept.wav");
        write(&kept, b"x");

        let project = Project {
            tempo: Tempo::Constant(120.0),
            audio_tracks: vec![],
            all_sample_refs: vec![sample_ref(None, Some("Samples/kept.wav"), "kept.wav")],
        };

        let set = referenced_paths(&project, &project_dir);
        assert!(set.contains(&fs::canonicalize(&kept).unwrap()));
        let mut asd_path = kept.into_os_string();
        asd_path.push(".asd");
        assert!(set.contains(&PathBuf::from(asd_path)));
    }

    #[test]
    fn referenced_paths_excludes_external_absolute_refs() {
        let dir = TempDir::new().unwrap();
        let project_dir = fs::canonicalize(dir.path()).unwrap();

        let outside_dir = TempDir::new().unwrap();
        let outside = outside_dir.path().join("library.wav");
        write(&outside, b"x");
        let outside_canon = fs::canonicalize(&outside).unwrap();

        let project = Project {
            tempo: Tempo::Constant(120.0),
            audio_tracks: vec![],
            all_sample_refs: vec![sample_ref(outside_canon.to_str(), None, "library.wav")],
        };

        let set = referenced_paths(&project, &project_dir);
        assert!(set.is_empty(), "external refs must not be added: {set:?}");
    }

    #[test]
    fn referenced_paths_ignores_unresolvable_refs() {
        let dir = TempDir::new().unwrap();
        let project_dir = fs::canonicalize(dir.path()).unwrap();

        let project = Project {
            tempo: Tempo::Constant(120.0),
            audio_tracks: vec![],
            all_sample_refs: vec![
                sample_ref(None, Some("Samples/missing.wav"), "missing.wav"),
                sample_ref(Some("C:/Windows/style/path.wav"), None, "path.wav"),
            ],
        };

        let set = referenced_paths(&project, &project_dir);
        assert!(set.is_empty());
    }

    #[test]
    fn find_candidates_flags_orphan_only() {
        let dir = TempDir::new().unwrap();
        let project_dir = fs::canonicalize(dir.path()).unwrap();

        let kept = project_dir.join("Samples/kept.wav");
        let kept_asd = project_dir.join("Samples/kept.wav.asd");
        let orphan = project_dir.join("Samples/orphan.wav");
        let notes = project_dir.join("Samples/notes.txt");
        write(&kept, b"k");
        write(&kept_asd, b"a");
        write(&orphan, b"o");
        write(&notes, b"n");

        let project = Project {
            tempo: Tempo::Constant(120.0),
            audio_tracks: vec![],
            all_sample_refs: vec![sample_ref(None, Some("Samples/kept.wav"), "kept.wav")],
        };
        let set = referenced_paths(&project, &project_dir);
        let cands = find_candidates(&project_dir, &set).unwrap();
        let names: Vec<_> = cands.iter().map(|c| c.relative.clone()).collect();
        assert_eq!(names, vec![PathBuf::from("Samples/orphan.wav")]);
    }

    #[test]
    fn find_candidates_skips_backup_directory() {
        let dir = TempDir::new().unwrap();
        let project_dir = fs::canonicalize(dir.path()).unwrap();

        // A bogus .wav inside Backup must not be flagged.
        let in_backup = project_dir.join("Backup/snapshot.wav");
        let outside = project_dir.join("Samples/orphan.wav");
        write(&in_backup, b"x");
        write(&outside, b"x");

        let project = Project {
            tempo: Tempo::Constant(120.0),
            audio_tracks: vec![],
            all_sample_refs: vec![],
        };
        let cands =
            find_candidates(&project_dir, &referenced_paths(&project, &project_dir)).unwrap();
        let names: Vec<_> = cands.iter().map(|c| c.relative.clone()).collect();
        assert_eq!(names, vec![PathBuf::from("Samples/orphan.wav")]);
    }

    #[test]
    fn format_dry_run_renders_summary() {
        let c = vec![PruneCandidate {
            absolute: PathBuf::from("/abs/orphan.wav"),
            relative: PathBuf::from("Samples/orphan.wav"),
            size_bytes: 2048,
        }];
        let s = format_dry_run(&c);
        assert!(s.contains("Unreferenced files:"));
        assert!(s.contains("Samples/orphan.wav"));
        assert!(s.contains("2.0 KB"));
        assert!(s.contains("1 file,"));
        assert!(s.contains("Use --delete"));
    }

    #[test]
    fn format_dry_run_empty_says_so() {
        let s = format_dry_run(&[]);
        assert_eq!(s, "No unreferenced audio files found.\n");
    }

    #[test]
    fn format_deleted_renders_summary() {
        let c = vec![PruneCandidate {
            absolute: PathBuf::from("/abs/a.wav"),
            relative: PathBuf::from("a.wav"),
            size_bytes: 100,
        }];
        let s = format_deleted(&c);
        assert!(s.contains("Deleted files:"));
        assert!(s.contains("Deleted 1 file"));
    }

    #[test]
    fn format_deleted_empty_says_so() {
        let s = format_deleted(&[]);
        assert_eq!(s, "No unreferenced audio files found.\n");
    }
}
