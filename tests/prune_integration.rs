use std::path::PathBuf;

use assert_cmd::Command;
use flate2::Compression;
use flate2::write::GzEncoder;
use predicates::prelude::*;
use std::io::Write;
use tempfile::TempDir;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn write_als(path: &std::path::Path, sample: &str) {
    let file = std::fs::File::create(path).unwrap();
    let mut encoder = GzEncoder::new(file, Compression::default());
    write!(
        encoder,
        r#"<Ableton><LiveSet>
  <Tracks/>
  <MainTrack><DeviceChain><Mixer><Tempo><Manual Value="120"/></Tempo></Mixer></DeviceChain></MainTrack>
  <SampleRef><FileRef><RelativePath Value="{sample}"/></FileRef></SampleRef>
</LiveSet></Ableton>"#
    )
    .unwrap();
    encoder.finish().unwrap();
}

#[test]
fn prune_dry_run_lists_orphan_without_deleting() {
    let dir = TempDir::new().unwrap();
    let als = dir.path().join("forjc.als");
    std::fs::copy(fixture_path("forjc.als"), &als).unwrap();
    let orphan = dir.path().join("orphan.wav");
    let sidecar = dir.path().join("orphan.wav.asd");
    std::fs::write(&orphan, b"junk").unwrap();
    std::fs::write(&sidecar, b"analysis").unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .arg("prune")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Unreferenced files:"))
        .stdout(predicate::str::contains("orphan.wav"))
        .stdout(predicate::str::contains("Use --delete"));

    assert!(orphan.exists(), "dry-run must not delete files");
    assert!(
        sidecar.exists(),
        "dry-run must not delete the audio sidecar"
    );
    assert!(als.exists(), ".als file must remain after dry-run");
}

#[test]
fn prune_with_delete_removes_orphan_only() {
    let dir = TempDir::new().unwrap();
    let als = dir.path().join("forjc.als");
    std::fs::copy(fixture_path("forjc.als"), &als).unwrap();
    let orphan = dir.path().join("orphan.wav");
    let sidecar = dir.path().join("orphan.wav.asd");
    std::fs::write(&orphan, b"junk").unwrap();
    std::fs::write(&sidecar, b"analysis").unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .args(["prune"])
        .arg(dir.path())
        .arg("--delete")
        .assert()
        .success()
        .stdout(predicate::str::contains("Deleted"))
        .stdout(predicate::str::contains("orphan.wav"));

    assert!(!orphan.exists(), "--delete must remove orphan.wav");
    assert!(!sidecar.exists(), "--delete must remove the audio sidecar");
    assert!(als.exists(), ".als file must remain");
}

#[test]
fn prune_move_to_preserves_relative_paths_and_moves_sidecars() {
    let dir = TempDir::new().unwrap();
    let project = dir.path().join("My Project");
    let source_dir = project.join("Samples/Unused");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::copy(fixture_path("forjc.als"), project.join("forjc.als")).unwrap();
    let audio = source_dir.join("take.wav");
    let sidecar = source_dir.join("take.wav.asd");
    std::fs::write(&audio, b"audio").unwrap();
    std::fs::write(&sidecar, b"analysis").unwrap();

    let move_to = dir.path().join("archive");
    let destination_dir = move_to.join("My Project/Samples/Unused");
    let destination_audio = destination_dir.join("take.wav");
    let destination_sidecar = destination_dir.join("take.wav.asd");

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .args(["prune", project.to_str().unwrap(), "--move-to"])
        .arg(&move_to)
        .assert()
        .success()
        .stdout(predicate::str::contains("Moved files:"))
        .stdout(predicate::str::contains("take.wav ->"));

    assert!(!audio.exists(), "source audio must be moved");
    assert!(!sidecar.exists(), "source sidecar must be moved");
    assert_eq!(std::fs::read(destination_audio).unwrap(), b"audio");
    assert_eq!(std::fs::read(destination_sidecar).unwrap(), b"analysis");
}

#[test]
fn prune_move_to_dry_run_only_reports_operations() {
    let dir = TempDir::new().unwrap();
    let project = dir.path().join("My Project");
    std::fs::create_dir(&project).unwrap();
    std::fs::copy(fixture_path("forjc.als"), project.join("forjc.als")).unwrap();
    let audio = project.join("orphan.wav");
    let sidecar = project.join("orphan.wav.asd");
    std::fs::write(&audio, b"audio").unwrap();
    std::fs::write(&sidecar, b"analysis").unwrap();

    let move_to = dir.path().join("archive");
    let target = move_to.join("My Project/orphan.wav");
    let target_sidecar = move_to.join("My Project/orphan.wav.asd");
    Command::cargo_bin("ableton-cli")
        .unwrap()
        .args(["prune", project.to_str().unwrap(), "--move-to"])
        .arg(&move_to)
        .arg("--dry-run")
        .assert()
        .success()
        .stdout(predicate::str::contains("Would move files:"))
        .stdout(predicate::str::contains(target.to_str().unwrap()))
        .stdout(predicate::str::contains(target_sidecar.to_str().unwrap()));

    assert!(audio.exists(), "dry-run must leave source audio in place");
    assert!(
        sidecar.exists(),
        "dry-run must leave source sidecar in place"
    );
    assert!(
        !move_to.exists(),
        "dry-run must not create destination folders"
    );
}

#[test]
fn prune_move_to_does_not_overwrite_existing_files() {
    let dir = TempDir::new().unwrap();
    let project = dir.path().join("My Project");
    std::fs::create_dir(&project).unwrap();
    std::fs::copy(fixture_path("forjc.als"), project.join("forjc.als")).unwrap();
    let audio = project.join("orphan.wav");
    std::fs::write(&audio, b"source").unwrap();

    let move_to = dir.path().join("archive");
    let destination = move_to.join("My Project/orphan.wav");
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    std::fs::write(&destination, b"existing").unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .args(["prune", project.to_str().unwrap(), "--move-to"])
        .arg(&move_to)
        .assert()
        .failure()
        .stderr(predicate::str::contains("move destination already exists"));

    assert!(
        audio.exists(),
        "source must remain when destination conflicts"
    );
    assert_eq!(std::fs::read(destination).unwrap(), b"existing");
}

#[test]
fn prune_delete_dry_run_does_not_remove_files() {
    let dir = TempDir::new().unwrap();
    let project = dir.path().join("My Project");
    std::fs::create_dir(&project).unwrap();
    std::fs::copy(fixture_path("forjc.als"), project.join("forjc.als")).unwrap();
    let audio = project.join("orphan.wav");
    let sidecar = project.join("orphan.wav.asd");
    std::fs::write(&audio, b"audio").unwrap();
    std::fs::write(&sidecar, b"analysis").unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .args(["prune", project.to_str().unwrap(), "--delete", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Would delete files:"));

    assert!(audio.exists());
    assert!(sidecar.exists());
}

#[test]
fn prune_writes_to_output_file_when_o_flag_set() {
    let dir = TempDir::new().unwrap();
    std::fs::copy(fixture_path("forjc.als"), dir.path().join("forjc.als")).unwrap();
    std::fs::write(dir.path().join("orphan.wav"), b"junk").unwrap();

    let out_dir = TempDir::new().unwrap();
    let out_path = out_dir.path().join("report.txt");
    Command::cargo_bin("ableton-cli")
        .unwrap()
        .arg("prune")
        .arg(dir.path())
        .arg("-o")
        .arg(&out_path)
        .assert()
        .success()
        .stdout(predicate::str::is_empty());

    let written = std::fs::read_to_string(&out_path).unwrap();
    assert!(written.contains("orphan.wav"));
}

#[test]
fn prune_reports_no_files_when_clean() {
    let dir = TempDir::new().unwrap();
    std::fs::copy(fixture_path("forjc.als"), dir.path().join("forjc.als")).unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .arg("prune")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No unreferenced audio files"));
}

#[test]
fn prune_aggregates_references_from_all_als_files() {
    let dir = TempDir::new().unwrap();
    write_als(&dir.path().join("first.als"), "Samples/first.wav");
    write_als(&dir.path().join("second.als"), "Samples/second.wav");
    let samples = dir.path().join("Samples");
    std::fs::create_dir(&samples).unwrap();
    std::fs::write(samples.join("first.wav"), b"keep").unwrap();
    std::fs::write(samples.join("second.wav"), b"keep").unwrap();
    std::fs::write(samples.join("orphan.wav"), b"orphan").unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .arg("prune")
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("orphan.wav"))
        .stdout(predicate::str::contains("6 B total"))
        .stdout(predicate::str::contains("first.wav").not())
        .stdout(predicate::str::contains("second.wav").not());
}

#[test]
fn prune_ignores_non_audio_files() {
    let dir = TempDir::new().unwrap();
    std::fs::copy(fixture_path("forjc.als"), dir.path().join("forjc.als")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"my notes").unwrap();
    std::fs::write(dir.path().join("orphan.wav"), b"junk").unwrap();

    let output = Command::cargo_bin("ableton-cli")
        .unwrap()
        .arg("prune")
        .arg(dir.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(output).unwrap();
    assert!(text.contains("orphan.wav"));
    assert!(!text.contains("notes.txt"));
}

#[test]
fn prune_skips_backup_directory() {
    let dir = TempDir::new().unwrap();
    std::fs::copy(fixture_path("forjc.als"), dir.path().join("forjc.als")).unwrap();
    let backup = dir.path().join("Backup");
    std::fs::create_dir(&backup).unwrap();
    let in_backup = backup.join("snapshot.wav");
    std::fs::write(&in_backup, b"old").unwrap();

    Command::cargo_bin("ableton-cli")
        .unwrap()
        .arg("prune")
        .arg(dir.path())
        .arg("--delete")
        .assert()
        .success();

    assert!(
        in_backup.exists(),
        "files in Backup/ must never be deleted"
    );
}

#[test]
fn prune_help_documents_flags() {
    Command::cargo_bin("ableton-cli")
        .unwrap()
        .args(["prune", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--delete"))
        .stdout(predicate::str::contains("--move-to"))
        .stdout(predicate::str::contains("--dry-run"))
        .stdout(predicate::str::contains("--output"));
}
