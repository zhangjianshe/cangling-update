//! Read image references and platform content from OCI and Docker image archives.
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub(super) type ImageDigests = BTreeMap<String, String>;

// ctr reports an index or manifest digest, never the CRI configuration ID.
// Docker-save archives may have no manifest digest until containerd imports them.
pub(super) type ImageTargets = BTreeMap<String, Vec<String>>;

struct PlatformImage {
    config: String,
    targets: Vec<String>,
}

type Platforms = BTreeMap<String, PlatformImage>;

pub(super) struct Bundle {
    images: BTreeMap<String, Platforms>,
    pub size_bytes: u64,
    pub sha256: String,
}

impl Bundle {
    pub fn read(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let size_bytes = file.metadata()?.len();
        let mut archive = TarIndex::read(&mut file, size_bytes)?;
        let images = archive.images()?;
        ensure!(!images.is_empty(), "TAR 中没有可识别的镜像引用");
        file.seek(SeekFrom::Start(0))?;
        let mut sha = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut length = 0;
        loop {
            let size = file.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            sha.update(&buffer[..size]);
            length += size as u64;
        }
        ensure!(length == size_bytes, "读取期间镜像 TAR 大小发生变化");
        Ok(Self {
            images,
            size_bytes,
            sha256: format!("{:x}", sha.finalize()),
        })
    }

    pub fn images_for(&self, platform: &str) -> Result<ImageDigests> {
        self.images
            .iter()
            .map(|(reference, configs)| {
                let image = configs
                    .get(platform)
                    .with_context(|| format!("镜像 {reference} 缺少 {platform} 的完整内容"))?;
                Ok((reference.clone(), image.config.clone()))
            })
            .collect()
    }

    pub fn targets_for(&self, platform: &str) -> ImageTargets {
        self.images
            .iter()
            .filter_map(|(name, platforms)| {
                Some((name.clone(), platforms.get(platform)?.targets.clone()))
            })
            .collect()
    }

    pub fn verify_export(&self, references: &[String], platforms: &[String]) -> Result<()> {
        for platform in platforms {
            let images = self.images_for(platform)?;
            for reference in references {
                ensure!(
                    images.contains_key(reference),
                    "导出包缺少镜像 {reference}（{platform}）"
                );
            }
        }
        Ok(())
    }
}

struct TarIndex<'a> {
    file: &'a mut File,
    entries: BTreeMap<String, (u64, u64)>,
}

#[derive(Deserialize)]
struct Index {
    manifests: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
    size: u64,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Manifest {
    config: Descriptor,
    layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Config {
    os: String,
    architecture: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerImage {
    config: String,
    repo_tags: Option<Vec<String>>,
    layers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OciImage {
    Index(Index),
    Manifest(Manifest),
}

impl<'a> TarIndex<'a> {
    fn read(file: &'a mut File, length: u64) -> Result<Self> {
        let mut tar = tar::Archive::new(&mut *file);
        let mut entries = BTreeMap::new();
        for entry in tar.entries_with_seek()? {
            let entry = entry?;
            if entry.header().entry_type().is_file() {
                let name = entry.path()?;
                let path = name
                    .to_str()
                    .context("TAR 文件路径须为 UTF-8")?
                    .trim_start_matches("./");
                let end = entry.raw_file_position().checked_add(entry.size());
                ensure!(end.is_some_and(|end| end <= length), "TAR 数据不完整");
                ensure!(
                    entries
                        .insert(path.to_owned(), (entry.raw_file_position(), entry.size()))
                        .is_none(),
                    "TAR 包含重复的文件 {path}"
                );
            }
        }
        Ok(Self { file, entries })
    }

    fn bytes(&mut self, name: &str) -> Result<Vec<u8>> {
        let (offset, length) = self
            .entries
            .get(name)
            .copied()
            .with_context(|| format!("TAR 缺少 {name}"))?;
        ensure!(length <= 16 * 1024 * 1024, "镜像元数据过大");
        self.file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; length as usize];
        self.file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn blob_name(descriptor: &Descriptor) -> Result<String> {
        let digest = descriptor
            .digest
            .strip_prefix("sha256:")
            .filter(|digest| super::hex_digest(digest))
            .context("OCI 描述符的 SHA-256 无效")?;
        Ok(format!("blobs/sha256/{digest}"))
    }

    fn has_blob(&self, desc: &Descriptor) -> Result<bool> {
        let name = Self::blob_name(desc)?;
        Ok(self
            .entries
            .get(&name)
            .is_some_and(|(_, size)| *size == desc.size))
    }

    fn blob<T: DeserializeOwned>(&mut self, desc: &Descriptor) -> Result<T> {
        ensure!(self.has_blob(desc)?, "OCI 内容缺失或大小不一致");
        let bytes = self.bytes(&Self::blob_name(desc)?)?;
        ensure!(desc.digest == config_digest(&bytes), "OCI 元数据摘要不一致");
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn oci_platforms(
        &mut self,
        desc: &Descriptor,
        depth: usize,
        output: &mut Platforms,
    ) -> Result<()> {
        ensure!(depth < 8, "OCI 索引嵌套过深");
        if !self.has_blob(desc)? {
            // An OCI index may reference architectures that were not included in this export.
            return Ok(());
        }
        let image: OciImage = self.blob(desc)?;
        match image {
            OciImage::Index(index) => {
                for child in index.manifests {
                    self.oci_platforms(&child, depth + 1, output)?;
                }
            }
            OciImage::Manifest(manifest) => {
                if !self.has_blob(&manifest.config)? {
                    return Ok(());
                }
                for layer in &manifest.layers {
                    if !self.has_blob(layer)? {
                        return Ok(());
                    }
                }
                // Attestations may have an empty config and are not runnable images.
                let config: Option<Config> = self
                    .blob::<serde_json::Value>(&manifest.config)
                    .map(|value| serde_json::from_value(value).ok())?;
                if let Some(config) = config {
                    output
                        .entry(format!("{}/{}", config.os, config.architecture))
                        .or_insert_with(|| PlatformImage {
                            config: manifest.config.digest,
                            targets: vec![desc.digest.clone()],
                        });
                }
            }
        }
        Ok(())
    }

    fn images(&mut self) -> Result<BTreeMap<String, Platforms>> {
        let mut images = BTreeMap::new();
        if self.entries.contains_key("index.json") {
            let index: Index = serde_json::from_slice(&self.bytes("index.json")?)?;
            for descriptor in index.manifests {
                let Some(reference) = descriptor
                    .annotations
                    .get("io.containerd.image.name")
                    .or_else(|| {
                        descriptor
                            .annotations
                            .get("org.opencontainers.image.ref.name")
                    })
                    .filter(|name| super::valid_image_reference(name))
                else {
                    continue;
                };
                let mut platforms = Platforms::new();
                self.oci_platforms(&descriptor, 0, &mut platforms)?;
                for image in platforms.values_mut() {
                    if !image.targets.contains(&descriptor.digest) {
                        image.targets.push(descriptor.digest.clone());
                    }
                }
                images
                    .entry(reference.clone())
                    .or_insert_with(Platforms::new)
                    .extend(platforms);
            }
        }
        if images.is_empty() && self.entries.contains_key("manifest.json") {
            let manifests: Vec<DockerImage> =
                serde_json::from_slice(&self.bytes("manifest.json")?)?;
            for image in manifests {
                let Some(tags) = image.repo_tags else {
                    continue;
                };
                let bytes = self.bytes(image.config.trim_start_matches("./"))?;
                let config: Config = serde_json::from_slice(&bytes)?;
                for layer in &image.layers {
                    if !self.entries.contains_key(layer.trim_start_matches("./")) {
                        bail!("Docker 镜像归档缺少镜像层 {layer}");
                    }
                }
                let id = config_digest(&bytes);
                let platform = format!("{}/{}", config.os, config.architecture);
                for tag in tags {
                    ensure!(super::valid_image_reference(&tag), "TAR 中的镜像引用无效");
                    images.entry(tag).or_insert_with(Platforms::new).insert(
                        platform.clone(),
                        PlatformImage {
                            config: id.clone(),
                            targets: Vec::new(),
                        },
                    );
                }
            }
        }
        Ok(images)
    }
}

fn config_digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
