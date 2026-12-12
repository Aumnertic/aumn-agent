//! Pinned, upstream archives. Update the version, archive member and SHA-256
//! together. No URL, digest, package or archive member comes from agent.toml.

use super::CoderTool;

pub(super) struct Release {
    pub version: &'static str,
    pub url: String,
    pub member: String,
    pub sha256: &'static str,
}

pub(super) fn release(tool: CoderTool, os: &str, arch: &str) -> Option<Release> {
    match tool {
        // The npm tarball includes a self-contained ES module. AA always
        // supplies CODEX_PATH, so the adapter doesn't need its bundled Codex.
        CoderTool::CodexAcp => Some(Release {
            version: "2.14.0",
            url: "https://registry.npmjs.org/@agentclientprotocol/codex-acp/-/codex-acp-2.14.0.tgz"
                .into(),
            member: "package/dist/index.js".into(),
            sha256: "084f57925a35c7207b1ee1054030066e2ddaaad24ae5ff146ba460d70f8e6dd8",
        }),
        // GitHub release asset digests for openai/codex, rust-v0.177.3.
        CoderTool::Codex => {
            let version = "0.177.3";
            let (target, sha256) = match (os, arch) {
                ("macos", "aarch64") => (
                    "aarch64-apple-darwin",
                    "f6b0aa9a547a3e51c160103e7bc75d5070842e8986d9b134b52d25ee4b70ba34",
                ),
                ("macos", "x86_64") => (
                    "x86_64-apple-darwin",
                    "01a5ec94887b2ae908799de10a68f9f7e5555e725a970e7b255f3eb74adcbef4",
                ),
                ("linux", "aarch64") => (
                    "aarch64-unknown-linux-musl",
                    "88db59695c8cf9637ae9ac9978e037d969d11c1d862f7e26847af44803746080",
                ),
                ("linux", "x86_64") => (
                    "x86_64-unknown-linux-musl",
                    "bd983f2a0525cef736287e86eccc741b51867252eea891ecc2967ad6c83e191a",
                ),
                _ => return None,
            };
            Some(Release {
                version,
                url: format!(
                    "https://github.com/openai/codex/releases/download/rust-v{version}/codex-{target}.tar.gz"
                ),
                member: format!("codex-{target}"),
                sha256,
            })
        }
        // Google's CLI archives, digests from formulae.brew.sh/api/cask/antigravity-cli.json.
        CoderTool::Agy => {
            let version = "1.5.29";
            let (asset, sha256) = match (os, arch) {
                ("macos", "aarch64") => (
                    "darwin-arm/cli_mac_arm64",
                    "66fd36a9d337ab7328d1c5fc617724c2bc1e4cd42918c4cb59dcaa8e4c26e664",
                ),
                ("macos", "x86_64") => (
                    "darwin-x64/cli_mac_x64",
                    "3a7daf4897fca675e52cba96a81a94feb8f62d78812b22c27d80621f3acecf5d",
                ),
                ("linux", "aarch64") => (
                    "linux-arm/cli_linux_arm64",
                    "b9669b72775e0fe604ae71389b2b4fd34bf4a0dc8ed4edae7806349a677a6a20",
                ),
                ("linux", "x86_64") => (
                    "linux-x64/cli_linux_x64",
                    "617ab53be8c77ad6c496ca9d3d108f569612b82785d639c69c45b0075b263555",
                ),
                _ => return None,
            };
            Some(Release {
                version,
                url: format!(
                    "https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-4984632496750592/{asset}.tar.gz"
                ),
                member: "antigravity".into(),
                sha256,
            })
        }
    }
}
