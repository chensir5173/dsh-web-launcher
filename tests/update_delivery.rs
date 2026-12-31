//! CR-17：受管判定、不可写降级与“只交付”到下载目录的集成测试。
//! 所有交付用例均使用 `support::TestDir` 临时目录与假 DownloadsLocator/OpenFolder/WriteProbe，
//! 并在注入的假文件系统上模拟失败；绝不写真实用户 Downloads、不弹窗、不触碰真实旧版与配置。
#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dsh_web_launcher::open::{
    DownloadsLocator, OpenFolder, SystemDownloadsLocator, downloads_dir_for_home,
};
use dsh_web_launcher::update::delivery::{
    DELIVERY_MANIFEST_FILE, DELIVERY_MANIFEST_SCHEMA_VERSION, DELIVERY_ROOT_DIR, DeliveryErrorKind,
    DeliveryFs, DeliveryManifest, DeliveryReceipt, DeliverySpec, DeliveryWriter, FsEntryKind,
    INSTALL_MARKER_FILE, InstallClassification, InstallExpectation, InstallLayoutFacts,
    MACOS_APP_BUNDLE_NAME, MACOS_ENTRYPOINT, MACOS_INSTALL_MARKER_REL_PATH, StdDeliveryFs,
    SystemWriteProbe, UpdateRoute, WINDOWS_INSTALL_MARKER_REL_PATH, WritePermissionProbe,
    classify_install_from_facts, classify_install_root, current_install_root, decide_update_route,
    deliver_package, delivery_destination_dir, install_root_from_exe, validate_install_marker_json,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::TestDir;

const VERSION: &str = "1.4.0";
const NEW_VERSION: &str = "1.5.0";
const PLATFORM: &str = "macos-arm64";
const PACKAGE_BYTES: &[u8] = b"PK\x03\x04 dsh-web-launcher delivery fixture payload 0123456789";
const OPEN_FAIL_MESSAGE: &str = "假的文件管理器拒绝打开";

// ---------- 共享测试桩 ----------

struct FakeDownloads {
    dir: PathBuf,
    calls: AtomicUsize,
}

impl FakeDownloads {
    fn ok(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl DownloadsLocator for FakeDownloads {
    fn downloads_dir(&self) -> Result<PathBuf, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.dir.clone())
    }
}

struct MissingDownloads {
    calls: AtomicUsize,
}

impl MissingDownloads {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl DownloadsLocator for MissingDownloads {
    fn downloads_dir(&self) -> Result<PathBuf, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err("没有可用的用户下载目录".to_string())
    }
}

#[derive(Default)]
struct FakeOpenFolder {
    calls: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
    fail: AtomicBool,
}

impl FakeOpenFolder {
    fn calls(&self) -> Vec<(PathBuf, PathBuf)> {
        self.calls.lock().expect("fake opener mutex").clone()
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }
}

impl OpenFolder for FakeOpenFolder {
    fn open_folder(&self, folder: &Path, highlight: &Path) -> Result<(), String> {
        self.calls
            .lock()
            .expect("fake opener mutex")
            .push((folder.to_path_buf(), highlight.to_path_buf()));
        if self.fail.load(Ordering::SeqCst) {
            Err(OPEN_FAIL_MESSAGE.to_string())
        } else {
            Ok(())
        }
    }
}

struct FakeProbe {
    result: Result<(), String>,
    calls: AtomicUsize,
}

impl FakeProbe {
    fn ok() -> Self {
        Self {
            result: Ok(()),
            calls: AtomicUsize::new(0),
        }
    }

    fn unwritable(reason: &str) -> Self {
        Self {
            result: Err(reason.to_string()),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl WritePermissionProbe for FakeProbe {
    fn probe_writable(&self, _root: &Path) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

#[derive(Default)]
struct FaultConfig {
    entry_kind_fail_on: Option<(usize, String)>,
    create_dir_fail_on: Option<(usize, String)>,
    create_new_fail_on: Option<(usize, String)>,
    write_fail_on: Option<(usize, String)>,
    write_flush_fail_on: Option<(usize, String)>,
    sync_fail_on: Option<(usize, String)>,
    rename_fail_on: Option<(usize, String)>,
    sync_dir_fail_on: Option<(usize, String)>,
    write_calls: usize,
    sync_calls: usize,
    create_new_calls: usize,
    rename_calls: usize,
    sync_dir_calls: usize,
    entry_kind_calls: usize,
    create_dir_calls: usize,
    entry_kind_log: Vec<(String, FsEntryKind)>,
}

impl FaultConfig {
    fn write_fail_once(message: &str) -> Self {
        Self {
            write_fail_on: Some((1, message.to_string())),
            ..Self::default()
        }
    }
    fn write_flush_fail_once(message: &str) -> Self {
        Self {
            write_flush_fail_on: Some((1, message.to_string())),
            ..Self::default()
        }
    }
    fn sync_fail_on_call(call: usize, message: &str) -> Self {
        Self {
            sync_fail_on: Some((call, message.to_string())),
            ..Self::default()
        }
    }
    fn rename_fail_on_call(call: usize, message: &str) -> Self {
        Self {
            rename_fail_on: Some((call, message.to_string())),
            ..Self::default()
        }
    }
    fn sync_dir_fail_once(message: &str) -> Self {
        Self {
            sync_dir_fail_on: Some((1, message.to_string())),
            ..Self::default()
        }
    }
    fn create_new_fail_on_call(call: usize, message: &str) -> Self {
        Self {
            create_new_fail_on: Some((call, message.to_string())),
            ..Self::default()
        }
    }
    fn create_dir_fail_on_call(call: usize, message: &str) -> Self {
        Self {
            create_dir_fail_on: Some((call, message.to_string())),
            ..Self::default()
        }
    }
    fn entry_kind_fail_on_call(call: usize, message: &str) -> Self {
        Self {
            entry_kind_fail_on: Some((call, message.to_string())),
            ..Self::default()
        }
    }
}

fn take_nth_fault(slot: &mut Option<(usize, String)>, call: usize) -> Option<String> {
    if let Some((target, _)) = slot.as_ref()
        && *target == call
    {
        return slot.take().map(|(_, message)| message);
    }
    None
}

struct FaultyFs {
    inner: StdDeliveryFs,
    cfg: Arc<Mutex<FaultConfig>>,
}

impl FaultyFs {
    fn new(cfg: Arc<Mutex<FaultConfig>>) -> Self {
        Self {
            inner: StdDeliveryFs,
            cfg,
        }
    }
}

struct FaultyWriter {
    inner: Box<dyn DeliveryWriter>,
    cfg: Arc<Mutex<FaultConfig>>,
}

impl Write for FaultyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.write_calls += 1;
        let call = cfg.write_calls;
        if let Some(message) = take_nth_fault(&mut cfg.write_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        let call = cfg.write_calls;
        if let Some(message) = take_nth_fault(&mut cfg.write_flush_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        self.inner.flush()
    }
}

impl DeliveryWriter for FaultyWriter {
    fn sync_all(&mut self) -> io::Result<()> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.sync_calls += 1;
        let call = cfg.sync_calls;
        if let Some(message) = take_nth_fault(&mut cfg.sync_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        self.inner.sync_all()
    }
}

impl DeliveryFs for FaultyFs {
    fn entry_kind(&self, path: &Path) -> io::Result<FsEntryKind> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.entry_kind_calls += 1;
        let call = cfg.entry_kind_calls;
        if let Some(message) = take_nth_fault(&mut cfg.entry_kind_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        let kind = self.inner.entry_kind(path)?;
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.entry_kind_log.push((path.display().to_string(), kind));
        Ok(kind)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.create_dir_calls += 1;
        let call = cfg.create_dir_calls;
        if let Some(message) = take_nth_fault(&mut cfg.create_dir_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        self.inner.create_dir(path)
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn DeliveryWriter>> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.create_new_calls += 1;
        let call = cfg.create_new_calls;
        if let Some(message) = take_nth_fault(&mut cfg.create_new_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        let inner = self.inner.create_new(path)?;
        Ok(Box::new(FaultyWriter {
            inner,
            cfg: Arc::clone(&self.cfg),
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.rename_calls += 1;
        let call = cfg.rename_calls;
        if let Some(message) = take_nth_fault(&mut cfg.rename_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_dir(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        let mut cfg = self.cfg.lock().expect("fault cfg");
        cfg.sync_dir_calls += 1;
        let call = cfg.sync_dir_calls;
        if let Some(message) = take_nth_fault(&mut cfg.sync_dir_fail_on, call) {
            return Err(io::Error::other(message));
        }
        drop(cfg);
        self.inner.sync_dir(dir)
    }
}

fn sha256_of(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn write_package(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).expect("write fixture package");
    path
}

fn spec_for(bytes: &[u8]) -> DeliverySpec {
    DeliverySpec::new(VERSION, PLATFORM, bytes.len() as u64, sha256_of(bytes))
}

fn marker_json(version: &str, platform: &str, arch: &str, entrypoint: &str) -> String {
    json!({
        "schemaVersion": 1,
        "managed": true,
        "version": version,
        "platform": platform,
        "arch": arch,
        "entrypoint": entrypoint
    })
    .to_string()
}

fn make_windows_install(root: &Path, expectation: &InstallExpectation) {
    fs::create_dir_all(root).expect("create install root");
    fs::write(root.join(&expectation.entrypoint), b"exe").expect("write entrypoint");
    fs::write(root.join("README.md"), b"readme").expect("write readme");
    fs::write(
        root.join(INSTALL_MARKER_FILE),
        marker_json(
            &expectation.version,
            &expectation.platform,
            &expectation.arch,
            &expectation.entrypoint,
        ),
    )
    .expect("write marker");
}

fn make_macos_install(app_root: &Path, expectation: &InstallExpectation) {
    let contents = app_root.join("Contents");
    fs::create_dir_all(contents.join("MacOS")).expect("create MacOS dir");
    fs::create_dir_all(contents.join("Resources")).expect("create Resources dir");
    fs::write(app_root.join(&expectation.entrypoint), b"bin").expect("write entrypoint");
    fs::write(contents.join("Info.plist"), b"plist").expect("write Info.plist");
    // 新裁定 A：macOS marker 位于 Contents/Resources/launcher-install.json（不是 .app 根）。
    fs::write(
        app_root.join(MACOS_INSTALL_MARKER_REL_PATH),
        marker_json(
            &expectation.version,
            &expectation.platform,
            &expectation.arch,
            &expectation.entrypoint,
        ),
    )
    .expect("write marker");
}

fn snapshot_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    collect_tree(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect_tree(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let entry = entry.expect("read dir entry");
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .expect("strip prefix")
            .to_string_lossy()
            .replace('\\', "/");
        let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
        if meta.is_dir() {
            out.push((format!("{rel}/"), Vec::new()));
            collect_tree(root, &path, out);
        } else if meta.is_file() {
            out.push((rel, fs::read(&path).expect("read tree file")));
        } else {
            out.push((format!("{rel}@other"), Vec::new()));
        }
    }
}

fn dir_has_temp(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        name.ends_with(".tmp") || name.starts_with('.')
    })
}

fn delivery_dir(downloads: &Path) -> PathBuf {
    downloads
        .join(DELIVERY_ROOT_DIR)
        .join(VERSION)
        .join(PLATFORM)
}

fn expected_package_path(downloads: &Path) -> PathBuf {
    delivery_dir(downloads).join(format!("dsh-web-launcher-{VERSION}-{PLATFORM}.zip"))
}

// ---------- 1. 受管标准布局与纯判定 ----------

#[test]
fn managed_windows_standard_layout_is_recognized() {
    let dir = TestDir::new("cr17-managed-win");
    let root = dir.join("dsh-web-launcher").join("installation");
    fs::create_dir_all(&root).unwrap();
    let expected = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    assert_eq!(expected.arch, "x64");
    assert_eq!(expected.entrypoint, "dsh-web-launcher.exe");
    expected.validate().unwrap();
    make_windows_install(&root, &expected);

    let classification = classify_install_root(&root, &expected);
    assert!(
        classification.is_managed(),
        "标准 Windows 布局应是 managed: {classification:?}"
    );
    let marker = classification.managed_marker().expect("managed 必须带标识");
    assert_eq!(marker.schema_version, 1);
    assert!(marker.managed);
    assert_eq!(marker.version, VERSION);
    assert_eq!(marker.platform, "windows-x64");
    assert_eq!(marker.arch, "x64");
    assert_eq!(marker.entrypoint, "dsh-web-launcher.exe");
    assert_eq!(classification.reason(), None);

    // 纯函数路径：相同事实 + 标识原文也必须得到 Managed。
    let facts = InstallLayoutFacts {
        root_is_dir: true,
        app_bundle_name_ok: false,
        marker_is_file: true,
        entrypoint_is_file: true,
        readme_is_file: true,
        info_plist_is_file: false,
        resources_is_dir: false,
    };
    let raw = fs::read_to_string(root.join(INSTALL_MARKER_FILE)).unwrap();
    let pure = classify_install_from_facts(&expected, Some(&raw), &facts);
    assert_eq!(pure, classification);
}

#[test]
fn managed_macos_standard_bundle_layout_is_recognized() {
    let dir = TestDir::new("cr17-managed-mac");
    let app_root = dir.join("Applications").join(MACOS_APP_BUNDLE_NAME);
    let expected = InstallExpectation::for_platform(PLATFORM, VERSION).unwrap();
    assert_eq!(expected.arch, "arm64");
    assert_eq!(expected.entrypoint, MACOS_ENTRYPOINT);
    make_macos_install(&app_root, &expected);

    let classification = classify_install_root(&app_root, &expected);
    assert!(
        classification.is_managed(),
        "标准 macOS 应用包应是 managed: {classification:?}"
    );
    let marker = classification.managed_marker().unwrap();
    assert_eq!(marker.platform, PLATFORM);
    assert_eq!(marker.version, VERSION);
    assert_eq!(marker.entrypoint, MACOS_ENTRYPOINT);

    let facts = InstallLayoutFacts {
        root_is_dir: true,
        app_bundle_name_ok: true,
        marker_is_file: true,
        entrypoint_is_file: true,
        readme_is_file: false,
        info_plist_is_file: true,
        resources_is_dir: true,
    };
    let raw = fs::read_to_string(app_root.join(MACOS_INSTALL_MARKER_REL_PATH)).unwrap();
    assert_eq!(
        classify_install_from_facts(&expected, Some(&raw), &facts),
        classification
    );
    // 裁定 A：macOS marker 必须位于 Contents/Resources，而不能仍放在 .app 根。
    assert!(
        !app_root.join(INSTALL_MARKER_FILE).exists(),
        "macOS marker 不应再位于 .app 根"
    );

    // macOS x64 也走同一套 .app 布局。
    let x64 = InstallExpectation::for_platform("macos-x64", VERSION).unwrap();
    assert_eq!(x64.arch, "x64");
    let x64_app = dir.join("x64").join(MACOS_APP_BUNDLE_NAME);
    make_macos_install(&x64_app, &x64);
    assert!(classify_install_root(&x64_app, &x64).is_managed());
    assert!(x64_app.join(MACOS_INSTALL_MARKER_REL_PATH).is_file());

    // 旧位置（.app 根）有 marker、但 Contents/Resources 没有 → unmanaged。
    let old_location = dir.join("mac-old-marker").join(MACOS_APP_BUNDLE_NAME);
    make_macos_install(&old_location, &expected);
    fs::rename(
        old_location.join(MACOS_INSTALL_MARKER_REL_PATH),
        old_location.join(INSTALL_MARKER_FILE),
    )
    .unwrap();
    let c = classify_install_root(&old_location, &expected);
    assert!(
        !c.is_managed(),
        "macOS marker 必须从 Contents/Resources 读取，旧位置不算受管: {c:?}"
    );
    assert!(c.reason().unwrap().contains(INSTALL_MARKER_FILE), "{c:?}");
}

#[test]
fn unmanaged_development_build_and_missing_marker_are_not_managed() {
    let dir = TestDir::new("cr17-unmanaged-dev");
    let dev = dir.join("target").join("debug");
    fs::create_dir_all(&dev).unwrap();
    fs::write(dev.join("dsh-web-launcher"), b"dev-bin").unwrap();
    fs::write(dev.join("dsh-web-launcher.exe"), b"dev-bin").unwrap();
    fs::write(dev.join("README.md"), b"readme").unwrap();

    for platform in ["windows-x64", "macos-x64", "macos-arm64"] {
        let expected = InstallExpectation::for_platform(platform, VERSION).unwrap();
        let classification = classify_install_root(&dev, &expected);
        assert!(
            !classification.is_managed(),
            "开发构建不应是 managed（{platform}）"
        );
        let reason = classification.reason().expect("unmanaged 必须有原因");
        assert!(
            reason.contains("launcher-install.json") || reason.contains("DSH Web Launcher.app"),
            "原因应指出缺失标识/布局: {reason}"
        );
        assert!(classification.managed_marker().is_none());
    }

    // 标识文件是目录（不是文件）→ unmanaged。
    let marker_as_dir = dir.join("marker-as-dir");
    let expected = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    fs::create_dir_all(marker_as_dir.join(INSTALL_MARKER_FILE)).unwrap();
    fs::write(marker_as_dir.join("dsh-web-launcher.exe"), b"exe").unwrap();
    fs::write(marker_as_dir.join("README.md"), b"readme").unwrap();
    let classification = classify_install_root(&marker_as_dir, &expected);
    assert!(!classification.is_managed());
    assert!(classification.reason().unwrap().contains("缺少"));
}

#[test]
fn unmanaged_unknown_layouts_are_rejected() {
    let dir = TestDir::new("cr17-unmanaged-layout");
    let expected_win = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();

    // 有合法标识但缺少 README.md。
    let no_readme = dir.join("no-readme");
    make_windows_install(&no_readme, &expected_win);
    fs::remove_file(no_readme.join("README.md")).unwrap();
    let c = classify_install_root(&no_readme, &expected_win);
    assert!(!c.is_managed());
    assert!(c.reason().unwrap().contains("README.md"), "{c:?}");

    // 有合法标识但缺少入口。
    let no_entry = dir.join("no-entry");
    make_windows_install(&no_entry, &expected_win);
    fs::remove_file(no_entry.join(&expected_win.entrypoint)).unwrap();
    let c = classify_install_root(&no_entry, &expected_win);
    assert!(!c.is_managed());
    assert!(
        c.reason().unwrap().contains("dsh-web-launcher.exe"),
        "{c:?}"
    );

    // 安装根不存在。
    let missing = dir.join("does-not-exist");
    let c = classify_install_root(&missing, &expected_win);
    assert!(!c.is_managed());
    assert!(c.reason().unwrap().contains("不是目录"), "{c:?}");

    // macOS：目录名不是 DSH Web Launcher.app（用户自行拼装的目录）。
    let expected_mac = InstallExpectation::for_platform(PLATFORM, VERSION).unwrap();
    let wrong_name = dir.join("my-custom-launcher");
    make_macos_install(&wrong_name, &expected_mac);
    let c = classify_install_root(&wrong_name, &expected_mac);
    assert!(!c.is_managed());
    assert!(c.reason().unwrap().contains(MACOS_APP_BUNDLE_NAME), "{c:?}");

    // macOS：标准名但缺 Resources（连 marker 所在目录一起缺失）→ unmanaged。
    let no_res = dir.join("no-res").join(MACOS_APP_BUNDLE_NAME);
    make_macos_install(&no_res, &expected_mac);
    fs::remove_dir_all(no_res.join("Contents").join("Resources")).unwrap();
    let c = classify_install_root(&no_res, &expected_mac);
    assert!(!c.is_managed());
    assert!(c.managed_marker().is_none());

    let no_plist = dir.join("no-plist").join(MACOS_APP_BUNDLE_NAME);
    make_macos_install(&no_plist, &expected_mac);
    fs::remove_file(no_plist.join("Contents").join("Info.plist")).unwrap();
    let c = classify_install_root(&no_plist, &expected_mac);
    assert!(!c.is_managed());
    assert!(c.reason().unwrap().contains("Info.plist"), "{c:?}");

    // Windows 标准布局事实喂给 macOS 期望、macOS 布局喂给 Windows 期望 → 都不受管。
    let win_root = dir.join("win-layout");
    make_windows_install(&win_root, &expected_win);
    let c = classify_install_root(&win_root, &expected_mac);
    assert!(!c.is_managed());
    let mac_root = dir.join("mac-layout").join(MACOS_APP_BUNDLE_NAME);
    make_macos_install(&mac_root, &expected_mac);
    let c = classify_install_root(&mac_root, &expected_win);
    assert!(!c.is_managed());
    let reason = c.reason().unwrap();
    assert!(
        reason.contains("dsh-web-launcher.exe") || reason.contains(INSTALL_MARKER_FILE),
        "Windows 期望不应把 macOS app 布局认作受管：{c:?}"
    );
}

#[test]
fn marker_with_any_inconsistent_field_is_not_managed() {
    let dir = TestDir::new("cr17-marker-fields");
    let expected = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    let base = json!({
        "schemaVersion": 1,
        "managed": true,
        "version": VERSION,
        "platform": "windows-x64",
        "arch": "x64",
        "entrypoint": "dsh-web-launcher.exe"
    });
    let valid = validate_install_marker_json(&base.to_string(), &expected).unwrap();
    assert_eq!(valid.version, VERSION);

    let cases: Vec<(&str, Value)> = vec![
        ("schemaVersion=2", json!({"schemaVersion": 2})),
        ("managed=false", json!({"managed": false})),
        ("version", json!({"version": "1.4.1"})),
        ("platform", json!({"platform": "macos-arm64"})),
        ("arch", json!({"arch": "arm64"})),
        (
            "entrypoint",
            json!({"entrypoint": "Contents/MacOS/dsh-web-launcher"}),
        ),
        ("缺失 version", json!({})),
    ];
    for (label, patch) in cases {
        let mut value = base.clone();
        let map = value.as_object_mut().unwrap();
        let patch_map = patch.as_object().unwrap();
        if label == "缺失 version" {
            map.remove("version");
        } else {
            for (k, v) in patch_map {
                map.insert(k.clone(), v.clone());
            }
        }
        assert!(
            validate_install_marker_json(&value.to_string(), &expected).is_err(),
            "{label} 应被拒绝"
        );
    }
    assert!(validate_install_marker_json("not-json", &expected).is_err());
    assert!(validate_install_marker_json("{}", &expected).is_err());
    assert!(validate_install_marker_json("[]", &expected).is_err());
    assert!(validate_install_marker_json("", &expected).is_err());

    // 超长标识文件（>64KB）直接拒绝。
    let oversized = format!("{}{}", " ".repeat(65 * 1024), base);
    assert!(validate_install_marker_json(&oversized, &expected).is_err());

    // 磁盘上的安装根使用不一致标识 → unmanaged。
    let bad_root = dir.join("bad-marker");
    make_windows_install(&bad_root, &expected);
    let mut bad = base.clone();
    bad.as_object_mut()
        .unwrap()
        .insert("arch".to_string(), json!("arm64"));
    fs::write(bad_root.join(INSTALL_MARKER_FILE), bad.to_string()).unwrap();
    let classification = classify_install_root(&bad_root, &expected);
    assert!(!classification.is_managed());
    assert!(
        classification.reason().unwrap().contains("arch"),
        "{classification:?}"
    );

    // 裁定 A：macOS 安装根的 marker 也在 Contents/Resources，字段不一致同样 unmanaged。
    let expected_mac = InstallExpectation::for_platform(PLATFORM, VERSION).unwrap();
    let mac_root = dir.join("bad-mac-marker").join(MACOS_APP_BUNDLE_NAME);
    make_macos_install(&mac_root, &expected_mac);
    let mut bad_mac = json!({
        "schemaVersion": 1,
        "managed": true,
        "version": VERSION,
        "platform": PLATFORM,
        "arch": "arm64",
        "entrypoint": MACOS_ENTRYPOINT
    });
    bad_mac
        .as_object_mut()
        .unwrap()
        .insert("version".to_string(), json!("1.4.1"));
    fs::write(
        mac_root.join(MACOS_INSTALL_MARKER_REL_PATH),
        bad_mac.to_string(),
    )
    .unwrap();
    let mac_bad = classify_install_root(&mac_root, &expected_mac);
    assert!(!mac_bad.is_managed());
    assert!(mac_bad.reason().unwrap().contains("version"), "{mac_bad:?}");
}

#[test]
fn install_root_derivation_matches_standard_layouts() {
    let dir = TestDir::new("cr17-root-derivation");

    let win_exe = dir.join("win").join("dsh-web-launcher.exe");
    let root = install_root_from_exe(&win_exe, "windows-x64").unwrap();
    assert_eq!(root, dir.join("win"));

    let app_root = dir.join(MACOS_APP_BUNDLE_NAME);
    let mac_exe = app_root.join(MACOS_ENTRYPOINT);
    let mac_root = install_root_from_exe(&mac_exe, "macos-arm64").unwrap();
    assert_eq!(mac_root, app_root);
    assert_eq!(
        install_root_from_exe(&mac_exe, "macos-x64").unwrap(),
        app_root
    );

    // macOS：可执行文件不在 .../Contents/MacOS/dsh-web-launcher 标准布局 → Err。
    assert!(
        install_root_from_exe(
            &dir.join("somewhere").join("dsh-web-launcher"),
            "macos-arm64"
        )
        .is_err()
    );
    assert!(
        install_root_from_exe(
            &app_root.join("Contents").join("MacOS").join("other"),
            "macos-arm64"
        )
        .is_err()
    );
    assert!(
        install_root_from_exe(
            &app_root
                .join("Contents")
                .join("Helper")
                .join("dsh-web-launcher"),
            "macos-arm64"
        )
        .is_err()
    );
    assert!(install_root_from_exe(&win_exe, "linux-x64").is_err());

    // 平台期望：未知平台或无效版本被拒绝；宿主期望可用且自洽。
    assert!(InstallExpectation::for_platform("linux-x64", VERSION).is_err());
    assert!(InstallExpectation::for_platform(PLATFORM, "not-a-version").is_err());
    assert!(InstallExpectation::for_platform(PLATFORM, "1.4.0-rc.1").is_err());
    let host = InstallExpectation::for_host().unwrap();
    host.validate().unwrap();
    assert!(host.arch == "x64" || host.arch == "arm64");
    assert!(host.entrypoint == "dsh-web-launcher.exe" || host.entrypoint == MACOS_ENTRYPOINT);
}

#[test]
fn for_host_matches_compiled_platform_and_version() {
    let host = InstallExpectation::for_host().unwrap();
    let platform = if cfg!(target_os = "windows") {
        "windows-x64"
    } else if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        "macos-arm64"
    } else if cfg!(target_os = "macos") && cfg!(target_arch = "x86_64") {
        "macos-x64"
    } else {
        // 本仓库正式支持 Windows 与 macOS；其它宿主仅验证 host_platform 行为不在此处假设。
        "skip"
    };
    if platform != "skip" {
        assert_eq!(host.platform, platform);
        assert_eq!(host.version, env!("CARGO_PKG_VERSION"));
    }
    // current_install_root 只读当前可执行文件路径，不应 panic；测试二进制位于开发构建目录，
    // 在 macOS 不属于 DSH Web Launcher.app/Contents/MacOS 标准布局，应安全地返回 Err（即非受管）。
    if platform != "skip" {
        match current_install_root() {
            Ok(root) => assert!(root.is_absolute()),
            Err(reason) => {
                assert!(
                    reason.contains("标准布局") || reason.contains("无法定位"),
                    "开发构建应得到非受管原因，而不是崩溃：{reason}"
                );
            }
        }
    }
}

#[test]
fn marker_rel_path_matches_platform_layout_ruling_a() {
    // 裁定 A：Windows marker 仍在安装根根目录；macOS 在 Contents/Resources。
    assert_eq!(WINDOWS_INSTALL_MARKER_REL_PATH, "launcher-install.json");
    assert_eq!(
        MACOS_INSTALL_MARKER_REL_PATH,
        "Contents/Resources/launcher-install.json"
    );
    assert_eq!(
        dsh_web_launcher::update::delivery::marker_rel_path_for_platform("windows-x64"),
        Some(WINDOWS_INSTALL_MARKER_REL_PATH)
    );
    for platform in ["macos-x64", "macos-arm64"] {
        assert_eq!(
            dsh_web_launcher::update::delivery::marker_rel_path_for_platform(platform),
            Some(MACOS_INSTALL_MARKER_REL_PATH)
        );
    }
    assert_eq!(
        dsh_web_launcher::update::delivery::marker_rel_path_for_platform("linux-x64"),
        None
    );
}

#[test]
fn classify_install_from_facts_pure_function_ignores_filesystem() {
    let expected = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    let raw = marker_json(VERSION, "windows-x64", "x64", "dsh-web-launcher.exe");
    let facts = InstallLayoutFacts {
        root_is_dir: true,
        app_bundle_name_ok: false,
        marker_is_file: true,
        entrypoint_is_file: true,
        readme_is_file: true,
        info_plist_is_file: false,
        resources_is_dir: false,
    };
    assert!(classify_install_from_facts(&expected, Some(&raw), &facts).is_managed());
    for broken in [
        InstallLayoutFacts {
            root_is_dir: false,
            ..facts
        },
        InstallLayoutFacts {
            marker_is_file: false,
            ..facts
        },
        InstallLayoutFacts {
            entrypoint_is_file: false,
            ..facts
        },
        InstallLayoutFacts {
            readme_is_file: false,
            ..facts
        },
    ] {
        let c = classify_install_from_facts(&expected, Some(&raw), &broken);
        assert!(!c.is_managed(), "{broken:?}");
    }
    assert!(!classify_install_from_facts(&expected, None, &facts).is_managed());
    assert!(!classify_install_from_facts(&expected, Some("bad-json"), &facts).is_managed());

    // 期望本身无效（arch/entrypoint 与平台不一致）→ unmanaged，不误判 managed。
    let invalid = InstallExpectation {
        version: VERSION.to_string(),
        platform: "windows-x64".to_string(),
        arch: "arm64".to_string(),
        entrypoint: "dsh-web-launcher.exe".to_string(),
    };
    let c = classify_install_from_facts(&invalid, Some(&raw), &facts);
    assert!(!c.is_managed());
    assert!(c.reason().unwrap().contains("期望"), "{c:?}");

    // macOS：app_bundle_name 不符或 Resources 缺失 → unmanaged。
    let expected_mac = InstallExpectation::for_platform(PLATFORM, VERSION).unwrap();
    let raw_mac = marker_json(VERSION, PLATFORM, "arm64", MACOS_ENTRYPOINT);
    let mac_facts = InstallLayoutFacts {
        root_is_dir: true,
        app_bundle_name_ok: true,
        marker_is_file: true,
        entrypoint_is_file: true,
        readme_is_file: false,
        info_plist_is_file: true,
        resources_is_dir: true,
    };
    assert!(classify_install_from_facts(&expected_mac, Some(&raw_mac), &mac_facts).is_managed());
    assert!(
        !classify_install_from_facts(
            &expected_mac,
            Some(&raw_mac),
            &InstallLayoutFacts {
                app_bundle_name_ok: false,
                ..mac_facts
            }
        )
        .is_managed()
    );
    assert!(
        !classify_install_from_facts(
            &expected_mac,
            Some(&raw_mac),
            &InstallLayoutFacts {
                resources_is_dir: false,
                ..mac_facts
            }
        )
        .is_managed()
    );
    assert!(
        !classify_install_from_facts(
            &expected_mac,
            Some(&raw_mac),
            &InstallLayoutFacts {
                info_plist_is_file: false,
                ..mac_facts
            }
        )
        .is_managed()
    );
}

// ---------- 2. 路由决策与写权限探测 ----------

#[test]
fn managed_and_writable_routes_to_in_place_transaction() {
    let dir = TestDir::new("cr17-route-writable");
    let root = dir.join("managed-win");
    let expected = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    make_windows_install(&root, &expected);
    let probe = FakeProbe::ok();
    let decision = decide_update_route(&root, &expected, &probe);
    assert!(decision.classification.is_managed());
    assert_eq!(decision.writable, Some(true));
    assert_eq!(decision.route, UpdateRoute::InPlaceTransaction);
    assert_eq!(probe.calls(), 1, "managed 必须探测安装根写权限");
    assert!(decision.reason.contains("原地"), "{}", decision.reason);
}

#[test]
fn managed_but_unwritable_routes_to_delivery_without_escalation() {
    let dir = TestDir::new("cr17-route-unwritable");
    let root = dir.join("managed-win");
    let expected = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    make_windows_install(&root, &expected);
    let before = snapshot_tree(&root);
    let probe = FakeProbe::unwritable("只读安装位置");
    let decision = decide_update_route(&root, &expected, &probe);
    assert!(decision.classification.is_managed());
    assert_eq!(decision.writable, Some(false));
    assert_eq!(decision.route, UpdateRoute::Delivery);
    assert_eq!(probe.calls(), 1);
    assert!(
        decision.reason.contains("只读安装位置"),
        "{}",
        decision.reason
    );
    assert_eq!(snapshot_tree(&root), before, "降级交付不得改动受管安装树");
}

#[test]
fn unmanaged_install_routes_to_delivery_without_probing() {
    let dir = TestDir::new("cr17-route-unmanaged");
    let dev = dir.join("dev-build");
    fs::create_dir_all(&dev).unwrap();
    fs::write(dev.join("dsh-web-launcher"), b"dev").unwrap();
    let before = snapshot_tree(&dev);
    let expected = InstallExpectation::for_platform("macos-arm64", VERSION).unwrap();
    let probe = FakeProbe::ok();
    let decision = decide_update_route(&dev, &expected, &probe);
    assert!(!decision.classification.is_managed());
    assert_eq!(decision.writable, None, "unmanaged 不应探测写权限");
    assert_eq!(decision.route, UpdateRoute::Delivery);
    assert_eq!(probe.calls(), 0, "unmanaged 不应在开发树里创建写探针");
    assert!(decision.reason.contains("非受管"), "{}", decision.reason);
    assert_eq!(snapshot_tree(&dev), before);
}

#[test]
fn probe_install_root_writable_checks_without_overwriting_or_leaving_files() {
    let dir = TestDir::new("cr17-probe");
    let root = dir.join("install");
    fs::create_dir_all(&root).unwrap();
    let existing = root.join("existing.txt");
    fs::write(&existing, b"do-not-touch").unwrap();
    let before = snapshot_tree(&root);

    let probe = SystemWriteProbe;
    probe.probe_writable(&root).expect("临时目录必须可写");
    assert_eq!(snapshot_tree(&root), before, "写探测不得覆盖或残留任何文件");

    // 不存在的目录 → Err，且不会创建它。
    let missing = dir.join("missing");
    assert!(probe.probe_writable(&missing).is_err());
    assert!(!missing.exists());

    // 文件而不是目录 → Err。
    let file_path = dir.join("not-a-dir");
    fs::write(&file_path, b"x").unwrap();
    assert!(probe.probe_writable(&file_path).is_err());

    // 真正的只读目录（Unix 才能用权限位可靠模拟）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readonly = dir.join("readonly-install");
        fs::create_dir_all(&readonly).unwrap();
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
        let result = probe.probe_writable(&readonly);
        // 清理前恢复写权限以便 TestDir Drop 能删除。
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
        let err: String = match result {
            Ok(()) => {
                // root 用户可绕过权限位；此时至少确认探针未覆盖任何已有文件。
                if unsafe { libc_geteuid() } != 0 {
                    panic!("只读目录应不可写");
                }
                return;
            }
            Err(e) => e,
        };
        assert!(err.contains("不可写"), "{err}");
        let entries: Vec<_> = fs::read_dir(&readonly).unwrap().collect();
        assert!(entries.is_empty(), "失败探测不得残留探针: {entries:?}");
    }
}

// 仅用于 Unix root 检测；不引入额外依赖。
#[cfg(unix)]
unsafe fn libc_geteuid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

// ---------- 3. 下载目录定位与交付目标路径 ----------

#[test]
fn downloads_dir_for_home_and_destination_are_version_platform_scoped() {
    let home = Path::new("/Users/example");
    assert_eq!(
        downloads_dir_for_home(home),
        PathBuf::from("/Users/example/Downloads")
    );

    let downloads = Path::new("/Users/example/Downloads");
    let dest = delivery_destination_dir(downloads, VERSION, "macos-arm64").unwrap();
    assert_eq!(
        dest,
        downloads
            .join(DELIVERY_ROOT_DIR)
            .join(VERSION)
            .join("macos-arm64")
    );
    let win = delivery_destination_dir(downloads, NEW_VERSION, "windows-x64").unwrap();
    assert_eq!(
        win,
        downloads
            .join(DELIVERY_ROOT_DIR)
            .join(NEW_VERSION)
            .join("windows-x64")
    );
    assert_ne!(dest, win);

    assert!(delivery_destination_dir(downloads, "../escape", PLATFORM).is_err());
    assert!(delivery_destination_dir(downloads, "1.4", PLATFORM).is_err());
    assert!(delivery_destination_dir(downloads, "1.4.0-rc.1", PLATFORM).is_err());
    assert!(delivery_destination_dir(downloads, VERSION, "linux-x64").is_err());
    assert!(delivery_destination_dir(downloads, VERSION, "../macos-arm64").is_err());
}

#[test]
fn system_downloads_locator_on_macos_resolves_real_home_downloads_without_writing() {
    let locator = SystemDownloadsLocator;
    let located = locator
        .downloads_dir()
        .expect("macOS 上应能从 HOME 定位 Downloads");
    assert!(
        located.is_absolute(),
        "下载目录必须是绝对路径：{}",
        located.display()
    );
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").expect("macOS 测试环境应有 HOME");
        assert_eq!(located, PathBuf::from(&home).join("Downloads"));
        // 只探测目录结构与是否可访问，不创建、不写入真实 ~/Downloads。
        if located.exists() {
            assert!(
                located.is_dir(),
                "{} 若是存在条目应为目录",
                located.display()
            );
        }
        let probe_dir = PathBuf::from(&home).join("Downloads");
        assert_eq!(
            dsh_web_launcher::open::default_downloads_dir().unwrap(),
            probe_dir
        );
    }
    // 定位函数本身是只读的：不应在调用后创建 Downloads 目录。
}

#[test]
fn missing_or_relative_downloads_dir_is_reported_as_unavailable() {
    let dir = TestDir::new("cr17-downloads-invalid");
    let source = write_package(dir.path(), "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(Arc::clone(&cfg));

    // locator 失败 → DownloadsUnavailable + retryable。
    let locator = MissingDownloads::new();
    let err = deliver_package(&spec, &source, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(err.retryable);
    assert!(
        err.message.contains("无法定位用户下载目录"),
        "{}",
        err.message
    );
    assert_eq!(locator.calls(), 1);
    assert!(opener.calls().is_empty());

    // Downloads 路径不存在 → DownloadsUnavailable + retryable。
    let missing = dir.join("no-such-downloads");
    let locator = FakeDownloads::ok(&missing);
    let err = deliver_package(&spec, &source, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(err.retryable);
    assert!(!missing.exists(), "定位失败不得创建下载目录");
    assert!(opener.calls().is_empty());

    // Downloads 是文件而不是目录 → DownloadsUnavailable + retryable。
    let file_downloads = dir.join("downloads-is-file");
    fs::write(&file_downloads, b"not a dir").unwrap();
    let locator = FakeDownloads::ok(&file_downloads);
    let err = deliver_package(&spec, &source, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(err.retryable);
    assert!(opener.calls().is_empty());

    // 相对路径 Downloads → 不可重试的 DownloadsUnavailable。
    let rel = dir.join("downloads");
    fs::create_dir_all(&rel).unwrap();
    let locator = RelativeDownloads(PathBuf::from("relative/Downloads"));
    let err = deliver_package(&spec, &source, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(!err.retryable);
    assert!(err.message.contains("绝对路径"), "{}", err.message);
    assert!(opener.calls().is_empty());
}

struct RelativeDownloads(PathBuf);

impl DownloadsLocator for RelativeDownloads {
    fn downloads_dir(&self) -> Result<PathBuf, String> {
        Ok(self.0.clone())
    }
}

// ---------- 4. 成功交付：真实路径、清单、打开器、旧版/配置/dsh 不变 ----------

fn make_legacy_and_config_env(dir: &TestDir, root: &Path) -> (PathBuf, PathBuf) {
    // 旧版安装树（不同版本）+ 用户配置 + dsh 数据目录，交付前后必须逐字节不变。
    let legacy = root.join("legacy-1.3.0");
    make_windows_install(
        &legacy,
        &InstallExpectation::for_platform("windows-x64", "1.3.0").unwrap(),
    );
    let config = dir.join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("settings.json"),
        b"{\"theme\":\"dark\",\"version\":1}",
    )
    .unwrap();
    fs::write(config.join("state.json"), b"{\"installed\":\"1.3.0\"}").unwrap();
    let dsh = dir.join("dsh-data");
    fs::create_dir_all(dsh.join("sessions")).unwrap();
    fs::write(
        dsh.join("sessions").join("s1.jsonl"),
        b"{\"role\":\"user\"}\n",
    )
    .unwrap();
    (config, dsh)
}

#[test]
fn delivery_writes_package_and_manifest_then_opens_folder_and_returns_real_paths() {
    let dir = TestDir::new("cr17-deliver-success");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "downloaded.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let (config, dsh) = make_legacy_and_config_env(&dir, &dir.join("home"));
    let config_before = snapshot_tree(&config);
    let dsh_before = snapshot_tree(&dsh);
    let legacy_before = snapshot_tree(&dir.join("home").join("legacy-1.3.0"));

    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(Arc::clone(&cfg));
    let receipt = deliver_package(&spec, &source, &locator, &opener, &fs_impl).expect("交付应成功");

    let dest = delivery_dir(&downloads);
    let expected_pkg = expected_package_path(&downloads);
    assert_eq!(receipt.folder, dest);
    assert_eq!(receipt.package_path, expected_pkg);
    assert_eq!(receipt.manifest_path, dest.join(DELIVERY_MANIFEST_FILE));
    assert!(receipt.package_path.is_absolute());
    assert!(receipt.package_path.exists());
    assert_eq!(
        fs::read(&receipt.package_path).unwrap(),
        PACKAGE_BYTES,
        "包字节必须逐字节一致"
    );
    assert_eq!(
        receipt.manifest.schema_version,
        DELIVERY_MANIFEST_SCHEMA_VERSION
    );
    assert_eq!(receipt.manifest.version, VERSION);
    assert_eq!(receipt.manifest.platform, PLATFORM);
    assert_eq!(receipt.manifest.package.size, PACKAGE_BYTES.len() as u64);
    assert_eq!(receipt.manifest.package.sha256, sha256_of(PACKAGE_BYTES));
    assert_eq!(
        receipt.manifest.package.file,
        format!("dsh-web-launcher-{VERSION}-{PLATFORM}.zip")
    );
    assert!(receipt.opened, "打开器成功时 opened=true");
    assert_eq!(receipt.open_error, None);

    // 清单文件落盘内容与返回结构一致，字段齐全。
    let raw_manifest = fs::read_to_string(&receipt.manifest_path).expect("清单文件存在");
    let parsed: Value = serde_json::from_str(&raw_manifest).expect("清单是合法 JSON");
    assert_eq!(parsed["schemaVersion"], json!(1));
    assert_eq!(parsed["version"], json!(VERSION));
    assert_eq!(parsed["platform"], json!(PLATFORM));
    assert_eq!(
        parsed["package"]["file"],
        json!(format!("dsh-web-launcher-{VERSION}-{PLATFORM}.zip"))
    );
    assert_eq!(parsed["package"]["size"], json!(PACKAGE_BYTES.len() as u64));
    assert_eq!(parsed["package"]["sha256"], json!(sha256_of(PACKAGE_BYTES)));

    // 打开器收到的是交付专用子目录与最终包路径。
    assert_eq!(opener.calls(), vec![(dest.clone(), expected_pkg.clone())]);

    // 包名/清单/目录名满足版本与平台隔离。
    assert_eq!(
        dest,
        downloads
            .join(DELIVERY_ROOT_DIR)
            .join(VERSION)
            .join(PLATFORM)
    );
    let mut names: Vec<String> = fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    let mut expected_names = vec![
        DELIVERY_MANIFEST_FILE.to_string(),
        format!("dsh-web-launcher-{VERSION}-{PLATFORM}.zip"),
    ];
    expected_names.sort();
    assert_eq!(
        names, expected_names,
        "交付目录内只能有成品包与清单，不能有临时半成品"
    );
    assert!(!dir_has_temp(&dest));
    assert!(!dir_has_temp(&downloads));

    // 旧版、配置、dsh 数据保持原样。
    assert_eq!(snapshot_tree(&config), config_before, "配置不得被触碰");
    assert_eq!(snapshot_tree(&dsh), dsh_before, "dsh 数据不得被触碰");
    assert_eq!(
        snapshot_tree(&dir.join("home").join("legacy-1.3.0")),
        legacy_before,
        "旧版不得被触碰"
    );
    // 未新增任何 .dsh 标记或其它文件到旧版/配置/dsh。
    assert!(!dsh.join(".dsh-update").exists());
    assert!(!config.join(".dsh-update").exists());
}

#[test]
fn delivery_reuses_existing_delivery_tree_without_errors() {
    let dir = TestDir::new("cr17-deliver-existing");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let detach = Arc::clone(&cfg);
    let fs_impl = FaultyFs::new(cfg);

    let first = deliver_package(&spec, &source, &locator, &opener, &fs_impl).expect("首次交付成功");
    assert_eq!(opener.calls().len(), 1);
    let second =
        deliver_package(&spec, &source, &locator, &opener, &fs_impl).expect("重复交付成功");
    assert_eq!(first.package_path, second.package_path);
    assert!(second.opened);
    assert_eq!(opener.calls().len(), 2);
    assert!(!dir_has_temp(&first.folder));
    assert_eq!(fs::read(&second.package_path).unwrap(), PACKAGE_BYTES);
    assert_eq!(detach.lock().unwrap().sync_dir_calls, 2);
    assert_eq!(
        detach.lock().unwrap().rename_calls,
        4,
        "两次交付各 rename 包与清单"
    );
}

#[test]
fn different_versions_and_platforms_deliver_to_separate_directories() {
    let dir = TestDir::new("cr17-deliver-isolation");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(cfg);

    let mut receipts = Vec::new();
    for (version, platform, bytes) in [
        (VERSION, PLATFORM, b"mac-arm payload".as_slice()),
        (VERSION, "windows-x64", b"win payload".as_slice()),
        (NEW_VERSION, PLATFORM, b"v1.5 mac payload".as_slice()),
    ] {
        let source = write_package(&source_dir, &format!("{version}-{platform}.zip"), bytes);
        let spec = DeliverySpec::new(version, platform, bytes.len() as u64, sha256_of(bytes));
        spec.validate().unwrap();
        let receipt =
            deliver_package(&spec, &source, &locator, &opener, &fs_impl).expect("交付应成功");
        let expected_dir = downloads
            .join(DELIVERY_ROOT_DIR)
            .join(version)
            .join(platform);
        assert_eq!(receipt.folder, expected_dir);
        assert_eq!(fs::read(&receipt.package_path).unwrap(), bytes);
        receipts.push(receipt);
    }
    assert_ne!(receipts[0].folder, receipts[1].folder);
    assert_ne!(receipts[0].folder, receipts[2].folder);
    assert_ne!(receipts[1].folder, receipts[2].folder);
    // 三个目录各自独立且清单只描述本目录的包。
    for receipt in &receipts {
        let raw = fs::read_to_string(&receipt.manifest_path).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], json!(receipt.manifest.version));
        assert_eq!(parsed["platform"], json!(receipt.manifest.platform));
    }
    assert_eq!(opener.calls().len(), 3);
}

#[test]
fn file_manager_open_failure_keeps_delivered_files_and_is_reported() {
    let dir = TestDir::new("cr17-open-fail");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    opener.set_fail(true);
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(cfg);

    let receipt = deliver_package(&spec, &source, &locator, &opener, &fs_impl)
        .expect("打开失败不推翻已完成的交付");
    assert!(!receipt.opened);
    assert_eq!(receipt.open_error.as_deref(), Some(OPEN_FAIL_MESSAGE));
    assert!(receipt.package_path.exists(), "包必须仍在");
    assert!(receipt.manifest_path.exists(), "清单必须仍在");
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert_eq!(opener.calls().len(), 1, "打开器只尝试一次，不无限重试");

    // 下一次打开成功时仍可正常交付/返回 opened=true。
    opener.set_fail(false);
    let receipt2 =
        deliver_package(&spec, &source, &locator, &opener, &fs_impl).expect("重交付成功");
    assert!(receipt2.opened);
    assert_eq!(receipt2.open_error, None);
}

// ---------- 5. 源包校验：缺失/大小不符/摘要不符/非法声明 ----------

#[test]
fn unverified_or_mismatched_package_is_never_delivered() {
    let dir = TestDir::new("cr17-package-verify");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(Arc::clone(&cfg));
    let spec = spec_for(PACKAGE_BYTES);

    // 源包缺失。
    let missing = dir.join("source").join("missing.zip");
    let err = deliver_package(&spec, &missing, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::PackageUnavailable);
    assert!(!err.retryable);
    assert!(err.message.contains("不存在"), "{}", err.message);
    assert!(opener.calls().is_empty());

    // 源包是目录而不是文件。
    let dir_as_pkg = dir.join("source").join("folder.zip");
    fs::create_dir_all(&dir_as_pkg).unwrap();
    let err = deliver_package(&spec, &dir_as_pkg, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::PackageUnavailable);
    assert!(!err.retryable);
    assert!(err.message.contains("普通文件"), "{}", err.message);
    assert!(opener.calls().is_empty());

    // 源包大小不符（多一字节/少一字节）。
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    for (label, bytes) in [
        ("shorter", &PACKAGE_BYTES[..PACKAGE_BYTES.len() - 1]),
        ("longer", &[PACKAGE_BYTES, b"!"].concat()[..]),
    ] {
        let path = write_package(&source_dir, &format!("{label}.zip"), bytes);
        let err = deliver_package(&spec, &path, &locator, &opener, &fs_impl).unwrap_err();
        assert_eq!(
            err.kind,
            DeliveryErrorKind::PackageMismatch,
            "{label}: {err:?}"
        );
        assert!(!err.retryable);
        assert!(
            err.message.contains("大小不符") || err.message.contains("摘要"),
            "{}",
            err.message
        );
        assert!(opener.calls().is_empty());
    }

    // 源包大小相同但摘要不符（未被完整字节校验的包绝不交付）。
    let mut tampered = PACKAGE_BYTES.to_vec();
    tampered[0] ^= 0xff;
    let tampered_path = write_package(&source_dir, "tampered.zip", &tampered);
    let err = deliver_package(&spec, &tampered_path, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::PackageMismatch);
    assert!(!err.retryable);
    assert!(opener.calls().is_empty());

    // 源包与期望摘要完全不符（另一份不同内容）。
    let other_bytes = b"a completely different archive";
    let other = write_package(&source_dir, "other.zip", other_bytes);
    let err = deliver_package(&spec, &other, &locator, &opener, &fs_impl).unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::PackageMismatch);
    assert!(!err.retryable);
    assert!(opener.calls().is_empty());

    // 以上任何失败都不应创建交付目录或写入 Downloads。
    let deliveries: Vec<_> = fs::read_dir(&downloads)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        deliveries.is_empty(),
        "未通过校验的包不得在 Downloads 留下任何东西：{deliveries:?}"
    );
    assert_eq!(locator.calls(), 0, "源包校验失败发生在定位 Downloads 之前");
    let snapshot = cfg.lock().unwrap();
    assert_eq!(snapshot.create_dir_calls, 0);
    assert_eq!(snapshot.create_new_calls, 0);
    assert_eq!(snapshot.rename_calls, 0);
}

#[test]
fn invalid_spec_and_manifest_are_rejected_before_any_downloads_access() {
    let dir = TestDir::new("cr17-invalid-spec");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(Arc::clone(&cfg));
    let digest = sha256_of(PACKAGE_BYTES);

    let bad_specs: Vec<(&str, DeliverySpec)> = vec![
        (
            "bad version",
            DeliverySpec {
                version: "1.4".into(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "prerelease version",
            DeliverySpec {
                version: "1.4.0-rc.1".into(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "bad platform",
            DeliverySpec {
                platform: "linux-x64".into(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "wrong file name",
            DeliverySpec {
                file: "evil.zip".into(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "path traversal file",
            DeliverySpec {
                file: "../dsh-web-launcher-1.4.0-macos-arm64.zip".into(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "zero size",
            DeliverySpec {
                size: 0,
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "short sha",
            DeliverySpec {
                sha256: "abcd".into(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "uppercase sha",
            DeliverySpec {
                sha256: digest.to_uppercase(),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
        (
            "non-hex sha",
            DeliverySpec {
                sha256: "g".repeat(64),
                ..spec_for(PACKAGE_BYTES)
            },
        ),
    ];
    for (label, spec) in bad_specs {
        let err = deliver_package(&spec, &source, &locator, &opener, &fs_impl).unwrap_err();
        assert_eq!(err.kind, DeliveryErrorKind::InvalidSpec, "{label}: {err:?}");
        assert!(!err.retryable, "{label} 不应可重试");
    }
    assert!(opener.calls().is_empty());
    assert_eq!(locator.calls(), 0);
    let snapshot = cfg.lock().unwrap();
    assert_eq!(snapshot.create_dir_calls, 0);
    assert_eq!(snapshot.create_new_calls, 0);
    assert_eq!(snapshot.entry_kind_calls, 0);

    // DeliveryManifest 校验：合法清单通过，各类非法被拒绝。
    let good = DeliveryManifest::from_spec(&spec_for(PACKAGE_BYTES));
    good.validate().expect("合法交付清单应通过");
    let mut wrong_schema = good.clone();
    wrong_schema.schema_version = 2;
    assert!(wrong_schema.validate().is_err());
    let mut wrong_version = good.clone();
    wrong_version.version = "1.4".to_string();
    assert!(wrong_version.validate().is_err());
    let mut wrong_platform = good.clone();
    wrong_platform.platform = "linux-x64".to_string();
    assert!(wrong_platform.validate().is_err());
    let mut wrong_file = good.clone();
    wrong_file.package.file = "other.zip".to_string();
    assert!(wrong_file.validate().is_err());
    let mut wrong_size = good.clone();
    wrong_size.package.size = 0;
    assert!(wrong_size.validate().is_err());
    let mut wrong_digest = good.clone();
    wrong_digest.package.sha256 = "xyz".to_string();
    assert!(wrong_digest.validate().is_err());
    // 清单 JSON 字段命名按 camelCase 且能反序列化回同一结构。
    let json = serde_json::to_string(&good).unwrap();
    let back: DeliveryManifest = serde_json::from_str(&json).unwrap();
    assert_eq!(back, good);
    let value: Value = serde_json::from_str(&json).unwrap();
    assert!(
        value.get("schemaVersion").is_some(),
        "schemaVersion 应为 camelCase: {json}"
    );
    assert!(value.get("package").and_then(|p| p.get("sha256")).is_some());
}

// ---------- 6. 写入/sync/rename 中途失败、清理、可重试 ----------

fn delivery_attempt_with_faults(
    downloads: &Path,
    source: &Path,
    spec: &DeliverySpec,
    cfg: FaultConfig,
    opener: &FakeOpenFolder,
) -> (
    Result<DeliveryReceipt, dsh_web_launcher::update::delivery::DeliveryError>,
    Arc<Mutex<FaultConfig>>,
) {
    let locator = FakeDownloads::ok(downloads);
    let cfg = Arc::new(Mutex::new(cfg));
    let fs_impl = FaultyFs::new(Arc::clone(&cfg));
    let result = deliver_package(spec, source, &locator, opener, &fs_impl);
    (result, cfg)
}

fn assert_delivery_clean_after_failure(downloads: &Path, dest: &Path, label: &str) {
    assert!(!dir_has_temp(dest), "{label}: 失败后不能残留临时文件");
    let delivered_marker = downloads.join(DELIVERY_ROOT_DIR);
    if delivered_marker.exists() {
        // 目录可能已被清除；若顶级存在重试一次保证失败清理完全。
        let leftovers = snapshot_tree(&delivered_marker);
        assert!(
            leftovers.is_empty(),
            "{label}: 失败后不能残留本次新建的目录或半成品: {leftovers:?}"
        );
    }
}

#[test]
fn downloads_unwritable_fails_retryably_and_creates_no_leftovers() {
    let dir = TestDir::new("cr17-downloads-unwritable");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let dest = delivery_dir(&downloads);
    let opener = FakeOpenFolder::default();

    // 模拟不可写下载目录：create_dir 第 1 次（创建 dsh-web-launcher-update）失败。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            create_dir_fail_on: Some((1, "写权限被拒绝".to_string())),
            ..Default::default()
        },
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(err.retryable, "发布目录不可写应为可重试错误");
    assert!(err.message.contains("写权限被拒绝"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "create_dir fail");
    let snapshot = cfg.lock().unwrap();
    assert_eq!(snapshot.create_dir_calls, 1);
    assert_eq!(
        snapshot.create_new_calls, 0,
        "目录都建不了就不该创建临时文件"
    );

    // 同一输入重试（去掉故障）应直接成功。
    let cfg_retry = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_retry = FaultyFs::new(Arc::clone(&cfg_retry));
    let locator = FakeDownloads::ok(&downloads);
    let receipt =
        deliver_package(&spec, &source, &locator, &opener, &fs_retry).expect("重试应成功");
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert_eq!(opener.calls().len(), 1);
}

#[test]
fn downloads_unwritable_real_permission_and_target_occupied_are_handled() {
    let dir = TestDir::new("cr17-downloads-real-perm");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let opener = FakeOpenFolder::default();

    // 交付根目录被同名文件占用 → DownloadsUnavailable。
    let occupied = dir.join("occupied");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join(DELIVERY_ROOT_DIR), b"not a dir").unwrap();
    let (result, _) =
        delivery_attempt_with_faults(&occupied, &source, &spec, FaultConfig::default(), &opener);
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(
        err.message.contains("非目录") || err.message.contains("同名"),
        "{}",
        err.message
    );
    assert!(opener.calls().is_empty());
    assert_eq!(
        fs::read(occupied.join(DELIVERY_ROOT_DIR)).unwrap(),
        b"not a dir"
    );

    // 交付最终包槽位被目录占用 → WriteFailed 且不覆盖已有条目。
    let slot = dir.join("slot-occupied");
    fs::create_dir_all(
        delivery_dir(&slot).join(format!("dsh-web-launcher-{VERSION}-{PLATFORM}.zip")),
    )
    .unwrap();
    let (result, _) =
        delivery_attempt_with_faults(&slot, &source, &spec, FaultConfig::default(), &opener);
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::WriteFailed);
    assert!(err.message.contains("非普通文件"), "{}", err.message);
    assert!(opener.calls().is_empty());

    // Unix：真实只读 Downloads (0o555) 注入写入失败，清理后重试成功。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readonly_downloads = dir.join("DownloadsReadonly");
        fs::create_dir_all(&readonly_downloads).unwrap();
        fs::set_permissions(&readonly_downloads, fs::Permissions::from_mode(0o555)).unwrap();
        let locator = FakeDownloads::ok(&readonly_downloads);
        let cfg = Arc::new(Mutex::new(FaultConfig::default()));
        let fs_impl = FaultyFs::new(Arc::clone(&cfg));
        let result = deliver_package(&spec, &source, &locator, &opener, &fs_impl);
        // 恢复权限以便清理/重试。
        fs::set_permissions(&readonly_downloads, fs::Permissions::from_mode(0o755)).unwrap();
        let err = match result {
            Ok(_) => {
                if unsafe { libc_geteuid() } != 0 {
                    panic!("只读 Downloads 应失败");
                }
                return;
            }
            Err(e) => e,
        };
        assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
        assert!(err.retryable, "只读 Downloads 应可重试");
        assert!(opener.calls().is_empty());
        assert_delivery_clean_after_failure(
            &readonly_downloads,
            &delivery_dir(&readonly_downloads),
            "readonly downloads",
        );

        let receipt = deliver_package(&spec, &source, &locator, &opener, &fs_impl)
            .expect("恢复权限后重试应成功");
        assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
        assert!(receipt.opened);
    }
}

#[test]
fn create_temp_file_failure_is_retryable_and_leaves_nothing() {
    let dir = TestDir::new("cr17-create-temp-fail");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let dest = delivery_dir(&downloads);
    let opener = FakeOpenFolder::default();

    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            create_new_fail_on: Some((1, "无法创建临时包：磁盘只读".to_string())),
            ..Default::default()
        },
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::WriteFailed);
    assert!(err.retryable);
    assert!(err.message.contains("磁盘只读"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert!(!dest.exists(), "创建临时文件前已建的空目录应回滚删除");
    assert!(!downloads.join(DELIVERY_ROOT_DIR).exists());
    assert_eq!(cfg.lock().unwrap().create_new_calls, 1);

    // 清单临时文件创建失败（第二次 create_new）：包已写入但只是临时文件，失败后全清。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            create_new_fail_on: Some((2, "清单临时文件创建失败".to_string())),
            ..Default::default()
        },
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::WriteFailed);
    assert!(err.retryable);
    assert!(
        err.message.contains("清单临时文件创建失败"),
        "{}",
        err.message
    );
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "manifest create_new fail");
    assert_eq!(cfg.lock().unwrap().create_new_calls, 2);
    assert_eq!(
        cfg.lock().unwrap().rename_calls,
        0,
        "失败发生在 rename 之前"
    );

    // 重试成功。
    let (result, _) =
        delivery_attempt_with_faults(&downloads, &source, &spec, FaultConfig::default(), &opener);
    let receipt = result.expect("重试应成功");
    assert!(receipt.opened);
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
}

#[test]
fn write_failure_during_package_or_manifest_cleans_up_and_is_retryable() {
    let dir = TestDir::new("cr17-write-fail");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let dest = delivery_dir(&downloads);
    let opener = FakeOpenFolder::default();

    // 第一次写（临时包）失败。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::write_fail_once("写入临时包失败：磁盘满"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::WriteFailed);
    assert!(err.retryable);
    assert!(err.message.contains("磁盘满"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "package write fail");
    assert_eq!(cfg.lock().unwrap().rename_calls, 0);

    // 第二次写（临时清单）失败：临时包仍在但绝不能成为成品，清理后不残留。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            write_fail_on: Some((2, "清单写入失败：空间不足".to_string())),
            ..Default::default()
        },
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::WriteFailed);
    assert!(err.retryable);
    assert!(err.message.contains("清单写入失败"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "manifest write fail");
    let snapshot = cfg.lock().unwrap();
    assert!(snapshot.write_calls >= 2);
    assert_eq!(snapshot.rename_calls, 0, "写入失败时不得 rename 成品");

    // 重试成功。
    let (result, _) =
        delivery_attempt_with_faults(&downloads, &source, &spec, FaultConfig::default(), &opener);
    let receipt = result.expect("重试应成功");
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert!(receipt.manifest_path.exists());
    assert!(receipt.opened);
}

#[test]
fn sync_failure_during_package_or_manifest_or_sync_dir_cleans_up_and_is_retryable() {
    let dir = TestDir::new("cr17-sync-fail");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let dest = delivery_dir(&downloads);
    let opener = FakeOpenFolder::default();

    // 临时包 sync 失败（第 1 次 sync_all）。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::sync_fail_on_call(1, "同步临时包失败：I/O 错误"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::SyncFailed);
    assert!(err.retryable);
    assert!(
        err.message.contains("同步临时安装包失败"),
        "{}",
        err.message
    );
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "package sync fail");
    assert_eq!(cfg.lock().unwrap().rename_calls, 0);

    // 临时清单 sync 失败（第 2 次 sync_all）。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::sync_fail_on_call(2, "同步清单失败：I/O 错误"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::SyncFailed);
    assert!(err.retryable);
    assert!(
        err.message.contains("同步临时交付清单失败"),
        "{}",
        err.message
    );
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "manifest sync fail");
    assert_eq!(cfg.lock().unwrap().rename_calls, 0);

    // 交付目录 sync 失败（rename 均已完成，但未确认落盘）：清理本次新建的成品与目录。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::sync_dir_fail_once("同步目录失败：I/O 错误"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::SyncFailed);
    assert!(err.retryable);
    assert!(err.message.contains("同步交付目录"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "sync_dir fail");
    assert_eq!(cfg.lock().unwrap().rename_calls, 2);

    // 重试成功。
    let (result, _) =
        delivery_attempt_with_faults(&downloads, &source, &spec, FaultConfig::default(), &opener);
    let receipt = result.expect("重试应成功");
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert!(receipt.opened);
}

#[test]
fn rename_failure_at_package_or_manifest_cleans_up_and_is_retryable() {
    let dir = TestDir::new("cr17-rename-fail");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let dest = delivery_dir(&downloads);
    let opener = FakeOpenFolder::default();

    // 包 rename 失败（第 1 次 rename）。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::rename_fail_on_call(1, "重命名安装包失败：权限拒绝"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::RenameFailed);
    assert!(err.retryable);
    assert!(err.message.contains("重命名安装包"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "package rename fail");
    assert_eq!(cfg.lock().unwrap().rename_calls, 1);

    // 清单 rename 失败（第 2 次 rename）：包已 rename 但清单未完成，本次新建的包成品也要清掉。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::rename_fail_on_call(2, "重命名清单失败：权限拒绝"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::RenameFailed);
    assert!(err.retryable);
    assert!(err.message.contains("重命名交付清单"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &dest, "manifest rename fail");
    assert_eq!(cfg.lock().unwrap().rename_calls, 2);

    // 重试成功。
    let (result, _) =
        delivery_attempt_with_faults(&downloads, &source, &spec, FaultConfig::default(), &opener);
    let receipt = result.expect("重试应成功");
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert!(receipt.manifest_path.exists());
    assert!(receipt.opened);
    assert!(!dir_has_temp(&dest));
}

#[test]
fn failure_does_not_delete_preexisting_delivery_artifacts() {
    let dir = TestDir::new("cr17-preserve-existing");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let dest = delivery_dir(&downloads);
    fs::create_dir_all(&dest).unwrap();
    let old_pkg = dest.join(format!("dsh-web-launcher-{VERSION}-{PLATFORM}.zip"));
    let old_manifest = dest.join(DELIVERY_MANIFEST_FILE);
    fs::write(&old_pkg, b"previously delivered package bytes").unwrap();
    fs::write(&old_manifest, b"{\"previous\":true}").unwrap();
    let before = snapshot_tree(&dest);
    let opener = FakeOpenFolder::default();

    // 首次 rename（包）失败：既有成品与清单必须原样保留，只清临时文件。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig::rename_fail_on_call(1, "目标已存在不可替换"),
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::RenameFailed);
    assert!(err.retryable);
    assert!(opener.calls().is_empty());
    assert_eq!(
        snapshot_tree(&dest),
        before,
        "失败清理不得删除用户已有交付成品"
    );
    assert_eq!(cfg.lock().unwrap().rename_calls, 1);

    // 清单写入阶段失败也保留原有成品。
    let (result, _) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            write_fail_on: Some((2, "写入清单失败".to_string())),
            ..Default::default()
        },
        &opener,
    );
    assert_eq!(result.unwrap_err().kind, DeliveryErrorKind::WriteFailed);
    assert_eq!(snapshot_tree(&dest), before);
    assert!(!dir_has_temp(&dest));

    // 无故障重试：成功且替换为新的包与清单，目录只剩两个成品。
    let (result, _) =
        delivery_attempt_with_faults(&downloads, &source, &spec, FaultConfig::default(), &opener);
    let receipt = result.expect("重试应成功");
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert_eq!(receipt.manifest.package.sha256, sha256_of(PACKAGE_BYTES));
    let mut names: Vec<String> = fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(!dir_has_temp(&dest));
}

#[test]
fn create_dir_failure_midway_cleans_up_created_parents_and_is_retryable() {
    let dir = TestDir::new("cr17-create-dir-midway");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let opener = FakeOpenFolder::default();

    // 第 1 次成功建 dsh-web-launcher-update，第二次建 <version> 失败 → 回滚已建目录。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            create_dir_fail_on: Some((2, "版本目录不可创建".to_string())),
            ..Default::default()
        },
        &opener,
    );
    let err = result.unwrap_err();
    assert_eq!(err.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(err.retryable);
    assert!(err.message.contains("版本目录不可创建"), "{}", err.message);
    assert!(opener.calls().is_empty());
    assert_delivery_clean_after_failure(&downloads, &delivery_dir(&downloads), "version dir fail");
    assert_eq!(cfg.lock().unwrap().create_dir_calls, 2);
    assert_eq!(cfg.lock().unwrap().create_new_calls, 0);

    // 第 3 次（平台目录）失败同样回滚。
    let (result, cfg) = delivery_attempt_with_faults(
        &downloads,
        &source,
        &spec,
        FaultConfig {
            create_dir_fail_on: Some((3, "平台目录不可创建".to_string())),
            ..Default::default()
        },
        &opener,
    );
    let err3 = result.unwrap_err();
    assert_eq!(err3.kind, DeliveryErrorKind::DownloadsUnavailable);
    assert!(err3.retryable);
    assert_delivery_clean_after_failure(&downloads, &delivery_dir(&downloads), "platform dir fail");
    assert_eq!(cfg.lock().unwrap().create_dir_calls, 3);

    // 重试成功。
    let (result, _) =
        delivery_attempt_with_faults(&downloads, &source, &spec, FaultConfig::default(), &opener);
    let receipt = result.expect("重试应成功");
    assert!(receipt.opened);
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
}

#[test]
fn route_decision_to_delivery_end_to_end_leaves_old_version_config_and_dsh_untouched() {
    let dir = TestDir::new("cr17-route-e2e");
    let downloads = dir.join("Downloads");
    fs::create_dir_all(&downloads).unwrap();
    let home = dir.join("home");
    let dev_build = home.join("dev-build");
    fs::create_dir_all(&dev_build).unwrap();
    fs::write(dev_build.join("dsh-web-launcher"), b"dev build binary").unwrap();
    fs::write(dev_build.join("README.md"), b"dev readme").unwrap();
    let old_version_root = home.join("old-1.3.0");
    make_windows_install(
        &old_version_root,
        &InstallExpectation::for_platform("windows-x64", "1.3.0").unwrap(),
    );
    let (config, dsh) = make_legacy_and_config_env(&dir, &home);

    // 用非受管开发构建判定 → Delivery（不探测写权限）。
    let expectation = InstallExpectation::for_platform("windows-x64", VERSION).unwrap();
    let probe = FakeProbe::ok();
    let decision = decide_update_route(&dev_build, &expectation, &probe);
    assert_eq!(decision.route, UpdateRoute::Delivery);
    assert_eq!(probe.calls(), 0);
    assert!(matches!(
        decision.classification,
        InstallClassification::Unmanaged { .. }
    ));

    // 受管但不可写 → Delivery（不尝试提权或覆写）。
    let managed_root = home.join("managed-1.4.0");
    make_windows_install(&managed_root, &expectation);
    let writable_probe = FakeProbe::unwritable("只读系统目录");
    let decision_unwritable = decide_update_route(&managed_root, &expectation, &writable_probe);
    assert_eq!(decision_unwritable.route, UpdateRoute::Delivery);
    let managed_before = snapshot_tree(&managed_root);
    let expected_before = snapshot_tree(&home);

    let source_dir = dir.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    let source = write_package(&source_dir, "pkg.zip", PACKAGE_BYTES);
    let spec = spec_for(PACKAGE_BYTES);
    let locator = FakeDownloads::ok(&downloads);
    let opener = FakeOpenFolder::default();
    let cfg = Arc::new(Mutex::new(FaultConfig::default()));
    let fs_impl = FaultyFs::new(cfg);

    let receipt = deliver_package(&spec, &source, &locator, &opener, &fs_impl).expect("交付应成功");
    assert_eq!(
        receipt.folder,
        downloads
            .join(DELIVERY_ROOT_DIR)
            .join(VERSION)
            .join(PLATFORM)
    );
    assert!(receipt.package_path.exists());
    assert!(receipt.manifest_path.exists());
    assert_eq!(fs::read(&receipt.package_path).unwrap(), PACKAGE_BYTES);
    assert!(receipt.opened);
    assert_eq!(opener.calls().len(), 1);

    // 旧版、开发构建、配置、dsh 全部逐字节不变。
    assert_eq!(
        snapshot_tree(&home),
        expected_before,
        "交付不得触碰旧版/开发构建/配置/dsh"
    );
    assert_eq!(
        snapshot_tree(&managed_root),
        managed_before,
        "不可写受管安装不得被改写"
    );
    assert_eq!(config, dir.join("config"));
    assert_eq!(dsh, dir.join("dsh-data"));
    assert!(!home.join("dsh-web-launcher-update").exists());
}
