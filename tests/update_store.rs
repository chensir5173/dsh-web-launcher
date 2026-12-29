#![cfg(unix)]
#![allow(dead_code)]

use dsh_web_launcher::update::model::{
    CandidateSnapshot, CheckOutcome, CheckRecord, UPDATE_MANIFEST_SCHEMA_VERSION, UpdateManifest,
    UpdatePackage,
};
use dsh_web_launcher::update::store::{self, StoredUpdateState};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;
use support::TestDir;

fn package(version: &str, platform: &str) -> UpdatePackage {
    UpdatePackage {
        file: format!("dsh-web-launcher-{version}-{platform}.zip"),
        size: 4096 + platform.len() as u64,
        sha256: if platform == "windows-x64" {
            "b".repeat(64)
        } else {
            "a".repeat(64)
        },
    }
}

fn make_candidate(version: &str) -> CandidateSnapshot {
    let tag = format!("v{version}");
    let mut packages = BTreeMap::new();
    packages.insert("macos-arm64".to_string(), package(version, "macos-arm64"));
    packages.insert("windows-x64".to_string(), package(version, "windows-x64"));
    CandidateSnapshot {
        version: version.to_string(),
        tag: tag.clone(),
        published_at: "2026-12-25T00:00:00Z".to_string(),
        notes: "中文发布说明：修复若干问题并改进体验。".to_string(),
        manifest: UpdateManifest {
            schema_version: UPDATE_MANIFEST_SCHEMA_VERSION,
            version: version.to_string(),
            tag,
            packages,
        },
        release_id: Some(4242),
    }
}

fn make_record(version: &str) -> CheckRecord {
    CheckRecord {
        checked_at: "2026-12-25T12:00:00Z".to_string(),
        outcome: CheckOutcome::Available {
            version: version.to_string(),
        },
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("读取 updater 目录")
        .map(|entry| {
            entry
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn backup_names(dir: &Path, file_name: &str) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|name| name.starts_with(&format!("{file_name}.corrupt")))
        .collect()
}

#[test]
fn three_json_files_roundtrip_with_schema_versions_and_survive_reload() {
    let temp = TestDir::new("update-store-roundtrip");
    let config_path = temp.join("config.json");
    let expected_root = temp.path().join("updater");
    assert_eq!(store::root(&config_path), expected_root);
    assert_eq!(
        store::load_state(&config_path).expect("初始空状态"),
        StoredUpdateState {
            candidate: None,
            last_check: None,
            ignored_versions: Vec::new(),
        }
    );

    let candidate = make_candidate("0.4.0");
    let record = make_record("0.4.0");
    store::save_candidate(&config_path, &candidate).expect("保存候选");
    store::save_last_check(&config_path, &record).expect("保存检查记录");
    // 两次写同一忽略版本与一次旧版本：去重并排序持久化。
    store::ignore_version(&config_path, "0.5.0").expect("忽略 0.5.0");
    store::ignore_version(&config_path, "0.4.0").expect("忽略 0.4.0");
    store::ignore_version(&config_path, "0.4.0").expect("重复忽略为幂等");

    let state = store::load_state(&config_path).expect("重新从磁盘读取状态");
    assert_eq!(state.candidate, Some(candidate.clone()));
    assert_eq!(state.last_check, Some(record.clone()));
    assert_eq!(
        state.ignored_versions,
        vec!["0.4.0".to_string(), "0.5.0".to_string()]
    );

    assert_eq!(
        names(&expected_root),
        vec!["candidate.json", "ignored-versions.json", "last-check.json"]
    );
    let candidate_text = fs::read_to_string(store::candidate_path(&config_path)).unwrap();
    assert!(candidate_text.contains("\"schemaVersion\": 1"));
    assert!(candidate_text.contains("\"version\": \"0.4.0\""));
    assert!(candidate_text.contains("中文发布说明"));
    let check_text = fs::read_to_string(store::last_check_path(&config_path)).unwrap();
    assert!(check_text.contains("\"checkedAt\": \"2026-12-25T12:00:00Z\""));
    assert!(check_text.contains("\"kind\": \"available\""));
    let ignored_text = fs::read_to_string(store::ignored_versions_path(&config_path)).unwrap();
    assert!(ignored_text.contains("\"schemaVersion\": 1"));
    assert!(ignored_text.contains("0.5.0"));
    // “稍后”仅是进程内提示状态，不落盘，也不能额外造出第四个文件。
    assert!(!candidate_text.contains("snooze") && !candidate_text.contains("dismissed"));
    assert!(!ignored_text.contains("snooze"));
    // 状态文件只对当前用户开放，临时文件已 rename，不留下 .tmp。
    for file in [
        store::candidate_path(&config_path),
        store::last_check_path(&config_path),
        store::ignored_versions_path(&config_path),
    ] {
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600,
            "{} 应为 0600",
            file.display()
        );
    }
    assert!(
        names(&expected_root)
            .iter()
            .all(|name| !name.ends_with(".tmp"))
    );

    // 重新读完整状态与分项读取一致，等价于下一次启动恢复。
    assert_eq!(
        store::load_candidate(&config_path).unwrap(),
        Some(candidate)
    );
    assert_eq!(store::load_last_check(&config_path).unwrap(), Some(record));
    assert_eq!(
        store::load_ignored_versions(&config_path).unwrap(),
        vec!["0.4.0".to_string(), "0.5.0".to_string()]
    );
}

#[test]
fn ignore_is_exact_across_newer_candidates_until_explicit_unignore() {
    let temp = TestDir::new("update-store-ignore");
    let config_path = temp.join("config.json");
    store::save_candidate(&config_path, &make_candidate("0.3.0")).unwrap();
    store::ignore_version(&config_path, "0.4.0").unwrap();
    store::ignore_version(&config_path, "0.5.0").unwrap();

    assert!(store::is_version_ignored(&config_path, "0.4.0").unwrap());
    assert!(!store::is_version_ignored(&config_path, "0.4.1").unwrap());
    assert!(!store::is_version_ignored(&config_path, "0.6.0").unwrap());

    // 保存更高版本的候选和检查记录不会自动删除旧忽略，也不会把旧忽略套到新版本上。
    let newer = make_candidate("0.6.0");
    store::save_candidate(&config_path, &newer).unwrap();
    store::save_last_check(&config_path, &make_record("0.6.0")).unwrap();
    assert_eq!(
        store::load_ignored_versions(&config_path).unwrap(),
        vec!["0.4.0".to_string(), "0.5.0".to_string()]
    );
    assert!(!store::is_version_ignored(&config_path, "0.6.0").unwrap());
    assert_eq!(store::load_candidate(&config_path).unwrap(), Some(newer));

    // 同一次手动检查确认了相同版本时才由服务解除它的忽略；精确匹配，不误清其它版本。
    assert!(!store::unignore_version(&config_path, "0.4.1").unwrap());
    assert!(!store::unignore_version(&config_path, "0.3.0").unwrap());
    assert_eq!(
        store::load_ignored_versions(&config_path).unwrap(),
        vec!["0.4.0".to_string(), "0.5.0".to_string()]
    );
    assert!(store::unignore_version(&config_path, "0.5.0").unwrap());
    assert!(!store::unignore_version(&config_path, "0.5.0").unwrap());
    assert_eq!(
        store::load_ignored_versions(&config_path).unwrap(),
        vec!["0.4.0".to_string()]
    );
    assert!(store::is_version_ignored(&config_path, "0.4.0").unwrap());
    assert!(store::unignore_version(&config_path, "0.4.0").unwrap());
    assert!(
        store::load_ignored_versions(&config_path)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn corrupt_or_incompatible_state_is_quarantined_and_rebuildable_without_losing_unknown_files() {
    let temp = TestDir::new("update-store-corrupt");
    let config_path = temp.join("config.json");
    let root = store::root(&config_path);
    fs::create_dir_all(&root).unwrap();
    let candidate_path = store::candidate_path(&config_path);
    let check_path = store::last_check_path(&config_path);
    let ignored_path = store::ignored_versions_path(&config_path);
    let candidate_raw = br#"{"schemaVersion":1,"version":"0.4.0""#.to_vec();
    let check_raw = br#"{"schemaVersion":1,"checkedAt":"2026-12-25T12:00:00Z","outcome":{"kind":"available","version":"   "}}"#.to_vec();
    let ignored_raw = br#"{"schemaVersion":1,"versions":["0.4.0","bad version"]}"#.to_vec();
    fs::write(&candidate_path, &candidate_raw).unwrap();
    fs::write(&check_path, &check_raw).unwrap();
    fs::write(&ignored_path, &ignored_raw).unwrap();
    let unknown = root.join("vendor-note.txt");
    fs::write(&unknown, b"keep-me").unwrap();
    let stale_temp = root.join("candidate.json.999.deadbeef.tmp");
    fs::write(&stale_temp, b"partial temp must stay untouched").unwrap();

    let state = store::load_state(&config_path).expect("损坏状态降级为空而非报错");
    assert_eq!(state.candidate, None);
    assert_eq!(state.last_check, None);
    assert!(state.ignored_versions.is_empty());
    assert!(!candidate_path.exists() && !check_path.exists() && !ignored_path.exists());
    assert_eq!(
        fs::read(root.join("candidate.json.corrupt")).unwrap(),
        candidate_raw
    );
    assert_eq!(
        fs::read(root.join("last-check.json.corrupt")).unwrap(),
        check_raw
    );
    assert_eq!(
        fs::read(root.join("ignored-versions.json.corrupt")).unwrap(),
        ignored_raw
    );
    assert_eq!(fs::read(&unknown).unwrap(), b"keep-me");
    assert_eq!(
        fs::read(&stale_temp).unwrap(),
        b"partial temp must stay untouched"
    );

    // 再次读取不会重复隔离，也不会改写未知文件或截断临时文件。
    let before_second_read = names(&root);
    let state_again = store::load_state(&config_path).unwrap();
    assert_eq!(state_again, state);
    assert_eq!(names(&root), before_second_read);

    // schemaVersion 不匹配（即便 payload 结构有效）也必须保留隔离，且不能覆盖已有 .corrupt。
    let mut candidate_json = serde_json::to_value(make_candidate("0.4.0")).unwrap();
    candidate_json["schemaVersion"] = json!(2);
    let malformed_schema = serde_json::to_vec_pretty(&candidate_json).unwrap();
    fs::write(&candidate_path, &malformed_schema).unwrap();
    assert_eq!(store::load_candidate(&config_path).unwrap(), None);
    assert_eq!(
        fs::read(root.join("candidate.json.corrupt")).unwrap(),
        candidate_raw
    );
    assert_eq!(
        fs::read(root.join("candidate.json.corrupt.1")).unwrap(),
        malformed_schema
    );
    assert_eq!(backup_names(&root, "candidate.json").len(), 2);
    assert_eq!(fs::read(&unknown).unwrap(), b"keep-me");
    assert_eq!(
        fs::read(&stale_temp).unwrap(),
        b"partial temp must stay untouched"
    );

    // 隔离后可重建：正常保存与读取新状态，未知文件仍在。
    let rebuilt = make_candidate("0.5.0");
    let rebuilt_record = make_record("0.5.0");
    store::save_candidate(&config_path, &rebuilt).unwrap();
    store::save_last_check(&config_path, &rebuilt_record).unwrap();
    store::ignore_version(&config_path, "0.5.0").unwrap();
    let rebuilt_state = store::load_state(&config_path).unwrap();
    assert_eq!(rebuilt_state.candidate, Some(rebuilt));
    assert_eq!(rebuilt_state.last_check, Some(rebuilt_record));
    assert_eq!(rebuilt_state.ignored_versions, vec!["0.5.0".to_string()]);
    assert_eq!(fs::read(&unknown).unwrap(), b"keep-me");
    assert_eq!(
        fs::read(&stale_temp).unwrap(),
        b"partial temp must stay untouched"
    );
    assert!(names(&root).contains(&"vendor-note.txt".to_string()));
}

#[test]
fn invalid_payload_is_rejected_before_any_existing_state_changes() {
    let temp = TestDir::new("update-store-validation");
    let config_path = temp.join("config.json");
    let candidate = make_candidate("0.4.0");
    let record = make_record("0.4.0");
    store::save_candidate(&config_path, &candidate).unwrap();
    store::save_last_check(&config_path, &record).unwrap();
    store::ignore_version(&config_path, "0.4.0").unwrap();
    let candidate_before = fs::read(store::candidate_path(&config_path)).unwrap();
    let check_before = fs::read(store::last_check_path(&config_path)).unwrap();
    let ignored_before = fs::read(store::ignored_versions_path(&config_path)).unwrap();

    let mut mismatched = make_candidate("0.5.0");
    mismatched.manifest.version = "0.4.0".to_string();
    let err = store::save_candidate(&config_path, &mismatched).unwrap_err();
    assert!(err.contains("不一致"), "{}", err);
    let bad_record = CheckRecord {
        checked_at: "2026-12-25T12:00:00Z".to_string(),
        outcome: CheckOutcome::Failed {
            message: "   ".to_string(),
        },
    };
    assert!(store::save_last_check(&config_path, &bad_record).is_err());
    assert!(store::ignore_version(&config_path, "bad version").is_err());
    assert!(store::save_ignored_versions(&config_path, &["bad version".to_string()]).is_err());

    assert_eq!(
        fs::read(store::candidate_path(&config_path)).unwrap(),
        candidate_before
    );
    assert_eq!(
        fs::read(store::last_check_path(&config_path)).unwrap(),
        check_before
    );
    assert_eq!(
        fs::read(store::ignored_versions_path(&config_path)).unwrap(),
        ignored_before
    );
    assert_eq!(
        store::load_candidate(&config_path).unwrap(),
        Some(candidate)
    );
    assert_eq!(store::load_last_check(&config_path).unwrap(), Some(record));
    assert_eq!(
        store::load_ignored_versions(&config_path).unwrap(),
        vec!["0.4.0".to_string()]
    );
    assert!(
        names(&store::root(&config_path))
            .iter()
            .all(|name| !name.ends_with(".tmp"))
    );
}

struct RestoreDirMode {
    path: PathBuf,
    mode: u32,
}

impl Drop for RestoreDirMode {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

fn make_dir_readonly(path: &Path) -> RestoreDirMode {
    let old_mode = fs::metadata(path)
        .expect("读取目录权限")
        .permissions()
        .mode();
    fs::set_permissions(path, fs::Permissions::from_mode(0o555)).expect("设置目录只读");
    RestoreDirMode {
        path: path.to_path_buf(),
        mode: old_mode,
    }
}

#[test]
fn failed_atomic_write_keeps_original_bytes_leaves_no_temp_and_can_retry() {
    let temp = TestDir::new("update-store-write-fail");
    let config_path = temp.join("config.json");
    let original = make_candidate("0.4.0");
    store::save_candidate(&config_path, &original).unwrap();
    let candidate_path = store::candidate_path(&config_path);
    let root = store::root(&config_path);
    let original_bytes = fs::read(&candidate_path).unwrap();

    // 目录不可写时在创建临时文件处失败：原文件仍是最初的完整内容。
    let guard = make_dir_readonly(&root);
    let replacement = make_candidate("0.5.0");
    let err = store::save_candidate(&config_path, &replacement).unwrap_err();
    assert!(!err.is_empty());
    drop(guard);

    assert_eq!(fs::read(&candidate_path).unwrap(), original_bytes);
    assert_eq!(store::load_candidate(&config_path).unwrap(), Some(original));
    assert!(names(&root).iter().all(|name| !name.ends_with(".tmp")));

    // 恢复目录权限后重试成功，不需要手工清理半写文件。
    store::save_candidate(&config_path, &replacement).unwrap();
    assert_eq!(
        store::load_candidate(&config_path).unwrap(),
        Some(replacement)
    );
    assert_eq!(names(&root), vec!["candidate.json".to_string()]);
}
