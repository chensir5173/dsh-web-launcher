//! CR-08：固定仓库 Release 读取、SemVer 判定与候选/下载目标契约。
//!
//! 测试用可注入 HttpTransport，不访问真实网络。

use dsh_web_launcher::update::model::CheckOutcome;
use dsh_web_launcher::update::release::{
    Discovery, DownloadTarget, MANIFEST_ASSET_NAME, RELEASES_PAGE_SIZE, ReleaseClient,
    canonical_asset_url, release_page_url, releases_page_url,
};
use dsh_web_launcher::update::semver::SemVer;
use dsh_web_launcher::update::transport::{
    HttpFuture, HttpReply, HttpRequest, HttpTransport, ReqwestTransport,
};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct FakeState {
    routes: HashMap<String, Vec<HttpReply>>,
    cursors: HashMap<String, usize>,
    requests: Vec<HttpRequest>,
}

struct FakeTransport {
    state: Mutex<FakeState>,
}

impl FakeTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState::default()),
        })
    }

    /// 设置某 URL 的响应脚本（单条即重复使用）；重置该 URL 的读取游标。
    fn set_route(&self, url: impl Into<String>, replies: Vec<HttpReply>) {
        let url = url.into();
        assert!(
            !replies.is_empty(),
            "fake route needs at least one reply: {url}"
        );
        let mut state = self.state.lock().unwrap();
        state.routes.insert(url.clone(), replies);
        state.cursors.insert(url, 0);
    }

    fn route(&self, url: impl Into<String>, reply: HttpReply) {
        self.set_route(url, vec![reply]);
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    fn requested_urls(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|request| request.url)
            .collect()
    }
}

impl HttpTransport for FakeTransport {
    fn get(&self, request: HttpRequest) -> HttpFuture<'_> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.requests.push(request.clone());
            let reply = {
                let replies = state
                    .routes
                    .get(&request.url)
                    .ok_or_else(|| format!("fake transport: 未配置 URL {}", request.url))?;
                let cursor = state.cursors.get(&request.url).copied().unwrap_or(0);
                let index = cursor.min(replies.len().saturating_sub(1));
                replies[index].clone()
            };
            let current_cursor = state.cursors.get(&request.url).copied().unwrap_or(0);
            let route_len = state.routes.get(&request.url).map(|r| r.len()).unwrap_or(0);
            if current_cursor + 1 < route_len {
                state
                    .cursors
                    .insert(request.url.clone(), current_cursor + 1);
            }
            // 与真实 HTTP 缓存语义一致：200 的当前 ETag 与 If-None-Match 相同则返回 304。
            if reply.status == 200
                && let (Some(if_none_match), Some(etag)) =
                    (request.if_none_match.as_deref(), reply.etag.as_deref())
                && if_none_match == etag
            {
                return Ok(HttpReply {
                    status: 304,
                    etag: reply.etag,
                    link: reply.link,
                    rate_limit_remaining: reply.rate_limit_remaining,
                    retry_after: reply.retry_after,
                    body: Vec::new(),
                });
            }
            Ok(reply)
        })
    }
}

fn sha(character: char) -> String {
    std::iter::repeat_n(character, 64).collect()
}

fn json_reply(value: &Value) -> HttpReply {
    HttpReply {
        status: 200,
        body: serde_json::to_vec(value).unwrap(),
        ..HttpReply::default()
    }
}

fn list_reply(releases: &[Value]) -> HttpReply {
    json_reply(&Value::Array(releases.to_vec()))
}

fn manifest_value(version: &str, packages: &[(&str, u64)]) -> Value {
    let mut map = serde_json::Map::new();
    for (platform, size) in packages {
        map.insert(
            (*platform).to_string(),
            json!({
                "file": format!("dsh-web-launcher-{version}-{platform}.zip"),
                "size": size,
                "sha256": sha('a'),
            }),
        );
    }
    json!({
        "schemaVersion": 1,
        "version": version,
        "tag": format!("v{version}"),
        "packages": Value::Object(map),
    })
}

fn release_value(
    id: u64,
    tag: &str,
    published_at: &str,
    draft: bool,
    prerelease: bool,
    notes: &str,
    assets: &[(&str, u64)],
) -> Value {
    let assets: Vec<Value> = assets
        .iter()
        .enumerate()
        .map(|(index, (name, size))| {
            json!({
                "id": id * 100 + index as u64 + 1,
                "name": name,
                "size": size,
                // 恶意/错误的下载地址必须始终被忽略。
                "browser_download_url": format!("https://evil.invalid/{name}"),
            })
        })
        .collect();
    json!({
        "id": id,
        "tag_name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "published_at": published_at,
        "body": notes,
        "assets": assets,
    })
}

/// 给某个版本登记有效的清单响应和对应资产，返回可直接放入 Release 列表的对象。
fn add_candidate(
    fake: &FakeTransport,
    id: u64,
    version: &str,
    platforms: &[(&str, u64)],
    notes: &str,
    published_at: &str,
) -> Value {
    let tag = format!("v{version}");
    let manifest = manifest_value(version, platforms);
    let manifest_len = serde_json::to_vec(&manifest).unwrap().len() as u64;
    let manifest_url = canonical_asset_url(&tag, MANIFEST_ASSET_NAME).unwrap();
    fake.route(manifest_url, json_reply(&manifest));
    let mut assets: Vec<(String, u64)> = vec![(MANIFEST_ASSET_NAME.to_string(), manifest_len)];
    for (platform, size) in platforms {
        assets.push((format!("dsh-web-launcher-{version}-{platform}.zip"), *size));
    }
    let borrowed: Vec<(&str, u64)> = assets.iter().map(|(n, s)| (n.as_str(), *s)).collect();
    release_value(id, &tag, published_at, false, false, notes, &borrowed)
}

fn failure(discovery: &Discovery) -> String {
    match &discovery.outcome {
        CheckOutcome::Failed { message } => message.clone(),
        other => panic!("expected Failed, got {other:?}"),
    }
}

fn client(fake: &Arc<FakeTransport>) -> ReleaseClient {
    ReleaseClient::new(fake.clone())
}

#[test]
fn semver_precedence_matches_spec_and_strict_release_tags() {
    let ordered = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
    ];
    let parsed: Vec<SemVer> = ordered.iter().map(|v| SemVer::parse(v).unwrap()).collect();
    for window in parsed.windows(2) {
        assert_eq!(
            window[0].precedence(&window[1]),
            Ordering::Less,
            "{:?} < {:?}",
            window[0],
            window[1]
        );
    }
    assert_eq!(
        SemVer::parse("1.0.0+build.1")
            .unwrap()
            .precedence(&SemVer::parse("1.0.0+other").unwrap()),
        Ordering::Equal
    );
    assert_ne!(
        SemVer::parse("1.0.0+build.1").unwrap(),
        SemVer::parse("1.0.0+other").unwrap()
    );
    assert_eq!(
        SemVer::parse("2.0.0-alpha.1")
            .unwrap()
            .precedence(&SemVer::parse("1.99.99").unwrap()),
        Ordering::Greater
    );
    for invalid in [
        "",
        "1.2",
        "1.2.3.4",
        "01.2.3",
        "1.02.3",
        "1.2.03",
        "1.2.3-",
        "1.2.3-alpha..1",
        "1.2.3-alpha_1",
        "1.2.3-01",
        "1.2.3+",
        "1.2.3+build..1",
        " 1.2.3",
        "1.2.3 ",
        "v1.2.3",
        "1.2.3+build+again",
    ] {
        assert!(SemVer::parse(invalid).is_err(), "should reject {invalid:?}");
    }
    for invalid_tag in [
        "1.2.3",
        "v1.2",
        "v1.2.3-rc.1",
        "v1.2.3+build.1",
        "v01.2.3",
        "V1.2.3",
        "v1.2.3 ",
        "release-1.2.3",
    ] {
        assert!(
            SemVer::parse_strict_tag(invalid_tag).is_err(),
            "should reject tag {invalid_tag:?}"
        );
    }
    let tag = SemVer::parse_strict_tag("v0.4.0").unwrap();
    assert_eq!(tag.release_version(), "0.4.0");
    assert_eq!(tag.release_tag(), "v0.4.0");
    assert!(SemVer::parse_strict_stable("0.4.0-rc.1").is_err());
    assert!(SemVer::parse_strict_stable("0.4.0+build").is_err());
}

#[tokio::test]
async fn selects_highest_strict_stable_release_by_semver_regardless_of_publish_date() {
    let fake = FakeTransport::new();
    // 高版本发布得更早；低版本补丁更新更晚，也不应遮住高版本。
    let low = add_candidate(
        &fake,
        19,
        "0.1.8",
        &[("macos-x64", 180)],
        "low",
        "2026-12-24T00:00:00Z",
    );
    let high = add_candidate(
        &fake,
        20,
        "0.2.0",
        &[("macos-x64", 200)],
        "high notes",
        "2026-12-01T00:00:00Z",
    );
    let higher_late = add_candidate(
        &fake,
        21,
        "0.3.0",
        &[("macos-x64", 300)],
        "v0.3 notes",
        "2026-11-15T00:00:00Z",
    );
    let patch_late = add_candidate(
        &fake,
        22,
        "0.2.9",
        &[("macos-x64", 290)],
        "late patch",
        "2026-12-25T00:00:00Z",
    );
    fake.route(
        releases_page_url(1),
        list_reply(&[low, high, higher_late, patch_late]),
    );
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    assert_eq!(
        discovery.outcome,
        CheckOutcome::Available {
            version: "0.3.0".to_string()
        }
    );
    let candidate = discovery.candidate.as_ref().expect("candidate");
    assert_eq!(candidate.version, "0.3.0");
    assert_eq!(candidate.tag, "v0.3.0");
    assert_eq!(candidate.notes, "v0.3 notes");
    assert_eq!(candidate.published_at, "2026-11-15T00:00:00Z");
    assert_eq!(candidate.release_id, Some(21));
    let download = discovery.download.as_ref().expect("download target");
    assert_eq!(download.tag, "v0.3.0");
    assert_eq!(download.file, "dsh-web-launcher-0.3.0-macos-x64.zip");
    assert_eq!(download.size, 300);
    assert_eq!(download.sha256, sha('a'));
    assert_eq!(
        download.url,
        "https://github.com/chensir5173/dsh-web-launcher/releases/download/v0.3.0/dsh-web-launcher-0.3.0-macos-x64.zip"
    );
    assert_eq!(download.release_id, 21);
    assert!(discovery.missing_platform_reason.is_none());
    let manifest_requests: Vec<String> = fake
        .requested_urls()
        .into_iter()
        .filter(|url| url.ends_with(MANIFEST_ASSET_NAME))
        .collect();
    assert_eq!(
        manifest_requests,
        vec![canonical_asset_url("v0.3.0", MANIFEST_ASSET_NAME).unwrap()]
    );
}

#[tokio::test]
async fn filters_draft_prerelease_and_non_strict_tags() {
    let fake = FakeTransport::new();
    let draft = release_value(
        11,
        "v9.0.0",
        "2026-12-20T00:00:00Z",
        true,
        false,
        "draft",
        &[],
    );
    let prerelease_flag =
        release_value(12, "v8.0.0", "2026-12-20T00:00:00Z", false, true, "rc", &[]);
    let prerelease_tag = release_value(
        13,
        "v7.0.0-rc.1",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "rc",
        &[],
    );
    let non_strict = release_value(
        14,
        "release-6.0.0",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "x",
        &[],
    );
    let candidate = add_candidate(
        &fake,
        15,
        "0.4.0",
        &[("macos-arm64", 400)],
        "ok",
        "2026-12-20T00:00:00Z",
    );
    fake.route(
        releases_page_url(1),
        list_reply(&[
            draft,
            prerelease_flag,
            prerelease_tag,
            non_strict,
            candidate,
        ]),
    );
    let discovery = client(&fake).check("0.1.7", "macos-arm64").await;
    assert_eq!(
        discovery.outcome,
        CheckOutcome::Available {
            version: "0.4.0".to_string()
        }
    );
    assert_eq!(discovery.candidate.as_ref().unwrap().release_id, Some(15));
    let urls = fake.requested_urls();
    for excluded in ["v9.0.0", "v8.0.0", "v7.0.0-rc.1", "release-6.0.0"] {
        assert!(
            !urls.iter().any(|url| url.contains(excluded)),
            "unexpected request for excluded {excluded}: {urls:?}"
        );
    }
}

#[tokio::test]
async fn highest_stable_invalid_manifest_fails_without_falling_back() {
    let fake = FakeTransport::new();
    let old = add_candidate(
        &fake,
        30,
        "0.4.0",
        &[("macos-x64", 400)],
        "older",
        "2026-12-01T00:00:00Z",
    );
    // 最高正式版 v0.5.0 的清单摘要非法；它应导致本次检查失败，而不是退回 v0.4.0。
    let mut bad_manifest = manifest_value("0.5.0", &[("macos-x64", 500)]);
    bad_manifest["packages"]["macos-x64"]["sha256"] = json!("not-a-sha");
    let manifest_url = canonical_asset_url("v0.5.0", MANIFEST_ASSET_NAME).unwrap();
    fake.route(manifest_url, json_reply(&bad_manifest));
    let bad = release_value(
        31,
        "v0.5.0",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "newest",
        &[
            (MANIFEST_ASSET_NAME, 100),
            ("dsh-web-launcher-0.5.0-macos-x64.zip", 500),
        ],
    );
    fake.route(releases_page_url(1), list_reply(&[old, bad]));
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    let message = failure(&discovery);
    assert!(
        message.contains("0.5.0") && message.contains("清单"),
        "message: {message}"
    );
    assert!(discovery.candidate.is_none());
    assert!(discovery.download.is_none());
    let urls = fake.requested_urls();
    assert!(
        !urls.iter().any(|url| url.contains("v0.4.0")),
        "must not fall back to old manifest: {urls:?}"
    );
}

#[tokio::test]
async fn manifest_and_asset_mismatches_are_rejected() {
    let version = "0.2.0";
    let tag = "v0.2.0";
    let zip = "dsh-web-launcher-0.2.0-macos-x64.zip";
    let base_manifest = manifest_value(version, &[("macos-x64", 123)]);
    let default_assets: Vec<(&str, u64)> = vec![(MANIFEST_ASSET_NAME, 100), (zip, 123)];

    // (case name, release assets, manifest payload or None to skip routing)
    type ManifestCase<'a> = (String, Vec<(&'a str, u64)>, Option<Value>);
    let mut cases: Vec<ManifestCase> = Vec::new();

    let mut schema = base_manifest.clone();
    schema["schemaVersion"] = json!(2);
    cases.push((
        "bad schemaVersion".into(),
        default_assets.clone(),
        Some(schema),
    ));

    let mut wrong_version = base_manifest.clone();
    wrong_version["version"] = json!("0.2.1");
    cases.push((
        "manifest version mismatch".into(),
        default_assets.clone(),
        Some(wrong_version),
    ));

    let mut wrong_tag = base_manifest.clone();
    wrong_tag["tag"] = json!("v0.2.1");
    cases.push((
        "manifest tag mismatch".into(),
        default_assets.clone(),
        Some(wrong_tag),
    ));

    let mut bad_sha = base_manifest.clone();
    bad_sha["packages"]["macos-x64"]["sha256"] = json!("abc");
    cases.push((
        "malformed sha256".into(),
        default_assets.clone(),
        Some(bad_sha),
    ));

    let mut zero_size = base_manifest.clone();
    zero_size["packages"]["macos-x64"]["size"] = json!(0);
    cases.push((
        "zero package size".into(),
        default_assets.clone(),
        Some(zero_size),
    ));

    let mut unknown_platform = base_manifest.clone();
    unknown_platform["packages"]["linux-x64"] = json!({
        "file": "dsh-web-launcher-0.2.0-linux-x64.zip",
        "size": 123,
        "sha256": sha('a'),
    });
    cases.push((
        "unknown platform".into(),
        default_assets.clone(),
        Some(unknown_platform),
    ));

    let mut wrong_file = base_manifest.clone();
    wrong_file["packages"]["macos-x64"]["file"] = json!("dsh-web-launcher-0.2.0-macos-arm64.zip");
    cases.push((
        "wrong package filename".into(),
        default_assets.clone(),
        Some(wrong_file),
    ));

    let no_package_asset: Vec<(&str, u64)> = vec![(MANIFEST_ASSET_NAME, 100)];
    cases.push((
        "package missing from assets".into(),
        no_package_asset,
        Some(base_manifest.clone()),
    ));

    let wrong_size: Vec<(&str, u64)> = vec![
        (MANIFEST_ASSET_NAME, 100),
        ("dsh-web-launcher-0.2.0-macos-x64.zip", 124),
    ];
    cases.push((
        "asset size mismatch".into(),
        wrong_size,
        Some(base_manifest.clone()),
    ));

    let duplicate_manifest: Vec<(&str, u64)> = vec![
        (MANIFEST_ASSET_NAME, 100),
        (MANIFEST_ASSET_NAME, 100),
        (zip, 123),
    ];
    cases.push((
        "duplicate manifest asset".into(),
        duplicate_manifest,
        Some(base_manifest.clone()),
    ));

    let missing_manifest: Vec<(&str, u64)> = vec![(zip, 123)];
    cases.push((
        "missing manifest asset".into(),
        missing_manifest,
        Some(base_manifest.clone()),
    ));

    for (label, assets, payload) in cases {
        let fake = FakeTransport::new();
        let release = release_value(
            41,
            tag,
            "2026-12-20T00:00:00Z",
            false,
            false,
            "notes",
            &assets,
        );
        fake.route(releases_page_url(1), list_reply(&[release]));
        if let Some(payload) = payload {
            fake.route(
                canonical_asset_url(tag, MANIFEST_ASSET_NAME).unwrap(),
                json_reply(&payload),
            );
        }
        let discovery = client(&fake).check("0.1.7", "macos-x64").await;
        match discovery.outcome {
            CheckOutcome::Failed { message } => {
                assert!(!message.is_empty(), "{label}: empty failure message");
            }
            other => panic!("{label}: expected Failed, got {other:?}"),
        }
        assert!(
            discovery.candidate.is_none(),
            "{label}: no candidate on mismatch"
        );
        assert!(
            discovery.download.is_none(),
            "{label}: no download on mismatch"
        );
    }
}

#[tokio::test]
async fn missing_current_platform_keeps_candidate_but_disables_install() {
    let fake = FakeTransport::new();
    let release = add_candidate(
        &fake,
        51,
        "0.5.0",
        &[("macos-arm64", 555)],
        "support notes",
        "2026-12-20T00:00:00Z",
    );
    fake.route(releases_page_url(1), list_reply(&[release]));
    let discovery = client(&fake).check("0.1.7", "windows-x64").await;
    assert_eq!(
        discovery.outcome,
        CheckOutcome::Available {
            version: "0.5.0".to_string()
        }
    );
    let candidate = discovery
        .candidate
        .as_ref()
        .expect("candidate stays visible");
    assert_eq!(candidate.version, "0.5.0");
    assert!(candidate.manifest.packages.contains_key("macos-arm64"));
    assert!(
        discovery.download.is_none(),
        "must not select another platform's package"
    );
    let reason = discovery
        .missing_platform_reason
        .as_deref()
        .expect("missing reason");
    assert!(reason.contains("windows-x64"), "reason: {reason}");
    assert_eq!(
        discovery.release_page_url.as_deref(),
        Some("https://github.com/chensir5173/dsh-web-launcher/releases/tag/v0.5.0")
    );
}

#[tokio::test]
async fn download_target_comes_from_fixed_repository_path_not_asset_download_url() {
    let fake = FakeTransport::new();
    let release = add_candidate(
        &fake,
        61,
        "0.2.0",
        &[("macos-x64", 1234)],
        "notes",
        "2026-12-20T00:00:00Z",
    );
    fake.route(releases_page_url(1), list_reply(&[release]));
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    let download = discovery.download.as_ref().expect("download");
    assert_eq!(
        download.url,
        "https://github.com/chensir5173/dsh-web-launcher/releases/download/v0.2.0/dsh-web-launcher-0.2.0-macos-x64.zip"
    );
    assert!(!download.url.contains("evil.invalid"));
    // 清单资产索引 0、zip 资产索引 1：asset_id 来自 Release 资产列表而非下载 URL。
    assert_eq!(download.asset_id, 61 * 100 + 2);
    assert_eq!(download.release_id, 61);
    assert!(
        fake.requested_urls()
            .iter()
            .all(|url| !url.contains("evil.invalid")),
        "must never request attacker URL: {:?}",
        fake.requested_urls()
    );
    let all_urls = fake.requested_urls();
    assert_eq!(all_urls.len(), 2, "only API list + manifest: {all_urls:?}");
    assert_eq!(all_urls[0], releases_page_url(1));
    assert_eq!(
        all_urls[1],
        canonical_asset_url("v0.2.0", MANIFEST_ASSET_NAME).unwrap()
    );
}

#[tokio::test]
async fn pagination_follows_only_fixed_page_urls_from_link() {
    let fake = FakeTransport::new();
    let old_release = release_value(
        71,
        "v0.1.8",
        "2026-12-01T00:00:00Z",
        false,
        false,
        "old",
        &[],
    );
    let new_release = add_candidate(
        &fake,
        72,
        "0.2.0",
        &[("macos-x64", 200)],
        "new",
        "2026-12-20T00:00:00Z",
    );
    let mut page1 = list_reply(&[old_release]);
    page1.link = Some(
        "<https://evil.example/next>; rel=\"next\", <https://evil.example/last>; rel=\"last\""
            .to_string(),
    );
    fake.route(releases_page_url(1), page1);
    fake.route(releases_page_url(2), list_reply(&[new_release]));
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    assert_eq!(
        discovery.outcome,
        CheckOutcome::Available {
            version: "0.2.0".to_string()
        }
    );
    let urls = fake.requested_urls();
    assert!(urls.len() >= 2);
    assert_eq!(urls[0], releases_page_url(1));
    assert_eq!(urls[1], releases_page_url(2));
    assert!(
        urls.iter().all(|url| !url.contains("evil.example")),
        "{urls:?}"
    );
}

#[tokio::test]
async fn a_full_page_without_link_requests_the_next_fixed_page() {
    let fake = FakeTransport::new();
    let mut items = Vec::new();
    for index in 1..=RELEASES_PAGE_SIZE {
        let tag = format!("v0.0.{index}");
        items.push(release_value(
            index as u64 + 100,
            &tag,
            "2026-11-01T00:00:00Z",
            false,
            false,
            "",
            &[],
        ));
    }
    assert_eq!(items.len(), 100);
    let candidate = add_candidate(
        &fake,
        301,
        "0.2.0",
        &[("macos-x64", 200)],
        "new",
        "2026-12-20T00:00:00Z",
    );
    fake.route(releases_page_url(1), list_reply(&items));
    fake.route(releases_page_url(2), list_reply(&[candidate]));
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    assert_eq!(
        discovery.outcome,
        CheckOutcome::Available {
            version: "0.2.0".to_string()
        }
    );
    let urls = fake.requested_urls();
    assert_eq!(urls[0], releases_page_url(1));
    assert_eq!(urls[1], releases_page_url(2));
}

#[tokio::test]
async fn etag_conditional_requests_reuse_cached_list_and_manifest() {
    let fake = FakeTransport::new();
    let manifest = manifest_value("0.2.0", &[("macos-x64", 200)]);
    let manifest_url = canonical_asset_url("v0.2.0", MANIFEST_ASSET_NAME).unwrap();
    let manifest_reply = HttpReply {
        status: 200,
        etag: Some("\"manifest-v1\"".into()),
        body: serde_json::to_vec(&manifest).unwrap(),
        ..HttpReply::default()
    };
    fake.route(manifest_url.clone(), manifest_reply);
    let release = release_value(
        81,
        "v0.2.0",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "notes",
        &[
            (MANIFEST_ASSET_NAME, 100),
            ("dsh-web-launcher-0.2.0-macos-x64.zip", 200),
        ],
    );
    let mut list = list_reply(&[release]);
    list.etag = Some("\"list-v1\"".into());
    fake.route(releases_page_url(1), list);

    let release_client = client(&fake);
    let first = release_client.check("0.1.7", "macos-x64").await;
    assert!(first.has_update());
    let second = release_client.check("0.1.7", "macos-x64").await;
    assert_eq!(first, second);
    let requests = fake.requests();
    assert_eq!(requests.len(), 4, "two requests per check: {requests:?}");
    assert!(requests[0].if_none_match.is_none());
    assert_eq!(
        requests[1].url,
        canonical_asset_url("v0.2.0", MANIFEST_ASSET_NAME).unwrap()
    );
    assert_eq!(requests[2].url, releases_page_url(1));
    assert_eq!(requests[2].if_none_match.as_deref(), Some("\"list-v1\""));
    assert_eq!(requests[3].url, manifest_url);
    assert_eq!(
        requests[3].if_none_match.as_deref(),
        Some("\"manifest-v1\"")
    );
}

#[tokio::test]
async fn rate_limits_and_transport_failures_are_reported_as_failures() {
    let fake = FakeTransport::new();
    fake.route(
        releases_page_url(1),
        HttpReply {
            status: 429,
            retry_after: Some("21".into()),
            rate_limit_remaining: Some("0".into()),
            body: br#"{"message":"API rate limit exceeded"}"#.to_vec(),
            ..HttpReply::default()
        },
    );
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    let message = failure(&discovery);
    assert!(
        message.contains("限流") && message.contains("21"),
        "{message}"
    );
    assert!(discovery.candidate.is_none());

    fake.route(
        releases_page_url(1),
        HttpReply {
            status: 403,
            rate_limit_remaining: Some("0".into()),
            body: br#"{"message":"rate limited"}"#.to_vec(),
            ..HttpReply::default()
        },
    );
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    let message = failure(&discovery);
    assert!(
        message.contains("限流") && message.contains("403"),
        "{message}"
    );

    fake.route(
        releases_page_url(1),
        HttpReply {
            status: 502,
            body: b"bad gateway".to_vec(),
            ..HttpReply::default()
        },
    );
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    assert!(failure(&discovery).contains("502"));

    // 成功后证明限流失败不会损毁客户端，稍后可重试。
    let candidate = add_candidate(
        &fake,
        91,
        "0.2.0",
        &[("macos-x64", 200)],
        "notes",
        "2026-12-20T00:00:00Z",
    );
    fake.route(releases_page_url(1), list_reply(&[candidate]));
    let recovered = client(&fake).check("0.1.7", "macos-x64").await;
    assert!(recovered.has_update());

    let empty = FakeTransport::new();
    let network_failure = client(&empty).check("0.1.7", "macos-x64").await;
    let message = failure(&network_failure);
    assert!(message.contains("获取 GitHub Releases 失败"), "{message}");

    let bad_route = FakeTransport::new();
    bad_route.route(
        releases_page_url(1),
        HttpReply {
            status: 200,
            body: b"not-json".to_vec(),
            ..HttpReply::default()
        },
    );
    let malformed = client(&bad_route).check("0.1.7", "macos-x64").await;
    assert!(failure(&malformed).contains("解析"));
}

#[tokio::test]
async fn uncached_304_manifest_error_and_missing_manifest_are_failures() {
    let fake = FakeTransport::new();
    fake.route(
        releases_page_url(1),
        HttpReply {
            status: 304,
            ..HttpReply::default()
        },
    );
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    assert!(failure(&discovery).contains("304"));
    assert!(fake.requests().len() == 1);

    let manifest_failure = FakeTransport::new();
    let release = release_value(
        101,
        "v0.2.0",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "notes",
        &[(MANIFEST_ASSET_NAME, 100)],
    );
    manifest_failure.route(releases_page_url(1), list_reply(&[release]));
    manifest_failure.route(
        canonical_asset_url("v0.2.0", MANIFEST_ASSET_NAME).unwrap(),
        HttpReply {
            status: 404,
            body: br#"{"message":"Not Found"}"#.to_vec(),
            ..HttpReply::default()
        },
    );
    let discovery = client(&manifest_failure).check("0.1.7", "macos-x64").await;
    let message = failure(&discovery);
    assert!(
        message.contains("清单") && message.contains("404"),
        "{message}"
    );

    let malformed_manifest = FakeTransport::new();
    let release = release_value(
        102,
        "v0.2.0",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "notes",
        &[(MANIFEST_ASSET_NAME, 100)],
    );
    malformed_manifest.route(releases_page_url(1), list_reply(&[release]));
    malformed_manifest.route(
        canonical_asset_url("v0.2.0", MANIFEST_ASSET_NAME).unwrap(),
        HttpReply {
            status: 200,
            body: b"{broken".to_vec(),
            ..HttpReply::default()
        },
    );
    let discovery = client(&malformed_manifest)
        .check("0.1.7", "macos-x64")
        .await;
    assert!(failure(&discovery).contains("解析更新清单"));
}

#[tokio::test]
async fn current_version_must_be_strict_stable_and_uncomparable_makes_no_request() {
    let fake = FakeTransport::new();
    for current in [
        "0.1.7-beta.1",
        "0.1.7+build.4",
        "v0.1.7",
        "0.1",
        "abc",
        "0.1.07",
    ] {
        let discovery = client(&fake).check(current, "macos-x64").await;
        match discovery.outcome {
            CheckOutcome::Uncomparable { ref message } => {
                assert!(message.contains("不是可比较"), "{current:?}: {message}");
            }
            other => panic!("{current:?}: expected Uncomparable, got {other:?}"),
        }
        assert!(discovery.candidate.is_none());
    }
    assert!(fake.requests().is_empty());
    let unsupported = client(&fake).check("0.1.7", "linux-x64").await;
    assert!(failure(&unsupported).contains("linux-x64"));
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn up_to_date_and_no_releases_do_not_fetch_a_manifest() {
    let fake = FakeTransport::new();
    let latest = add_candidate(
        &fake,
        111,
        "0.3.0",
        &[("macos-x64", 300)],
        "notes",
        "2026-12-20T00:00:00Z",
    );
    fake.route(releases_page_url(1), list_reply(&[latest]));
    let discovery = client(&fake).check("0.3.0", "macos-x64").await;
    assert_eq!(
        discovery.outcome,
        CheckOutcome::UpToDate {
            latest_version: Some("0.3.0".to_string())
        }
    );
    assert!(discovery.candidate.is_none());
    assert_eq!(fake.requested_urls(), vec![releases_page_url(1)]);
    let newer_current = client(&fake).check("0.4.0", "macos-x64").await;
    assert_eq!(
        newer_current.outcome,
        CheckOutcome::UpToDate {
            latest_version: Some("0.3.0".to_string())
        }
    );
    assert_eq!(
        fake.requested_urls().len(),
        2,
        "only list pages, no manifest"
    );

    let empty = FakeTransport::new();
    empty.route(releases_page_url(1), list_reply(&[]));
    let none = client(&empty).check("0.1.7", "macos-x64").await;
    assert_eq!(
        none.outcome,
        CheckOutcome::UpToDate {
            latest_version: None
        }
    );
    assert_eq!(empty.requested_urls(), vec![releases_page_url(1)]);
}

#[tokio::test]
async fn duplicate_highest_stable_release_fails_before_manifest_fetch() {
    let fake = FakeTransport::new();
    let first = release_value(
        121,
        "v0.2.0",
        "2026-12-20T00:00:00Z",
        false,
        false,
        "a",
        &[],
    );
    let second = release_value(
        122,
        "v0.2.0",
        "2026-12-21T00:00:00Z",
        false,
        false,
        "b",
        &[],
    );
    fake.route(releases_page_url(1), list_reply(&[first, second]));
    let discovery = client(&fake).check("0.1.7", "macos-x64").await;
    let message = failure(&discovery);
    assert!(message.contains("重复"), "{message}");
    assert_eq!(fake.requested_urls(), vec![releases_page_url(1)]);

    // 固定 URL 构造函数只允许固定仓库和安全文件名。
    assert!(canonical_asset_url("v0.2.0", "../escape.zip").is_err());
    assert!(canonical_asset_url("0.2.0", "file.zip").is_err());
    assert!(release_page_url("latest").is_err());
    assert_eq!(
        release_page_url("v0.2.0").unwrap(),
        "https://github.com/chensir5173/dsh-web-launcher/releases/tag/v0.2.0"
    );
}

#[test]
fn discovery_candidate_and_download_target_types_are_public_and_copyable_for_service() {
    let target = DownloadTarget {
        release_id: 1,
        asset_id: 2,
        tag: "v0.2.0".into(),
        file: "a.zip".into(),
        size: 10,
        sha256: sha('b'),
        url: "https://github.com/x".into(),
    };
    assert_eq!(target.clone(), target);
}

#[test]
fn production_http_transport_builds_offline_without_network_access() {
    let _transport = ReqwestTransport::new().expect("reqwest rustls client should build offline");
}
