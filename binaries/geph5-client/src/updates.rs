//! Fork update channel.
//!
//! The desktop GUI's updater (gephgui-wry `autoupdate.rs`) asks the client for
//! the update manifest and then downloads
//! `{base_url}/{track}/{version}/{filename}`. Both the manifest and the full
//! Windows installer (`gephgui-wry` + manager + client) are published on the
//! fork's latest GitHub Release. The manifest carries the installer's
//! SHA-256, which the GUI verifies after downloading.
//!
//! GitHub release assets live at a flat path, while the GUI appends the track,
//! version and filename to `base_url`. Keeping those appended segments in the
//! query string of the installer URL lets the unchanged GUI download the
//! release asset.

use std::{sync::LazyLock, time::Duration};

const MANIFEST_URL: &str =
    "https://github.com/InFengQwQ/geph5/releases/latest/download/geph5-update-manifest.json";
const INSTALLER_BASE_URL: &str =
    "https://github.com/InFengQwQ/geph5/releases/latest/download/geph-windows-setup.exe?channel=";

pub async fn get_update_manifest() -> anyhow::Result<(serde_json::Value, String)> {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::ClientBuilder::new()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .unwrap()
    });
    let response = CLIENT.get(MANIFEST_URL).send().await?.error_for_status()?;
    let manifest: serde_json::Value = serde_json::from_slice(&response.bytes().await?)?;
    anyhow::ensure!(
        manifest
            .get("windows-stable")
            .and_then(|entry| entry.get("version"))
            .and_then(|version| version.as_str())
            .is_some(),
        "fork update manifest is missing windows-stable"
    );
    Ok((manifest, INSTALLER_BASE_URL.to_string()))
}
