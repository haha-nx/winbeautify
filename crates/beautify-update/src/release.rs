//! Finding the latest release on GitHub.
//!
//! Deliberately not the REST API: `https://github.com/<repo>/releases/latest`
//! redirects to the latest release's tag page, and the tag falls out of the
//! final URL. That is one plain GET with no JSON schema, no `User-Agent`
//! quota, and no client library beyond the HTTP call itself. The trade-off —
//! release *assets* have to follow a fixed naming scheme rather than being
//! discovered — is fine, because the release script in `tools/` is the only
//! producer.

use crate::version::{is_newer, parse_tag};
use beautify_core::http::{resolve_redirect_location, Url};

/// The GitHub repository releases are read from.
pub const RELEASE_REPO: &str = "haha-nx/winbeautify";

/// A release worth updating to, with the URLs of the installer and its
/// `.sha256` sidecar.
#[derive(Debug, Clone)]
pub struct Release {
    /// The release tag as GitHub spells it (`v0.3.3`).
    pub tag: String,
    /// The bare version (`0.3.3`) — used for staging directories, installer
    /// asset naming, and reporting to the user.
    pub version: String,
    /// The standalone NSIS installer executable (`WinBeautify_<ver>_x64-setup.exe`).
    pub setup_url: String,
    /// The sidecar holding the installer's SHA-256, as produced by
    /// `tools/make-release.ps1`.
    pub sha256_url: String,
}

/// Name of the NSIS installer asset for a bare version (`0.3.3`).
/// The `.sha256` sidecar is this plus `.sha256`.
pub fn setup_asset_name(version: &str) -> String {
    format!("WinBeautify_{version}_x64-setup.exe")
}

/// Look up the latest release and report it only if it is newer than
/// `current_version`.
///
/// `Ok(None)` covers every benign "nothing to do": the repository has no
/// releases yet, or the latest one is not newer than what is running.
pub fn check(current_version: &str) -> Result<Option<Release>, String> {
    let latest_url = format!("https://github.com/{RELEASE_REPO}/releases/latest");
    let (status, final_url) = resolve_redirect_location(&latest_url, 15_000)
        .map_err(|e| format!("连接发布页失败: {e}"))?;

    if status == 404 {
        // No releases at all is a normal state for a young project, not an
        // error to toast.
        return Ok(None);
    }
    if status == 401 || status == 403 {
        return Err("发布页拒绝了请求（可能被限流），稍后再试".to_string());
    }
    if !(200..300).contains(&status) {
        return Err(format!("发布页返回错误: HTTP {status}"));
    }

    let final_parsed =
        Url::parse(&final_url).ok_or_else(|| "发布页没有重定向到具体的版本".to_string())?;
    let tag = tag_from_final_url(&final_parsed)
        .ok_or_else(|| "发布页没有重定向到具体的版本".to_string())?;
    let Some(triple) = parse_tag(&tag) else {
        return Err(format!("无法识别版本号: {tag}"));
    };
    let version = format!("{}.{}.{}", triple.0, triple.1, triple.2);
    if !is_newer(current_version, &version) {
        return Ok(None);
    }

    let setup_name = setup_asset_name(&version);
    Ok(Some(Release {
        setup_url: format!(
            "https://github.com/{RELEASE_REPO}/releases/download/{tag}/{setup_name}"
        ),
        sha256_url: format!(
            "https://github.com/{RELEASE_REPO}/releases/download/{tag}/{setup_name}.sha256"
        ),
        tag,
        version,
    }))
}

/// The tag is the last segment of the redirect target,
/// `/<owner>/<repo>/releases/tag/v0.2.1`.
fn tag_from_final_url(url: &Url) -> Option<String> {
    let expected_prefix = format!("/{RELEASE_REPO}/releases/tag/");
    if !url.path.starts_with(&expected_prefix) {
        return None;
    }
    let tag = url.path.split('/').next_back()?.to_string();
    (!tag.is_empty()).then_some(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setup_name_follows_the_scheme_the_release_script_writes() {
        assert_eq!(setup_asset_name("0.3.3"), "WinBeautify_0.3.3_x64-setup.exe");
    }

    #[test]
    fn the_tag_is_read_off_a_tag_page_url() {
        let url = Url::parse(&format!(
            "https://github.com/{RELEASE_REPO}/releases/tag/v0.2.1"
        ))
        .unwrap();
        assert_eq!(tag_from_final_url(&url).as_deref(), Some("v0.2.1"));
    }

    #[test]
    fn urls_that_are_not_tag_pages_are_rejected() {
        let url = Url::parse(&format!(
            "https://github.com/{RELEASE_REPO}/releases/latest"
        ))
        .unwrap();
        assert_eq!(tag_from_final_url(&url), None);
        let url = Url::parse("https://github.com/other/repo/releases/tag/v9.9.9").unwrap();
        assert_eq!(tag_from_final_url(&url), None);
    }

    #[test]
    fn a_real_check_against_the_release_feed_is_wired_up() {
        let url = format!("https://github.com/{RELEASE_REPO}/releases/latest");
        if let Ok((status, final_url)) = resolve_redirect_location(&url, 10_000) {
            if (200..300).contains(&status) {
                let parsed = Url::parse(&final_url).expect("valid redirect URL");
                assert!(
                    tag_from_final_url(&parsed).is_some(),
                    "a successful latest-page hit must redirect to a tag: {final_url}"
                );
            }
        }
    }
}
