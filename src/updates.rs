//! Looks on GitHub for a newer release. It only says there is one, and never downloads it.

use windows::Foundation::Uri;
use windows::Web::Http::HttpClient;
use windows::core::HSTRING;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DOWNLOAD: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest");

/// The latest release's version, if it's newer than this one. Waits for the network.
pub fn newer() -> Option<String> {
    let release: serde_json::Value = serde_json::from_str(&latest_release().ok()?).ok()?;
    let version = release["tag_name"].as_str()?.trim_start_matches('v');
    (numbers(version)? > numbers(VERSION)?).then(|| version.to_owned())
}

fn latest_release() -> windows::core::Result<String> {
    let client = HttpClient::new()?;
    // GitHub refuses requests that don't say what sent them.
    client.DefaultRequestHeaders()?.UserAgent()?.TryParseAdd(&HSTRING::from("SheSSH"))?;
    let url = DOWNLOAD.replace("github.com", "api.github.com/repos");
    Ok(client.GetStringAsync(&Uri::CreateUri(&HSTRING::from(url))?)?.join()?.to_string())
}

fn numbers(version: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert!(numbers("0.10.0") > numbers("0.9.9"));
        assert!(numbers("1.0.0") > numbers("0.99.99"));
        assert!(numbers(VERSION).is_some());
        assert_eq!(numbers("1.0"), None);
        assert_eq!(numbers("1.0.0-beta"), None);
        assert_eq!(numbers("<b>1.0.0"), None);
    }
}
