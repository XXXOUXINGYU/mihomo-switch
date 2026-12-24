use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use reqwest::{Client, Proxy};
use serde::Deserialize;
use uuid::Uuid;

use crate::{models::AppSettings, runtime_paths};

const RELEASE_API_URL: &str = "https://api.github.com/repos/MetaCubeX/mihomo/releases/latest";
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 192 * 1024 * 1024;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const REQUEST_TIMEOUT_SECS: u64 = 300;

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub release_url: String,
    pub published_at: Option<String>,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Downloaded and verified replacement core. The temporary directory is
/// removed when this value is dropped.
pub struct PreparedCore {
    dir: PathBuf,
    exe_path: PathBuf,
}

impl PreparedCore {
    pub fn exe_path(&self) -> &Path {
        &self.exe_path
    }
}

impl Drop for PreparedCore {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn build_client(settings: &AppSettings) -> Result<Client> {
    let mut builder = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .user_agent(format!("mihomo-switch/{}", env!("CARGO_PKG_VERSION")));
    if settings.local_proxy_enabled {
        let url = settings.local_proxy_url.trim();
        if !url.is_empty() {
            builder = builder.proxy(Proxy::all(url).context("本地代理地址无效")?);
        }
    }
    builder.build().context("构建内核更新客户端失败")
}

fn platform_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "386"
    } else {
        "amd64"
    }
}

fn select_asset<'a>(assets: &'a [GithubAsset], tag: &str) -> Result<&'a GithubAsset> {
    let arch = platform_arch();
    let expected = format!("mihomo-windows-{arch}-{tag}.zip");
    if let Some(asset) = assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case(&expected))
    {
        return Ok(asset);
    }
    if arch == "amd64" {
        let compatible = format!("mihomo-windows-amd64-compatible-{tag}.zip");
        if let Some(asset) = assets
            .iter()
            .find(|asset| asset.name.eq_ignore_ascii_case(&compatible))
        {
            return Ok(asset);
        }
    }
    Err(anyhow!("未在最新发布中找到适配当前平台的内核压缩包"))
}

fn error_detail(body: &str) -> String {
    let detail: String = body.trim().chars().take(200).collect();
    if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    }
}

pub async fn fetch_latest_release(settings: &AppSettings) -> Result<ReleaseInfo> {
    if !cfg!(target_os = "windows") {
        return Err(anyhow!("一键更新目前仅支持 Windows 内核"));
    }
    let client = build_client(settings)?;
    let response = client
        .get(RELEASE_API_URL)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .context("请求 GitHub 最新内核版本失败")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!(
            "检查内核更新失败: HTTP {status}{}",
            error_detail(&body)
        ));
    }
    let release: GithubRelease = response
        .json()
        .await
        .context("解析 GitHub 发布信息失败")?;
    let version = runtime_paths::parse_release_version(&release.tag_name)
        .ok_or_else(|| anyhow!("无法识别最新内核版本号: {}", release.tag_name))?;
    let asset = select_asset(&release.assets, &release.tag_name)?;
    Ok(ReleaseInfo {
        version,
        release_url: release.html_url,
        published_at: release.published_at,
        asset_name: asset.name.clone(),
        asset_url: asset.browser_download_url.clone(),
        asset_size: asset.size,
    })
}

fn extract_mihomo_exe(archive_path: &Path, exe_path: &Path) -> Result<()> {
    let file = fs::File::open(archive_path).context("打开内核压缩包失败")?;
    let mut archive = zip::ZipArchive::new(file).context("解析内核压缩包失败")?;
    let mut exact_index = None;
    let mut any_exe_index = None;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).context("读取内核压缩包目录失败")?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let base_name = name.rsplit('/').next().unwrap_or_default();
        if base_name.eq_ignore_ascii_case("mihomo.exe") {
            exact_index = Some(index);
            break;
        }
        if any_exe_index.is_none() && base_name.to_ascii_lowercase().ends_with(".exe") {
            any_exe_index = Some(index);
        }
    }
    let target_index =
        exact_index.or(any_exe_index).ok_or_else(|| anyhow!("内核压缩包中未找到 mihomo.exe"))?;
    let entry = archive
        .by_index(target_index)
        .context("读取内核压缩包中的 mihomo.exe 失败")?;
    if entry.size() > MAX_BINARY_BYTES {
        return Err(anyhow!("内核文件体积超出限制"));
    }

    let mut output = fs::File::create(exe_path).context("创建内核临时文件失败")?;
    let mut limited = entry.take(MAX_BINARY_BYTES + 1);
    let written = io::copy(&mut limited, &mut output).context("解压内核失败")?;
    output.flush().context("写入内核临时文件失败")?;
    drop(output);
    if written > MAX_BINARY_BYTES {
        let _ = fs::remove_file(exe_path);
        return Err(anyhow!("内核文件体积超出限制"));
    }

    let mut header = [0u8; 2];
    let mut extracted = fs::File::open(exe_path).context("读取内核临时文件失败")?;
    if extracted.read_exact(&mut header).is_err() || &header != b"MZ" {
        let _ = fs::remove_file(exe_path);
        return Err(anyhow!("下载的内核文件格式无效"));
    }
    Ok(())
}

pub async fn prepare_update(
    settings: &AppSettings,
    release: &ReleaseInfo,
) -> Result<PreparedCore> {
    if release.asset_size > MAX_ARCHIVE_BYTES {
        return Err(anyhow!("内核压缩包体积超出限制"));
    }
    let client = build_client(settings)?;
    let mut response = client
        .get(&release.asset_url)
        .send()
        .await
        .context("下载内核压缩包失败")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!(
            "下载内核失败: HTTP {status}{}",
            error_detail(&body)
        ));
    }
    if let Some(length) = response.content_length() {
        if length > MAX_ARCHIVE_BYTES {
            return Err(anyhow!("内核压缩包体积超出限制"));
        }
    }

    let dir = std::env::temp_dir().join(format!("mihomo-switch-core-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).context("创建内核临时目录失败")?;
    let archive_path = dir.join("mihomo.zip");
    let exe_path = dir.join("mihomo.exe");
    let prepared = PreparedCore { dir, exe_path };

    let result = async {
        let mut file =
            fs::File::create(&archive_path).context("创建内核压缩包临时文件失败")?;
        let mut written: u64 = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| anyhow!("下载内核时连接中断: {error}"))?
        {
            let next = written
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| anyhow!("内核压缩包体积异常"))?;
            if next > MAX_ARCHIVE_BYTES {
                return Err(anyhow!("内核压缩包体积超出限制"));
            }
            written = next;
            file.write_all(&chunk).context("写入内核压缩包失败")?;
        }
        file.flush().context("写入内核压缩包失败")?;
        drop(file);
        if release.asset_size > 0 && written != release.asset_size {
            return Err(anyhow!("下载的内核压缩包大小与发布信息不一致"));
        }

        extract_mihomo_exe(&archive_path, prepared.exe_path())?;
        let actual_version = runtime_paths::run_mihomo_version(prepared.exe_path())
            .ok_or_else(|| anyhow!("下载的内核程序无法读取版本号，已保留当前内核"))?;
        if actual_version != release.version {
            return Err(anyhow!(
                "下载的内核版本 ({actual_version}) 与发布版本 ({}) 不一致",
                release.version
            ));
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let _ = fs::remove_file(&archive_path);
    result?;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::write::SimpleFileOptions;

    fn asset(name: &str) -> GithubAsset {
        GithubAsset {
            name: name.to_string(),
            browser_download_url: format!("https://example.invalid/{name}"),
            size: 1,
        }
    }

    #[test]
    fn selects_standard_platform_asset() {
        let tag = "v1.19.35";
        let arch = platform_arch();
        let expected = format!("mihomo-windows-{arch}-{tag}.zip");
        let assets = vec![
            asset("mihomo-windows-386-v1.19.35.zip"),
            asset(&expected),
        ];
        let selected = select_asset(&assets, tag).expect("select asset");
        assert_eq!(selected.name, expected);
    }

    #[test]
    fn falls_back_to_compatible_asset_on_amd64() {
        if platform_arch() != "amd64" {
            return;
        }
        let tag = "v1.19.35";
        let compatible = format!("mihomo-windows-amd64-compatible-{tag}.zip");
        let assets = vec![asset(&compatible)];
        let selected = select_asset(&assets, tag).expect("select compatible asset");
        assert_eq!(selected.name, compatible);
    }

    #[test]
    fn rejects_release_without_platform_asset() {
        let assets = vec![asset("mihomo-windows-arm64-v1.19.35.zip")];
        if platform_arch() == "arm64" {
            return;
        }
        assert!(select_asset(&assets, "v1.19.35").is_err());
    }

    #[test]
    fn extracts_mihomo_exe_from_archive() {
        let dir = std::env::temp_dir().join(format!("mihomo-switch-zip-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let archive_path = dir.join("core.zip");
        let exe_path = dir.join("mihomo.exe");

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        writer
            .start_file("mihomo-windows-amd64.exe", options)
            .expect("start entry");
        writer.write_all(b"MZ-test-core").expect("write entry");
        let archive = writer.finish().expect("finish archive");
        fs::write(&archive_path, archive.into_inner()).expect("write archive");

        extract_mihomo_exe(&archive_path, &exe_path).expect("extract core");
        assert_eq!(fs::read(&exe_path).expect("read extracted core"), b"MZ-test-core");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_archive_without_mihomo_exe() {
        let dir = std::env::temp_dir().join(format!("mihomo-switch-zip-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let archive_path = dir.join("core.zip");
        let exe_path = dir.join("mihomo.exe");

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        writer.start_file("readme.txt", options).expect("start entry");
        writer.write_all(b"not a core").expect("write entry");
        let archive = writer.finish().expect("finish archive");
        fs::write(&archive_path, archive.into_inner()).expect("write archive");

        assert!(extract_mihomo_exe(&archive_path, &exe_path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
