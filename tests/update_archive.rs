//! CR-16：ZIP 内容校验与平台受管布局集成测试。
//!
//! 使用测试内最小 ZIP 写入器（stored/deflate，deflate 用 flate2，CRC 用 crc32fast）手工构造夹具；
//! 全部夹具写入 support::TestDir 临时目录，不访问网络、不写真实安装目录。
#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use flate2::Compression;
use flate2::write::DeflateEncoder;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use dsh_web_launcher::update::archive::{
    ArchiveEntryKind, ArchiveError, ArchiveLimits, MAX_ARCHIVE_ENTRIES, extract_validated,
    extract_validated_with, inspect_archive, inspect_archive_with,
};
use dsh_web_launcher::update::delivery::InstallExpectation;
use dsh_web_launcher::update::layout::{
    self, CodesignAvailability, CodesignCheck, MacosCodesignVerifier,
};
use support::TestDir;

const VERSION: &str = "2.3.4";
const WIN_PLATFORM: &str = "windows-x64";
const MAC_X64: &str = "macos-x64";
const MAC_ARM64: &str = "macos-arm64";

// ---------------------------------------------------------------------------
// 最小 ZIP 写入器（只用于测试夹具）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Host {
    Windows,
    Unix,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Method {
    Stored,
    Deflate,
}

#[derive(Clone)]
struct TestEntry {
    name: String,
    data: Vec<u8>,
    method: Method,
    unix_mode: Option<u32>,
    host: Option<Host>,
    flags: u16,
    method_override: Option<u16>,
    crc_override: Option<u32>,
    extra: Vec<u8>,
}

impl TestEntry {
    fn file(name: &str, data: &[u8]) -> Self {
        Self {
            name: name.to_string(),
            data: data.to_vec(),
            method: Method::Stored,
            unix_mode: None,
            host: None,
            flags: 0,
            method_override: None,
            crc_override: None,
            extra: Vec::new(),
        }
    }

    fn text(name: &str, text: &str) -> Self {
        Self::file(name, text.as_bytes())
    }

    fn dir(name: &str) -> Self {
        let mut entry = Self::file(&format!("{name}/"), b"");
        entry.unix_mode = Some(0o040755);
        entry.host = Some(Host::Unix);
        entry
    }

    fn deflated(mut self) -> Self {
        self.method = Method::Deflate;
        self
    }

    fn unix_mode(mut self, mode: u32) -> Self {
        self.unix_mode = Some(mode);
        self.host = Some(Host::Unix);
        self
    }

    fn flags(mut self, flags: u16) -> Self {
        self.flags = flags;
        self
    }

    fn method_override(mut self, method: u16) -> Self {
        self.method_override = Some(method);
        self
    }

    fn crc_override(mut self, crc: u32) -> Self {
        self.crc_override = Some(crc);
        self
    }

    fn extra(mut self, extra: &[u8]) -> Self {
        self.extra = extra.to_vec();
        self
    }
}

fn deflate_data(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("压缩写入");
    encoder.finish().expect("压缩完成")
}

struct ZipBuilder {
    host: Host,
    entries: Vec<TestEntry>,
}

impl ZipBuilder {
    fn new(host: Host) -> Self {
        Self {
            host,
            entries: Vec::new(),
        }
    }

    fn add(&mut self, entry: TestEntry) -> &mut Self {
        self.entries.push(entry);
        self
    }

    fn build(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for entry in &self.entries {
            let local_offset = out.len() as u32;
            let host = entry.host.unwrap_or(self.host);
            let (compressed, method) = match entry.method_override {
                Some(method) => (entry.data.clone(), method),
                None => match entry.method {
                    Method::Stored => (entry.data.clone(), 0u16),
                    Method::Deflate => (deflate_data(&entry.data), 8u16),
                },
            };
            let crc = entry
                .crc_override
                .unwrap_or_else(|| crc32fast::hash(&entry.data));
            let name = entry.name.as_bytes();
            let is_dir = entry.name.ends_with('/');
            let version_made_by: u16 = match host {
                Host::Windows => 20,
                Host::Unix => (3 << 8) | 30,
            };
            let external_attr: u32 = match host {
                Host::Windows => {
                    if is_dir {
                        0x10
                    } else {
                        0
                    }
                }
                Host::Unix => {
                    let mode = entry
                        .unix_mode
                        .unwrap_or(if is_dir { 0o040755 } else { 0o100644 });
                    (mode << 16) | if is_dir { 0x10 } else { 0 }
                }
            };

            // 本地头
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&entry.flags.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0x0021u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&(entry.extra.len() as u16).to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(&entry.extra);
            out.extend_from_slice(&compressed);

            // 中央目录
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&version_made_by.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&entry.flags.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0x0021u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&(entry.extra.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&external_attr.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name);
            central.extend_from_slice(&entry.extra);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        let count = self.entries.len() as u16;
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}

// ---------------------------------------------------------------------------
// 受管包内容夹具
// ---------------------------------------------------------------------------

fn marker_json(version: &str, platform: &str, arch: &str, entrypoint: &str) -> String {
    serde_json::json!({
        "schemaVersion": 1,
        "version": version,
        "platform": platform,
        "arch": arch,
        "entrypoint": entrypoint,
        "managed": true,
    })
    .to_string()
}

fn windows_marker(version: &str) -> String {
    marker_json(version, WIN_PLATFORM, "x64", "dsh-web-launcher.exe")
}

fn macos_marker(version: &str, platform: &str) -> String {
    let arch = if platform == MAC_ARM64 {
        "arm64"
    } else {
        "x64"
    };
    marker_json(version, platform, arch, "Contents/MacOS/dsh-web-launcher")
}

fn info_plist(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key><string>dsh-web-launcher</string>
    <key>CFBundleIdentifier</key><string>com.dsh.web-launcher</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>{version}</string>
    <key>CFBundleVersion</key><string>{version}</string>
</dict>
</plist>
"#
    )
}

fn windows_entries(exe: &[u8], marker: &str) -> Vec<TestEntry> {
    vec![
        TestEntry::file("dsh-web-launcher.exe", exe),
        TestEntry::text("README.md", "windows readme\n"),
        TestEntry::text("launcher-install.json", marker),
    ]
}

fn windows_zip(entries: Vec<TestEntry>) -> Vec<u8> {
    let mut builder = ZipBuilder::new(Host::Windows);
    for entry in entries {
        builder.add(entry);
    }
    builder.build()
}

fn macos_entries(_platform: &str, version: &str, exe: &[u8], marker: &str) -> Vec<TestEntry> {
    let app = layout::MACOS_APP_BUNDLE_DIR_ENTRY;
    vec![
        TestEntry::dir(app),
        TestEntry::dir(&format!("{app}/Contents")),
        TestEntry::dir(&format!("{app}/Contents/MacOS")),
        TestEntry::dir(&format!("{app}/Contents/Resources")),
        TestEntry::file(layout::MACOS_ENTRYPOINT_ARCHIVE_PATH, exe)
            .unix_mode(0o100755)
            .deflated(),
        TestEntry::text(layout::MACOS_INFO_PLIST_ARCHIVE_PATH, &info_plist(version))
            .unix_mode(0o100644),
        TestEntry::text(layout::MACOS_PKGINFO_ARCHIVE_PATH, "APPL????").unix_mode(0o100644),
        TestEntry::file(layout::MACOS_APPICON_ARCHIVE_PATH, b"icns-data").unix_mode(0o100644),
        TestEntry::text(layout::MACOS_MARKER_ARCHIVE_PATH, marker).unix_mode(0o100644),
        TestEntry::text(layout::MACOS_README_PATH, "macos readme\n").unix_mode(0o100644),
    ]
}

fn macos_zip(entries: Vec<TestEntry>) -> Vec<u8> {
    let mut builder = ZipBuilder::new(Host::Unix);
    for entry in entries {
        builder.add(entry);
    }
    builder.build()
}

fn write_zip(dir: &TestDir, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).expect("写入 zip 夹具");
    path
}

fn expectation(platform: &str) -> InstallExpectation {
    layout::expectation_for_platform(platform, VERSION).expect("构造期望")
}

fn inspect_bytes(
    dir: &TestDir,
    name: &str,
    bytes: &[u8],
    expectation: &InstallExpectation,
) -> Result<dsh_web_launcher::update::archive::ValidatedArchive, ArchiveError> {
    let path = write_zip(dir, name, bytes);
    inspect_archive(&path, expectation)
}

fn expect_layout_error(
    dir: &TestDir,
    name: &str,
    bytes: &[u8],
    expectation: &InstallExpectation,
    needle: &str,
) {
    match inspect_bytes(dir, name, bytes, expectation) {
        Err(ArchiveError::Layout(message)) => assert!(
            message.contains(needle),
            "Layout 错误信息应包含 {needle:?}，实际：{message}"
        ),
        other => panic!("期望 Layout({needle:?})，实际：{other:?}"),
    }
}

struct RecordingVerifier {
    availability: CodesignAvailability,
    result: Result<(), String>,
    seen: std::sync::Mutex<Vec<PathBuf>>,
}

impl RecordingVerifier {
    fn available() -> Self {
        Self {
            availability: CodesignAvailability::Available,
            result: Ok(()),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            availability: CodesignAvailability::Available,
            result: Err(message.to_string()),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn with_availability(availability: CodesignAvailability) -> Self {
        Self {
            availability,
            result: Ok(()),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<PathBuf> {
        self.seen.lock().expect("锁").clone()
    }
}

impl MacosCodesignVerifier for RecordingVerifier {
    fn availability(&self) -> CodesignAvailability {
        self.availability
    }

    fn verify_app_bundle(&self, app_bundle: &Path) -> Result<(), String> {
        self.seen.lock().expect("锁").push(app_bundle.to_path_buf());
        self.result.clone()
    }
}

// ---------------------------------------------------------------------------
// 正常包解析与解包
// ---------------------------------------------------------------------------

#[test]
fn windows_package_inspect_and_extract_succeeds() {
    let dir = TestDir::new("cr16-win-ok");
    let exe = b"MZ-fake-windows-launcher-payload";
    let marker = windows_marker(VERSION);
    let mut entries = windows_entries(exe, &marker);
    // README 使用 deflate 覆盖压缩分支
    entries[1] = entries[1].clone().deflated();
    let bytes = windows_zip(entries);
    let path = write_zip(&dir, "windows.zip", &bytes);
    let exp = expectation(WIN_PLATFORM);

    let archive = inspect_archive(&path, &exp).expect("inspect windows");
    assert_eq!(archive.marker.schema_version, 1);
    assert_eq!(archive.marker.version, VERSION);
    assert_eq!(archive.marker.platform, WIN_PLATFORM);
    assert_eq!(archive.marker.arch, "x64");
    assert_eq!(archive.marker.entrypoint, "dsh-web-launcher.exe");
    assert!(archive.marker.managed);
    assert_eq!(archive.entries.len(), 3);
    let exe_entry = archive
        .entries
        .iter()
        .find(|entry| entry.path == "dsh-web-launcher.exe")
        .expect("exe 条目");
    assert_eq!(exe_entry.kind, ArchiveEntryKind::File);
    assert_eq!(exe_entry.method, 0);
    assert_eq!(exe_entry.uncompressed_size, exe.len() as u64);
    assert_eq!(exe_entry.sha256.len(), 64);
    assert_eq!(archive.info_plist_version, None);
    assert_eq!(archive.archive_sha256.len(), 64);
    assert_eq!(
        archive.total_uncompressed_bytes,
        archive
            .entries
            .iter()
            .map(|entry| entry.uncompressed_size)
            .sum::<u64>()
    );

    let dest = dir.join("extract-windows");
    let extracted = extract_validated(&path, &exp, &dest).expect("extract windows");
    assert_eq!(extracted.codesign, CodesignCheck::NotApplicable);
    assert_eq!(fs::read(dest.join("dsh-web-launcher.exe")).unwrap(), exe);
    assert_eq!(
        fs::read_to_string(dest.join("README.md")).unwrap(),
        "windows readme\n"
    );
    assert_eq!(
        fs::read_to_string(dest.join("launcher-install.json")).unwrap(),
        marker
    );
    assert_eq!(extracted.archive, archive);
}

#[test]
fn macos_packages_inspect_and_extract_with_injected_codesign() {
    for (platform, arch) in [(MAC_X64, "x64"), (MAC_ARM64, "arm64")] {
        let dir = TestDir::new("cr16-macos-ok");
        let exe = format!("#!/bin/sh\necho {arch}\n");
        let marker = macos_marker(VERSION, platform);
        let entries = macos_entries(platform, VERSION, exe.as_bytes(), &marker);
        let path = write_zip(&dir, "macos.zip", &macos_zip(entries));
        let exp = expectation(platform);
        assert_eq!(exp.arch, arch);

        let archive = inspect_archive(&path, &exp).expect("inspect macos");
        assert_eq!(archive.marker.arch, arch);
        assert_eq!(archive.marker.platform, platform);
        assert_eq!(archive.marker.entrypoint, "Contents/MacOS/dsh-web-launcher");
        assert_eq!(archive.info_plist_version.as_deref(), Some(VERSION));
        assert!(
            archive
                .entries
                .iter()
                .any(|entry| entry.path == layout::MACOS_MARKER_ARCHIVE_PATH
                    && entry.unix_mode == Some(0o100644))
        );

        let verifier = RecordingVerifier::available();
        let dest = dir.join("extract-macos");
        let extracted =
            extract_validated_with(&path, &exp, &dest, &ArchiveLimits::default(), &verifier)
                .expect("extract macos");
        assert_eq!(extracted.codesign, CodesignCheck::VerifiedSelfConsistent);
        let seen = verifier.calls();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0], dest.join("DSH Web Launcher.app"));
        assert!(seen[0].join("Contents/Info.plist").is_file());
        assert!(
            seen[0]
                .join("Contents/Resources/launcher-install.json")
                .is_file()
        );

        let extracted_exe = dest.join("DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher");
        assert_eq!(fs::read(&extracted_exe).unwrap(), exe.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&extracted_exe).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "入口应保留可执行权限: {mode:o}");
        }
        assert_eq!(
            fs::read_to_string(dest.join("README.md")).unwrap(),
            "macos readme\n"
        );
        assert_eq!(
            fs::read_to_string(dest.join("DSH Web Launcher.app/Contents/Info.plist")).unwrap(),
            info_plist(VERSION)
        );
    }
}

#[test]
fn macos_codesign_unavailable_is_skipped() {
    let dir = TestDir::new("cr16-macos-skip");
    let entries = macos_entries(
        MAC_ARM64,
        VERSION,
        b"#!/bin/sh\nexit 0\n",
        &macos_marker(VERSION, MAC_ARM64),
    );
    let path = write_zip(&dir, "macos.zip", &macos_zip(entries));
    let exp = expectation(MAC_ARM64);
    for (index, (availability, expected)) in [
        (
            CodesignAvailability::NotMacOs,
            CodesignCheck::SkippedNotMacOs,
        ),
        (
            CodesignAvailability::BinaryMissing,
            CodesignCheck::SkippedUnavailable,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let verifier = RecordingVerifier::with_availability(availability);
        let dest = dir.join(&format!("extract-skip-{index}"));
        let extracted =
            extract_validated_with(&path, &exp, &dest, &ArchiveLimits::default(), &verifier)
                .expect("extract");
        assert_eq!(extracted.codesign, expected);
        assert!(verifier.calls().is_empty(), "不可用时不应调用 verify");
    }
}

#[test]
fn macos_codesign_verification_failure_is_reported() {
    let dir = TestDir::new("cr16-macos-signfail");
    let entries = macos_entries(
        MAC_X64,
        VERSION,
        b"#!/bin/sh\nexit 0\n",
        &macos_marker(VERSION, MAC_X64),
    );
    let path = write_zip(&dir, "macos.zip", &macos_zip(entries));
    let exp = expectation(MAC_X64);
    let verifier = RecordingVerifier::failing("签名结构与包内资源不一致");
    let dest = dir.join("extract-signfail");
    match extract_validated_with(&path, &exp, &dest, &ArchiveLimits::default(), &verifier) {
        Err(ArchiveError::Codesign(message)) => {
            assert!(message.contains("签名结构与包内资源不一致"), "{message}");
        }
        other => panic!("期望 Codesign 错误，实际：{other:?}"),
    }
    assert_eq!(verifier.calls().len(), 1);
}

fn collect_dir_entries(root: &Path, prefix: &str, entries: &mut Vec<TestEntry>) {
    let mut children: Vec<_> = fs::read_dir(root)
        .expect("读取目录")
        .map(|entry| entry.expect("目录项"))
        .collect();
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let name = child.file_name().to_string_lossy().into_owned();
        let rel = format!("{prefix}/{name}");
        let metadata = fs::metadata(child.path()).expect("元数据");
        if metadata.is_dir() {
            let mut dir_entry = TestEntry::dir(&rel);
            dir_entry.unix_mode = Some(0o040755);
            dir_entry.host = Some(Host::Unix);
            entries.push(dir_entry);
            collect_dir_entries(&child.path(), &rel, entries);
        } else if metadata.is_file() {
            let data = fs::read(child.path()).expect("读取文件");
            entries.push(TestEntry::file(&rel, &data).unix_mode(metadata_mode(&metadata)));
        }
    }
}

#[cfg(unix)]
fn metadata_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    metadata.mode()
}

#[cfg(not(unix))]
fn metadata_mode(_metadata: &fs::Metadata) -> u32 {
    0o100644
}

#[cfg(target_os = "macos")]
#[test]
fn macos_real_adhoc_signed_app_verifies_with_system_codesign() {
    use std::os::unix::fs::PermissionsExt;
    if !Path::new("/usr/bin/codesign").is_file() {
        eprintln!("跳过：/usr/bin/codesign 不存在");
        return;
    }
    let dir = TestDir::new("cr16-macos-adhoc");
    let app = dir.join(layout::MACOS_APP_BUNDLE_DIR_ENTRY);
    let contents = app.join("Contents");
    fs::create_dir_all(contents.join("MacOS")).unwrap();
    fs::create_dir_all(contents.join("Resources")).unwrap();
    let exe_path = contents.join("MacOS/dsh-web-launcher");
    fs::write(&exe_path, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(contents.join("Info.plist"), info_plist(VERSION)).unwrap();
    fs::write(contents.join("PkgInfo"), "APPL????").unwrap();
    fs::write(contents.join("Resources/AppIcon.icns"), b"icns-data").unwrap();
    fs::write(
        contents.join("Resources/launcher-install.json"),
        macos_marker(VERSION, layout_host_platform()),
    )
    .unwrap();

    let status = std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&app)
        .status()
        .expect("执行 codesign");
    assert!(status.success(), "ad-hoc codesign 失败");

    let mut entries = vec![TestEntry::dir(layout::MACOS_APP_BUNDLE_DIR_ENTRY)];
    collect_dir_entries(&app, layout::MACOS_APP_BUNDLE_DIR_ENTRY, &mut entries);
    entries.push(TestEntry::text(layout::MACOS_README_PATH, "macos readme\n").unix_mode(0o100644));
    let path = write_zip(&dir, "adhoc.zip", &macos_zip(entries));
    let exp = layout::expectation_for_host(VERSION).expect("主机期望");
    let dest = dir.join("extract-adhoc");
    let extracted = extract_validated(&path, &exp, &dest).expect("系统 codesign 验证");
    assert_eq!(extracted.codesign, CodesignCheck::VerifiedSelfConsistent);
    assert_eq!(
        extracted.archive.info_plist_version.as_deref(),
        Some(VERSION)
    );
}

#[cfg(target_os = "macos")]
fn layout_host_platform() -> &'static str {
    if std::env::consts::ARCH == "aarch64" {
        MAC_ARM64
    } else {
        MAC_X64
    }
}

// ---------------------------------------------------------------------------
// marker / 布局 / 版本 / 平台 / 架构 / entrypoint 校验
// ---------------------------------------------------------------------------

#[test]
fn marker_mismatches_are_rejected() {
    let dir = TestDir::new("cr16-marker-bad");
    let exp = expectation(WIN_PLATFORM);
    let exe = b"MZ-exe";
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "wrong-version",
            marker_json("9.9.9", WIN_PLATFORM, "x64", "dsh-web-launcher.exe"),
            "version",
        ),
        (
            "wrong-platform",
            marker_json(VERSION, MAC_X64, "x64", "dsh-web-launcher.exe"),
            "platform",
        ),
        (
            "wrong-arch",
            marker_json(VERSION, WIN_PLATFORM, "arm64", "dsh-web-launcher.exe"),
            "arch",
        ),
        (
            "wrong-entrypoint",
            marker_json(VERSION, WIN_PLATFORM, "x64", "other.exe"),
            "entrypoint",
        ),
    ];
    for (name, marker, needle) in cases {
        let bytes = windows_zip(windows_entries(exe, &marker));
        expect_layout_error(&dir, &format!("{name}.zip"), &bytes, &exp, needle);
    }

    // schemaVersion 不支持
    let mut value: serde_json::Value = serde_json::from_str(&windows_marker(VERSION)).unwrap();
    value["schemaVersion"] = serde_json::json!(2);
    let bytes = windows_zip(windows_entries(exe, &value.to_string()));
    expect_layout_error(&dir, "schema.zip", &bytes, &exp, "schemaVersion");

    // managed 必须为 true
    let mut value: serde_json::Value = serde_json::from_str(&windows_marker(VERSION)).unwrap();
    value["managed"] = serde_json::json!(false);
    let bytes = windows_zip(windows_entries(exe, &value.to_string()));
    expect_layout_error(&dir, "managed.zip", &bytes, &exp, "managed");

    // 非法 JSON
    let bytes = windows_zip(windows_entries(exe, "not-json"));
    expect_layout_error(&dir, "badjson.zip", &bytes, &exp, "JSON");

    // 缺字段
    let mut value: serde_json::Value = serde_json::from_str(&windows_marker(VERSION)).unwrap();
    value.as_object_mut().unwrap().remove("entrypoint");
    let bytes = windows_zip(windows_entries(exe, &value.to_string()));
    expect_layout_error(&dir, "missingfield.zip", &bytes, &exp, "JSON");
}

#[test]
fn marker_missing_is_rejected() {
    let dir = TestDir::new("cr16-marker-missing");
    let exp = expectation(WIN_PLATFORM);
    let entries = vec![
        TestEntry::file("dsh-web-launcher.exe", b"MZ-exe"),
        TestEntry::text("README.md", "readme"),
    ];
    let bytes = windows_zip(entries);
    expect_layout_error(
        &dir,
        "win-missing.zip",
        &bytes,
        &exp,
        "launcher-install.json",
    );

    let exp = expectation(MAC_X64);
    let entries: Vec<TestEntry> = macos_entries(
        MAC_X64,
        VERSION,
        b"#!/bin/sh\nexit 0\n",
        &macos_marker(VERSION, MAC_X64),
    )
    .into_iter()
    .filter(|entry| entry.name != layout::MACOS_MARKER_ARCHIVE_PATH)
    .collect();
    let bytes = macos_zip(entries);
    expect_layout_error(
        &dir,
        "mac-missing.zip",
        &bytes,
        &exp,
        "launcher-install.json",
    );
}

#[test]
fn macos_info_plist_version_rules() {
    let dir = TestDir::new("cr16-plist");
    let exp = expectation(MAC_X64);
    let marker = macos_marker(VERSION, MAC_X64);
    let exe = b"#!/bin/sh\nexit 0\n";

    // Info.plist 版本与期望不一致
    let entries = macos_entries(MAC_X64, "9.9.9", exe, &marker);
    let bytes = macos_zip(entries);
    expect_layout_error(&dir, "plist-wrong.zip", &bytes, &exp, "Info.plist");

    // 无可识别的版本键：可解析语义不适用，允许（info_plist_version = None）
    let mut entries = macos_entries(MAC_X64, VERSION, exe, &marker);
    let plist_index = entries
        .iter()
        .position(|entry| entry.name == layout::MACOS_INFO_PLIST_ARCHIVE_PATH)
        .expect("plist 条目");
    entries[plist_index] = TestEntry::text(
        layout::MACOS_INFO_PLIST_ARCHIVE_PATH,
        "<plist><dict><key>CFBundleExecutable</key><string>dsh-web-launcher</string></dict></plist>",
    )
    .unix_mode(0o100644);
    let archive = inspect_bytes(&dir, "plist-nokeys.zip", &macos_zip(entries), &exp)
        .expect("无可解析版本键应允许");
    assert_eq!(archive.info_plist_version, None);
}

#[test]
fn unexpected_top_level_and_disallowed_entries_are_rejected() {
    let dir = TestDir::new("cr16-layout-extra");
    let exp = expectation(WIN_PLATFORM);
    let mut entries = windows_entries(b"MZ-exe", &windows_marker(VERSION));
    entries.push(TestEntry::text("notes.txt", "unexpected"));
    let bytes = windows_zip(entries);
    expect_layout_error(&dir, "win-extra.zip", &bytes, &exp, "允许的条目");

    let exp = expectation(MAC_ARM64);
    let mut entries = macos_entries(
        MAC_ARM64,
        VERSION,
        b"#!/bin/sh\nexit 0\n",
        &macos_marker(VERSION, MAC_ARM64),
    );
    entries.push(TestEntry::text("extra.txt", "unexpected").unix_mode(0o100644));
    let bytes = macos_zip(entries);
    expect_layout_error(&dir, "mac-extra.zip", &bytes, &exp, "意外顶层");

    // macOS 顶层 .app 必须是目录（不含子条目，避免先触发路径冲突）
    let entries: Vec<TestEntry> = vec![
        TestEntry::file(layout::MACOS_APP_BUNDLE_DIR_ENTRY, b"not-a-directory").unix_mode(0o100644),
        TestEntry::text(layout::MACOS_README_PATH, "macos readme\n").unix_mode(0o100644),
    ];
    let bytes = macos_zip(entries);
    expect_layout_error(&dir, "mac-appfile.zip", &bytes, &exp, "必须是目录");

    // macOS 缺少必需文件（PkgInfo）
    let entries: Vec<TestEntry> = macos_entries(
        MAC_ARM64,
        VERSION,
        b"#!/bin/sh\nexit 0\n",
        &macos_marker(VERSION, MAC_ARM64),
    )
    .into_iter()
    .filter(|entry| entry.name != layout::MACOS_PKGINFO_ARCHIVE_PATH)
    .collect();
    let bytes = macos_zip(entries);
    expect_layout_error(&dir, "mac-no-pkginfo.zip", &bytes, &exp, "PkgInfo");
}

// ---------------------------------------------------------------------------
// 路径安全 / 符号链接 / 特殊文件 / 重复条目
// ---------------------------------------------------------------------------

#[test]
fn unsafe_paths_are_rejected() {
    let dir = TestDir::new("cr16-unsafe-path");
    let exp = expectation(WIN_PLATFORM);
    let exe = b"MZ-exe";
    let marker = windows_marker(VERSION);
    let raw_names: Vec<&str> = vec![
        "../evil.txt",
        "sub/../../evil.txt",
        "/etc/passwd",
        "C:evil.txt",
        "C:/evil.txt",
        "dir\\evil.txt",
        "DSH Web Launcher.app/Contents/./x",
        "a//b.txt",
        "README.md ",
        "CON",
        "nul.txt",
        "trailing./file.txt",
    ];
    for (index, raw) in raw_names.iter().enumerate() {
        let mut entries = windows_entries(exe, &marker);
        entries.push(TestEntry::text(raw, "evil"));
        let bytes = windows_zip(entries);
        match inspect_bytes(&dir, &format!("unsafe-{index}.zip"), &bytes, &exp) {
            Err(ArchiveError::UnsafePath { path, .. }) => {
                assert_eq!(path, *raw, "UnsafePath 应报告原始条目名");
            }
            other => panic!("期望 UnsafePath({raw:?})，实际：{other:?}"),
        }
    }
}

#[test]
fn special_files_are_rejected() {
    let dir = TestDir::new("cr16-special");
    let exp = expectation(MAC_X64);
    let exe = b"#!/bin/sh\nexit 0\n";
    let marker = macos_marker(VERSION, MAC_X64);
    for (mode, name) in [
        (0o020644u32, "char-device"),
        (0o010644, "fifo"),
        (0o140644, "socket"),
    ] {
        let mut entries = macos_entries(MAC_X64, VERSION, exe, &marker);
        entries.push(
            TestEntry::file(
                &format!("DSH Web Launcher.app/Contents/Resources/{name}"),
                b"x",
            )
            .unix_mode(mode),
        );
        match inspect_bytes(&dir, &format!("{name}.zip"), &macos_zip(entries), &exp) {
            Err(ArchiveError::UnsupportedEntryKind { path, mode: actual }) => {
                assert!(path.contains(name), "{path}");
                assert_eq!(actual, mode, "UnsupportedEntryKind 原样报告 unix_mode");
            }
            other => panic!("期望 UnsupportedEntryKind({name})，实际：{other:?}"),
        }
    }
}

#[test]
fn duplicate_entries_and_path_conflicts_are_rejected() {
    let dir = TestDir::new("cr16-dups");
    let exp = expectation(WIN_PLATFORM);
    let exe = b"MZ-exe";
    let marker = windows_marker(VERSION);

    // 完全重复
    let mut entries = windows_entries(exe, &marker);
    entries.push(TestEntry::text("README.md", "dup"));
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "dup-exact.zip", &bytes, &exp) {
        Err(ArchiveError::DuplicateEntry { path }) => assert_eq!(path, "README.md"),
        other => panic!("期望 DuplicateEntry，实际：{other:?}"),
    }

    // 仅大小写不同的重复
    let mut entries = windows_entries(exe, &marker);
    entries.push(TestEntry::text("readme.md", "dup"));
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "dup-case.zip", &bytes, &exp) {
        Err(ArchiveError::DuplicateEntry { .. }) => {}
        other => panic!("期望 DuplicateEntry(case)，实际：{other:?}"),
    }

    // 文件作为另一条目的父目录
    let mut entries = windows_entries(exe, &marker);
    entries.push(TestEntry::text("notes.txt", "file"));
    entries.push(TestEntry::text("notes.txt/child.txt", "child"));
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "conflict.zip", &bytes, &exp) {
        Err(ArchiveError::PathConflict { path, other }) => {
            assert_eq!(path, "notes.txt");
            assert_eq!(other, "notes.txt/child.txt");
        }
        other => panic!("期望 PathConflict，实际：{other:?}"),
    }
}

#[test]
fn symlink_escapes_are_rejected() {
    let dir = TestDir::new("cr16-symlink-escape");
    let exp = expectation(MAC_X64);
    let exe = b"#!/bin/sh\nexit 0\n";
    let marker = macos_marker(VERSION, MAC_X64);
    let link_name = "DSH Web Launcher.app/Contents/MacOS/link";
    let resolved_missing = "DSH Web Launcher.app/Contents/MacOS/missing.txt";
    let targets: Vec<(&str, &str, &str)> = vec![
        (
            "../../../../etc/passwd",
            "逃逸归档根",
            "../../../../etc/passwd",
        ),
        ("/etc/passwd", "绝对路径", "/etc/passwd"),
        ("missing.txt", "不在归档内", resolved_missing),
        ("..\\..\\outside.txt", "反斜杠", "..\\..\\outside.txt"),
        ("../../../..", "逃逸归档根", "../../../.."),
    ];
    for (index, (target, needle, reported)) in targets.iter().enumerate() {
        let mut entries = macos_entries(MAC_X64, VERSION, exe, &marker);
        entries.push(TestEntry::file(link_name, target.as_bytes()).unix_mode(0o120777));
        match inspect_bytes(
            &dir,
            &format!("escape-{index}.zip"),
            &macos_zip(entries),
            &exp,
        ) {
            Err(ArchiveError::SymlinkEscape {
                path,
                target: actual,
                reason,
            }) => {
                assert_eq!(path, link_name);
                assert_eq!(
                    actual, *reported,
                    "SymlinkEscape.target 为解析后的路径或原始逃逸目标"
                );
                assert!(
                    reason.contains(needle),
                    "reason {reason:?} 应包含 {needle:?}"
                );
            }
            other => panic!("期望 SymlinkEscape({target:?})，实际：{other:?}"),
        }
    }

    // 必需文件不能是符号链接（即便指向归档内文件）
    let mut entries: Vec<TestEntry> = macos_entries(MAC_X64, VERSION, exe, &marker)
        .into_iter()
        .filter(|entry| entry.name != layout::MACOS_README_PATH)
        .collect();
    entries.push(
        TestEntry::file(
            layout::MACOS_README_PATH,
            layout::MACOS_MARKER_ARCHIVE_PATH.as_bytes(),
        )
        .unix_mode(0o120777),
    );
    match inspect_bytes(&dir, "required-symlink.zip", &macos_zip(entries), &exp) {
        Err(ArchiveError::Layout(message)) => {
            assert!(
                message.contains("普通文件") || message.contains("符号链接"),
                "必需条目为符号链接应被拒绝，实际：{message}"
            )
        }
        other => panic!("期望 Layout(符号链接)，实际：{other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn internal_symlink_is_allowed_and_extracted_inside_package() {
    let dir = TestDir::new("cr16-symlink-ok");
    let exp = expectation(MAC_ARM64);
    let exe = b"#!/bin/sh\nexit 0\n";
    let marker = macos_marker(VERSION, MAC_ARM64);
    let mut entries = macos_entries(MAC_ARM64, VERSION, exe, &marker);
    entries.push(
        TestEntry::file(
            layout::MACOS_CODE_RESOURCES_ARCHIVE_PATH,
            b"../Resources/launcher-install.json",
        )
        .unix_mode(0o120777),
    );
    let path = write_zip(&dir, "internal-link.zip", &macos_zip(entries));
    let verifier = RecordingVerifier::available();
    let dest = dir.join("extract-link");
    let extracted =
        extract_validated_with(&path, &exp, &dest, &ArchiveLimits::default(), &verifier)
            .expect("包内符号链接应被允许解包");
    assert_eq!(extracted.codesign, CodesignCheck::VerifiedSelfConsistent);
    let link = dest.join(layout::MACOS_CODE_RESOURCES_ARCHIVE_PATH);
    let target = fs::read_link(&link).expect("读取符号链接");
    assert_eq!(target, PathBuf::from("../Resources/launcher-install.json"));
    assert_eq!(fs::read_to_string(&link).unwrap(), marker);
    // 解包结果全部位于目标目录内
    let canonical_dest = fs::canonicalize(&dest).unwrap();
    let canonical_app = fs::canonicalize(dest.join(layout::MACOS_APP_BUNDLE_DIR_ENTRY)).unwrap();
    assert!(canonical_app.starts_with(&canonical_dest));
}

// ---------------------------------------------------------------------------
// 损坏 / 格式拒绝
// ---------------------------------------------------------------------------

#[test]
fn corrupt_and_unsupported_archives_are_rejected() {
    let dir = TestDir::new("cr16-corrupt");
    let exp = expectation(WIN_PLATFORM);
    let exe = b"MZ-exe";
    let marker = windows_marker(VERSION);

    // CRC 不符
    let mut entries = windows_entries(exe, &marker);
    entries[1] = entries[1].clone().crc_override(0xdead_beef);
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "crc.zip", &bytes, &exp) {
        Err(ArchiveError::CrcMismatch { path, expected, .. }) => {
            assert_eq!(path, "README.md");
            assert_eq!(expected, 0xdead_beef);
        }
        other => panic!("期望 CrcMismatch，实际：{other:?}"),
    }

    // 非 ZIP
    let text = b"this is definitely not a zip archive";
    match inspect_bytes(&dir, "notzip.bin", text, &exp) {
        Err(ArchiveError::NotZip(_)) => {}
        other => panic!("期望 NotZip，实际：{other:?}"),
    }
    match inspect_bytes(&dir, "tiny.bin", b"hi", &exp) {
        Err(ArchiveError::NotZip(_)) => {}
        other => panic!("期望 NotZip(tiny)，实际：{other:?}"),
    }

    // 截断（去掉尾部）
    let good = windows_zip(windows_entries(exe, &marker));
    assert!(matches!(
        inspect_bytes(&dir, "truncated.zip", &good[..good.len() - 5], &exp),
        Err(ArchiveError::NotZip(_))
            | Err(ArchiveError::Truncated(_))
            | Err(ArchiveError::Malformed(_))
    ));

    // 中央目录签名损坏
    let mut corrupted = good.clone();
    let eocd = corrupted.len() - 22;
    let cd_offset =
        u32::from_le_bytes(corrupted[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    corrupted[cd_offset] ^= 0xFF;
    match inspect_bytes(&dir, "corrupt-cd.zip", &corrupted, &exp) {
        Err(ArchiveError::Malformed(_)) => {}
        other => panic!("期望 Malformed(中央目录)，实际：{other:?}"),
    }

    // 加密标志
    let mut entries = windows_entries(exe, &marker);
    entries[1] = entries[1].clone().flags(0x0001);
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "encrypted.zip", &bytes, &exp) {
        Err(ArchiveError::EncryptedEntry { path }) => assert_eq!(path, "README.md"),
        other => panic!("期望 EncryptedEntry，实际：{other:?}"),
    }
    let mut entries = windows_entries(exe, &marker);
    entries[1] = entries[1].clone().flags(0x0040);
    let bytes = windows_zip(entries);
    assert!(matches!(
        inspect_bytes(&dir, "encrypted-strong.zip", &bytes, &exp),
        Err(ArchiveError::EncryptedEntry { .. })
    ));

    // 不支持的压缩方式（bzip2=12）
    let mut entries = windows_entries(exe, &marker);
    entries[1] = entries[1].clone().method_override(12);
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "method.zip", &bytes, &exp) {
        Err(ArchiveError::UnsupportedCompression { path, method }) => {
            assert_eq!(path, "README.md");
            assert_eq!(method, 12);
        }
        other => panic!("期望 UnsupportedCompression，实际：{other:?}"),
    }

    // ZIP64 extra 字段
    let mut entries = windows_entries(exe, &marker);
    entries[1] = entries[1].clone().extra(&[0x01, 0x00, 0x00, 0x00]);
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "zip64.zip", &bytes, &exp) {
        Err(ArchiveError::Zip64Unsupported(_)) => {}
        other => panic!("期望 Zip64Unsupported，实际：{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 炸弹 / 有界限制
// ---------------------------------------------------------------------------

#[test]
fn archive_bombs_are_rejected() {
    let dir = TestDir::new("cr16-bombs");
    let exp = expectation(WIN_PLATFORM);
    let marker = windows_marker(VERSION);
    let exe = vec![b'A'; 400];

    // 条目数上限
    let bytes = windows_zip(windows_entries(&exe, &marker));
    let limits = ArchiveLimits {
        max_entries: 2,
        ..Default::default()
    };
    let path = write_zip(&dir, "entries.zip", &bytes);
    assert!(matches!(
        inspect_archive_with(&path, &exp, &limits),
        Err(ArchiveError::EntryCountExceeded { count: 3, limit: 2 })
    ));

    // 单条目解压大小上限
    let limits = ArchiveLimits {
        max_entry_uncompressed_bytes: 100,
        ..Default::default()
    };
    let path = write_zip(&dir, "entry-size.zip", &bytes);
    assert!(matches!(
        inspect_archive_with(&path, &exp, &limits),
        Err(ArchiveError::EntryTooLarge { limit: 100, .. })
    ));

    // 总解压大小上限
    let limits = ArchiveLimits {
        max_total_uncompressed_bytes: exe.len() as u64 + 10,
        ..Default::default()
    };
    let path = write_zip(&dir, "total-size.zip", &bytes);
    assert!(matches!(
        inspect_archive_with(&path, &exp, &limits),
        Err(ArchiveError::TotalUncompressedTooLarge { .. })
    ));

    // 压缩比上限（默认 100）：高度可压缩数据
    let big_exe = vec![b'A'; 20_000];
    let mut entries = windows_entries(&big_exe, &marker);
    entries[0] = entries[0].clone().deflated();
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "ratio.zip", &bytes, &exp) {
        Err(ArchiveError::CompressionRatioExceeded { path, ratio, limit }) => {
            assert_eq!(path, "dsh-web-launcher.exe");
            assert!(ratio > 100, "{ratio}");
            assert_eq!(limit, 100);
        }
        other => panic!("期望 CompressionRatioExceeded，实际：{other:?}"),
    }

    // 默认条目上限（513 个条目）
    let mut entries = Vec::new();
    for index in 0..=MAX_ARCHIVE_ENTRIES {
        entries.push(TestEntry::text(&format!("file-{index}.txt"), "x"));
    }
    let bytes = windows_zip(entries);
    match inspect_bytes(&dir, "default-entries.zip", &bytes, &exp) {
        Err(ArchiveError::EntryCountExceeded { count, limit }) => {
            assert_eq!(count, MAX_ARCHIVE_ENTRIES + 1);
            assert_eq!(limit, MAX_ARCHIVE_ENTRIES);
        }
        other => panic!("期望 EntryCountExceeded(默认)，实际：{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 解包目标目录
// ---------------------------------------------------------------------------

#[test]
fn extract_destination_must_be_empty_directory() {
    let dir = TestDir::new("cr16-dest");
    let exp = expectation(WIN_PLATFORM);
    let bytes = windows_zip(windows_entries(b"MZ-exe", &windows_marker(VERSION)));
    let path = write_zip(&dir, "win.zip", &bytes);

    let non_empty = dir.join("nonempty");
    fs::create_dir_all(&non_empty).unwrap();
    fs::write(non_empty.join("existing.txt"), "x").unwrap();
    assert!(matches!(
        extract_validated(&path, &exp, &non_empty),
        Err(ArchiveError::ExtractDestination(_))
    ));

    let file_dest = dir.join("file-as-dest");
    fs::write(&file_dest, "x").unwrap();
    assert!(matches!(
        extract_validated(&path, &exp, &file_dest),
        Err(ArchiveError::ExtractDestination(_))
    ));

    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let extracted = extract_validated(&path, &exp, &empty).expect("空目录应可解包");
    assert_eq!(extracted.destination, empty);
    assert!(empty.join("dsh-web-launcher.exe").is_file());
}
